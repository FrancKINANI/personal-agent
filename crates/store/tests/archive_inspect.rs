//! `archive.inspect` decides whether a container deserves trust before anything
//! else reads it: structural integrity first, then internal consistency.

mod common;

use std::io::{Cursor, Write};

use common::{Harness, archive_command, create_with_history, harness};
use pad_domain::{DataClass, KernelError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// The manifest the kernel would write for these two record files, with counts
/// derived from the content so a fixture edit cannot trip the wrong check.
fn manifest_for(workflows: &[u8], events: &[u8]) -> Value {
    let parsed: Vec<Value> = serde_json::from_slice(workflows).expect("workflows");
    let events_parsed: Vec<Value> = serde_json::from_slice(events).expect("events");
    let count = |key: &str| -> usize {
        parsed
            .iter()
            .map(|w| w[key].as_array().map(Vec::len).unwrap_or(0))
            .sum()
    };
    json!({
        "archive_version": "1.0",
        "created_at": "2026-11-19T08:00:00Z",
        "producer": "test/1.0",
        "workflow_count": parsed.len(),
        "task_count": count("tasks"),
        "decision_count": count("decisions"),
        "event_count": events_parsed.len(),
        "maximum_data_class": "D2",
        "files": [
            { "path": "workflows.json", "sha256": sha256(workflows), "bytes": workflows.len() },
            { "path": "events.json", "sha256": sha256(events), "bytes": events.len() }
        ]
    })
}

/// Build a container out of exactly these entries.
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

/// The two record files of an archive the kernel produced.
fn records(h: &Harness) -> (Vec<u8>, Vec<u8>) {
    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");
    let zip = |name: &str| {
        let mut zip = zip::ZipArchive::new(Cursor::new(document.bytes.clone())).expect("zip");
        let mut file = zip.by_name(name).expect("entry");
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut content).expect("entry body");
        content
    };
    (zip("workflows.json"), zip("events.json"))
}

#[test]
fn accepts_an_archive_the_kernel_produced_and_reports_what_it_holds() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let report = pad_kernel::archive::inspect(&document.bytes).expect("verified archive");

    assert_eq!(report.archive_version, "1.0");
    assert_eq!(report.workflow_count, 1);
    assert_eq!(report.task_count, 1);
    assert_eq!(report.decision_count, 1);
    assert_eq!(report.event_count, 3);
    assert_eq!(report.maximum_data_class, DataClass::D2);
    assert_eq!(report.files.len(), 2);
}

#[test]
fn refuses_a_record_file_whose_digest_disagrees_with_the_manifest() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);
    let manifest = manifest_for(&workflows, &events);

    // Same length, still valid JSON, one character different inside a value:
    // only the digest can notice.
    let mut tampered = events.clone();
    let anchor = b"project.created";
    let at = tampered
        .windows(anchor.len())
        .position(|window| window == anchor)
        .expect("event type present");
    tampered[at] = b'q';
    assert_eq!(tampered.len(), events.len());
    let _: Vec<Value> = serde_json::from_slice(&tampered).expect("still valid JSON");

    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &tampered),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("events.json"),
                "reason names the file: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_container_entry_the_manifest_does_not_cover() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);
    let manifest = manifest_for(&workflows, &events);

    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &events),
        ("extra.json", b"{\"smuggled\":true}"),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("extra.json"),
                "reason names the entry: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_manifest_whose_counts_disagree_with_the_files() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);
    let mut manifest = manifest_for(&workflows, &events);
    manifest["workflow_count"] = json!(2);

    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("workflow_count"),
                "reason names the count: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Rewrite the events file through `edit`, then rebuild a manifest that covers
/// the new bytes, so only the history checks can refuse the result.
fn archive_with_edited_events(h: &Harness, edit: impl FnOnce(&mut Vec<Value>)) -> Vec<u8> {
    let (workflows, events) = records(h);
    let mut parsed: Vec<Value> = serde_json::from_slice(&events).expect("events");
    edit(&mut parsed);
    let edited = serde_json::to_vec(&parsed).expect("events serialize");
    let manifest = manifest_for(&workflows, &edited);
    pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &edited),
    ])
}

#[test]
fn refuses_an_event_that_belongs_to_no_archived_workflow() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let bytes = archive_with_edited_events(&h, |events| {
        let mut orphan = events[0].clone();
        orphan["workflow_id"] = json!("wf-orphan");
        events.push(orphan);
    });

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("wf-orphan"),
                "reason names the workflow: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_history_with_a_gap_in_its_sequence() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let bytes = archive_with_edited_events(&h, |events| {
        events[0]["sequence"] = json!(7);
    });

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("sequence"),
                "reason names the gap: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_an_archive_that_understates_its_data_class() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);
    let mut manifest = manifest_for(&workflows, &events);
    assert_eq!(manifest["maximum_data_class"], "D2");
    manifest["maximum_data_class"] = json!("D1");

    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("maximum_data_class"),
                "reason names the class: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_record_the_canonical_contract_rejects() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);

    // Well-typed, so serde accepts it: only the contract knows a timestamp is
    // not a date-time.
    let mut parsed: Vec<Value> = serde_json::from_slice(&workflows).expect("workflows");
    parsed[0]["created_at"] = json!("yesterday");
    let edited = serde_json::to_vec(&parsed).expect("workflows serialize");

    let manifest = manifest_for(&edited, &events);
    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &edited),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("workflows.json"),
                "reason names the file: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_manifest_that_violates_the_canonical_contract() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);
    let mut manifest = manifest_for(&workflows, &events);
    manifest["archive_version"] = json!("2.0");

    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &workflows),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains("manifest.json"),
                "reason names the manifest: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn refuses_an_archive_that_reuses_a_workflow_identifier() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);

    let mut parsed: Vec<Value> = serde_json::from_slice(&workflows).expect("workflows");
    let duplicate = parsed[0].clone();
    parsed.push(duplicate);
    let edited = serde_json::to_vec(&parsed).expect("workflows serialize");
    let manifest = manifest_for(&edited, &events);
    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &edited),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(reason.contains("identifier"), "{reason}");
            assert!(reason.contains("more than once"), "{reason}");
        }
        other => panic!("expected an identifier refusal, got {other:?}"),
    }
}

#[test]
fn refuses_a_task_whose_dependency_is_outside_its_workflow() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let (workflows, events) = records(&h);

    let mut parsed: Vec<Value> = serde_json::from_slice(&workflows).expect("workflows");
    parsed[0]["tasks"][0]["dependency_ids"] = json!(["task-missing"]);
    let edited = serde_json::to_vec(&parsed).expect("workflows serialize");
    let manifest = manifest_for(&edited, &events);
    let bytes = pack(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("workflows.json", &edited),
        ("events.json", &events),
    ]);

    match pad_kernel::archive::inspect(&bytes) {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(reason.contains("dependency"), "{reason}");
        }
        other => panic!("expected a dependency refusal, got {other:?}"),
    }
}

#[test]
fn reports_the_digest_of_the_container_it_verified() {
    let h = harness();
    create_with_history(&h, "own", "owner-0001");
    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let report = pad_kernel::archive::inspect(&document.bytes).expect("verified");
    assert_eq!(
        report.sha256,
        sha256(&document.bytes),
        "the report names the file by the digest a sender can publish out of band"
    );
    assert_eq!(report.bytes as usize, document.bytes.len());
}
