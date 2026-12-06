//! `project.delete` purges one workflow atomically, keeps a content-free
//! tombstone and replays through its minimal receipt.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{KernelCommand, KernelError};
use pad_kernel::{ApplicationService, DeletionReceipt};
use pad_store::SqliteStore;
use serde_json::json;

fn delete_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    expected_revision: i64,
    confirmation_id: &str,
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "project.delete",
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": { "confirmation_id": confirmation_id },
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.delete command")
}

/// Create a workflow with one task and one decision (revision 3).
fn populated(service: &ApplicationService<std::sync::Arc<SqliteStore>>) -> String {
    let created = service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.clone().expect("workflow id");
    let created_event = created.event_id.expect("create event");

    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-2",
                "request_id": "req-2",
                "principal_id": "owner-0001",
                "operation": "task.add",
                "workflow_id": workflow_id,
                "expected_revision": 1,
                "input": {
                    "title": "Chart the accounts",
                    "priority": "high",
                    "dependency_ids": []
                },
                "source_refs": [created_event],
                "trace_id": "trace-2"
            }))
            .expect("task command"),
        )
        .expect("add task");

    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-3",
                "request_id": "req-3",
                "principal_id": "owner-0001",
                "operation": "decision.record",
                "workflow_id": workflow_id,
                "expected_revision": 2,
                "input": { "content": "Keep the legacy chart." },
                "source_refs": [],
                "trace_id": "trace-3"
            }))
            .expect("decision command"),
        )
        .expect("record decision");

    workflow_id
}

/// Issue the owner confirmation a deletion consumes.
fn approve(
    service: &ApplicationService<std::sync::Arc<SqliteStore>>,
    command_id: &str,
    workflow_id: &str,
    expected_revision: i64,
) -> String {
    let result = service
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

fn list_command(command_id: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": "req-list",
        "principal_id": "owner-0001",
        "operation": "project.list",
        "workflow_id": null,
        "expected_revision": null,
        "input": {},
        "source_refs": [],
        "trace_id": "trace-list"
    }))
    .expect("valid project.list command")
}

fn receipt(result: pad_kernel::CommandResult) -> DeletionReceipt {
    result.deletion.expect("deletion receipt")
}

#[test]
fn delete_purges_children_and_keeps_a_minimal_tombstone() {
    let path = std::env::temp_dir().join(format!("pad-delete-{}.db", std::process::id()));
    let ledger = pad_store::default_ledger_path(&path);
    let mirror = path.with_extension("mirror.jsonl");
    for file in [&path, &ledger, &mirror] {
        let _ = std::fs::remove_file(file);
    }
    let store = std::sync::Arc::new(
        SqliteStore::open_with_ledger_and_mirror(&path, Some(&ledger), Some(&mirror))
            .expect("open file store"),
    );
    let service = ApplicationService::unauthenticated(store);
    let workflow_id = populated(&service);

    let approval = approve(&service, "cmd-approve", &workflow_id, 3);
    let deleted = service
        .execute(&delete_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            3,
            &approval,
        ))
        .expect("delete");
    assert!(!deleted.replayed);
    assert_eq!(deleted.event_id, None, "deletion keeps no business event");
    assert_eq!(deleted.new_revision, None);
    let receipt = receipt(deleted);
    assert_eq!(receipt.workflow_id, workflow_id);
    assert_eq!(receipt.final_revision, 3);
    assert!(!receipt.deleted_at.is_empty());

    let get = service
        .execute(&get_command("cmd-5", "owner-0001", &workflow_id))
        .expect_err("the workflow is gone");
    assert!(matches!(get, KernelError::NotFound), "{get:?}");
    let listed = service
        .execute(&list_command("cmd-6"))
        .expect("list")
        .workflows
        .expect("workflows");
    assert!(listed.is_empty());

    let conn = rusqlite::Connection::open(&path).expect("reopen");
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count")
    };
    assert_eq!(count("workflow"), 0);
    assert_eq!(count("task"), 0);
    assert_eq!(count("decision"), 0);
    assert_eq!(count("workflow_event"), 0);
    assert_eq!(count("command_log"), 1, "only the deletion receipt remains");
    assert_eq!(count("deletion_tombstone"), 1);
    // The confirmation outlives the purge as evidence; it holds no business
    // text, only the action, the target id and the scope fingerprint.
    assert_eq!(count("approval"), 1);
    let (approval_status, summary): (String, String) = conn
        .query_row(
            "SELECT status, parameters_summary FROM approval",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("approval row");
    assert_eq!(approval_status, "consumed");
    assert!(
        !summary.contains("Alpha") && !summary.contains("Chart the accounts"),
        "the approval summary keeps no business text"
    );
    let (tomb_workflow, tomb_command, tomb_revision, text): (String, String, i64, String) = conn
        .query_row(
            "SELECT workflow_id, command_id, final_revision, \
                    workflow_id || command_id || deleted_at \
             FROM deletion_tombstone",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("tombstone");
    assert_eq!(tomb_workflow, workflow_id);
    assert_eq!(tomb_command, "cmd-4");
    assert_eq!(tomb_revision, 3);
    assert!(
        !text.contains("Alpha") && !text.contains("Chart the accounts"),
        "the tombstone keeps no business text"
    );

    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn replay_returns_the_same_receipt_and_conflicts_on_new_content() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let approval = approve(&h.service, "cmd-approve", &workflow_id, 3);
    let command = delete_command("cmd-4", "owner-0001", &workflow_id, 3, &approval);

    let first = receipt(h.service.execute(&command).expect("delete"));
    let replay = h.service.execute(&command).expect("replay");
    assert!(replay.replayed);
    let replayed = receipt(replay);
    assert_eq!(replayed, first);

    // Same command id, different content. `source_refs` participates in the
    // fingerprint, so it changes the request without breaking deletion policy.
    let mut conflicted = delete_command("cmd-4", "owner-0001", &workflow_id, 3, &approval);
    conflicted.source_refs = vec!["evt-other".into()];
    assert!(matches!(
        h.service.execute(&conflicted),
        Err(KernelError::IdempotencyConflict)
    ));

    let retry = delete_command("cmd-5", "owner-0001", &workflow_id, 3, &approval);
    assert!(matches!(
        h.service.execute(&retry),
        Err(KernelError::NotFound)
    ));
}

#[test]
fn stale_revision_and_foreign_owner_delete_nothing() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let approval = approve(&h.service, "cmd-approve", &workflow_id, 3);

    let stale = delete_command("cmd-4", "owner-0001", &workflow_id, 2, &approval);
    assert!(matches!(
        h.service.execute(&stale),
        Err(KernelError::RevisionConflict)
    ));

    let foreign = delete_command("cmd-5", "owner-0002", &workflow_id, 3, &approval);
    assert!(matches!(
        h.service.execute(&foreign),
        Err(KernelError::NotFound)
    ));

    let state = h
        .service
        .execute(&get_command("cmd-6", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.revision, 3);
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.decisions.len(), 1);
}

