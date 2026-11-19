//! `archive.create` renders the whole owner's instance as the portable,
//! versioned ZIP of ADR 0005, and never writes state.

mod common;

use std::io::{Cursor, Read};

use common::{Harness, create_command, harness};
use pad_domain::{KernelCommand, KernelError, Workflow, WorkflowEvent};
use pad_kernel::validation;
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
