//! `archive.inspect` reads untrusted bytes. These tests bound what a hostile
//! container can make the kernel allocate.

mod common;

use std::io::{Cursor, Write};

use common::{archive_command, create_with_history, harness};
use pad_domain::KernelError;
use pad_kernel::archive::{
    MAX_CONTAINER_BYTES, MAX_ENTRIES, MAX_MANIFEST_BYTES, MAX_RECORD_BYTES, inspect,
};
use serde_json::json;
use sha2::{Digest, Sha256};

const OWNER: &str = "owner-0001";

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// Build a container out of exactly these entries, uncompressed.
fn pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (name, content) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("entry");
            writer.write_all(content).expect("entry body");
        }
        writer.finish().expect("container");
    }
    cursor.into_inner()
}

/// A manifest that satisfies the canonical contract, describing exactly these
/// two record files.
fn manifest_for(workflows: &[u8], events: &[u8]) -> Vec<u8> {
    let manifest = json!({
        "archive_version": "1.0",
        "created_at": "2026-11-19T08:00:00Z",
        "producer": "test/1.0",
        "workflow_count": 0,
        "task_count": 0,
        "decision_count": 0,
        "event_count": 0,
        "maximum_data_class": "D2",
        "files": [
            { "path": "workflows.json", "sha256": sha256(workflows), "bytes": workflows.len() },
            { "path": "events.json", "sha256": sha256(events), "bytes": events.len() }
        ]
    });
    serde_json::to_vec(&manifest).expect("manifest")
}

fn rejected_reason(outcome: Result<pad_kernel::archive::ArchiveInspection, KernelError>) -> String {
    match outcome {
        Err(KernelError::ArchiveRejected(reason)) => reason,
        other => panic!("expected an archive refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_container_above_the_published_size_limit() {
    let bytes = vec![0u8; MAX_CONTAINER_BYTES as usize + 1];
    let reason = rejected_reason(inspect(&bytes));
    assert!(reason.contains("container"), "{reason}");
    assert!(
        reason.contains(&MAX_CONTAINER_BYTES.to_string()),
        "{reason}"
    );
}

#[test]
fn refuses_a_container_with_more_entries_than_the_limit_allows() {
    let names: Vec<String> = (0..=MAX_ENTRIES).map(|index| format!("e{index}")).collect();
    let entries: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), &b"x"[..]))
        .collect();
    let bytes = pack(&entries);
    let reason = rejected_reason(inspect(&bytes));
    assert!(reason.contains("entries"), "{reason}");
}

#[test]
fn refuses_a_manifest_above_its_size_limit() {
    let big = vec![b' '; MAX_MANIFEST_BYTES + 1];
    let bytes = pack(&[("manifest.json", &big)]);
    let reason = rejected_reason(inspect(&bytes));
    assert!(reason.contains("manifest.json"), "{reason}");
    assert!(reason.contains("larger than"), "{reason}");
}

#[test]
fn refuses_a_record_file_above_its_size_limit() {
    let big = vec![b' '; MAX_RECORD_BYTES + 1];
    let manifest = manifest_for(&big, b"[]");
    let bytes = pack(&[
        ("manifest.json", &manifest),
        ("workflows.json", &big),
        ("events.json", b"[]"),
    ]);
    let reason = rejected_reason(inspect(&bytes));
    assert!(reason.contains("workflows.json"), "{reason}");
    assert!(reason.contains("larger than"), "{reason}");
}

/// An archive the kernel produced must stay inside the ceiling it enforces on
/// input: it must never hand out a container its own reader would refuse.
#[test]
fn the_kernels_own_archive_stays_inside_the_published_limits() {
    let h = harness();
    create_with_history(&h, "limits", OWNER);
    let result = h
        .service
        .execute(&archive_command("cmd-limits", OWNER))
        .expect("archive");
    let archive = result.archive.expect("archive document");

    assert!(archive.bytes.len() as u64 <= MAX_CONTAINER_BYTES);
    let inspection = inspect(&archive.bytes).expect("the kernel's own archive");
    assert_eq!(inspection.sha256, archive.sha256);
    assert!(inspection.files.len() <= MAX_ENTRIES);
    assert!(
        inspection
            .files
            .iter()
            .all(|file| file.bytes <= MAX_RECORD_BYTES)
    );
}
