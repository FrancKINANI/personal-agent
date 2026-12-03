//! `archive.import` restores a verified container into an empty instance, in one
//! transaction, without resurrecting any confirmation.

mod common;

use std::io::{Cursor, Read, Write};

use common::{Harness, archive_command, create_with_history, get_command, harness};
use pad_domain::{KernelCommand, KernelError, Workflow, WorkflowEvent};
use pad_kernel::{ImportRequest, Store};
use serde_json::json;

const SOURCE_OWNER: &str = "owner-0001";
const TARGET_OWNER: &str = "owner-0002";

fn import_command(command_id: &str, principal_id: &str, mode: &str, sha256: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "archive.import",
        "workflow_id": null,
        "expected_revision": null,
        "input": { "mode": mode, "sha256": sha256 },
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid archive.import command")
}

/// Produce the archive of one source instance.
fn archive_of(h: &Harness, command_id: &str) -> (Vec<u8>, String) {
    let document = h
        .service
        .execute(&archive_command(command_id, SOURCE_OWNER))
        .expect("archive")
        .archive
        .expect("archive document");
    (document.bytes, document.sha256)
}

fn read_entry(container: &[u8], name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(Cursor::new(container)).expect("zip");
    let mut file = zip.by_name(name).expect("entry");
    let mut content = Vec::new();
    file.read_to_end(&mut content).expect("entry body");
    content
}

fn repack(container: &[u8], name: &str, replacement: &[u8]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for entry in ["manifest.json", "workflows.json", "events.json"] {
            let body = if entry == name {
                replacement.to_vec()
            } else {
                read_entry(container, entry)
            };
            writer
                .start_file(entry, zip::write::SimpleFileOptions::default())
                .expect("entry");
            writer.write_all(&body).expect("entry body");
        }
        writer.finish().expect("container");
    }
    cursor.into_inner()
}

#[test]
fn a_verified_archive_round_trips_into_an_empty_instance() {
    let source = harness();
    let workflow_id = create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    let result = target
        .service
        .import_archive(
            &import_command("cmd-import", TARGET_OWNER, "apply", &sha256),
            &bytes,
        )
        .expect("import");

    let report = result.archive_import.expect("import report");
    assert!(report.applied, "apply writes");
    assert_eq!(report.inspection.workflow_count, 1);
    assert_eq!(report.inspection.task_count, 1);
    assert_eq!(report.inspection.decision_count, 1);
    assert_eq!(report.inspection.event_count, 3);
    assert_eq!(report.inspection.sha256, sha256);
    assert!(!result.replayed);

    // The restored workflow is reachable by the importing owner, with its
    // children and its whole event history.
    let restored = target
        .service
        .execute(&get_command("cmd-get", TARGET_OWNER, &workflow_id))
        .expect("read restored workflow")
        .state
        .expect("state");
    assert_eq!(restored.workflow_id, workflow_id);
    assert_eq!(restored.owner_id, TARGET_OWNER);
    assert_eq!(restored.tasks.len(), 1);
    assert_eq!(restored.decisions.len(), 1);
    let events = target
        .store
        .list_events(TARGET_OWNER, &workflow_id)
        .expect("events")
        .expect("owned workflow");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].event_type, "project.created");
}

#[test]
fn preview_reports_the_contents_and_writes_nothing() {
    let source = harness();
    create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    let result = target
        .service
        .import_archive(
            &import_command("cmd-preview", TARGET_OWNER, "preview", &sha256),
            &bytes,
        )
        .expect("preview");

    let report = result.archive_import.expect("report");
    assert!(!report.applied, "preview has no effect");
    assert_eq!(report.inspection.workflow_count, 1);
    assert_eq!(
        target.store.count_workflows().expect("count"),
        0,
        "preview must leave the instance empty"
    );
}

#[test]
fn a_container_that_disagrees_with_the_command_digest_is_refused() {
    let source = harness();
    create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, _sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    let outcome = target.service.import_archive(
        &import_command(
            "cmd-import",
            TARGET_OWNER,
            "apply",
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ),
        &bytes,
    );
    match outcome {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(reason.contains("digest"), "{reason}");
        }
        other => panic!("expected a digest refusal, got {other:?}"),
    }
    assert_eq!(target.store.count_workflows().expect("count"), 0);
}

#[test]
fn a_tampered_container_is_refused_and_writes_nothing() {
    let source = harness();
    create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    // Same length, still valid JSON, one character changed inside a value: the
    // manifest digest is the only thing that can notice.
    let mut events = read_entry(&bytes, "events.json");
    let anchor = b"project.created";
    let at = events
        .windows(anchor.len())
        .position(|window| window == anchor)
        .expect("event type present");
    events[at] = b'q';
    assert_eq!(
        events.len(),
        read_entry(&bytes, "events.json").len(),
        "tampering keeps the length"
    );
    let tampered = repack(&bytes, "events.json", &events);

    let target = harness();
    let outcome = target.service.import_archive(
        &import_command("cmd-import", TARGET_OWNER, "apply", &sha256),
        &tampered,
    );
    match outcome {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(reason.contains("events.json"), "{reason}");
        }
        other => panic!("expected a verification refusal, got {other:?}"),
    }
    assert_eq!(target.store.count_workflows().expect("count"), 0);
}

#[test]
fn an_import_into_a_non_empty_instance_is_refused_without_overwriting() {
    let source = harness();
    let workflow_id = create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    target
        .service
        .import_archive(
            &import_command("cmd-first", TARGET_OWNER, "apply", &sha256),
            &bytes,
        )
        .expect("first import");

    // A second, distinct command over the same container: it is not an
    // idempotent replay, so it must refuse rather than duplicate or overwrite.
    let outcome = target.service.import_archive(
        &import_command("cmd-second", TARGET_OWNER, "apply", &sha256),
        &bytes,
    );
    match outcome {
        Err(KernelError::ArchiveRejected(reason)) => {
            assert!(
                reason.contains(&workflow_id),
                "the refusal names the collision: {reason}"
            );
        }
        other => panic!("expected a collision refusal, got {other:?}"),
    }
    assert_eq!(target.store.count_workflows().expect("count"), 1);
}

