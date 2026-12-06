//! SQLite persistence implementing the transaction/recovery protocol:
//! `BEGIN IMMEDIATE`, guarded writes, state + event + command log in one commit.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pad_domain::{
    ActorType, Approval, ApprovalStatus, DELETION_ACTION, DataClass, Decision, ImpactLevel,
    KernelError, MutationOutcome, ProjectStatus, Task, TaskPriority, TaskStatus, Workflow,
    WorkflowEvent, completed_dependencies, now_rfc3339, validate_task_dependencies,
};
use pad_kernel::{
    ApprovalOutcome, CreateRequest, DeleteRequest, DeletionOutcome, ImportOutcome, ImportRequest,
    IssueApprovalRequest, ListRequest, RecordDecisionRequest, Store, TaskAddRequest, TaskMutation,
    TaskMutationOutcome, TaskMutationRequest, TransitionRequest, UpdateRequest, WorkflowSnapshot,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::ledger::{DeletionLedger, LedgerEntry};

const PRAGMAS: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;
PRAGMA foreign_keys=ON;
";

const INITIAL_DDL: &str = "
CREATE TABLE IF NOT EXISTS workflow (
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
CREATE TABLE IF NOT EXISTS task (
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
CREATE TABLE IF NOT EXISTS workflow_event (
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
CREATE TABLE IF NOT EXISTS command_log (
    command_id    TEXT PRIMARY KEY,
    fingerprint   TEXT NOT NULL,
    workflow_id   TEXT,
    base_revision INTEGER,
    new_revision  INTEGER,
    event_id      TEXT
);
";

/// Ordered, checksummed, forward-only migrations. Never edit an applied entry;
/// add a new one instead.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_initial", INITIAL_DDL),
    (
        "0002_event_attribution",
        "ALTER TABLE workflow_event ADD COLUMN trace_id TEXT;
         ALTER TABLE workflow_event ADD COLUMN proposal_ref TEXT;",
    ),
    (
        "0003_decision",
        "CREATE TABLE IF NOT EXISTS decision (
            decision_id TEXT PRIMARY KEY,
            workflow_id TEXT NOT NULL REFERENCES workflow(workflow_id),
            content     TEXT NOT NULL,
            author_type TEXT NOT NULL,
            author_ref  TEXT,
            created_at  TEXT NOT NULL,
            source_refs TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS decision_workflow
            ON decision(workflow_id, created_at, decision_id);",
    ),
    (
        "0004_deletion_tombstone",
        "CREATE TABLE IF NOT EXISTS deletion_tombstone (
            workflow_id    TEXT PRIMARY KEY,
            command_id     TEXT NOT NULL UNIQUE,
            deleted_at     TEXT NOT NULL,
            final_revision INTEGER NOT NULL
        );",
    ),
    (
        // The approval row deliberately has no foreign key to `workflow`: it is
        // the evidence of the confirmation that authorized a deletion, so it
        // outlives the purge like the tombstone does.
        "0005_approval",
        "CREATE TABLE IF NOT EXISTS approval (
            approval_id           TEXT PRIMARY KEY,
            principal_id          TEXT NOT NULL,
            request_id            TEXT NOT NULL,
            workflow_id           TEXT,
            action_id             TEXT NOT NULL,
            action_fingerprint    TEXT NOT NULL,
            capability_id         TEXT NOT NULL,
            target                TEXT NOT NULL,
            parameters_summary    TEXT NOT NULL,
            outbound_data_classes TEXT NOT NULL,
            destination           TEXT,
            impact_level          TEXT NOT NULL,
            consequences          TEXT NOT NULL,
            reversibility         TEXT NOT NULL,
            created_at            TEXT NOT NULL,
            expires_at            TEXT NOT NULL,
            status                TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS approval_open
            ON approval(workflow_id, action_id, status);
        ALTER TABLE command_log ADD COLUMN approval_id TEXT;",
    ),
    (
        // The local profile has exactly one owner. `singleton` makes that a
        // schema guarantee, not a convention: a second `principal` row is
        // refused by the database before any application code sees it.
        "0006_identity",
        "CREATE TABLE IF NOT EXISTS principal (
            principal_id    TEXT PRIMARY KEY,
            passphrase_hash TEXT NOT NULL,
            created_at      TEXT NOT NULL,
            singleton       INTEGER NOT NULL UNIQUE CHECK (singleton = 1)
        );
        CREATE TABLE IF NOT EXISTS session (
            token_hash   TEXT PRIMARY KEY,
            principal_id TEXT NOT NULL REFERENCES principal(principal_id),
            created_at   TEXT NOT NULL,
            expires_at   TEXT NOT NULL,
            revoked_at   TEXT
        );
        CREATE INDEX IF NOT EXISTS session_principal
            ON session(principal_id, expires_at);",
    ),
];

fn checksum(sql: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(sql.as_bytes()))
}

fn migrate(conn: &mut Connection) -> Result<(), KernelError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_meta (
            version    INTEGER PRIMARY KEY,
            name       TEXT NOT NULL,
            checksum   TEXT NOT NULL,
            applied_at TEXT NOT NULL
        );",
    )
    .map_err(storage)?;

    let applied: Vec<(i64, String, String)> = {
        let mut statement = conn
            .prepare("SELECT version, name, checksum FROM schema_meta ORDER BY version")
            .map_err(storage)?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?
    };

    for (index, (version, name, stored)) in applied.iter().enumerate() {
        let expected = MIGRATIONS.get(index).ok_or_else(|| {
            internal("database schema is newer than this build; restore a verified backup")
        })?;
        if *version != index as i64 + 1 || name != expected.0 || stored != &checksum(expected.1) {
            return Err(internal(
                "database schema metadata is inconsistent; restore a verified backup",
            ));
        }
    }

    for (index, (name, sql)) in MIGRATIONS.iter().enumerate().skip(applied.len()) {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        tx.execute_batch(sql).map_err(storage)?;
        tx.execute(
            "INSERT INTO schema_meta (version, name, checksum, applied_at) VALUES (?1, ?2, ?3, ?4)",
            params![index as i64 + 1, name, checksum(sql), now_rfc3339()],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
    }
    Ok(())
}

fn integrity_check(conn: &Connection) -> Result<(), KernelError> {
    let mut statement = conn.prepare("PRAGMA quick_check").map_err(storage)?;
    let results: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .map_err(storage)?
        .collect::<Result<_, _>>()
        .map_err(storage)?;
    if results.len() == 1 && results[0] == "ok" {
        return Ok(());
    }
    Err(KernelError::StorageUnavailable(format!(
        "database integrity check failed: {}",
        results.join("; ")
    )))
}

fn storage(e: rusqlite::Error) -> KernelError {
    KernelError::StorageUnavailable(e.to_string())
}

fn internal(msg: impl Into<String>) -> KernelError {
    KernelError::Internal(msg.into())
}

fn status_wire(s: ProjectStatus) -> &'static str {
    match s {
        ProjectStatus::Draft => "draft",
        ProjectStatus::Active => "active",
        ProjectStatus::Waiting => "waiting",
        ProjectStatus::Blocked => "blocked",
        ProjectStatus::Completed => "completed",
        ProjectStatus::Cancelled => "cancelled",
        ProjectStatus::Archived => "archived",
    }
}

/// Report a stored approval value that cannot be decoded as corruption rather
/// than silently dropping evidence.
fn corrupt_approval(column: &str, detail: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("approval column {column}: {detail}"),
        )),
    )
}

fn approval_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Approval> {
    let status: String = row.get("status")?;
    let impact_level: String = row.get("impact_level")?;
    let target: String = row.get("target")?;
    let classes: String = row.get("outbound_data_classes")?;
    let consequences: String = row.get("consequences")?;
    Ok(Approval {
        approval_id: row.get("approval_id")?,
        principal_id: row.get("principal_id")?,
        request_id: row.get("request_id")?,
        workflow_id: row.get("workflow_id")?,
        action_id: row.get("action_id")?,
        action_fingerprint: row.get("action_fingerprint")?,
        capability_id: row.get("capability_id")?,
        target: serde_json::from_str(&target).map_err(|e| corrupt_approval("target", e))?,
        parameters_summary: row.get("parameters_summary")?,
        outbound_data_classes: serde_json::from_str(&classes)
            .map_err(|e| corrupt_approval("outbound_data_classes", e))?,
        destination: row.get("destination")?,
        impact_level: ImpactLevel::from_wire(&impact_level)
            .ok_or_else(|| corrupt_approval("impact_level", &impact_level))?,
        consequences: serde_json::from_str(&consequences)
            .map_err(|e| corrupt_approval("consequences", e))?,
        reversibility: row.get("reversibility")?,
        created_at: row.get("created_at")?,
        expires_at: row.get("expires_at")?,
        status: ApprovalStatus::from_wire(&status)
            .ok_or_else(|| corrupt_approval("status", &status))?,
    })
}

