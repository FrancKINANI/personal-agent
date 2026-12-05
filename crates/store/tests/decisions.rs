//! Owner-confirmed decisions: attribution, revision guard, idempotency and
//! source retention.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{DecisionRecordInput, KernelCommand, KernelError};
use pad_kernel::ApplicationService;
use pad_store::SqliteStore;
use serde_json::json;

fn decision_command(
    command_id: &str,
    workflow_id: &str,
    expected_revision: i64,
    content: &str,
    source_refs: &[&str],
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": "owner-0001",
        "operation": "decision.record",
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": { "content": content },
        "source_refs": source_refs,
        "trace_id": "trace-decision"
    }))
    .expect("valid decision.record command")
}

#[test]
fn owner_decision_is_persisted_and_visible_in_state() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.clone().expect("workflow id");
    let created_event = created.event_id.clone().expect("event id");

    let recorded = h
        .service
        .execute(&decision_command(
            "cmd-2",
            &workflow_id,
            1,
            "Keep the existing chart of accounts.",
            &[&created_event],
        ))
        .expect("record decision");
    assert_eq!(recorded.new_revision, Some(2));
    assert!(!recorded.replayed);

    let state = h
        .service
        .execute(&get_command("cmd-3", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.revision, 2);
    assert_eq!(state.decisions.len(), 1);
    assert_eq!(h.store.count_events().expect("events"), 2);
    let decision = &state.decisions[0];
    assert_eq!(decision.content, "Keep the existing chart of accounts.");
    assert_eq!(decision.author_type, "owner");
    assert_eq!(decision.author_ref, None);
    assert_eq!(decision.source_refs, vec![created_event]);

    let listed = h
        .service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-4",
                "request_id": "req-4",
                "principal_id": "owner-0001",
                "operation": "project.list",
                "workflow_id": null,
                "expected_revision": null,
                "input": {},
                "source_refs": [],
                "trace_id": "trace-list"
            }))
            .expect("list command"),
        )
        .expect("list")
        .workflows
        .expect("workflows");
    assert_eq!(listed[0].decisions.len(), 1, "list carries decisions too");
}

#[test]
fn decision_replay_conflict_and_stale_revision() {
    let h = harness();
    let workflow_id = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("id");
    let record = decision_command("cmd-2", &workflow_id, 1, "First decision", &[]);
    let first = h.service.execute(&record).expect("record");
    assert_eq!(first.new_revision, Some(2));

    let replay = h.service.execute(&record).expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.new_revision, Some(2));
    assert_eq!(replay.event_id, first.event_id);

    let conflicted = decision_command("cmd-2", &workflow_id, 1, "Changed decision", &[]);
    assert!(matches!(
        h.service.execute(&conflicted),
        Err(KernelError::IdempotencyConflict)
    ));

    let stale = decision_command("cmd-5", &workflow_id, 1, "Another decision", &[]);
    assert!(matches!(
        h.service.execute(&stale),
        Err(KernelError::RevisionConflict)
    ));

    let state = h
        .service
        .execute(&get_command("cmd-6", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.decisions.len(), 1, "only one decision was written");
    assert_eq!(state.revision, 2);
    assert_eq!(h.store.count_events().expect("events"), 2);
}

#[test]
fn agent_proposal_alone_cannot_record_a_decision() {
    let h = harness();
    let workflow_id = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("id");

    let mut command = decision_command("cmd-2", &workflow_id, 1, "Agent wants this", &[]);
    command.origin = Some(
        serde_json::from_value(json!({
            "actor_type": "agent",
            "actor_id": "agent-x",
            "actor_version": "1.0.0",
            "proposal_ref": "proposal-1"
        }))
        .expect("origin"),
    );
    let err = h
        .service
        .execute(&command)
        .expect_err("agent proposal must be refused");
    assert!(matches!(err, KernelError::Forbidden(_)), "{err:?}");

    let state = h
        .service
        .execute(&get_command("cmd-3", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert!(state.decisions.is_empty());
    assert_eq!(state.revision, 1);
}

#[test]
fn decision_sources_must_resolve_in_the_same_workflow() {
    let h = harness();
    let workflow_id = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("id");

    let err = h
        .service
        .execute(&decision_command(
            "cmd-2",
            &workflow_id,
            1,
            "Decision with a missing source",
            &["evt-does-not-exist"],
        ))
        .expect_err("unresolved source must be refused");
    assert!(matches!(err, KernelError::DependencyUnavailable(_)));

    let state = h
        .service
        .execute(&get_command("cmd-3", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert!(state.decisions.is_empty());
    assert_eq!(state.revision, 1);
}

#[test]
fn decision_payload_rejects_unknown_fields() {
    let typed: Result<DecisionRecordInput, _> = serde_json::from_value(json!({
        "content": "ok",
        "extra": true
    }));
    assert!(typed.is_err());
}

#[test]
fn decision_event_records_the_trace_and_event_type() {
    let path = std::env::temp_dir().join(format!("pad-decisions-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = std::sync::Arc::new(SqliteStore::open(&path).expect("open file store"));
    let service = ApplicationService::unauthenticated(store);
    let workflow_id = service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create")
        .workflow_id
        .expect("id");
    service
        .execute(&decision_command("cmd-2", &workflow_id, 1, "Recorded", &[]))
        .expect("record");

    let conn = rusqlite::Connection::open(&path).expect("reopen");
    let (event_type, trace_id): (String, String) = conn
        .query_row(
            "SELECT event_type, trace_id FROM workflow_event \
             WHERE event_type = 'decision.recorded'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("decision event");
    assert_eq!(event_type, "decision.recorded");
    assert_eq!(trace_id, "trace-decision");

    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}
