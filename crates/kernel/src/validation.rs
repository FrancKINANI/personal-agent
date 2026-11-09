//! Canonical JSON Schema validation (Draft 2020-12).
//!
//! `contracts/` is a vendored copy of the canonical contracts, whose source of
//! truth is the `personal-agent-architecture` documentation repository. It is
//! synced from there by `mise run contracts:sync` and checked by
//! `mise run contracts:check`. Format assertions are enabled so
//! `format: date-time` is enforced, not annotated.

use std::path::PathBuf;
use std::sync::OnceLock;

use jsonschema::Validator;
use serde_json::Value;

use pad_domain::KernelError;

const SCHEMA_REL: &str = "contracts/core-contracts.schema.json";

/// Locate the vendored contract set by walking up from this crate to the repo
/// root.
pub fn schema_path() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let candidate = dir.join(SCHEMA_REL);
        if candidate.is_file() {
            return candidate;
        }
        if !dir.pop() {
            break;
        }
    }
    PathBuf::from(SCHEMA_REL)
}

fn compile() -> Result<Validator, String> {
    let path = schema_path();
    let bytes =
        std::fs::read(&path).map_err(|e| format!("cannot read schema {}: {e}", path.display()))?;
    let schema: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("schema is not valid JSON: {e}"))?;
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .map_err(|e| format!("schema does not compile: {e}"))
}

fn compiled() -> &'static Result<Validator, String> {
    static V: OnceLock<Result<Validator, String>> = OnceLock::new();
    V.get_or_init(compile)
}

/// Validate an arbitrary instance against the canonical schema.
pub fn validate_instance(instance: &Value) -> Result<(), KernelError> {
    let validator = compiled()
        .as_ref()
        .map_err(|e| KernelError::Internal(e.clone()))?;
    if validator.is_valid(instance) {
        return Ok(());
    }
    let mut problems: Vec<String> = validator
        .iter_errors(instance)
        .take(16)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    if problems.is_empty() {
        problems.push("instance rejected without a reported detail".into());
    }
    Err(KernelError::SchemaViolation(problems.join("; ")))
}

/// Validate a typed command by first serializing it to its wire form.
pub fn validate_command(cmd: &pad_domain::KernelCommand) -> Result<(), KernelError> {
    let value = serde_json::to_value(cmd)
        .map_err(|e| KernelError::Internal(format!("cannot serialize command: {e}")))?;
    validate_instance(&value)
}