fn status_parse(s: &str) -> Result<ProjectStatus, KernelError> {
    Ok(match s {
        "draft" => ProjectStatus::Draft,
        "active" => ProjectStatus::Active,
        "waiting" => ProjectStatus::Waiting,
        "blocked" => ProjectStatus::Blocked,
        "completed" => ProjectStatus::Completed,
        "cancelled" => ProjectStatus::Cancelled,
        "archived" => ProjectStatus::Archived,
        other => {
            return Err(internal(format!(
                "unknown project status in store: {other}"
            )));
        }
    })
}

fn class_wire(c: DataClass) -> &'static str {
    match c {
        DataClass::D0 => "D0",
        DataClass::D1 => "D1",
        DataClass::D2 => "D2",
        DataClass::D3 => "D3",
        DataClass::Unknown => "unknown",
    }
}

fn class_parse(s: &str) -> Result<DataClass, KernelError> {
    Ok(match s {
        "D0" => DataClass::D0,
        "D1" => DataClass::D1,
        "D2" => DataClass::D2,
        "D3" => DataClass::D3,
        "unknown" => DataClass::Unknown,
        other => return Err(internal(format!("unknown data class in store: {other}"))),
    })
}

fn task_status_parse(s: &str) -> Result<TaskStatus, KernelError> {
    Ok(match s {
        "proposed" => TaskStatus::Proposed,
        "ready" => TaskStatus::Ready,
        "in_progress" => TaskStatus::InProgress,
        "waiting" => TaskStatus::Waiting,
        "completed" => TaskStatus::Completed,
        "cancelled" => TaskStatus::Cancelled,
        other => return Err(internal(format!("unknown task status in store: {other}"))),
    })
}

fn task_priority_parse(s: &str) -> Result<TaskPriority, KernelError> {
    Ok(match s {
        "low" => TaskPriority::Low,
        "normal" => TaskPriority::Normal,
        "high" => TaskPriority::High,
        "urgent" => TaskPriority::Urgent,
        other => return Err(internal(format!("unknown task priority in store: {other}"))),
    })
}

fn task_status_wire(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Proposed => "proposed",
        TaskStatus::Ready => "ready",
        TaskStatus::InProgress => "in_progress",
        TaskStatus::Waiting => "waiting",
        TaskStatus::Completed => "completed",
        TaskStatus::Cancelled => "cancelled",
    }
}

fn task_priority_wire(priority: TaskPriority) -> &'static str {
    match priority {
        TaskPriority::Low => "low",
        TaskPriority::Normal => "normal",
        TaskPriority::High => "high",
        TaskPriority::Urgent => "urgent",
    }
}

fn load_tasks(conn: &Connection, workflow_id: &str) -> Result<Vec<Task>, KernelError> {
    let mut statement = conn
        .prepare(
            "SELECT task_id, title, description, status, priority, dependency_ids, due_at, \
                    source_refs, revision, created_at, updated_at \
             FROM task WHERE workflow_id = ?1 ORDER BY task_id",
        )
        .map_err(storage)?;
    let rows = statement
        .query_map(params![workflow_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
            ))
        })
        .map_err(storage)?;
    rows.map(|row| {
        let (
            task_id,
            title,
            description,
            status,
            priority,
            dependency_ids,
            due_at,
            source_refs,
            revision,
            created_at,
            updated_at,
        ) = row.map_err(storage)?;
        Ok(Task {
            task_id,
            title,
            description,
            status: task_status_parse(&status)?,
            priority: task_priority_parse(&priority)?,
            dependency_ids: serde_json::from_str(&dependency_ids)
                .map_err(|e| internal(format!("task dependencies parse: {e}")))?,
            due_at,
            source_refs: serde_json::from_str(&source_refs)
                .map_err(|e| internal(format!("task sources parse: {e}")))?,
            revision,
            created_at,
            updated_at,
        })
    })
    .collect()
}

