//! Command attribution, origin completeness and the workflow data-class limit
//! are enforced at the kernel boundary and persisted on the audit event.

use std::path::PathBuf;
use std::sync::Arc;

use pad_domain::KernelError;
use pad_kernel::ApplicationService;
use pad_store::SqliteStore;
use serde_json::{Value, json};

fn temp_database(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pad-{name}-{}.db", std::process::id()))
}

fn command(class: &str, origin: Value, extensions: Option<Value>) -> Value {
    let mut command = json!({
        "command_version": "1.0",
        "command_id": "cmd-attribution",
        "request_id": "req-attribution",
        "principal_id": "owner-0001",
        "operation": "project.create",
        "workflow_id": null,
        "expected_revision": null,
        "origin": origin,
        "input": {
            "title": "Attribution",
            "objective": "Record who acted.",
            "completion_criteria": ["Evidence retained"],
            "maximum_data_class": class
        },
        "source_refs": [],
        "trace_id": "trace-attribution"
    });
    if let Some(extensions) = extensions {
        command["extensions"] = extensions;
    }
    command
}

fn execute(value: Value) -> Result<pad_kernel::CommandResult, KernelError> {
    let store = SqliteStore::open_in_memory().expect("open store");
    ApplicationService::unauthenticated(store)
        .execute(&serde_json::from_value(value).expect("command"))
}

#[test]
fn complete_agent_origin_is_persisted_on_the_audit_event() {
    let path = temp_database("attribution");
    let _ = std::fs::remove_file(&path);

    let store = SqliteStore::open(&path).expect("open file store");
    let service = ApplicationService::unauthenticated(store);
    service
        .execute(
            &serde_json::from_value(command(
                "D2",
                json!({
                    "actor_type": "agent",
                    "actor_id": "agent-x",
                    "actor_version": "1.0.0",
                    "proposal_ref": "proposal-7"
                }),
                Some(json!({"vendor": {"v": 1}})),
            ))
            .expect("command"),
        )
        .expect("create with a complete agent origin");

    let conn = rusqlite::Connection::open(&path).expect("reopen");
    let (trace_id, proposal_ref): (String, Option<String>) = conn
        .query_row(
            "SELECT trace_id, proposal_ref FROM workflow_event",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("event row");
    assert_eq!(trace_id, "trace-attribution");
    assert_eq!(proposal_ref.as_deref(), Some("proposal-7"));

    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn incomplete_non_owner_origin_is_refused_before_persistence() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    for origin in [
        json!({"actor_type": "agent", "actor_id": "agent-x"}),
        json!({"actor_type": "module", "actor_version": "1.0.0"}),
        json!({"actor_type": "agent", "actor_id": "agent-x", "actor_version": "1.0.0"}),
    ] {
        let err = service
            .execute(&serde_json::from_value(command("D2", origin, None)).expect("command"))
            .expect_err("incomplete origin must be refused");
        assert!(matches!(err, KernelError::InvalidEnvelope(_)), "{err:?}");
    }
    assert_eq!(store.count_workflows().expect("count"), 0);
}

#[test]
fn absent_origin_remains_valid_and_owner_origin_is_allowed() {
    assert!(execute(command("D2", Value::Null, None)).is_ok());
    assert!(execute(command("D2", json!({"actor_type": "owner"}), None)).is_ok());
}

#[test]
fn project_create_refuses_d3_and_unknown_data_classes() {
    for class in ["D3", "unknown"] {
        let err = execute(command(class, Value::Null, None)).expect_err("refused class");
        assert!(
            matches!(err, KernelError::SchemaViolation(_)),
            "{class}: {err:?}"
        );
    }
    for class in ["D0", "D1", "D2"] {
        assert!(
            execute(command(class, Value::Null, None)).is_ok(),
            "{class}"
        );
    }
}