#[test]
fn agent_origin_and_wrong_confirmation_are_forbidden() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let approval = approve(&h.service, "cmd-approve", &workflow_id, 3);

    let mut agent = delete_command("cmd-4", "owner-0001", &workflow_id, 3, &approval);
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

    let wrong = delete_command("cmd-5", "owner-0001", &workflow_id, 3, "conf-0001");
    assert!(matches!(
        h.service.execute(&wrong),
        Err(KernelError::Forbidden(_))
    ));

    let state = h
        .service
        .execute(&get_command("cmd-6", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.revision, 3);
}

#[test]
fn delete_rejects_invalid_inputs() {
    let h = harness();
    let workflow_id = populated(&h.service);

    let missing: Result<KernelCommand, _> = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": "cmd-4",
        "request_id": "req-4",
        "principal_id": "owner-0001",
        "operation": "project.delete",
        "workflow_id": workflow_id,
        "expected_revision": 3,
        "input": {},
        "source_refs": [],
        "trace_id": "trace-4"
    }));
    let command = missing.expect("input is checked by the schema, not serde");
    assert!(matches!(
        h.service.execute(&command),
        Err(KernelError::SchemaViolation(_))
    ));

    let unknown = serde_json::from_value::<KernelCommand>(json!({
        "command_version": "1.0",
        "command_id": "cmd-5",
        "request_id": "req-5",
        "principal_id": "owner-0001",
        "operation": "project.delete",
        "workflow_id": workflow_id,
        "expected_revision": 3,
        "input": { "confirmation_id": workflow_id, "force": true },
        "source_refs": [],
        "trace_id": "trace-5"
    }))
    .expect("command");
    assert!(matches!(
        h.service.execute(&unknown),
        Err(KernelError::SchemaViolation(_))
    ));
}

#[test]
fn deleted_workflow_cannot_be_exported() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let approval = approve(&h.service, "cmd-approve", &workflow_id, 3);
    h.service
        .execute(&delete_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            3,
            &approval,
        ))
        .expect("delete");

    let export = serde_json::from_value::<KernelCommand>(json!({
        "command_version": "1.0",
        "command_id": "cmd-5",
        "request_id": "req-5",
        "principal_id": "owner-0001",
        "operation": "project.export",
        "workflow_id": workflow_id,
        "expected_revision": null,
        "input": { "format": "json" },
        "source_refs": [],
        "trace_id": "trace-5"
    }))
    .expect("export command");
    assert!(matches!(
        h.service.execute(&export),
        Err(KernelError::NotFound)
    ));
}

#[test]
fn deletion_writes_no_project_deleted_event() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let approval = approve(&h.service, "cmd-approve", &workflow_id, 3);
    let before = h.store.count_events().expect("events");
    assert_eq!(before, 4, "three mutations plus the approval");

    h.service
        .execute(&delete_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            3,
            &approval,
        ))
        .expect("delete");
    assert_eq!(h.store.count_events().expect("events"), 0);
    assert_eq!(h.store.count_tasks().expect("tasks"), 0);
    assert_eq!(h.store.count_workflows().expect("workflows"), 0);
}