fn replay_task_mutation(
    tx: &Transaction<'_>,
    command_id: &str,
    fingerprint: &str,
) -> Result<Option<TaskMutationOutcome>, KernelError> {
    let existing = tx
        .query_row(
            "SELECT fingerprint, workflow_id, new_revision, event_id \
             FROM command_log WHERE command_id = ?1",
            params![command_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(storage)?;
    let Some((stored_fingerprint, workflow_id, revision, event_id)) = existing else {
        return Ok(None);
    };
    if stored_fingerprint != fingerprint {
        return Err(KernelError::IdempotencyConflict);
    }
    let workflow_id = workflow_id.ok_or_else(|| internal("task command has no workflow id"))?;
    let event_id = event_id.ok_or_else(|| internal("task command has no event id"))?;
    let payload: String = tx
        .query_row(
            "SELECT payload FROM workflow_event WHERE event_id = ?1 AND workflow_id = ?2",
            params![event_id, workflow_id],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let value: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|e| internal(format!("task event payload is invalid: {e}")))?;
    let task: Task = serde_json::from_value(
        value
            .get("task")
            .cloned()
            .ok_or_else(|| internal("task event has no task snapshot"))?,
    )
    .map_err(|e| internal(format!("task event snapshot is invalid: {e}")))?;
    Ok(Some(TaskMutationOutcome {
        task,
        workflow_revision: revision
            .ok_or_else(|| internal("task command has no resulting revision"))?,
        event_id,
        replayed: true,
    }))
}

fn ensure_task_dependencies(
    conn: &Connection,
    workflow_id: &str,
    task_id: &str,
    dependency_ids: &[String],
) -> Result<(), KernelError> {
    let tasks = load_tasks(conn, workflow_id)?;
    validate_task_dependencies(&tasks, task_id, dependency_ids)
}

fn load_decisions(conn: &Connection, workflow_id: &str) -> Result<Vec<Decision>, KernelError> {
    let mut statement = conn
        .prepare(
            "SELECT decision_id, content, author_type, author_ref, created_at, source_refs \
             FROM decision WHERE workflow_id = ?1 \
             ORDER BY created_at, decision_id",
        )
        .map_err(storage)?;
    let rows = statement
        .query_map(params![workflow_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(storage)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(storage)?
        .into_iter()
        .map(
            |(decision_id, content, author_type, author_ref, created_at, source_refs)| {
                Ok(Decision {
                    decision_id,
                    content,
                    author_type,
                    author_ref,
                    created_at,
                    source_refs: serde_json::from_str(&source_refs)
                        .map_err(|e| internal(format!("decision sources parse: {e}")))?,
                })
            },
        )
        .collect()
}

fn load_workflow(
    conn: &Connection,
    owner_id: &str,
    workflow_id: &str,
) -> Result<Option<Workflow>, KernelError> {
    let raw = conn
        .query_row(
            "SELECT workflow_id, owner_id, title, objective, completion_criteria, \
                    status, maximum_data_class, revision, created_at, updated_at \
             FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
            params![workflow_id, owner_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        )
        .optional()
        .map_err(storage)?;

    let Some((id, owner, title, objective, criteria, status, class, revision, created, updated)) =
        raw
    else {
        return Ok(None);
    };

    Ok(Some(Workflow {
        workflow_id: id.clone(),
        owner_id: owner,
        title,
        objective,
        completion_criteria: serde_json::from_str(&criteria)
            .map_err(|e| internal(format!("criteria parse: {e}")))?,
        status: status_parse(&status)?,
        maximum_data_class: class_parse(&class)?,
        revision,
        created_at: created,
        updated_at: updated,
        tasks: load_tasks(conn, &id)?,
        decisions: load_decisions(conn, &id)?,
        source_refs: Vec::new(),
    }))
}

fn load_events(conn: &Connection, workflow_id: &str) -> Result<Vec<WorkflowEvent>, KernelError> {
    let mut statement = conn
        .prepare(
            "SELECT event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
                    command_id, occurred_at, payload \
             FROM workflow_event WHERE workflow_id = ?1 ORDER BY sequence",
        )
        .map_err(storage)?;
    let rows = statement
        .query_map(params![workflow_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })
        .map_err(storage)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(storage)?
        .into_iter()
        .map(
            |(
                event_id,
                workflow_id,
                sequence,
                event_type,
                actor_type,
                actor_ref,
                command_id,
                occurred_at,
                payload,
            )| {
                Ok(WorkflowEvent {
                    event_id,
                    workflow_id,
                    sequence,
                    event_type,
                    actor_type: ActorType::from_wire(&actor_type).ok_or_else(|| {
                        internal(format!("unknown actor type in store: {actor_type}"))
                    })?,
                    actor_ref,
                    command_id,
                    occurred_at,
                    payload: serde_json::from_str(&payload)
                        .map_err(|error| internal(format!("event payload parse: {error}")))?,
                })
            },
        )
        .collect()
}

/// A single-writer SQLite store.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    runtime: Mutex<Runtime>,
}

/// The external durability state: the deletion ledger and the workflows whose
/// durable deletion intent exists but whose local purge is not yet confirmed.
struct Runtime {
    ledger: Option<DeletionLedger>,
    unavailable: HashSet<String>,
    /// A store opened for a restore already holds the operator-supplied ledger,
    /// which is itself the protected evidence; it does not need a second copy
    /// before finishing a pending intent. A normal store does.
    require_pending_mirror: bool,
}

impl Runtime {
    fn ensure_available(&self, workflow_id: &str) -> Result<(), KernelError> {
        if self.unavailable.contains(workflow_id) {
            return Err(KernelError::NotFound);
        }
        Ok(())
    }
}

impl SqliteStore {
    /// Open (creating if needed) the database, migrate, verify integrity and
    /// reapply every deletion the ledger records.
    ///
    /// The ledger defaults to `<database>.deletion-ledger` beside the database.
    /// Before real data it must move to the backup target; the path is
    /// configurable through `open_with_ledger` and the CLI's `--ledger`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, KernelError> {
        let path = path.as_ref();
        let ledger = default_ledger_path(path);
        Self::open_with_ledger(path, Some(ledger.as_path()))
    }

    /// Open the database with an explicit ledger path.
    ///
    /// `None` leaves the store without a ledger, and deletion then fails closed.
    pub fn open_with_ledger(
        path: impl AsRef<Path>,
        ledger: Option<&Path>,
    ) -> Result<Self, KernelError> {
        Self::open_internal(path, ledger, None, true)
    }

    /// Open the database with an explicit ledger and an off-host mirror.
    ///
    /// The mirror is written on every deletion intent and must be configured
    /// before `project.delete` will run. `None` keeps the local-only behaviour
    /// for read-only and test use; it does not make deletion available.
    pub fn open_with_ledger_and_mirror(
        path: impl AsRef<Path>,
        ledger: Option<&Path>,
        mirror: Option<&Path>,
    ) -> Result<Self, KernelError> {
        Self::open_internal(path, ledger, mirror, true)
    }

    /// Open a restored database. The ledger comes from the backup or from the
    /// operator's newer copy, so it is already the protected evidence; a
    /// pending intent may be finished without a second mirror.
    pub(crate) fn open_for_restore(
        path: impl AsRef<Path>,
        ledger: Option<&Path>,
    ) -> Result<Self, KernelError> {
        Self::open_internal(path, ledger, None, false)
    }

    fn open_internal(
        path: impl AsRef<Path>,
        ledger: Option<&Path>,
        mirror: Option<&Path>,
        require_pending_mirror: bool,
    ) -> Result<Self, KernelError> {
        let mut conn = Connection::open(path).map_err(storage)?;
        conn.execute_batch(PRAGMAS).map_err(storage)?;
        migrate(&mut conn)?;
        integrity_check(&conn)?;
        let ledger = ledger
            .map(|path| DeletionLedger::open_with_mirror(path, mirror.map(Path::to_path_buf)))
            .transpose()?;
        let mut runtime = Runtime {
            ledger,
            unavailable: HashSet::new(),
            require_pending_mirror,
        };
        recover(&mut conn, &mut runtime)?;
        Ok(Self {
            conn: Mutex::new(conn),
            runtime: Mutex::new(runtime),
        })
    }

    /// Open an in-memory database (tests).
    pub fn open_in_memory() -> Result<Self, KernelError> {
        Self::open_memory(None, None)
    }

    /// Open an in-memory database with a durable ledger (tests).
    pub fn open_in_memory_with_ledger(ledger: impl AsRef<Path>) -> Result<Self, KernelError> {
        Self::open_memory(Some(ledger.as_ref().to_path_buf()), None)
    }

    /// Open an in-memory database with a durable ledger and its mirror (tests).
    pub fn open_in_memory_with_ledger_and_mirror(
        ledger: impl AsRef<Path>,
        mirror: impl AsRef<Path>,
    ) -> Result<Self, KernelError> {
        Self::open_memory(
            Some(ledger.as_ref().to_path_buf()),
            Some(mirror.as_ref().to_path_buf()),
        )
    }

    fn open_memory(ledger: Option<PathBuf>, mirror: Option<PathBuf>) -> Result<Self, KernelError> {
        let mut conn = Connection::open_in_memory().map_err(storage)?;
        conn.execute_batch(PRAGMAS).map_err(storage)?;
        migrate(&mut conn)?;
        integrity_check(&conn)?;
        let ledger = ledger
            .map(|path| DeletionLedger::open_with_mirror(path, mirror))
            .transpose()?;
        let mut runtime = Runtime {
            ledger,
            unavailable: HashSet::new(),
            require_pending_mirror: true,
        };
        recover(&mut conn, &mut runtime)?;
        Ok(Self {
            conn: Mutex::new(conn),
            runtime: Mutex::new(runtime),
        })
    }

    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, KernelError> {
        self.conn
            .lock()
            .map_err(|_| internal("store mutex poisoned"))
    }

    fn runtime(&self) -> Result<std::sync::MutexGuard<'_, Runtime>, KernelError> {
        self.runtime
            .lock()
            .map_err(|_| internal("store runtime mutex poisoned"))
    }

    /// Revoke every live session and expire every pending approval after a
    /// restore. A token or confirmation found in a backup was not issued for
    /// the restored instance and must never authorize anything.
    pub fn invalidate_restored_authority(&self) -> Result<(), KernelError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let now = now_rfc3339();
        tx.execute(
            "UPDATE session SET revoked_at = ?1 WHERE revoked_at IS NULL",
            params![now],
        )
        .map_err(storage)?;
        tx.execute(
            "UPDATE approval SET status = 'expired' WHERE status = 'pending'",
            [],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)
    }

    /// Number of workflow rows. Used by tests and diagnostics.
    pub fn count_workflows(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_row("SELECT COUNT(*) FROM workflow", [], |r| r.get(0))
            .map_err(storage)
    }

    /// Number of event rows. Used by tests and diagnostics.
    pub fn count_events(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_row("SELECT COUNT(*) FROM workflow_event", [], |r| r.get(0))
            .map_err(storage)
    }

    /// Number of task rows. Used by tests and diagnostics.
    pub fn count_tasks(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_row("SELECT COUNT(*) FROM task", [], |r| r.get(0))
            .map_err(storage)
    }
}

/// The ledger lives beside the database unless the caller names another path.
pub fn default_ledger_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(".deletion-ledger");
    PathBuf::from(name)
}

/// Reapply every deletion the ledger records before the store serves anything.
///
/// A completed entry means the purge happened somewhere; a pending entry means
/// it was authorized and may not have committed. Both are authoritative, so a
/// restored snapshot cannot resurrect the workflow.
fn recover(conn: &mut Connection, runtime: &mut Runtime) -> Result<(), KernelError> {
    let Some(ledger) = runtime.ledger.as_mut() else {
        return Ok(());
    };
    let entries: Vec<LedgerEntry> = ledger.entries().to_vec();
    for entry in &entries {
        // A pending intent is about to purge. Its evidence must already be on
        // the protected mirror, or the purge waits until the mirror is back.
        if entry.completion.is_none() && runtime.require_pending_mirror {
            ledger.ensure_mirror_has(&entry.command_id)?;
        }
        let deleted_at = entry
            .completion
            .as_ref()
            .map(|completion| completion.deleted_at.clone())
            .unwrap_or_else(now_rfc3339);
        let final_revision = entry
            .completion
            .as_ref()
            .map(|completion| completion.final_revision)
            .unwrap_or(entry.expected_revision);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        finish_deletion(&tx, entry, &deleted_at, final_revision)?;
        tx.commit().map_err(storage)?;
        if entry.completion.is_none() {
            ledger.complete(&entry.command_id, &deleted_at, final_revision)?;
        }
    }
    Ok(())
}

