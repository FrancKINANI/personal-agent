//! `archive.create` renders the whole owner's instance as the portable,
//! versioned ZIP of ADR 0005, and never writes state.

mod common;

use std::io::{Cursor, Read};

use common::{Harness, create_command, harness};
use pad_domain::{KernelCommand, KernelError, Workflow, WorkflowEvent};
use pad_kernel::{Store, validation};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

fn archive_command(command_id: &str, principal_id: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "archive.create",
        "workflow_id": null,
        "expected_revision": null,
        "input": {},
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid archive.create command")
}

/// Read one entry out of the produced container.
fn entry(bytes: &[u8], name: &str) -> Vec<u8> {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).expect("zip container");
    let mut file = zip.by_name(name).expect("entry present");
    let mut content = Vec::new();
    file.read_to_end(&mut content).expect("entry readable");
    content
}

fn manifest(archive: &[u8]) -> Value {
    serde_json::from_slice(&entry(archive, "manifest.json")).expect("manifest is JSON")
}

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// Create a workflow with a task, a decision and several events.
fn populated(h: &Harness, principal_id: &str, tag: &str) -> String {
    let mut create = create_command(&format!("{tag}-1"), "Ledger");
    create.principal_id = principal_id.to_string();
    let workflow_id = h
        .service
        .execute(&create)
        .expect("create")
        .workflow_id
        .expect("workflow id");

    let task: KernelCommand = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": format!("{tag}-2"),
        "request_id": "req-2",
        "principal_id": principal_id,
        "operation": "task.add",
        "workflow_id": workflow_id,
        "expected_revision": 1,
        "input": { "title": "Reconcile", "priority": "normal", "dependency_ids": [] },
        "source_refs": [],
        "trace_id": "trace-2"
    }))
    .expect("task command");
    h.service.execute(&task).expect("add task");

    let decision: KernelCommand = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": format!("{tag}-3"),
        "request_id": "req-3",
        "principal_id": principal_id,
        "operation": "decision.record",
        "workflow_id": workflow_id,
        "expected_revision": 2,
        "input": { "content": "Keep the ledger exported weekly." },
        "source_refs": [],
        "trace_id": "trace-3"
    }))
    .expect("decision command");
    h.service.execute(&decision).expect("record decision");

    workflow_id
}

#[test]
fn archive_carries_the_owner_history_and_a_verifiable_manifest() {
    let h = harness();
    let workflow_id = populated(&h, "owner-0001", "own");
    let foreign = populated(&h, "owner-0002", "other");

    let before = h.store.count_events().expect("events");

    let result = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive");
    assert_eq!(
        h.store.count_events().expect("events"),
        before,
        "a read writes no event"
    );
    assert_eq!(result.workflow_id, None);
    assert_eq!(result.event_id, None, "an archive writes no event");
    assert!(!result.replayed);
    let document = result.archive.expect("archive document");
    assert!(document.file_name.starts_with("pad-archive-"));
    assert!(document.file_name.ends_with(".zip"));
    assert_eq!(document.sha256, sha256(&document.bytes));
    assert!(!document.bytes.is_empty());

    let manifest = manifest(&document.bytes);
    validation::validate_instance(&manifest).expect("manifest matches its contract");
    assert_eq!(manifest["archive_version"], "1.0");
    assert_eq!(
        manifest["producer"],
        concat!("pad-kernel/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(manifest["workflow_count"], 1, "only the owner's workflow");
    assert_eq!(manifest["task_count"], 1);
    assert_eq!(manifest["decision_count"], 1);
    assert_eq!(manifest["maximum_data_class"], "D2");

    let workflows: Vec<Workflow> =
        serde_json::from_slice(&entry(&document.bytes, "workflows.json"))
            .expect("workflows are canonical documents");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0].workflow_id, workflow_id);
    assert_ne!(workflows[0].workflow_id, foreign);

    let events: Vec<WorkflowEvent> = serde_json::from_slice(&entry(&document.bytes, "events.json"))
        .expect("events are canonical documents");
    assert!(!events.is_empty());
    assert!(events.iter().all(|event| event.workflow_id == workflow_id));
    assert_eq!(manifest["event_count"], events.len());

    let files = manifest["files"].as_array().expect("file entries");
    assert_eq!(files.len(), 2);
    for file in files {
        let name = file["path"].as_str().expect("path");
        let content = entry(&document.bytes, name);
        assert_eq!(file["sha256"], sha256(&content), "{name} digest");
        assert_eq!(file["bytes"], content.len(), "{name} size");
    }
}

