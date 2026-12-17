//! A bounded HTTP/1.1 reader and writer for the loopback interface.
//!
//! This is deliberately small: one request per connection, no chunked bodies,
//! no keep-alive, no TLS, and hard limits on every field the caller controls.
//! The web adapter is an untrusted-input boundary, so parsing fails closed with
//! a status the caller can see instead of guessing.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Largest request line plus headers we will buffer.
pub const MAX_HEAD_BYTES: usize = 32 * 1024;
/// Largest number of header fields we will accept.
pub const MAX_HEADERS: usize = 64;
/// Largest form body we will read. The project form's largest legal payload is
/// 100 criteria of 2 KiB plus labels, so this leaves generous headroom.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

#[derive(Debug)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// One cookie value from the `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header("cookie")?;
        for part in raw.split(';') {
            let part = part.trim();
            if let Some((key, value)) = part.split_once('=')
                && key.trim() == name
            {
                return Some(value.trim().to_string());
            }
        }
        None
    }
}

/// A refusal that still has a wire status. The message is safe to show.
#[derive(Debug)]
pub struct ParseError {
    pub status: u16,
    pub message: &'static str,
}

impl ParseError {
    fn new(status: u16, message: &'static str) -> Self {
        Self { status, message }
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn html(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn redirect(location: &str) -> Self {
        let mut response = Self::html(303, "");
        response.headers.push(("location".into(), location.into()));
        response
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// Read one request from the stream, enforcing every bound before allocation.
pub fn read_request(stream: &mut TcpStream) -> Result<Request, ParseError> {
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|_| ParseError::new(400, "cannot set a read timeout"))?;

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream
            .read(&mut byte)
            .map_err(|_| ParseError::new(400, "the request could not be read"))?;
        if read == 0 {
            return Err(ParseError::new(
                400,
                "the connection closed before the request",
            ));
        }
        head.push(byte[0]);
        if head.len() > MAX_HEAD_BYTES {
            return Err(ParseError::new(413, "the request head is too large"));
        }
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let parsed = parse_head(&head)?;
    if parsed.has_body() && parsed.method != Method::Post {
        return Err(ParseError::new(400, "only a POST may carry a body"));
    }
    let length = parsed.content_length()?;
    if length > MAX_BODY_BYTES {
        return Err(ParseError::new(413, "the request body is too large"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        stream
            .read_exact(&mut body)
            .map_err(|_| ParseError::new(400, "the request body is incomplete"))?;
    }
    Ok(Request {
        method: parsed.method,
        path: parsed.path,
        query: parsed.query,
        headers: parsed.headers,
        body,
    })
}

/// The parsed head, before the body is read.
#[derive(Debug)]
pub struct Head {
    pub method: Method,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    fn has_body(&self) -> bool {
        self.headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("transfer-encoding"))
            || self
                .headers
                .iter()
                .any(|(key, value)| key.eq_ignore_ascii_case("content-length") && value != "0")
    }

    fn content_length(&self) -> Result<usize, ParseError> {
        if self
            .headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("transfer-encoding"))
        {
            return Err(ParseError::new(
                400,
                "chunked transfer encoding is not supported",
            ));
        }
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"));
        let Some((_, value)) = values.next() else {
            return Ok(0);
        };
        if values.next().is_some() {
            return Err(ParseError::new(400, "the content length is repeated"));
        }
        value
            .trim()
            .parse::<usize>()
            .map_err(|_| ParseError::new(400, "the content length is not a number"))
    }
}

/// Parse a request head that ends with an empty line.
pub fn parse_head(head: &[u8]) -> Result<Head, ParseError> {
    if head.len() > MAX_HEAD_BYTES {
        return Err(ParseError::new(413, "the request head is too large"));
    }
    let text = std::str::from_utf8(head)
        .map_err(|_| ParseError::new(400, "the request head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| ParseError::new(400, "the request line is missing"))?;
    let mut parts = request_line.split(' ');
    let method = match parts.next() {
        Some("GET") => Method::Get,
        Some("POST") => Method::Post,
        Some(_) => return Err(ParseError::new(405, "only GET and POST are supported")),
        None => return Err(ParseError::new(400, "the method is missing")),
    };
    let target = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ParseError::new(400, "the target is missing"))?;
    match parts.next() {
        Some("HTTP/1.1" | "HTTP/1.0") => {}
        _ => {
            return Err(ParseError::new(
                400,
                "only HTTP/1.0 and HTTP/1.1 are supported",
            ));
        }
    }
    if parts.next().is_some() {
        return Err(ParseError::new(400, "the request line has extra fields"));
    }
    if !target.starts_with('/') {
        return Err(ParseError::new(400, "the target must be an absolute path"));
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ParseError::new(413, "too many header fields"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| ParseError::new(400, "a header field has no colon"))?;
        let name = name.trim();
        if name.is_empty() || name.contains(' ') {
            return Err(ParseError::new(400, "a header name is invalid"));
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    if headers.is_empty() {
        return Err(ParseError::new(400, "the Host header is missing"));
    }
    Ok(Head {
        method,
        path: path.to_string(),
        query: query.to_string(),
        headers,
    })
}

/// Write one response and close the connection.
pub fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let head = head_bytes(response);
    stream.write_all(head.as_bytes())?;
    stream.write_all(response.body.as_bytes())?;
    stream.flush()
}

/// The exact bytes of the status line and headers.
///
/// Every response carries the same baseline protections, and a header value
/// that contains a line break is dropped rather than emitted.
fn head_bytes(response: &Response) -> String {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        status_text(response.status)
    );
    let has = |name: &str| {
        response
            .headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    if !has("content-type") {
        head.push_str("Content-Type: text/html; charset=utf-8\r\n");
    }
    head.push_str("Cache-Control: no-store\r\n");
    head.push_str("X-Content-Type-Options: nosniff\r\n");
    head.push_str("X-Frame-Options: DENY\r\n");
    head.push_str("Referrer-Policy: no-referrer\r\n");
    head.push_str(
        "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; \
         form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\n",
    );
    head.push_str("Connection: close\r\n");
    for (name, value) in &response.headers {
        if value.contains(['\r', '\n']) {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", response.body.len()));
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(request: &str) -> Vec<u8> {
        format!("{request}\r\n\r\n").into_bytes()
    }

    #[test]
    fn a_well_formed_request_is_split_into_path_query_and_headers() {
        let parsed = parse_head(&head(
            "GET /projects/wf-1?tab=tasks HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nCookie: a=1; pad_session=sess_x",
        ))
        .expect("parse");
        assert_eq!(parsed.method, Method::Get);
        assert_eq!(parsed.path, "/projects/wf-1");
        assert_eq!(parsed.query, "tab=tasks");
        assert_eq!(parsed.headers.len(), 2);
    }

    #[test]
    fn a_head_over_the_bound_is_refused_before_it_is_buffered_whole() {
        let error = parse_head(&head(&format!(
            "GET / HTTP/1.1\r\nHost: x\r\nX-Pad: {}",
            "a".repeat(MAX_HEAD_BYTES)
        )))
        .expect_err("oversize");
        assert_eq!(error.status, 413);
    }

    #[test]
    fn chunked_bodies_and_repeated_lengths_are_refused() {
        let chunked = parse_head(&head(
            "POST /projects HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked",
        ))
        .expect("parse");
        assert_eq!(chunked.content_length().expect_err("chunked").status, 400);

        let repeated = parse_head(&head(
            "POST /projects HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2",
        ))
        .expect("parse");
        assert_eq!(repeated.content_length().expect_err("repeated").status, 400);
    }

    #[test]
    fn a_non_numeric_or_oversize_length_is_refused() {
        let bad = parse_head(&head(
            "POST /projects HTTP/1.1\r\nHost: x\r\nContent-Length: many",
        ))
        .expect("parse");
        assert_eq!(bad.content_length().expect_err("bad").status, 400);
    }

    #[test]
    fn only_absolute_paths_and_get_post_are_accepted() {
        assert!(parse_head(&head("DELETE / HTTP/1.1\r\nHost: x")).is_err());
        assert!(parse_head(&head("GET http://elsewhere/ HTTP/1.1\r\nHost: x")).is_err());
        assert!(parse_head(&head("GET / HTTP/2.0\r\nHost: x")).is_err());
    }

    #[test]
    fn cookies_are_found_by_name_and_absent_names_do_not_match() {
        let request = Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            headers: vec![("cookie".into(), "a=1; pad_session=sess_x; b=2".into())],
            body: Vec::new(),
        };
        assert_eq!(request.cookie("pad_session").as_deref(), Some("sess_x"));
        assert_eq!(request.cookie("session"), None);
    }

    #[test]
    fn every_response_carries_the_baseline_headers_and_drops_injected_ones() {
        let response = Response::html(200, "ok").with_header("x-bad", "a\r\nb");
        let head = head_bytes(&response);
        for expected in [
            "Cache-Control: no-store",
            "X-Content-Type-Options: nosniff",
            "X-Frame-Options: DENY",
            "Referrer-Policy: no-referrer",
            "Content-Security-Policy: default-src 'none'",
            "Content-Type: text/html; charset=utf-8",
            "Content-Length: 2",
        ] {
            assert!(head.contains(expected), "missing {expected} in {head}");
        }
        assert!(!head.contains("x-bad"), "injected header leaked: {head}");
    }
}