/// Purge one workflow from a transaction and record its minimal evidence.
///
/// The caller decides whether the durable intent is new, replayed or being
/// reconciled; this function only makes the local outcome match it.
fn finish_deletion(
    tx: &Transaction<'_>,
    entry: &LedgerEntry,
    deleted_at: &str,
    final_revision: i64,
) -> Result<DeletionOutcome, KernelError> {
    tx.execute(
        "DELETE FROM task WHERE workflow_id = ?1",
        params![entry.workflow_id],
    )
    .map_err(storage)?;
    tx.execute(
        "DELETE FROM decision WHERE workflow_id = ?1",
        params![entry.workflow_id],
    )
    .map_err(storage)?;
    tx.execute(
        "DELETE FROM workflow_event WHERE workflow_id = ?1",
        params![entry.workflow_id],
    )
    .map_err(storage)?;
    // The durable intent is the authority: consume a still-pending approval as
    // evidence even if the original attempt rolled back before doing so.
    tx.execute(
        "UPDATE approval SET status = 'consumed' \
         WHERE workflow_id = ?1 AND action_id = ?2 AND status = 'pending'",
        params![entry.workflow_id, DELETION_ACTION],
    )
    .map_err(storage)?;
    tx.execute(
        "DELETE FROM command_log WHERE workflow_id = ?1 AND command_id <> ?2",
        params![entry.workflow_id, entry.command_id],
    )
    .map_err(storage)?;
    tx.execute(
        "DELETE FROM workflow WHERE workflow_id = ?1",
        params![entry.workflow_id],
    )
    .map_err(storage)?;

    let tombstone: Option<(String, i64)> = tx
        .query_row(
            "SELECT command_id, final_revision FROM deletion_tombstone WHERE workflow_id = ?1",
            params![entry.workflow_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?;
    match tombstone {
        Some((command_id, revision))
            if command_id == entry.command_id && revision == final_revision => {}
        Some((command_id, _)) => {
            return Err(unavailable(format!(
                "the ledger and the store disagree about the deletion of {}: \
                 the tombstone names command {command_id}",
                entry.workflow_id
            )));
        }
        None => {
            tx.execute(
                "INSERT INTO deletion_tombstone \
                 (workflow_id, command_id, deleted_at, final_revision) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    entry.workflow_id,
                    entry.command_id,
                    deleted_at,
                    final_revision
                ],
            )
            .map_err(storage)?;
        }
    }

    let logged: Option<String> = tx
        .query_row(
            "SELECT fingerprint FROM command_log WHERE command_id = ?1",
            params![entry.command_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    match logged {
        Some(fingerprint) if fingerprint == entry.fingerprint => {}
        Some(_) => return Err(KernelError::IdempotencyConflict),
        None => {
            tx.execute(
                "INSERT INTO command_log \
                 (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![
                    entry.command_id,
                    entry.fingerprint,
                    entry.workflow_id,
                    entry.expected_revision,
                    final_revision
                ],
            )
            .map_err(storage)?;
        }
    }

    Ok(DeletionOutcome {
        workflow_id: entry.workflow_id.clone(),
        deleted_at: deleted_at.to_string(),
        final_revision,
        replayed: entry.completion.is_some(),
    })
}

fn unavailable(message: String) -> KernelError {
    KernelError::DependencyUnavailable(message)
}

impl Store for SqliteStore {
    fn add_task(&self, req: TaskAddRequest) -> Result<TaskMutationOutcome, KernelError> {
        let runtime = self.runtime()?;
        runtime.ensure_available(&req.workflow_id)?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;
        if let Some((fingerprint, workflow_id, revision, event_id)) = existing {
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            let workflow_id = workflow_id.unwrap_or_default();
            let event_id = event_id.unwrap_or_default();
            let payload: String = tx
                .query_row(
                    "SELECT payload FROM workflow_event WHERE event_id = ?1 AND workflow_id = ?2",
                    params![event_id, workflow_id],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            let value: serde_json::Value = serde_json::from_str(&payload)
                .map_err(|e| internal(format!("task event payload is invalid: {e}")))?;
            let task: Task = serde_json::from_value(
                value
                    .get("task")
                    .cloned()
                    .ok_or_else(|| internal("task event has no task snapshot"))?,
            )
            .map_err(|e| internal(format!("task event snapshot is invalid: {e}")))?;
            return Ok(TaskMutationOutcome {
                task,
                workflow_revision: revision
                    .ok_or_else(|| internal("task command has no resulting revision"))?,
                event_id,
                replayed: true,
            });
        }

        let revision = tx
            .query_row(
                "SELECT revision FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        ensure_task_dependencies(
            &tx,
            &req.workflow_id,
            &req.task_id,
            &req.input.dependency_ids,
        )?;
        for source_ref in &req.source_refs {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow_id = ?1 AND event_id = ?2)",
                    params![req.workflow_id, source_ref],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if !exists {
                return Err(KernelError::DependencyUnavailable(format!(
                    "source {source_ref} is not retained in this workflow"
                )));
            }
        }

        let changed = tx
            .execute(
                "UPDATE workflow SET revision = revision + 1, updated_at = ?1 \
                 WHERE workflow_id = ?2 AND owner_id = ?3 AND revision = ?4",
                params![
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }
        let workflow_revision = revision + 1;
        let task = Task {
            task_id: req.task_id.clone(),
            title: req.input.title.clone(),
            description: req.input.description.clone(),
            status: TaskStatus::Proposed,
            priority: req.input.priority,
            dependency_ids: req.input.dependency_ids.clone(),
            due_at: req.input.due_at.clone(),
            source_refs: req.source_refs.clone(),
            revision: 1,
            created_at: req.now.clone(),
            updated_at: req.now.clone(),
        };
        let dependencies = serde_json::to_string(&task.dependency_ids)
            .map_err(|e| internal(format!("task dependencies serialize: {e}")))?;
        let source_refs = serde_json::to_string(&task.source_refs)
            .map_err(|e| internal(format!("task sources serialize: {e}")))?;
        let status = serde_json::to_value(task.status)
            .map_err(|e| internal(format!("task status serialize: {e}")))?
            .as_str()
            .ok_or_else(|| internal("task status did not serialize as text"))?
            .to_string();
        let priority = match task.priority {
            TaskPriority::Low => "low",
            TaskPriority::Normal => "normal",
            TaskPriority::High => "high",
            TaskPriority::Urgent => "urgent",
        };
        tx.execute(
            "INSERT INTO task \
             (task_id, workflow_id, title, description, status, priority, dependency_ids, \
              due_at, source_refs, revision, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10)",
            params![
                task.task_id,
                req.workflow_id,
                task.title,
                task.description,
                status,
                priority,
                dependencies,
                task.due_at,
                source_refs,
                req.now,
            ],
        )
        .map_err(storage)?;

        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "task": task,
            "workflow_revision": workflow_revision,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, 'task.proposed', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                req.event_id,
                req.workflow_id,
                sequence,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                workflow_revision,
                req.event_id,
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(TaskMutationOutcome {
            task,
            workflow_revision,
            event_id: req.event_id,
            replayed: false,
        })
    }

    fn mutate_task(&self, req: TaskMutationRequest) -> Result<TaskMutationOutcome, KernelError> {
        let runtime = self.runtime()?;
        runtime.ensure_available(&req.workflow_id)?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        if let Some(outcome) = replay_task_mutation(&tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }

        let workflow_revision = tx
            .query_row(
                "SELECT revision FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        if workflow_revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        let tasks = load_tasks(&tx, &req.workflow_id)?;
        let mut task = tasks
            .iter()
            .find(|task| task.task_id == req.task_id)
            .cloned()
            .ok_or(KernelError::NotFound)?;

        let (event_type, event_details) = match req.mutation {
            TaskMutation::Update(changes) => {
                if let Some(dependencies) = &changes.dependency_ids {
                    if task.status != TaskStatus::Proposed {
                        return Err(KernelError::Forbidden(
                            "task dependencies can only be changed while proposed".into(),
                        ));
                    }
                    validate_task_dependencies(&tasks, &req.task_id, dependencies)?;
                }
                let changed_fields: Vec<&str> = [
                    changes.title.as_ref().map(|_| "title"),
                    changes.description.as_ref().map(|_| "description"),
                    changes.priority.as_ref().map(|_| "priority"),
                    changes.dependency_ids.as_ref().map(|_| "dependency_ids"),
                    changes.due_at.as_ref().map(|_| "due_at"),
                ]
                .into_iter()
                .flatten()
                .collect();
                if let Some(title) = changes.title {
                    task.title = title;
                }
                if let Some(description) = changes.description {
                    task.description = Some(description);
                }
                if let Some(priority) = changes.priority {
                    task.priority = priority;
                }
                if let Some(dependency_ids) = changes.dependency_ids {
                    task.dependency_ids = dependency_ids;
                }
                if let Some(due_at) = changes.due_at {
                    task.due_at = Some(due_at);
                }
                (
                    "task.updated".to_string(),
                    serde_json::json!({ "changed_fields": changed_fields }),
                )
            }
            TaskMutation::Transition {
                operation,
                event_type,
                target_status,
                allowed_from,
                require_completed_dependencies,
                reason,
                completion_note,
            } => {
                if !allowed_from.contains(&task.status) {
                    return Err(KernelError::Forbidden(format!(
                        "{operation} is not allowed from task status {}",
                        task_status_wire(task.status),
                    )));
                }
                if require_completed_dependencies {
                    completed_dependencies(&tasks, &task.dependency_ids)?;
                }
                let from = task.status;
                task.status = target_status;
                (
                    event_type,
                    serde_json::json!({
                        "from": task_status_wire(from),
                        "to": task_status_wire(target_status),
                        "reason": reason,
                        "completion_note": completion_note,
                    }),
                )
            }
        };

        task.revision += 1;
        task.updated_at = req.now.clone();
        let next_workflow_revision = workflow_revision + 1;
        let dependencies = serde_json::to_string(&task.dependency_ids)
            .map_err(|e| internal(format!("task dependencies serialize: {e}")))?;
        let source_refs = serde_json::to_string(&task.source_refs)
            .map_err(|e| internal(format!("task sources serialize: {e}")))?;
        let changed = tx
            .execute(
                "UPDATE workflow SET revision = revision + 1, updated_at = ?1 \
                 WHERE workflow_id = ?2 AND owner_id = ?3 AND revision = ?4",
                params![
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }
        let changed = tx
            .execute(
                "UPDATE task SET title = ?1, description = ?2, status = ?3, priority = ?4, \
                 dependency_ids = ?5, due_at = ?6, source_refs = ?7, revision = ?8, updated_at = ?9 \
                 WHERE workflow_id = ?10 AND task_id = ?11 AND revision = ?12",
                params![
                    task.title,
                    task.description,
                    task_status_wire(task.status),
                    task_priority_wire(task.priority),
                    dependencies,
                    task.due_at,
                    source_refs,
                    task.revision,
                    req.now,
                    req.workflow_id,
                    req.task_id,
                    task.revision - 1,
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }
        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "task": task,
            "workflow_revision": next_workflow_revision,
            "details": event_details,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                req.event_id,
                req.workflow_id,
                sequence,
                event_type,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                next_workflow_revision,
                req.event_id,
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(TaskMutationOutcome {
            task,
            workflow_revision: next_workflow_revision,
            event_id: req.event_id,
            replayed: false,
        })
    }

    fn create_project(&self, req: CreateRequest) -> Result<MutationOutcome, KernelError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        // 1. Idempotency check on the primary key.
        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;

        if let Some((fingerprint, workflow_id, revision, event_id)) = existing {
            if fingerprint == req.fingerprint {
                return Ok(MutationOutcome::Replayed {
                    workflow_id: workflow_id.unwrap_or_default(),
                    new_revision: revision.unwrap_or(0),
                    event_id: event_id.unwrap_or_default(),
                });
            }
            return Err(KernelError::IdempotencyConflict);
        }

        // 2. Insert the workflow at revision 1.
        let criteria = serde_json::to_string(&req.completion_criteria)
            .map_err(|e| internal(format!("criteria serialize: {e}")))?;
        tx.execute(
            "INSERT INTO workflow \
             (workflow_id, owner_id, title, objective, completion_criteria, status, \
              maximum_data_class, revision, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
            params![
                req.workflow_id,
                req.principal_id,
                req.title,
                req.objective,
                criteria,
                status_wire(ProjectStatus::Draft),
                class_wire(req.maximum_data_class),
                req.now,
            ],
        )
        .map_err(storage)?;

        // 3. Insert the matching event, sequence 1.
        let payload = serde_json::json!({ "status": "draft", "revision": 1 }).to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, 1, 'project.created', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                req.event_id,
                req.workflow_id,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;

        // 4. Insert the command log entry.
        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, NULL, 1, ?4)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.event_id
            ],
        )
        .map_err(storage)?;

        tx.commit().map_err(storage)?;

        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision: 1,
            event_id: req.event_id,
        })
    }

    fn update_project(&self, req: UpdateRequest) -> Result<MutationOutcome, KernelError> {
        let runtime = self.runtime()?;
        runtime.ensure_available(&req.workflow_id)?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;

        if let Some((fingerprint, workflow_id, revision, event_id)) = existing {
            if fingerprint == req.fingerprint {
                return Ok(MutationOutcome::Replayed {
                    workflow_id: workflow_id.unwrap_or_default(),
                    new_revision: revision.unwrap_or(0),
                    event_id: event_id.unwrap_or_default(),
                });
            }
            return Err(KernelError::IdempotencyConflict);
        }

        let raw = tx
            .query_row(
                "SELECT revision, title, objective, completion_criteria \
                 FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;

        let (revision, current_title, current_objective, current_criteria) = raw;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        let title = req.changes.title.as_deref().unwrap_or(&current_title);
        let objective = req
            .changes
            .objective
            .as_deref()
            .unwrap_or(&current_objective);
        let criteria = match &req.changes.completion_criteria {
            Some(criteria) => serde_json::to_string(criteria)
                .map_err(|e| internal(format!("criteria serialize: {e}")))?,
            None => current_criteria,
        };
        let changed_fields: Vec<&str> = [
            req.changes.title.as_ref().map(|_| "title"),
            req.changes.objective.as_ref().map(|_| "objective"),
            req.changes
                .completion_criteria
                .as_ref()
                .map(|_| "completion_criteria"),
        ]
        .into_iter()
        .flatten()
        .collect();

        let changed = tx
            .execute(
                "UPDATE workflow \
                 SET title = ?1, objective = ?2, completion_criteria = ?3, \
                     revision = revision + 1, updated_at = ?4 \
                 WHERE workflow_id = ?5 AND owner_id = ?6 AND revision = ?7",
                params![
                    title,
                    objective,
                    criteria,
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }

        let new_revision = revision + 1;
        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "revision": new_revision,
            "changed_fields": changed_fields,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, 'project.updated', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                req.event_id,
                req.workflow_id,
                sequence,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;

        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                new_revision,
                req.event_id
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn record_decision(&self, req: RecordDecisionRequest) -> Result<MutationOutcome, KernelError> {
        let runtime = self.runtime()?;
        runtime.ensure_available(&req.workflow_id)?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;

        if let Some((fingerprint, workflow_id, revision, event_id)) = existing {
            if fingerprint == req.fingerprint {
                return Ok(MutationOutcome::Replayed {
                    workflow_id: workflow_id.unwrap_or_default(),
                    new_revision: revision.unwrap_or(0),
                    event_id: event_id.unwrap_or_default(),
                });
            }
            return Err(KernelError::IdempotencyConflict);
        }

        let revision: i64 = tx
            .query_row(
                "SELECT revision FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        for source_ref in &req.source_refs {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM workflow_event \
                     WHERE workflow_id = ?1 AND event_id = ?2) \
                     OR EXISTS(SELECT 1 FROM task \
                     WHERE workflow_id = ?1 AND task_id = ?2)",
                    params![req.workflow_id, source_ref],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if !exists {
                return Err(KernelError::DependencyUnavailable(format!(
                    "source {source_ref} is not retained in this workflow"
                )));
            }
        }

        let changed = tx
            .execute(
                "UPDATE workflow SET revision = revision + 1, updated_at = ?1 \
                 WHERE workflow_id = ?2 AND owner_id = ?3 AND revision = ?4",
                params![
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }

        let new_revision = revision + 1;
        let source_refs = serde_json::to_string(&req.source_refs)
            .map_err(|e| internal(format!("decision sources serialize: {e}")))?;
        tx.execute(
            "INSERT INTO decision \
             (decision_id, workflow_id, content, author_type, author_ref, created_at, source_refs) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                req.decision_id,
                req.workflow_id,
                req.content,
                req.actor_type.as_str(),
                req.actor_ref,
                req.now,
                source_refs,
            ],
        )
        .map_err(storage)?;

        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "decision": Decision {
                decision_id: req.decision_id.clone(),
                content: req.content.clone(),
                author_type: req.actor_type.as_str().to_string(),
                author_ref: req.actor_ref.clone(),
                created_at: req.now.clone(),
                source_refs: req.source_refs.clone(),
            },
            "revision": new_revision,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, 'decision.recorded', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                req.event_id,
                req.workflow_id,
                sequence,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;

        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                new_revision,
                req.event_id
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn issue_approval(&self, req: IssueApprovalRequest) -> Result<ApprovalOutcome, KernelError> {
        let runtime = self.runtime()?;
        if let Some(workflow_id) = req.approval.workflow_id.as_deref() {
            runtime.ensure_available(workflow_id)?;
        }
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, approval_id, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;

        if let Some((fingerprint, approval_id, event_id)) = existing {
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            let approval_id = approval_id
                .ok_or_else(|| internal("approval command logged without an approval_id"))?;
            let approval = tx
                .query_row(
                    "SELECT * FROM approval WHERE approval_id = ?1",
                    params![approval_id],
                    approval_from_row,
                )
                .optional()
                .map_err(storage)?
                .ok_or_else(|| internal("approval row missing for a replayed command"))?;
            tx.commit().map_err(storage)?;
            return Ok(ApprovalOutcome {
                approval,
                event_id: event_id.unwrap_or_default(),
                replayed: true,
            });
        }

        let revision: i64 = tx
            .query_row(
                "SELECT revision FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.approval.workflow_id, req.approval.principal_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        let target = serde_json::to_string(&req.approval.target)
            .map_err(|e| internal(format!("approval target serialize: {e}")))?;
        let classes = serde_json::to_string(&req.approval.outbound_data_classes)
            .map_err(|e| internal(format!("approval classes serialize: {e}")))?;
        let consequences = serde_json::to_string(&req.approval.consequences)
            .map_err(|e| internal(format!("approval consequences serialize: {e}")))?;
        tx.execute(
            "INSERT INTO approval \
             (approval_id, principal_id, request_id, workflow_id, action_id, \
              action_fingerprint, capability_id, target, parameters_summary, \
              outbound_data_classes, destination, impact_level, consequences, \
              reversibility, created_at, expires_at, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                req.approval.approval_id,
                req.approval.principal_id,
                req.approval.request_id,
                req.approval.workflow_id,
                req.approval.action_id,
                req.approval.action_fingerprint,
                req.approval.capability_id,
                target,
                req.approval.parameters_summary,
                classes,
                req.approval.destination,
                req.approval.impact_level.as_str(),
                consequences,
                req.approval.reversibility,
                req.approval.created_at,
                req.approval.expires_at,
                req.approval.status.as_str(),
            ],
        )
        .map_err(storage)?;

        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.approval.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "approval": req.approval,
            "revision": revision,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, 'approval.issued', ?4, NULL, ?5, ?6, ?7, ?8, ?9)",
            params![
                req.event_id,
                req.approval.workflow_id,
                sequence,
                ActorType::Owner.as_str(),
                req.command_id,
                req.approval.created_at,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;

        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, \
              event_id, approval_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                req.command_id,
                req.fingerprint,
                req.approval.workflow_id,
                revision,
                revision,
                req.event_id,
                req.approval.approval_id,
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(ApprovalOutcome {
            approval: req.approval,
            event_id: req.event_id,
            replayed: false,
        })
    }

    fn delete_workflow(&self, req: DeleteRequest) -> Result<DeletionOutcome, KernelError> {
        let mut runtime_guard = self.runtime()?;
        let runtime = &mut *runtime_guard;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;

        if let Some((fingerprint, workflow_id, revision)) = existing {
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            let deleted_at: Option<String> = tx
                .query_row(
                    "SELECT deleted_at FROM deletion_tombstone WHERE workflow_id = ?1",
                    params![workflow_id.as_deref()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage)?;
            let Some(deleted_at) = deleted_at else {
                return Err(internal(
                    "deletion receipt missing for a replayed deletion command",
                ));
            };
            tx.commit().map_err(storage)?;
            if let Some(ledger) = runtime.ledger.as_mut()
                && ledger
                    .lookup(&req.command_id)
                    .is_some_and(|entry| entry.completion.is_none())
            {
                // The purge committed but the completion did not; finishing it
                // now is safe and keeps the ledger from staying pending.
                let _ = ledger.complete(&req.command_id, &deleted_at, revision.unwrap_or_default());
            }
            return Ok(DeletionOutcome {
                workflow_id: workflow_id.unwrap_or_default(),
                deleted_at,
                final_revision: revision.unwrap_or_default(),
                replayed: true,
            });
        }

        // A deletion without durable evidence outside this database is refused:
        // a restore would otherwise resurrect the workflow silently. The mirror
        // is mandatory for this command; a local-only store can still serve
        // reads, but it cannot delete.
        let recorded = {
            let ledger = runtime.ledger.as_ref().ok_or_else(|| {
                unavailable(
                    "project.delete requires a durable deletion ledger; \
                     none is configured"
                        .into(),
                )
            })?;
            if ledger.mirror_path().is_none() {
                return Err(unavailable(
                    "project.delete requires an off-host deletion ledger mirror; \
                     pass --ledger-mirror (or set PAD_LEDGER_MIRROR) on the protected medium"
                        .into(),
                ));
            }
            ledger.lookup(&req.command_id).cloned()
        };

        if let Some(entry) = recorded {
            if entry.fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            // A retry after a crash may find the intent locally but not yet on
            // the mirror. Finish the mirror write before purging.
            if entry.completion.is_none()
                && let Some(ledger) = runtime.ledger.as_mut()
            {
                ledger.ensure_mirror_has(&entry.command_id)?;
            }
            let deleted_at = entry
                .completion
                .as_ref()
                .map(|completion| completion.deleted_at.clone())
                .unwrap_or_else(now_rfc3339);
            let final_revision = entry
                .completion
                .as_ref()
                .map(|completion| completion.final_revision)
                .unwrap_or(entry.expected_revision);
            let outcome = finish_deletion(&tx, &entry, &deleted_at, final_revision)?;
            tx.commit().map_err(storage)?;
            runtime.unavailable.remove(&entry.workflow_id);
            if entry.completion.is_none()
                && let Some(ledger) = runtime.ledger.as_mut()
            {
                ledger.complete(&entry.command_id, &deleted_at, final_revision)?;
            }
            return Ok(DeletionOutcome {
                replayed: true,
                ..outcome
            });
        }

        let revision: i64 = tx
            .query_row(
                "SELECT revision FROM workflow WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        // Consume the approval in the same transaction as the purge: a token
        // authorizes exactly one deletion, for this owner, action, workflow and
        // revision, and only before it expires.
        let consumed = tx
            .execute(
                "UPDATE approval SET status = 'consumed' \
                 WHERE approval_id = ?1 AND principal_id = ?2 AND action_id = ?3 \
                   AND workflow_id = ?4 AND action_fingerprint = ?5 \
                   AND status = 'pending' \
                   AND julianday(expires_at) > julianday(?6)",
                params![
                    req.approval_id,
                    req.principal_id,
                    DELETION_ACTION,
                    req.workflow_id,
                    req.approval_fingerprint,
                    req.now
                ],
            )
            .map_err(storage)?;
        if consumed != 1 {
            return Err(KernelError::Forbidden(
                "project.delete requires a pending approval issued for this workflow, \
                 owner and revision"
                    .into(),
            ));
        }

        // The intent is durable before any row is purged. If the ledger cannot
        // confirm it, the transaction rolls back and the workflow survives.
        let entry = {
            let ledger = runtime.ledger.as_mut().ok_or_else(|| {
                unavailable(
                    "project.delete requires a durable deletion ledger; \
                     none is configured"
                        .into(),
                )
            })?;
            ledger.append_intent(
                &req.workflow_id,
                &req.command_id,
                &req.fingerprint,
                req.expected_revision,
                &req.now,
            )?
        };
        // Hide the workflow from concurrent reads before the local commit, and
        // keep it hidden if the commit fails: the intent is irrevocable.
        runtime.unavailable.insert(req.workflow_id.clone());

        let outcome = finish_deletion(&tx, &entry, &req.now, revision)?;
        tx.commit().map_err(storage)?;
        runtime.unavailable.remove(&req.workflow_id);
        if let Some(ledger) = runtime.ledger.as_mut() {
            // The purge is committed. A completion failure leaves a pending
            // intent that recovery finishes; it must not undo the deletion.
            let _ = ledger.complete(&req.command_id, &req.now, revision);
        }

        Ok(DeletionOutcome {
            replayed: false,
            ..outcome
        })
    }

    fn transition_project(&self, req: TransitionRequest) -> Result<MutationOutcome, KernelError> {
        let runtime = self.runtime()?;
        runtime.ensure_available(&req.workflow_id)?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint, workflow_id, new_revision, event_id \
                 FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;
        if let Some((fingerprint, workflow_id, revision, event_id)) = existing {
            if fingerprint == req.fingerprint {
                return Ok(MutationOutcome::Replayed {
                    workflow_id: workflow_id.unwrap_or_default(),
                    new_revision: revision.unwrap_or(0),
                    event_id: event_id.unwrap_or_default(),
                });
            }
            return Err(KernelError::IdempotencyConflict);
        }

        let (status, revision, criteria) = tx
            .query_row(
                "SELECT status, revision, completion_criteria FROM workflow \
                 WHERE workflow_id = ?1 AND owner_id = ?2",
                params![req.workflow_id, req.principal_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        let current_status = status_parse(&status)?;
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        current_status.require_transition_to(req.target_status)?;
        if !req.allowed_from.contains(&current_status) {
            return Err(KernelError::Forbidden(format!(
                "{} is not allowed from project status {}",
                req.operation,
                status_wire(current_status),
            )));
        }
        if (req.target_status == ProjectStatus::Completed) != req.completion.is_some() {
            return Err(KernelError::DependencyUnavailable(
                "project completion requires criterion evidence".into(),
            ));
        }
        if let Some(completion) = &req.completion {
            let criteria: Vec<String> = serde_json::from_str(&criteria)
                .map_err(|e| internal(format!("criteria parse: {e}")))?;
            completion.validate_criteria(&criteria)?;
            for evidence in &completion.completion_evidence {
                for source_ref in &evidence.source_refs {
                    let exists: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM workflow_event \
                             WHERE workflow_id = ?1 AND event_id = ?2) \
                             OR EXISTS(SELECT 1 FROM task \
                             WHERE workflow_id = ?1 AND task_id = ?2)",
                            params![req.workflow_id, source_ref],
                            |row| row.get(0),
                        )
                        .map_err(storage)?;
                    if !exists {
                        return Err(KernelError::DependencyUnavailable(format!(
                            "completion evidence source {source_ref} is not retained in this workflow"
                        )));
                    }
                }
            }
        }

        let changed = tx
            .execute(
                "UPDATE workflow SET status = ?1, revision = revision + 1, updated_at = ?2 \
                WHERE workflow_id = ?3 AND owner_id = ?4 AND revision = ?5 AND status = ?6",
                params![
                    status_wire(req.target_status),
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision,
                    status_wire(current_status)
                ],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }

        let new_revision = revision + 1;
        let sequence: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event \
                 WHERE workflow_id = ?1",
                params![req.workflow_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let payload = serde_json::json!({
            "from": status_wire(current_status),
            "to": status_wire(req.target_status),
            "reason": req.reason,
            "completion": req.completion,
            "revision": new_revision,
        })
        .to_string();
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
              command_id, occurred_at, payload, trace_id, proposal_ref) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                req.event_id,
                req.workflow_id,
                sequence,
                req.event_type,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                payload,
                req.attribution.trace_id,
                req.attribution.proposal_ref,
            ],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                new_revision,
                req.event_id
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn import_archive(&self, req: ImportRequest) -> Result<ImportOutcome, KernelError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        let existing = tx
            .query_row(
                "SELECT fingerprint FROM command_log WHERE command_id = ?1",
                params![req.command_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(storage)?;
        if let Some(fingerprint) = existing {
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            return Ok(ImportOutcome {
                workflow_count: req.workflows.len(),
                task_count: req.workflows.iter().map(|w| w.tasks.len()).sum(),
                decision_count: req.workflows.iter().map(|w| w.decisions.len()).sum(),
                event_count: req.events.len(),
                replayed: true,
            });
        }

        // A restore is additive only into an empty instance: overwriting or
        // merging two histories would make the audit trail ambiguous.
        let held: Vec<String> = {
            let mut statement = tx
                .prepare("SELECT workflow_id FROM workflow")
                .map_err(storage)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(storage)?;
            rows.collect::<Result<_, _>>().map_err(storage)?
        };
        if !held.is_empty() {
            if let Some(collision) = req
                .workflows
                .iter()
                .find(|workflow| held.contains(&workflow.workflow_id))
            {
                return Err(KernelError::ArchiveRejected(format!(
                    "workflow {} already exists; an import never overwrites",
                    collision.workflow_id
                )));
            }
            return Err(KernelError::ArchiveRejected(
                "the instance is not empty; an import applies only to an empty instance".into(),
            ));
        }

        for workflow in &req.workflows {
            let criteria = serde_json::to_string(&workflow.completion_criteria)
                .map_err(|e| internal(format!("criteria serialize: {e}")))?;
            tx.execute(
                "INSERT INTO workflow \
                 (workflow_id, owner_id, title, objective, completion_criteria, status, \
                  maximum_data_class, revision, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    workflow.workflow_id,
                    req.owner_id,
                    workflow.title,
                    workflow.objective,
                    criteria,
                    status_wire(workflow.status),
                    class_wire(workflow.maximum_data_class),
                    workflow.revision,
                    workflow.created_at,
                    workflow.updated_at,
                ],
            )
            .map_err(storage)?;

            for task in &workflow.tasks {
                let dependencies = serde_json::to_string(&task.dependency_ids)
                    .map_err(|e| internal(format!("task dependencies serialize: {e}")))?;
                let task_sources = serde_json::to_string(&task.source_refs)
                    .map_err(|e| internal(format!("task sources serialize: {e}")))?;
                tx.execute(
                    "INSERT INTO task \
                     (task_id, workflow_id, title, description, status, priority, \
                      dependency_ids, due_at, source_refs, revision, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        task.task_id,
                        workflow.workflow_id,
                        task.title,
                        task.description,
                        task_status_wire(task.status),
                        task_priority_wire(task.priority),
                        dependencies,
                        task.due_at,
                        task_sources,
                        task.revision,
                        task.created_at,
                        task.updated_at,
                    ],
                )
                .map_err(storage)?;
            }

            for decision in &workflow.decisions {
                let decision_sources = serde_json::to_string(&decision.source_refs)
                    .map_err(|e| internal(format!("decision sources serialize: {e}")))?;
                tx.execute(
                    "INSERT INTO decision \
                     (decision_id, workflow_id, content, author_type, author_ref, \
                      created_at, source_refs) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        decision.decision_id,
                        workflow.workflow_id,
                        decision.content,
                        decision.author_type,
                        decision.author_ref,
                        decision.created_at,
                        decision_sources,
                    ],
                )
                .map_err(storage)?;
            }
        }

        for event in &req.events {
            let payload = serde_json::to_string(&event.payload)
                .map_err(|e| internal(format!("event payload serialize: {e}")))?;
            // trace_id and proposal_ref stay NULL: the archive carries the
            // canonical event only, and inventing attribution would be a lie.
            tx.execute(
                "INSERT INTO workflow_event \
                 (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
                  command_id, occurred_at, payload, trace_id, proposal_ref) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL)",
                params![
                    event.event_id,
                    event.workflow_id,
                    event.sequence,
                    event.event_type,
                    event.actor_type.as_str(),
                    event.actor_ref,
                    event.command_id,
                    event.occurred_at,
                    payload,
                ],
            )
            .map_err(storage)?;
        }

        // The import itself is the durable mutation: one journal row makes the
        // command idempotent without inventing a business event.
        tx.execute(
            "INSERT INTO command_log (command_id, fingerprint) VALUES (?1, ?2)",
            params![req.command_id, req.fingerprint],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(ImportOutcome {
            workflow_count: req.workflows.len(),
            task_count: req.workflows.iter().map(|w| w.tasks.len()).sum(),
            decision_count: req.workflows.iter().map(|w| w.decisions.len()).sum(),
            event_count: req.events.len(),
            replayed: false,
        })
    }

    fn get_workflow(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Workflow>, KernelError> {
        let runtime = self.runtime()?;
        if runtime.unavailable.contains(workflow_id) {
            return Ok(None);
        }
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(storage)?;
        let workflow = load_workflow(&tx, owner_id, workflow_id)?;
        tx.commit().map_err(storage)?;
        Ok(workflow)
    }

    fn snapshot(&self, owner_id: &str) -> Result<Vec<WorkflowSnapshot>, KernelError> {
        let runtime = self.runtime()?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(storage)?;
        let ids: Vec<String> = {
            let mut statement = tx
                .prepare(
                    "SELECT workflow_id FROM workflow WHERE owner_id = ?1 ORDER BY workflow_id",
                )
                .map_err(storage)?;
            let rows = statement
                .query_map(params![owner_id], |row| row.get::<_, String>(0))
                .map_err(storage)?;
            rows.collect::<Result<Vec<String>, _>>()
                .map_err(storage)?
                .into_iter()
                .filter(|id| !runtime.unavailable.contains(id))
                .collect()
        };
        let mut snapshots = Vec::with_capacity(ids.len());
        for id in ids {
            let workflow = load_workflow(&tx, owner_id, &id)?
                .ok_or_else(|| internal("workflow disappeared inside one snapshot"))?;
            let events = load_events(&tx, &id)?;
            snapshots.push(WorkflowSnapshot { workflow, events });
        }
        tx.commit().map_err(storage)?;
        Ok(snapshots)
    }

    fn list_events(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Vec<WorkflowEvent>>, KernelError> {
        let runtime = self.runtime()?;
        if runtime.unavailable.contains(workflow_id) {
            return Ok(None);
        }
        let conn = self.lock()?;
        let owned: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow \
                 WHERE workflow_id = ?1 AND owner_id = ?2)",
                params![workflow_id, owner_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !owned {
            return Ok(None);
        }
        load_events(&conn, workflow_id).map(Some)
    }

    fn list_workflows(
        &self,
        req: ListRequest,
    ) -> Result<(Vec<Workflow>, Option<String>), KernelError> {
        let runtime = self.runtime()?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(storage)?;
        let status = req.status.map(status_wire);
        let hidden: Vec<String> = runtime.unavailable.iter().cloned().collect();
        let mut sql = String::from(
            "SELECT workflow_id, owner_id, title, objective, completion_criteria, \
                    status, maximum_data_class, revision, created_at, updated_at \
             FROM workflow \
             WHERE owner_id = ?1 \
               AND (?2 IS NULL OR status = ?2) \
               AND (?3 IS NULL OR instr(lower(title), lower(?3)) > 0 \
                    OR instr(lower(objective), lower(?3)) > 0) \
               AND (?4 IS NULL OR workflow_id > ?4)",
        );
        if !hidden.is_empty() {
            sql.push_str(" AND workflow_id NOT IN (");
            for index in 0..hidden.len() {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&format!("?{}", 6 + index));
            }
            sql.push(')');
        }
        sql.push_str(" ORDER BY workflow_id LIMIT ?5");
        let limit = req.limit + 1;
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![
            &req.principal_id,
            &status,
            &req.text_query,
            &req.cursor,
            &limit,
        ];
        for workflow_id in &hidden {
            values.push(workflow_id);
        }
        let mut statement = tx.prepare(&sql).map_err(storage)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            })
            .map_err(storage)?;
        let raw: Vec<_> = rows.collect::<Result<_, _>>().map_err(storage)?;
        drop(statement);
        let has_more = raw.len() as i64 > req.limit;
        let workflows = raw
            .into_iter()
            .take(req.limit as usize)
            .map(
                |(
                    id,
                    owner,
                    title,
                    objective,
                    criteria,
                    status,
                    class,
                    revision,
                    created,
                    updated,
                )| {
                    let completion_criteria = serde_json::from_str(&criteria)
                        .map_err(|e| internal(format!("criteria parse: {e}")))?;
                    let tasks = load_tasks(&tx, &id)?;
                    let decisions = load_decisions(&tx, &id)?;
                    Ok(Workflow {
                        workflow_id: id,
                        owner_id: owner,
                        title,
                        objective,
                        completion_criteria,
                        status: status_parse(&status)?,
                        maximum_data_class: class_parse(&class)?,
                        revision,
                        created_at: created,
                        updated_at: updated,
                        tasks,
                        decisions,
                        source_refs: Vec::new(),
                    })
                },
            )
            .collect::<Result<Vec<_>, KernelError>>()?;
        let next_cursor = if has_more {
            workflows
                .last()
                .map(|workflow| workflow.workflow_id.clone())
        } else {
            None
        };
        tx.commit().map_err(storage)?;
        Ok((workflows, next_cursor))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pad_domain::KernelCommand;
    use pad_kernel::ApplicationService;
    use serde_json::json;

    use super::SqliteStore;

    #[test]
    fn lifecycle_commands_follow_the_allowed_path_and_emit_named_events() {
        let store = Arc::new(SqliteStore::open_in_memory().expect("open store"));
        let service = ApplicationService::unauthenticated(Arc::clone(&store));
        let create: KernelCommand = serde_json::from_value(json!({
            "command_version": "1.0",
            "command_id": "cmd-create",
            "request_id": "req-create",
            "principal_id": "owner-1",
            "operation": "project.create",
            "workflow_id": null,
            "expected_revision": null,
            "input": {
                "title": "Lifecycle test",
                "objective": "",
                "completion_criteria": ["Finished"],
                "maximum_data_class": "D1"
            },
            "source_refs": [],
            "trace_id": "trace-create"
        }))
        .expect("valid create command");
        let created = service.execute(&create).expect("create project");
        let workflow_id = created.workflow_id.expect("workflow id");

        let transitions = [
            ("project.activate", json!({}), "active"),
            ("project.pause", json!({}), "waiting"),
            ("project.resume", json!({}), "active"),
            (
                "project.block",
                json!({ "reason": "Waiting for input" }),
                "blocked",
            ),
            ("project.unblock", json!({}), "active"),
            (
                "project.cancel",
                json!({ "reason": "No longer needed" }),
                "cancelled",
            ),
            ("project.archive", json!({}), "archived"),
        ];
        for (index, (operation, input, _)) in transitions.iter().enumerate() {
            let command_id = format!("cmd-transition-{index}");
            let command: KernelCommand = serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": command_id,
                "request_id": format!("req-{index}"),
                "principal_id": "owner-1",
                "operation": operation,
                "workflow_id": workflow_id,
                "expected_revision": index as i64 + 1,
                "input": input,
                "source_refs": [],
                "trace_id": format!("trace-{index}")
            }))
            .expect("valid transition command");
            let result = service.execute(&command).expect("transition");
            assert_eq!(result.new_revision, Some(index as i64 + 2));
        }

        let events: Vec<String> = {
            let conn = store.conn.lock().expect("store lock");
            let mut statement = conn
                .prepare("SELECT event_type FROM workflow_event ORDER BY sequence")
                .expect("prepare event query");
            statement
                .query_map([], |row| row.get(0))
                .expect("query events")
                .collect::<Result<_, _>>()
                .expect("read events")
        };
        assert_eq!(
            events,
            [
                "project.created",
                "project.activated",
                "project.paused",
                "project.resumed",
                "project.blocked",
                "project.unblocked",
                "project.cancelled",
                "project.archived"
            ]
        );
    }
}
