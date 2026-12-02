//! An existing database without schema metadata is migrated forward in place,
//! preserving rows and adding the event attribution columns.

use std::path::PathBuf;

use pad_store::SqliteStore;
use rusqlite::Connection;

const LEGACY_SCHEMA: &str = "
CREATE TABLE workflow (
    workflow_id         TEXT PRIMARY KEY,
    owner_id            TEXT NOT NULL,
    title               TEXT NOT NULL,
    objective           TEXT NOT NULL,
    completion_criteria TEXT NOT NULL,
    status              TEXT NOT NULL,
    maximum_data_class  TEXT NOT NULL,
    revision            INTEGER NOT NULL,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);
CREATE TABLE task (
    task_id         TEXT PRIMARY KEY,
    workflow_id     TEXT NOT NULL REFERENCES workflow(workflow_id),
    title           TEXT NOT NULL,
    description     TEXT,
    status          TEXT NOT NULL,
    priority        TEXT NOT NULL,
    dependency_ids  TEXT NOT NULL,
    due_at          TEXT,
    source_refs     TEXT NOT NULL,
    revision        INTEGER NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
CREATE TABLE workflow_event (
    event_id    TEXT PRIMARY KEY,
    workflow_id TEXT NOT NULL,
    sequence    INTEGER NOT NULL,
    event_type  TEXT NOT NULL,
    actor_type  TEXT NOT NULL,
    actor_ref   TEXT,
    command_id  TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    payload     TEXT NOT NULL,
    UNIQUE (workflow_id, sequence)
);
CREATE TABLE command_log (
    command_id    TEXT PRIMARY KEY,
    fingerprint   TEXT NOT NULL,
    workflow_id   TEXT,
    base_revision INTEGER,
    new_revision  INTEGER,
    event_id      TEXT
);
INSERT INTO workflow VALUES (
    'wf-legacy', 'owner-0001', 'Legacy', 'Survive the upgrade', '[]',
    'draft', 'D2', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
";

fn temp_database() -> PathBuf {
    std::env::temp_dir().join(format!("pad-migrations-{}.db", std::process::id()))
}

#[test]
fn legacy_database_is_migrated_without_losing_rows() {
    let path = temp_database();
    let _ = std::fs::remove_file(&path);
    Connection::open(&path)
        .expect("create legacy database")
        .execute_batch(LEGACY_SCHEMA)
        .expect("legacy schema");

    let store = SqliteStore::open(&path).expect("migrate forward");
    assert_eq!(store.count_workflows().expect("count"), 1);

    let conn = Connection::open(&path).expect("reopen");
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(workflow_event)")
        .expect("table info")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("collect");
    assert!(columns.contains(&"trace_id".to_string()), "{columns:?}");
    assert!(columns.contains(&"proposal_ref".to_string()), "{columns:?}");

    let applied: Vec<(i64, String)> = conn
        .prepare("SELECT version, name FROM schema_meta ORDER BY version")
        .expect("schema meta")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("collect");
    assert_eq!(
        applied,
        vec![
            (1, "0001_initial".to_string()),
            (2, "0002_event_attribution".to_string()),
            (3, "0003_decision".to_string()),
            (4, "0004_deletion_tombstone".to_string()),
            (5, "0005_approval".to_string()),
            (6, "0006_identity".to_string())
        ]
    );

    drop(conn);
    drop(store);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn a_tampered_migration_checksum_is_refused() {
    let path = temp_database().with_extension("tampered.db");
    let _ = std::fs::remove_file(&path);
    drop(SqliteStore::open(&path).expect("create current schema"));
    Connection::open(&path)
        .expect("reopen")
        .execute(
            "UPDATE schema_meta SET checksum = 'sha256:0' WHERE version = 1",
            [],
        )
        .expect("tamper");
    assert!(SqliteStore::open(&path).is_err());
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}
