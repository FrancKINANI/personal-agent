//! Validator-agreement test (spec SC-004).
//!
//! The Node `tools/contract-check` and this Rust validator must reach the same
//! verdict on the canonical example set. This test runs the Rust validator over
//! every example: `valid/` must be accepted, `invalid/` must be rejected.

use std::fs;
use std::path::PathBuf;

use pad_kernel::validation;
use serde_json::Value;

fn examples_dir() -> PathBuf {
    validation::schema_path()
        .parent()
        .expect("schema has a parent")
        .join("examples")
}

fn json_files(dir: &PathBuf) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
}

fn load(path: &PathBuf) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn valid_examples_are_accepted() {
    let dir = examples_dir().join("valid");
    let files = json_files(&dir);
    for path in &files {
        let instance = load(path);
        if let Err(e) = validation::validate_instance(&instance) {
            panic!(
                "{} should be accepted but was rejected: {e}",
                path.display()
            );
        }
    }
    assert!(
        files.len() >= 20,
        "expected a non-trivial valid set, got {}",
        files.len()
    );
}

#[test]
fn invalid_examples_are_rejected() {
    let dir = examples_dir().join("invalid");
    let files = json_files(&dir);
    for path in &files {
        let instance = load(path);
        assert!(
            validation::validate_instance(&instance).is_err(),
            "{} should be rejected but was accepted",
            path.display()
        );
    }
    assert!(
        files.len() >= 40,
        "expected a non-trivial invalid set, got {}",
        files.len()
    );
}
