//! `application/x-www-form-urlencoded` parsing with hard bounds.
//!
//! The web adapter accepts forms from a browser it does not trust. Duplicate
//! keys are refused instead of resolved by an implicit precedence rule, and
//! every field is bounded before it reaches a command.

const MAX_FIELDS: usize = 64;
const MAX_KEY_BYTES: usize = 256;
const MAX_VALUE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub struct FormError {
    pub message: &'static str,
}

impl FormError {
    fn new(message: &'static str) -> Self {
        Self { message }
    }
}

/// Parse a form body into ordered key/value pairs.
pub fn parse_form(body: &[u8]) -> Result<Vec<(String, String)>, FormError> {
    let text = std::str::from_utf8(body).map_err(|_| FormError::new("the form is not UTF-8"))?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut fields = Vec::new();
    for pair in text.split('&') {
        if fields.len() >= MAX_FIELDS {
            return Err(FormError::new("too many form fields"));
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(raw_key)?;
        let value = decode(raw_value)?;
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(FormError::new("a form field name is invalid"));
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(FormError::new("a form value is too large"));
        }
        if fields.iter().any(|(existing, _)| existing == &key) {
            return Err(FormError::new("a form field is repeated"));
        }
        fields.push((key, value));
    }
    Ok(fields)
}

/// Look up one field by name.
pub fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn decode(input: &str) -> Result<String, FormError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                let hex = bytes
                    .get(index + 1..index + 3)
                    .ok_or_else(|| FormError::new("a percent escape is truncated"))?;
                let text = std::str::from_utf8(hex)
                    .map_err(|_| FormError::new("a percent escape is invalid"))?;
                let byte = u8::from_str_radix(text, 16)
                    .map_err(|_| FormError::new("a percent escape is invalid"))?;
                out.push(byte);
                index += 3;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| FormError::new("the form is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_and_plus_decoding_round_trips_text() {
        let fields = parse_form(b"title=Hello+world%21&objective=a%26b").expect("parse");
        assert_eq!(field(&fields, "title"), Some("Hello world!"));
        assert_eq!(field(&fields, "objective"), Some("a&b"));
    }

    #[test]
    fn a_missing_equals_means_an_empty_value() {
        let fields = parse_form(b"flag").expect("parse");
        assert_eq!(field(&fields, "flag"), Some(""));
    }

    #[test]
    fn a_repeated_field_is_refused_instead_of_silently_resolved() {
        let error = parse_form(b"title=a&title=b").expect_err("repeated");
        assert!(error.message.contains("repeated"), "{}", error.message);
    }

    #[test]
    fn a_bad_percent_escape_is_refused() {
        assert!(parse_form(b"title=%zz").is_err());
        assert!(parse_form(b"title=%2").is_err());
        assert!(parse_form(b"title=%ff").is_err(), "invalid UTF-8");
    }

    #[test]
    fn an_oversize_value_is_refused() {
        let body = format!("title={}", "a".repeat(MAX_VALUE_BYTES + 1));
        assert!(parse_form(body.as_bytes()).is_err());
    }

    #[test]
    fn too_many_fields_are_refused() {
        let body = (0..MAX_FIELDS + 1)
            .map(|index| format!("f{index}=x"))
            .collect::<Vec<_>>()
            .join("&");
        assert!(parse_form(body.as_bytes()).is_err());
    }
}
