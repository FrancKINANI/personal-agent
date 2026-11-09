//! Revision-guarded project updates are atomic and idempotent.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{KernelError, ProjectStatus};
use serde_json::{Value, json};

fn update_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    expected_revision: i64,
    changes: Value,
) -> pad_domain::KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "project.update",
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": { "changes": changes },
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.update command")
}

#[test]
fn update_changes_only_requested_fields_and_records_event() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let result = h
        .service
        .execute(&update_command(
            "cmd-update",
            "owner-0001",
            &workflow_id,
            1,
            json!({ "title": "Beta", "objective": "New objective" }),
        ))
        .expect("update");

    assert_eq!(result.new_revision, Some(2));
    assert!(!result.replayed);
    assert_eq!(h.store.count_events().unwrap(), 2);
    let read = h
        .service
        .execute(&get_command("cmd-get", "owner-0001", &workflow_id))
        .expect("get");
    let state = read.state.expect("state");
    assert_eq!(state.title, "Beta");
    assert_eq!(state.objective, "New objective");
    assert_eq!(
        state.completion_criteria,
        vec!["Chart of accounts migrated"]
    );
    assert_eq!(state.status, ProjectStatus::Draft);
    assert_eq!(state.revision, 2);
}

#[test]
fn stale_revision_is_refused_without_state_or_event_change() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    h.service
        .execute(&update_command(
            "cmd-first",
            "owner-0001",
            &workflow_id,
            1,
            json!({ "title": "Beta" }),
        ))
        .expect("first update");
    let err = h
        .service
        .execute(&update_command(
            "cmd-stale",
            "owner-0001",
            &workflow_id,
            1,
            json!({ "title": "Gamma" }),
        ))
        .expect_err("stale update must fail");

    assert!(matches!(err, KernelError::RevisionConflict));
    assert_eq!(h.store.count_events().unwrap(), 2);
    let read = h
        .service
        .execute(&get_command("cmd-get", "owner-0001", &workflow_id))
        .expect("get");
    let state = read.state.expect("state");
    assert_eq!(state.title, "Beta");
    assert_eq!(state.revision, 2);
}

#[test]
fn identical_update_replays_and_changed_payload_conflicts() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");
    let update = update_command(
        "cmd-update",
        "owner-0001",
        &workflow_id,
        1,
        json!({ "title": "Beta" }),
    );

    let first = h.service.execute(&update).expect("first update");
    let replay = h.service.execute(&update).expect("replay");
    assert!(replay.replayed);
    assert_eq!(first.event_id, replay.event_id);
    assert_eq!(replay.new_revision, Some(2));

    let conflict = h
        .service
        .execute(&update_command(
            "cmd-update",
            "owner-0001",
            &workflow_id,
            1,
            json!({ "title": "Gamma" }),
        ))
        .expect_err("same command id with changed content must fail");
    assert!(matches!(conflict, KernelError::IdempotencyConflict));
    assert_eq!(h.store.count_events().unwrap(), 2);
}

#[test]
fn update_cannot_change_another_owners_workflow() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&update_command(
            "cmd-intruder",
            "owner-9999",
            &workflow_id,
            1,
            json!({ "title": "Hijacked" }),
        ))
        .expect_err("another owner must not update the workflow");

    assert!(matches!(err, KernelError::NotFound));
    assert_eq!(h.store.count_events().unwrap(), 1);
}

#[test]
fn invalid_empty_update_is_rejected_before_writing() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-create", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&update_command(
            "cmd-empty",
            "owner-0001",
            &workflow_id,
            1,
            json!({}),
        ))
        .expect_err("empty changes must fail schema validation");

    assert!(matches!(err, KernelError::SchemaViolation(_)));
    assert_eq!(h.store.count_events().unwrap(), 1);
}