#[test]
fn an_empty_instance_produces_a_valid_empty_archive() {
    let h = harness();
    let document = h
        .service
        .execute(&archive_command("cmd-1", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let manifest = manifest(&document.bytes);
    validation::validate_instance(&manifest).expect("manifest matches its contract");
    assert_eq!(manifest["workflow_count"], 0);
    assert_eq!(manifest["task_count"], 0);
    assert_eq!(manifest["decision_count"], 0);
    assert_eq!(manifest["event_count"], 0);
    assert_eq!(manifest["maximum_data_class"], "D0");

    let workflows: Vec<Workflow> =
        serde_json::from_slice(&entry(&document.bytes, "workflows.json")).expect("workflows");
    let events: Vec<WorkflowEvent> =
        serde_json::from_slice(&entry(&document.bytes, "events.json")).expect("events");
    assert!(workflows.is_empty());
    assert!(events.is_empty());
}

#[test]
fn archive_creation_is_owner_only_and_takes_no_target() {
    let h = harness();

    let mut agent = archive_command("cmd-1", "owner-0001");
    agent.origin = Some(
        serde_json::from_value(json!({
            "actor_type": "agent",
            "actor_id": "agent-x",
            "actor_version": "1.0.0",
            "proposal_ref": "proposal-1"
        }))
        .expect("origin"),
    );
    assert!(matches!(
        h.service.execute(&agent),
        Err(KernelError::Forbidden(_))
    ));

    let mut targeted = archive_command("cmd-2", "owner-0001");
    targeted.workflow_id = Some("wf-0001".to_string());
    assert!(matches!(
        h.service.execute(&targeted),
        Err(KernelError::SchemaViolation(_))
    ));

    let mut scoped = archive_command("cmd-3", "owner-0001");
    scoped.input = json!({ "format": "zip" });
    assert!(matches!(
        h.service.execute(&scoped),
        Err(KernelError::SchemaViolation(_))
    ));
}

#[test]
fn archives_of_the_same_instant_with_different_content_get_distinct_file_names() {
    let h = harness();
    populated(&h, "owner-0001", "own");

    let at = "2026-11-19T08:00:00.5Z";
    let empty = pad_kernel::archive::build(&[], at).expect("empty archive");
    let snapshots = h.store.snapshot("owner-0001").expect("snapshot");
    let full = pad_kernel::archive::build(&snapshots, at).expect("full archive");

    assert_ne!(
        empty.bytes, full.bytes,
        "the two archives hold different data"
    );
    assert_ne!(
        empty.file_name, full.file_name,
        "two archives of one instant must not share a name: the adapter would overwrite one"
    );
}

#[test]
fn the_debug_rendering_of_a_document_is_a_summary_not_a_byte_dump() {
    let h = harness();
    populated(&h, "owner-0001", "own");
    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let rendered = format!("{document:?}");
    assert!(
        rendered.len() < 300,
        "debug rendering must not print every byte (got {} chars)",
        rendered.len()
    );
    assert!(rendered.contains(&document.file_name));
    assert!(rendered.contains(&document.sha256));
}

/// Entry names actually present in the container, in archive order.
fn names(bytes: &[u8]) -> Vec<String> {
    ZipArchive::new(Cursor::new(bytes))
        .expect("zip container")
        .file_names()
        .map(|name| name.expect("entry name").to_string())
        .collect()
}

/// Issue the owner confirmation a deletion consumes.
fn approve(h: &Harness, command_id: &str, workflow_id: &str, expected_revision: i64) -> String {
    let result = h
        .service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": command_id,
                "request_id": format!("req-{command_id}"),
                "principal_id": "owner-0001",
                "operation": "approval.issue",
                "workflow_id": workflow_id,
                "expected_revision": expected_revision,
                "input": {},
                "source_refs": [],
                "trace_id": format!("trace-{command_id}")
            }))
            .expect("approval command"),
        )
        .expect("issue approval");
    result.approval.expect("approval").approval_id
}

#[test]
fn the_container_holds_exactly_the_entries_the_manifest_declares() {
    let h = harness();
    populated(&h, "owner-0001", "own");
    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let mut entries = names(&document.bytes);
    entries.sort();
    assert_eq!(
        entries,
        ["events.json", "manifest.json", "workflows.json"],
        "an undeclared entry would carry data the manifest does not cover"
    );

    let manifest = manifest(&document.bytes);
    let declared: Vec<&str> = manifest["files"]
        .as_array()
        .expect("file entries")
        .iter()
        .map(|file| file["path"].as_str().expect("path"))
        .collect();
    assert_eq!(
        declared,
        ["workflows.json", "events.json"],
        "the manifest covers every entry except itself"
    );
}

#[test]
fn a_pending_approval_is_archived_as_history_but_never_as_approval_state() {
    let h = harness();
    let workflow_id = populated(&h, "owner-0001", "own");
    let approval_id = approve(&h, "cmd-approve", &workflow_id, 3);

    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let events: Vec<WorkflowEvent> =
        serde_json::from_slice(&entry(&document.bytes, "events.json")).expect("events");
    let issued = events
        .iter()
        .find(|event| event.event_type == "approval.issued")
        .expect("the issuance is part of the workflow history");
    assert!(
        issued.payload.to_string().contains(&approval_id),
        "history keeps the approval it recorded"
    );
    assert!(
        !names(&document.bytes)
            .iter()
            .any(|name| name.contains("approval")),
        "no approval record file: a restore must not find a usable confirmation"
    );
}

#[test]
fn a_purged_workflow_and_its_tombstone_stay_out_of_the_archive() {
    let h = harness();
    let doomed = populated(&h, "owner-0001", "doomed");
    let survivor = populated(&h, "owner-0001", "survivor");
    let approval_id = approve(&h, "cmd-approve", &doomed, 3);
    h.service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-delete",
                "request_id": "req-delete",
                "principal_id": "owner-0001",
                "operation": "project.delete",
                "workflow_id": doomed,
                "expected_revision": 3,
                "input": { "confirmation_id": approval_id },
                "source_refs": [],
                "trace_id": "trace-delete"
            }))
            .expect("delete command"),
        )
        .expect("delete");

    let document = h
        .service
        .execute(&archive_command("cmd-9", "owner-0001"))
        .expect("archive")
        .archive
        .expect("archive document");

    let workflows: Vec<Workflow> =
        serde_json::from_slice(&entry(&document.bytes, "workflows.json")).expect("workflows");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0].workflow_id, survivor);

    let events: Vec<WorkflowEvent> =
        serde_json::from_slice(&entry(&document.bytes, "events.json")).expect("events");
    assert!(events.iter().all(|event| event.workflow_id == survivor));
    assert!(
        !names(&document.bytes)
            .iter()
            .any(|name| name.contains("tombstone") || name.contains("approval")),
        "deletion evidence is the ledger's job, not the archive's"
    );
}
