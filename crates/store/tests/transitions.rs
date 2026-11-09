//! Explicit project status transitions are guarded and revisioned.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{KernelCommand, KernelError, ProjectStatus};
use serde_json::{Value, json};

fn transition_command(
    command_id: &str,
    operation: &str,
    workflow_id: &str,
    expected_revision: i64,
    input: Value,
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": "owner-0001",
        "operation": operation,
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": input,
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project transition command")
}

#[test]
fn draft_project_can_be_cancelled_and_archived_atomically() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let cancelled = h
        .service
        .execute(&transition_command(
            "cmd-cancel",
            "project.cancel",
            &workflow_id,
            1,
            json!({ "reason": "No longer needed" }),
        ))
        .expect("cancel");
    assert_eq!(cancelled.new_revision, Some(2));
    assert!(!cancelled.replayed);

    let archived = h
        .service
        .execute(&transition_command(
            "cmd-archive",
            "project.archive",
            &workflow_id,
            2,
            json!({}),
        ))
        .expect("archive");
    assert_eq!(archived.new_revision, Some(3));
    assert_eq!(h.store.count_events().unwrap(), 3);

    let read = h
        .service
        .execute(&get_command("cmd-get", "owner-0001", &workflow_id))
        .expect("get");
    let state = read.state.expect("state");
    assert_eq!(state.status, ProjectStatus::Archived);
    assert_eq!(state.revision, 3);
}

#[test]
fn invalid_transition_is_refused_without_a_new_event() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&transition_command(
            "cmd-pause",
            "project.pause",
            &workflow_id,
            1,
            json!({}),
        ))
        .expect_err("draft cannot be paused");

    assert!(matches!(err, KernelError::Forbidden(_)));
    assert_eq!(h.store.count_events().unwrap(), 1);
    let read = h
        .service
        .execute(&get_command("cmd-get", "owner-0001", &workflow_id))
        .expect("get");
    assert_eq!(read.state.expect("state").status, ProjectStatus::Draft);
}

#[test]
fn transition_replay_is_idempotent_and_changed_reason_conflicts() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");
    let cancel = transition_command(
        "cmd-cancel",
        "project.cancel",
        &workflow_id,
        1,
        json!({ "reason": "No longer needed" }),
    );

    let first = h.service.execute(&cancel).expect("cancel");
    let replay = h.service.execute(&cancel).expect("replay");
    assert!(replay.replayed);
    assert_eq!(first.event_id, replay.event_id);
    assert_eq!(h.store.count_events().unwrap(), 2);

    let conflict = h
        .service
        .execute(&transition_command(
            "cmd-cancel",
            "project.cancel",
            &workflow_id,
            1,
            json!({ "reason": "Changed reason" }),
        ))
        .expect_err("same id with changed content must conflict");
    assert!(matches!(conflict, KernelError::IdempotencyConflict));
    assert_eq!(h.store.count_events().unwrap(), 2);
}

#[test]
fn cancel_without_required_reason_is_rejected_before_persistence() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&transition_command(
            "cmd-cancel",
            "project.cancel",
            &workflow_id,
            1,
            json!({}),
        ))
        .expect_err("reason is required");

    assert!(matches!(err, KernelError::SchemaViolation(_)));
    assert_eq!(h.store.count_events().unwrap(), 1);
}

#[test]
fn project_completion_requires_complete_evidence_from_the_same_workflow() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");
    let created_event = created.event_id.expect("create event");
    h.service
        .execute(&transition_command(
            "cmd-activate",
            "project.activate",
            &workflow_id,
            1,
            json!({}),
        ))
        .expect("activate");

    let missing = h
        .service
        .execute(&transition_command(
            "cmd-complete-missing",
            "project.complete",
            &workflow_id,
            2,
            json!({
                "completion_note": "Complete",
                "completion_evidence": []
            }),
        ))
        .expect_err("all criteria need evidence");
    assert!(matches!(missing, KernelError::DependencyUnavailable(_)));

    let unresolved = h
        .service
        .execute(&transition_command(
            "cmd-complete-unresolved",
            "project.complete",
            &workflow_id,
            2,
            json!({
                "completion_note": "Complete",
                "completion_evidence": [{
                    "criterion_index": 0,
                    "source_refs": ["evt-not-retained"]
                }]
            }),
        ))
        .expect_err("evidence references must resolve inside the workflow");
    assert!(matches!(unresolved, KernelError::DependencyUnavailable(_)));

    let duplicate = h
        .service
        .execute(&transition_command(
            "cmd-complete-duplicate",
            "project.complete",
            &workflow_id,
            2,
            json!({
                "completion_note": "Complete",
                "completion_evidence": [
                    {"criterion_index": 0, "source_refs": [created_event]},
                    {"criterion_index": 0, "source_refs": [created_event]}
                ]
            }),
        ))
        .expect_err("a criterion must have exactly one evidence entry");
    assert!(matches!(duplicate, KernelError::DependencyUnavailable(_)));
    assert_eq!(h.store.count_events().unwrap(), 2);

    let complete = transition_command(
        "cmd-complete",
        "project.complete",
        &workflow_id,
        2,
        json!({
            "completion_note": "Criterion verified.",
            "completion_evidence": [{
                "criterion_index": 0,
                "source_refs": [created_event]
            }]
        }),
    );
    let result = h.service.execute(&complete).expect("complete project");
    assert_eq!(result.new_revision, Some(3));
    let replay = h.service.execute(&complete).expect("replay completion");
    assert!(replay.replayed);
    assert_eq!(replay.event_id, result.event_id);
    assert_eq!(h.store.count_events().unwrap(), 3);

    let read = h
        .service
        .execute(&get_command("cmd-get", "owner-0001", &workflow_id))
        .expect("read completed project");
    assert_eq!(read.state.expect("state").status, ProjectStatus::Completed);
}
