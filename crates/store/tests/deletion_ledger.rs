//! The independent deletion ledger is durable before the purge, authoritative
//! across a restore, and a hard prerequisite for deleting anything.

mod common;

use std::path::{Path, PathBuf};

use common::{Harness, create_with_history};
use pad_domain::{KernelCommand, KernelError};
use pad_kernel::{ApplicationService, Store};
use pad_store::SqliteStore;
use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pad-ledger-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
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

fn approve(service: &ApplicationService<std::sync::Arc<SqliteStore>>, workflow_id: &str) -> String {
    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-approve",
                "request_id": "req-approve",
                "principal_id": "owner-0001",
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
        .expect("approval")
        .approval_id
}

fn ledger_lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).expect("ledger file");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("ledger line is JSON"))
        .collect()
}

fn ledger_path(dir: &Path) -> PathBuf {
    dir.join("deletion-ledger.jsonl")
}

#[test]
fn a_deletion_records_a_durable_intent_then_a_completion() {
    let dir = temp_dir("intent");
    let db = dir.join("pad.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    h.service
        .execute(&delete_command(
            "cmd-delete",
            "owner-0001",
            &workflow_id,
            3,
            &approval,
        ))
        .expect("delete");

    let lines = ledger_lines(&ledger);
    assert_eq!(lines.len(), 2, "one intent and one completion: {lines:?}");
    assert_eq!(lines[0]["kind"], "intent");
    assert_eq!(lines[0]["sequence"], 1);
    assert_eq!(lines[0]["workflow_id"], workflow_id);
    assert_eq!(lines[0]["command_id"], "cmd-delete");
    assert_eq!(lines[0]["expected_revision"], 3);
    assert!(
        lines[0]["fingerprint"]
            .as_str()
            .is_some_and(|value| value.starts_with("sha256:")),
        "the ledger keeps the request fingerprint"
    );
    assert_eq!(lines[1]["kind"], "completion");
    assert_eq!(lines[1]["sequence"], 1);
    assert_eq!(lines[1]["command_id"], "cmd-delete");
    assert_eq!(lines[1]["final_revision"], 3);
    assert!(
        lines[1]["deleted_at"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "the completion records when the purge took effect"
    );

    let text = std::fs::read_to_string(&ledger).expect("ledger text");
    assert!(
        !text.contains("Ledger") && !text.contains("Reconcile") && !text.contains("Keep the"),
        "the ledger holds identifiers and counts, never business text: {text}"
    );
}

#[test]
fn a_deletion_fails_closed_when_the_ledger_cannot_be_written() {
    let dir = temp_dir("unwritable");
    let db = dir.join("pad.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    // The ledger existed at open; make the same path unwritable.
    std::fs::create_dir(&ledger).expect("ledger path is now a directory");

    let outcome = h.service.execute(&delete_command(
        "cmd-delete",
        "owner-0001",
        &workflow_id,
        3,
        &approval,
    ));
    match outcome {
        Err(KernelError::DependencyUnavailable(reason)) => {
            assert!(reason.contains("ledger"), "{reason}");
        }
        other => panic!("expected a ledger refusal, got {other:?}"),
    }

    assert!(
        h.store
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_some(),
        "a refused deletion leaves the workflow in place"
    );
    let conn = rusqlite::Connection::open(&db).expect("reopen");
    let status: String = conn
        .query_row("SELECT status FROM approval", [], |row| row.get(0))
        .expect("approval row");
    assert_eq!(status, "pending", "the rolled-back attempt keeps the token");
    let journal: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM command_log WHERE command_id = 'cmd-delete'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(journal, 0);
}

#[test]
fn a_restore_reapplies_the_ledger_before_serving() {
    let dir = temp_dir("restore");
    let db = dir.join("pad.db");
    let restored = dir.join("restored.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    // A consistent snapshot taken before the deletion, like a backup.
    let source = rusqlite::Connection::open(&db).expect("snapshot connection");
    source
        .execute("VACUUM INTO ?1", [restored.to_str().expect("utf-8 path")])
        .expect("snapshot");
    drop(source);

    h.service
        .execute(&delete_command(
            "cmd-delete",
            "owner-0001",
            &workflow_id,
            3,
            &approval,
        ))
        .expect("delete");

    // Restoring the older snapshot must not resurrect the workflow: opening the
    // store reapplies every ledger intent before anything can be read.
    let restored_store = std::sync::Arc::new(
        SqliteStore::open_with_ledger(&restored, Some(&ledger)).expect("open restored store"),
    );
    assert_eq!(
        restored_store.count_workflows().expect("count"),
        0,
        "the restored snapshot is purged before serving"
    );
    assert!(
        restored_store
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_none()
    );
    let conn = rusqlite::Connection::open(&restored).expect("reopen restored");
    let tombstones: i64 = conn
        .query_row("SELECT COUNT(*) FROM deletion_tombstone", [], |row| {
            row.get(0)
        })
        .expect("tombstones");
    assert_eq!(tombstones, 1, "the deletion evidence is restored too");
    let journal: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM command_log WHERE command_id = 'cmd-delete'",
            [],
            |row| row.get(0),
        )
        .expect("journal");
    assert_eq!(journal, 1);
}

#[test]
fn a_pending_intent_is_finished_when_the_store_opens() {
    let dir = temp_dir("pending");
    let db = dir.join("pad.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);
    let command = delete_command("cmd-crash", "owner-0001", &workflow_id, 3, &approval);

    // The crash window: the intent is durable, the local purge never committed.
    let intent = json!({
        "kind": "intent",
        "sequence": 1,
        "workflow_id": workflow_id,
        "command_id": "cmd-crash",
        "fingerprint": command.fingerprint(),
        "expected_revision": 3,
        "recorded_at": "2026-12-05T00:00:00Z"
    });
    std::fs::write(&ledger, format!("{intent}\n")).expect("write intent");
    drop(h);
    drop(store);

    let reopened = std::sync::Arc::new(
        SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("reopen store"),
    );
    assert_eq!(reopened.count_workflows().expect("count"), 0);
    assert!(
        reopened
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_none()
    );

    let lines = ledger_lines(&ledger);
    assert_eq!(lines.len(), 2, "recovery completes the intent: {lines:?}");
    assert_eq!(lines[1]["kind"], "completion");
    assert_eq!(lines[1]["final_revision"], 3);

    let conn = rusqlite::Connection::open(&db).expect("reopen db");
    let (status, tombstones): (String, i64) = conn
        .query_row(
            "SELECT (SELECT status FROM approval), \
                    (SELECT COUNT(*) FROM deletion_tombstone)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("state");
    assert_eq!(status, "consumed");
    assert_eq!(tombstones, 1);
}

#[test]
fn a_recorded_command_with_another_fingerprint_is_refused() {
    let dir = temp_dir("conflict");
    let db = dir.join("pad.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    // A prior process recorded this command id with a different request.
    let foreign = json!({
        "kind": "intent",
        "sequence": 1,
        "workflow_id": workflow_id,
        "command_id": "cmd-delete",
        "fingerprint": "sha256:another-request",
        "expected_revision": 3,
        "recorded_at": "2026-12-05T00:00:00Z"
    });
    std::fs::write(&ledger, format!("{foreign}\n")).expect("write intent");
    drop(h);
    drop(store);

    // Opening replays the intent and records its command in the journal.
    let store = std::sync::Arc::new(
        SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("reopen store"),
    );
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };

    let outcome = h.service.execute(&delete_command(
        "cmd-delete",
        "owner-0001",
        &workflow_id,
        3,
        &approval,
    ));
    assert!(
        matches!(outcome, Err(KernelError::IdempotencyConflict)),
        "a command id cannot be reused with another request: {outcome:?}"
    );
    assert!(
        h.store
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_none(),
        "the recorded intent is authoritative and already purged it"
    );
}

#[test]
fn a_store_without_a_ledger_refuses_to_delete() {
    let store = std::sync::Arc::new(SqliteStore::open_in_memory().expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    let outcome = h.service.execute(&delete_command(
        "cmd-delete",
        "owner-0001",
        &workflow_id,
        3,
        &approval,
    ));
    match outcome {
        Err(KernelError::DependencyUnavailable(reason)) => {
            assert!(reason.contains("ledger"), "{reason}");
        }
        other => panic!("expected a ledger refusal, got {other:?}"),
    }
    assert!(
        h.store
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_some()
    );
}

#[test]
fn sequences_never_repeat_across_deletions() {
    let dir = temp_dir("sequence");
    let db = dir.join("pad.db");
    let ledger = ledger_path(&dir);
    let store =
        std::sync::Arc::new(SqliteStore::open_with_ledger(&db, Some(&ledger)).expect("open store"));
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };

    for index in 1..=2 {
        let tag = format!("own{index}");
        let workflow_id = create_with_history(&h, &tag, "owner-0001");
        let approval = approve(&h.service, &workflow_id);
        h.service
            .execute(&delete_command(
                &format!("cmd-delete-{index}"),
                "owner-0001",
                &workflow_id,
                3,
                &approval,
            ))
            .expect("delete");
    }

    let intents: Vec<Value> = ledger_lines(&ledger)
        .into_iter()
        .filter(|line| line["kind"] == "intent")
        .collect();
    assert_eq!(intents.len(), 2);
    assert_eq!(intents[0]["sequence"], 1);
    assert_eq!(intents[1]["sequence"], 2);
}

#[test]
fn concurrent_writers_never_reuse_a_sequence() {
    use pad_store::DeletionLedger;
    use std::sync::{Arc, Barrier};

    let dir = temp_dir("concurrent");
    let ledger_path = dir.join("ledger.jsonl");
    let writers = 8;
    let barrier = Arc::new(Barrier::new(writers));

    // Each writer opens its own handle, as a second process would. The lock in
    // `append_intent` must serialize them and reload the file first.
    let handles: Vec<_> = (0..writers)
        .map(|index| {
            let path = ledger_path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut ledger = DeletionLedger::open(&path).expect("open ledger");
                barrier.wait();
                ledger
                    .append_intent(
                        &format!("wf-{index}"),
                        &format!("cmd-{index}"),
                        &format!("fp-{index}"),
                        3,
                        "2026-12-05T00:00:00Z",
                    )
                    .expect("append");
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("writer");
    }

    let reopened = DeletionLedger::open(&ledger_path).expect("reopen ledger");
    assert_eq!(reopened.entries().len(), writers);
    let mut sequences: Vec<u64> = reopened.entries().iter().map(|e| e.sequence).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, (1..=writers as u64).collect::<Vec<_>>());
    assert_eq!(reopened.high_water(), writers as u64);
}

#[test]
fn an_uncommitted_trailing_fragment_is_ignored_and_repaired() {
    use pad_store::DeletionLedger;

    let dir = temp_dir("torn");
    let path = dir.join("ledger.jsonl");
    // One complete record, then a write that failed midway and never returned.
    std::fs::write(
        &path,
        concat!(
            "{\"kind\":\"intent\",\"sequence\":1,\"workflow_id\":\"wf\",\"command_id\":\"cmd\",",
            "\"fingerprint\":\"fp\",\"expected_revision\":3,\"recorded_at\":\"2026-12-05T00:00:00Z\"}\n",
            "{\"kind\":\"intent\",\"sequ"
        ),
    )
    .expect("write torn ledger");

    let mut ledger = DeletionLedger::open(&path).expect("open ignores the fragment");
    assert_eq!(ledger.entries().len(), 1);

    ledger
        .append_intent("wf2", "cmd2", "fp2", 3, "2026-12-05T00:00:00Z")
        .expect("append after repair");

    let reopened = DeletionLedger::open(&path).expect("reopen");
    assert_eq!(reopened.entries().len(), 2);
    assert_eq!(reopened.high_water(), 2);
}
