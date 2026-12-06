//! `approval.issue` binds an owner confirmation to one workflow revision, and
//! `project.delete` consumes it exactly once.

mod common;

use std::path::PathBuf;

use common::{Harness, create_command, harness};
use pad_domain::{ApprovalStatus, ImpactLevel, KernelCommand, KernelError};
use pad_kernel::{ApplicationService, Store};
use pad_store::SqliteStore;
use serde_json::json;

fn temp_database(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pad-{name}-{}.db", std::process::id()))
}

fn issue_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    expected_revision: i64,
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "approval.issue",
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": {},
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid approval.issue command")
}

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

fn created(h: &Harness) -> String {
    h.service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("workflow id")
}

fn issue(h: &Harness, command_id: &str, workflow_id: &str, revision: i64) -> String {
    h.service
        .execute(&issue_command(
            command_id,
            "owner-0001",
            workflow_id,
            revision,
        ))
        .expect("issue approval")
        .approval
        .expect("approval")
        .approval_id
}

#[test]
fn issue_describes_the_scope_and_replays_without_a_second_event() {
    let h = harness();
    let workflow_id = created(&h);

    let result = h
        .service
        .execute(&issue_command("cmd-2", "owner-0001", &workflow_id, 1))
        .expect("issue approval");
    let approval = result.approval.expect("approval");
    assert_eq!(approval.action_id, "project.delete");
    assert_eq!(approval.status, ApprovalStatus::Pending);
    assert_eq!(approval.impact_level, ImpactLevel::I4);
    assert_eq!(approval.workflow_id.as_deref(), Some(workflow_id.as_str()));
    assert_eq!(approval.capability_id, "kernel");
    assert!(approval.action_fingerprint.starts_with("sha256:"));
    assert!(approval.outbound_data_classes.is_empty());
    assert_eq!(approval.destination, None);
    assert_eq!(approval.target["revision"], 1);
    assert!(approval.parameters_summary.contains(&workflow_id));
    assert!(approval.created_at < approval.expires_at);

    let events = h
        .store
        .list_events("owner-0001", &workflow_id)
        .expect("events")
        .expect("owned");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event_type, "approval.issued");
    assert_eq!(events[1].command_id, "cmd-2");

    let replay = h
        .service
        .execute(&issue_command("cmd-2", "owner-0001", &workflow_id, 1))
        .expect("replay");
    assert!(replay.replayed);
    assert_eq!(
        replay.approval.expect("approval").approval_id,
        approval.approval_id
    );
    assert_eq!(
        h.store
            .list_events("owner-0001", &workflow_id)
            .expect("events")
            .expect("owned")
            .len(),
        2,
        "a replay writes no second event"
    );
}

#[test]
fn delete_consumes_the_approval_once_and_keeps_it_as_evidence() {
    let path = temp_database("approval-consume");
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
    let workflow_id = service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("workflow id");
    let approval_id = service
        .execute(&issue_command("cmd-2", "owner-0001", &workflow_id, 1))
        .expect("issue")
        .approval
        .expect("approval")
        .approval_id;

    service
        .execute(&delete_command(
            "cmd-3",
            "owner-0001",
            &workflow_id,
            1,
            &approval_id,
        ))
        .expect("delete");

    let conn = rusqlite::Connection::open(&path).expect("reopen");
    let (status, consumed_summary): (String, String) = conn
        .query_row(
            "SELECT status, parameters_summary FROM approval",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("approval row");
    assert_eq!(status, "consumed");
    assert!(!consumed_summary.contains("Alpha"));

    // The token names one workflow: it cannot authorize another deletion.
    let other = service
        .execute(&create_command("cmd-4", "Beta"))
        .expect("create")
        .workflow_id
        .expect("workflow id");
    assert!(matches!(
        service.execute(&delete_command(
            "cmd-5",
            "owner-0001",
            &other,
            1,
            &approval_id
        )),
        Err(KernelError::Forbidden(_))
    ));

    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn delete_refuses_an_unknown_or_foreign_approval() {
    let h = harness();
    let workflow_id = created(&h);
    let approval_id = issue(&h, "cmd-2", &workflow_id, 1);

    assert!(matches!(
        h.service.execute(&delete_command(
            "cmd-3",
            "owner-0001",
            &workflow_id,
            1,
            "apv-unknown"
        )),
        Err(KernelError::Forbidden(_))
    ));
    assert!(matches!(
        h.service.execute(&delete_command(
            "cmd-4",
            "owner-0002",
            &workflow_id,
            1,
            &approval_id
        )),
        Err(KernelError::NotFound)
    ));

    let state = h
        .service
        .execute(&common::get_command("cmd-5", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.revision, 1);
}

#[test]
fn a_workflow_change_makes_the_approval_stale() {
    let h = harness();
    let workflow_id = created(&h);
    let approval_id = issue(&h, "cmd-2", &workflow_id, 1);

    h.service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-3",
                "request_id": "req-3",
                "principal_id": "owner-0001",
                "operation": "project.update",
                "workflow_id": workflow_id,
                "expected_revision": 1,
                "input": { "changes": { "title": "Beta" } },
                "source_refs": [],
                "trace_id": "trace-3"
            }))
            .expect("update command"),
        )
        .expect("update");

    assert!(matches!(
        h.service.execute(&delete_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            2,
            &approval_id
        )),
        Err(KernelError::Forbidden(_))
    ));
    assert_eq!(
        h.service
            .execute(&common::get_command("cmd-5", "owner-0001", &workflow_id))
            .expect("get")
            .state
            .expect("state")
            .revision,
        2
    );
}

#[test]
fn an_expired_approval_is_refused() {
    let path = temp_database("approval-expired");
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
    let workflow_id = service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("workflow id");
    let approval_id = service
        .execute(&issue_command("cmd-2", "owner-0001", &workflow_id, 1))
        .expect("issue")
        .approval
        .expect("approval")
        .approval_id;

    rusqlite::Connection::open(&path)
        .expect("reopen")
        .execute(
            "UPDATE approval SET expires_at = '2000-01-01T00:00:00Z'",
            [],
        )
        .expect("expire the approval");

    assert!(matches!(
        service.execute(&delete_command(
            "cmd-3",
            "owner-0001",
            &workflow_id,
            1,
            &approval_id
        )),
        Err(KernelError::Forbidden(_))
    ));
    assert!(
        service
            .execute(&common::get_command("cmd-4", "owner-0001", &workflow_id))
            .is_ok()
    );

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn issuing_requires_the_owner_current_revision_and_an_empty_input() {
    let h = harness();
    let workflow_id = created(&h);

    let mut agent = issue_command("cmd-2", "owner-0001", &workflow_id, 1);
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
    assert!(matches!(
        h.service
            .execute(&issue_command("cmd-3", "owner-0002", &workflow_id, 1)),
        Err(KernelError::NotFound)
    ));
    assert!(matches!(
        h.service
            .execute(&issue_command("cmd-4", "owner-0001", &workflow_id, 9)),
        Err(KernelError::RevisionConflict)
    ));

    let unknown = serde_json::from_value::<KernelCommand>(json!({
        "command_version": "1.0",
        "command_id": "cmd-5",
        "request_id": "req-5",
        "principal_id": "owner-0001",
        "operation": "approval.issue",
        "workflow_id": workflow_id,
        "expected_revision": 1,
        "input": { "reason": "the owner cannot choose the action" },
        "source_refs": [],
        "trace_id": "trace-5"
    }))
    .expect("command");
    assert!(matches!(
        h.service.execute(&unknown),
        Err(KernelError::SchemaViolation(_))
    ));
}