#[test]
fn repeating_the_same_import_command_replays_instead_of_writing_twice() {
    let source = harness();
    create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    let command = import_command("cmd-import", TARGET_OWNER, "apply", &sha256);
    target
        .service
        .import_archive(&command, &bytes)
        .expect("first import");
    let replay = target
        .service
        .import_archive(&command, &bytes)
        .expect("replay");

    assert!(replay.replayed, "the same command id replays");
    assert!(replay.archive_import.expect("report").applied);
    assert_eq!(target.store.count_workflows().expect("count"), 1);
    assert_eq!(target.store.count_events().expect("count"), 3);
}

#[test]
fn a_partial_write_failure_leaves_no_state_behind() {
    let target = harness();
    let at = "2026-01-01T00:00:00Z";

    let mut first = workflow("wf-first", at);
    let mut second = workflow("wf-second", at);
    // The task table has a global primary key: the second insert fails after
    // the first workflow has already been written inside the transaction.
    let colliding = task("task-shared", at);
    first.tasks.push(colliding.clone());
    second.tasks.push(colliding);

    let outcome = target.store.import_archive(ImportRequest {
        command_id: "cmd-import".into(),
        fingerprint: "sha256:partial".into(),
        owner_id: TARGET_OWNER.into(),
        workflows: vec![first, second],
        events: vec![],
    });

    assert!(outcome.is_err(), "the collision must fail the import");
    assert_eq!(target.store.count_workflows().expect("count"), 0);
    assert_eq!(target.store.count_tasks().expect("count"), 0);
    assert_eq!(target.store.count_events().expect("count"), 0);
}

#[test]
fn an_archived_approval_is_history_and_not_a_usable_confirmation() {
    let source = harness();
    let workflow_id = create_with_history(&source, "own", SOURCE_OWNER);
    let approval = source
        .service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-approve",
                "request_id": "req-approve",
                "principal_id": SOURCE_OWNER,
                "operation": "approval.issue",
                "workflow_id": workflow_id,
                "expected_revision": 3,
                "input": {},
                "source_refs": [],
                "trace_id": "trace-approve"
            }))
            .expect("approval command"),
        )
        .expect("issue approval")
        .approval
        .expect("approval");
    // `approval.issue` records history but does not bump the workflow revision.
    let revision = 3;
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    target
        .service
        .import_archive(
            &import_command("cmd-import", TARGET_OWNER, "apply", &sha256),
            &bytes,
        )
        .expect("import");

    let events: Vec<WorkflowEvent> = target
        .store
        .list_events(TARGET_OWNER, &workflow_id)
        .expect("events")
        .expect("owned");
    let issued = events
        .iter()
        .find(|event| event.event_type == "approval.issued")
        .expect("the issuance is history");
    assert!(
        issued.payload.to_string().contains(&approval.approval_id),
        "history names the approval"
    );

    let delete = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": "cmd-delete",
        "request_id": "req-delete",
        "principal_id": TARGET_OWNER,
        "operation": "project.delete",
        "workflow_id": workflow_id,
        "expected_revision": revision,
        "input": { "confirmation_id": approval.approval_id },
        "source_refs": [],
        "trace_id": "trace-delete"
    }))
    .expect("delete command");
    assert!(
        matches!(
            target.service.execute(&delete),
            Err(KernelError::Forbidden(_))
        ),
        "no approval row was imported, so the archived token cannot delete"
    );
    assert_eq!(
        target.store.count_workflows().expect("count"),
        1,
        "the workflow survives the refused deletion"
    );
}

#[test]
fn importing_an_archive_owned_by_another_principal_rebinds_it() {
    let source = harness();
    let workflow_id = create_with_history(&source, "own", SOURCE_OWNER);
    let (bytes, sha256) = archive_of(&source, "cmd-archive");

    let target = harness();
    target
        .service
        .import_archive(
            &import_command("cmd-import", TARGET_OWNER, "apply", &sha256),
            &bytes,
        )
        .expect("import");

    assert!(
        target
            .store
            .get_workflow(TARGET_OWNER, &workflow_id)
            .expect("read")
            .is_some(),
        "the importing principal owns the restored data"
    );
    assert!(
        target
            .store
            .get_workflow(SOURCE_OWNER, &workflow_id)
            .expect("read")
            .is_none(),
        "the source principal cannot reach it"
    );
}

fn workflow(workflow_id: &str, at: &str) -> Workflow {
    Workflow {
        workflow_id: workflow_id.into(),
        owner_id: TARGET_OWNER.into(),
        title: "Imported".into(),
        objective: "Restored".into(),
        completion_criteria: vec!["done".into()],
        status: pad_domain::ProjectStatus::Draft,
        maximum_data_class: pad_domain::DataClass::D0,
        revision: 1,
        created_at: at.into(),
        updated_at: at.into(),
        tasks: vec![],
        decisions: vec![],
        source_refs: vec![],
    }
}

fn task(task_id: &str, at: &str) -> pad_domain::Task {
    pad_domain::Task {
        task_id: task_id.into(),
        title: "Task".into(),
        description: None,
        status: pad_domain::TaskStatus::Proposed,
        priority: pad_domain::TaskPriority::Normal,
        dependency_ids: vec![],
        due_at: None,
        source_refs: vec![],
        revision: 1,
        created_at: at.into(),
        updated_at: at.into(),
    }
}
