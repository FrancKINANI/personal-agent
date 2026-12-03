//! PostgreSQL persistence adapter for the kernel's stable [`pad_kernel::Store`]
//! contract. Capability plugins never receive a database connection.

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
use postgres::types::ToSql;
use postgres::{Client, GenericClient, NoTls, Row, Transaction};
use sha2::{Digest, Sha256};

const INITIAL_DDL: &str = "
CREATE TABLE IF NOT EXISTS workflow (
    workflow_id TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL,
    title TEXT NOT NULL,
    objective TEXT NOT NULL,
    completion_criteria TEXT NOT NULL,
    status TEXT NOT NULL,
    maximum_data_class TEXT NOT NULL,
    revision BIGINT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS task (
    task_id TEXT PRIMARY KEY,
    workflow_id TEXT NOT NULL REFERENCES workflow(workflow_id),
    title TEXT NOT NULL,
    description TEXT,
    status TEXT NOT NULL,
    priority TEXT NOT NULL,
    dependency_ids TEXT NOT NULL,
    due_at TEXT,
    source_refs TEXT NOT NULL,
    revision BIGINT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_event (
    event_id TEXT PRIMARY KEY,
    workflow_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    event_type TEXT NOT NULL,
    actor_type TEXT NOT NULL,
    actor_ref TEXT,
    command_id TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    payload TEXT NOT NULL,
    UNIQUE (workflow_id, sequence)
);
CREATE TABLE IF NOT EXISTS command_log (
    command_id TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    workflow_id TEXT,
    base_revision BIGINT,
    new_revision BIGINT,
    event_id TEXT
);
";

macro_rules! p {
    ($($value:expr),* $(,)?) => {
        &[$(&$value as &(dyn ToSql + Sync)),*]
    };
}

/// Ordered, checksummed, forward-only migrations. Never edit an applied entry;
/// add a new one instead.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_initial", INITIAL_DDL),
    (
        "0002_event_attribution",
        "ALTER TABLE workflow_event ADD COLUMN IF NOT EXISTS trace_id TEXT;
         ALTER TABLE workflow_event ADD COLUMN IF NOT EXISTS proposal_ref TEXT;",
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
            final_revision BIGINT NOT NULL
        );",
    ),
    (
        // No foreign key: the approval outlives the workflow it authorized.
        "0005_approval",
        "CREATE TABLE IF NOT EXISTS approval (
            approval_id TEXT PRIMARY KEY,
            principal_id TEXT NOT NULL,
            request_id TEXT NOT NULL,
            workflow_id TEXT,
            action_id TEXT NOT NULL,
            action_fingerprint TEXT NOT NULL,
            capability_id TEXT NOT NULL,
            target TEXT NOT NULL,
            parameters_summary TEXT NOT NULL,
            outbound_data_classes TEXT NOT NULL,
            destination TEXT,
            impact_level TEXT NOT NULL,
            consequences TEXT NOT NULL,
            reversibility TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            status TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS approval_open
            ON approval(workflow_id, action_id, status);
        ALTER TABLE command_log ADD COLUMN IF NOT EXISTS approval_id TEXT;",
    ),
];

fn checksum(sql: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(sql.as_bytes()))
}

fn migrate(client: &mut Client) -> Result<(), KernelError> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_meta (
                version BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                checksum TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );",
        )
        .map_err(storage)?;

    let applied: Vec<(i64, String, String)> = client
        .query(
            "SELECT version, name, checksum FROM schema_meta ORDER BY version",
            &[],
        )
        .map_err(storage)?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();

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
        let mut tx = client.transaction().map_err(storage)?;
        tx.batch_execute(sql).map_err(storage)?;
        tx.execute(
            "INSERT INTO schema_meta (version, name, checksum, applied_at) \
             VALUES ($1, $2, $3, $4)",
            p![index as i64 + 1, name, checksum(sql), now_rfc3339()],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
    }
    Ok(())
}

fn storage(error: postgres::Error) -> KernelError {
    KernelError::StorageUnavailable(error.to_string())
}

/// The adapter speaks no TLS, so a remote database would carry the owner's data
/// in the clear. Refuse such a target before any connection is attempted: the
/// only safe targets are the loopback interface and a local Unix socket.
fn refuse_unprotected_remote_host(connection_string: &str) -> Result<(), KernelError> {
    let config: postgres::Config = connection_string.parse().map_err(|error| {
        KernelError::Forbidden(format!("unreadable PostgreSQL connection string: {error}"))
    })?;
    for host in config.get_hosts() {
        match host {
            postgres::config::Host::Unix(_) => {}
            postgres::config::Host::Tcp(name)
                if name == "localhost" || name == "127.0.0.1" || name == "::1" => {}
            postgres::config::Host::Tcp(name) => {
                return Err(KernelError::Forbidden(format!(
                    "the PostgreSQL adapter has no TLS and refuses the non-loopback host {name:?}; \
                     use a local database, or add transport security before reaching it remotely"
                )));
            }
        }
    }
    Ok(())
}

fn internal(message: impl Into<String>) -> KernelError {
    KernelError::Internal(message.into())
}

fn status_wire(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Draft => "draft",
        ProjectStatus::Active => "active",
        ProjectStatus::Waiting => "waiting",
        ProjectStatus::Blocked => "blocked",
        ProjectStatus::Completed => "completed",
        ProjectStatus::Cancelled => "cancelled",
        ProjectStatus::Archived => "archived",
    }
}

fn status_parse(value: &str) -> Result<ProjectStatus, KernelError> {
    match value {
        "draft" => Ok(ProjectStatus::Draft),
        "active" => Ok(ProjectStatus::Active),
        "waiting" => Ok(ProjectStatus::Waiting),
        "blocked" => Ok(ProjectStatus::Blocked),
        "completed" => Ok(ProjectStatus::Completed),
        "cancelled" => Ok(ProjectStatus::Cancelled),
        "archived" => Ok(ProjectStatus::Archived),
        other => Err(internal(format!(
            "unknown project status in store: {other}"
        ))),
    }
}

fn class_wire(class: DataClass) -> &'static str {
    match class {
        DataClass::D0 => "D0",
        DataClass::D1 => "D1",
        DataClass::D2 => "D2",
        DataClass::D3 => "D3",
        DataClass::Unknown => "unknown",
    }
}

fn class_parse(value: &str) -> Result<DataClass, KernelError> {
    match value {
        "D0" => Ok(DataClass::D0),
        "D1" => Ok(DataClass::D1),
        "D2" => Ok(DataClass::D2),
        "D3" => Ok(DataClass::D3),
        "unknown" => Ok(DataClass::Unknown),
        other => Err(internal(format!("unknown data class in store: {other}"))),
    }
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

fn task_status_parse(value: &str) -> Result<TaskStatus, KernelError> {
    match value {
        "proposed" => Ok(TaskStatus::Proposed),
        "ready" => Ok(TaskStatus::Ready),
        "in_progress" => Ok(TaskStatus::InProgress),
        "waiting" => Ok(TaskStatus::Waiting),
        "completed" => Ok(TaskStatus::Completed),
        "cancelled" => Ok(TaskStatus::Cancelled),
        other => Err(internal(format!("unknown task status in store: {other}"))),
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

fn task_priority_parse(value: &str) -> Result<TaskPriority, KernelError> {
    match value {
        "low" => Ok(TaskPriority::Low),
        "normal" => Ok(TaskPriority::Normal),
        "high" => Ok(TaskPriority::High),
        "urgent" => Ok(TaskPriority::Urgent),
        other => Err(internal(format!("unknown task priority in store: {other}"))),
    }
}

fn task_from_row(row: &Row) -> Result<Task, KernelError> {
    Ok(Task {
        task_id: row.get(0),
        title: row.get(1),
        description: row.get(2),
        status: task_status_parse(&row.get::<_, String>(3))?,
        priority: task_priority_parse(&row.get::<_, String>(4))?,
        dependency_ids: serde_json::from_str(&row.get::<_, String>(5))
            .map_err(|error| internal(format!("task dependencies parse: {error}")))?,
        due_at: row.get(6),
        source_refs: serde_json::from_str(&row.get::<_, String>(7))
            .map_err(|error| internal(format!("task sources parse: {error}")))?,
        revision: row.get(8),
        created_at: row.get(9),
        updated_at: row.get(10),
    })
}

fn approval_from_row(row: &Row) -> Result<Approval, KernelError> {
    let status: String = row.get("status");
    let impact_level: String = row.get("impact_level");
    Ok(Approval {
        approval_id: row.get("approval_id"),
        principal_id: row.get("principal_id"),
        request_id: row.get("request_id"),
        workflow_id: row.get("workflow_id"),
        action_id: row.get("action_id"),
        action_fingerprint: row.get("action_fingerprint"),
        capability_id: row.get("capability_id"),
        target: serde_json::from_str(&row.get::<_, String>("target"))
            .map_err(|error| internal(format!("approval target parse: {error}")))?,
        parameters_summary: row.get("parameters_summary"),
        outbound_data_classes: serde_json::from_str(&row.get::<_, String>("outbound_data_classes"))
            .map_err(|error| internal(format!("approval classes parse: {error}")))?,
        destination: row.get("destination"),
        impact_level: ImpactLevel::from_wire(&impact_level)
            .ok_or_else(|| internal(format!("unknown approval impact level: {impact_level}")))?,
        consequences: serde_json::from_str(&row.get::<_, String>("consequences"))
            .map_err(|error| internal(format!("approval consequences parse: {error}")))?,
        reversibility: row.get("reversibility"),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        status: ApprovalStatus::from_wire(&status)
            .ok_or_else(|| internal(format!("unknown approval status: {status}")))?,
    })
}

fn load_tasks<C: GenericClient>(
    client: &mut C,
    workflow_id: &str,
) -> Result<Vec<Task>, KernelError> {
    client
        .query(
            "SELECT task_id, title, description, status, priority, dependency_ids, due_at, \
                    source_refs, revision, created_at, updated_at \
             FROM task WHERE workflow_id = $1 ORDER BY task_id",
            p![workflow_id],
        )
        .map_err(storage)?
        .iter()
        .map(task_from_row)
        .collect()
}

fn load_decisions<C: GenericClient>(
    client: &mut C,
    workflow_id: &str,
) -> Result<Vec<Decision>, KernelError> {
    client
        .query(
            "SELECT decision_id, content, author_type, author_ref, created_at, source_refs \
             FROM decision WHERE workflow_id = $1 ORDER BY created_at, decision_id",
            p![workflow_id],
        )
        .map_err(storage)?
        .iter()
        .map(|row| {
            Ok(Decision {
                decision_id: row.get(0),
                content: row.get(1),
                author_type: row.get(2),
                author_ref: row.get(3),
                created_at: row.get(4),
                source_refs: serde_json::from_str(&row.get::<_, String>(5))
                    .map_err(|error| internal(format!("decision sources parse: {error}")))?,
            })
        })
        .collect()
}

fn acquire_command_lock(tx: &mut Transaction<'_>, command_id: &str) -> Result<(), KernelError> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        p![command_id],
    )
    .map_err(storage)?;
    Ok(())
}

fn existing_mutation(
    client: &mut impl GenericClient,
    command_id: &str,
    fingerprint: &str,
) -> Result<Option<MutationOutcome>, KernelError> {
    let row = client
        .query_opt(
            "SELECT fingerprint, workflow_id, new_revision, event_id \
             FROM command_log WHERE command_id = $1",
            p![command_id],
        )
        .map_err(storage)?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<_, String>(0) != fingerprint {
        return Err(KernelError::IdempotencyConflict);
    }
    Ok(Some(MutationOutcome::Replayed {
        workflow_id: row.get::<_, Option<String>>(1).unwrap_or_default(),
        new_revision: row.get::<_, Option<i64>>(2).unwrap_or_default(),
        event_id: row.get::<_, Option<String>>(3).unwrap_or_default(),
    }))
}

struct NewEvent<'a> {
    event_id: &'a str,
    workflow_id: &'a str,
    event_type: &'a str,
    actor_type: ActorType,
    actor_ref: &'a Option<String>,
    command_id: &'a str,
    occurred_at: &'a str,
    payload: &'a str,
    trace_id: &'a str,
    proposal_ref: &'a Option<String>,
}

fn insert_event(tx: &mut Transaction<'_>, event: NewEvent<'_>) -> Result<(), KernelError> {
    let sequence: i64 = tx
        .query_one(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM workflow_event WHERE workflow_id = $1",
            p![event.workflow_id],
        )
        .map_err(storage)?
        .get(0);
    tx.execute(
        "INSERT INTO workflow_event \
         (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, command_id, \
          occurred_at, payload, trace_id, proposal_ref) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        p![
            event.event_id,
            event.workflow_id,
            sequence,
            event.event_type,
            event.actor_type.as_str(),
            event.actor_ref,
            event.command_id,
            event.occurred_at,
            event.payload,
            event.trace_id,
            event.proposal_ref
        ],
    )
    .map_err(storage)?;
    Ok(())
}

fn insert_command_log(
    tx: &mut Transaction<'_>,
    command_id: &str,
    fingerprint: &str,
    workflow_id: &str,
    base_revision: Option<i64>,
    new_revision: i64,
    event_id: &str,
) -> Result<(), KernelError> {
    tx.execute(
        "INSERT INTO command_log \
         (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
         VALUES ($1, $2, $3, $4, $5, $6)",
        p![
            command_id,
            fingerprint,
            workflow_id,
            base_revision,
            new_revision,
            event_id
        ],
    )
    .map_err(storage)?;
    Ok(())
}

/// PostgreSQL-backed implementation of the kernel persistence contract.
pub struct PostgresStore {
    // ponytail: one connection; use a pool if concurrent throughput matters.
    client: Mutex<Client>,
}

impl PostgresStore {
    /// Connect to PostgreSQL and create the adapter's schema if it is absent.
    ///
    /// The connection string follows libpq/PostgreSQL conventions. PostgreSQL
    /// extensions are deployment-managed and are not installed automatically.
    pub fn connect(connection_string: &str) -> Result<Self, KernelError> {
        refuse_unprotected_remote_host(connection_string)?;
        let mut client = Client::connect(connection_string, NoTls).map_err(storage)?;
        migrate(&mut client)?;
        Ok(Self {
            client: Mutex::new(client),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Client>, KernelError> {
        self.client
            .lock()
            .map_err(|_| internal("store mutex poisoned"))
    }

    /// Number of workflow rows, for diagnostics.
    pub fn count_workflows(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_one("SELECT COUNT(*) FROM workflow", &[])
            .map(|row| row.get(0))
            .map_err(storage)
    }

    /// Number of retained workflow events, for diagnostics.
    pub fn count_events(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_one("SELECT COUNT(*) FROM workflow_event", &[])
            .map(|row| row.get(0))
            .map_err(storage)
    }

    /// Number of tasks, for diagnostics.
    pub fn count_tasks(&self) -> Result<i64, KernelError> {
        self.lock()?
            .query_one("SELECT COUNT(*) FROM task", &[])
            .map(|row| row.get(0))
            .map_err(storage)
    }
}

impl Store for PostgresStore {
    fn create_project(&self, req: CreateRequest) -> Result<MutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = existing_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }
        let criteria = serde_json::to_string(&req.completion_criteria)
            .map_err(|error| internal(format!("criteria serialize: {error}")))?;
        tx.execute(
            "INSERT INTO workflow \
             (workflow_id, owner_id, title, objective, completion_criteria, status, \
              maximum_data_class, revision, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, 'draft', $6, 1, $7, $7)",
            p![
                req.workflow_id,
                req.principal_id,
                req.title,
                req.objective,
                criteria,
                class_wire(req.maximum_data_class),
                req.now
            ],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO workflow_event \
             (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, command_id, \
              occurred_at, payload, trace_id, proposal_ref) \
             VALUES ($1, $2, 1, 'project.created', $3, $4, $5, $6, $7, $8, $9)",
            p![
                req.event_id,
                req.workflow_id,
                req.actor_type.as_str(),
                req.actor_ref,
                req.command_id,
                req.now,
                serde_json::json!({"status": "draft", "revision": 1}).to_string(),
                req.attribution.trace_id,
                req.attribution.proposal_ref
            ],
        )
        .map_err(storage)?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            None,
            1,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision: 1,
            event_id: req.event_id,
        })
    }

    fn update_project(&self, req: UpdateRequest) -> Result<MutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = existing_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }
        let row = tx
            .query_opt(
                "SELECT revision, title, objective, completion_criteria FROM workflow \
                 WHERE workflow_id = $1 AND owner_id = $2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        let revision: i64 = row.get(0);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        let title: String = req.changes.title.clone().unwrap_or_else(|| row.get(1));
        let objective: String = req.changes.objective.clone().unwrap_or_else(|| row.get(2));
        let criteria = match &req.changes.completion_criteria {
            Some(value) => serde_json::to_string(value)
                .map_err(|error| internal(format!("criteria serialize: {error}")))?,
            None => row.get(3),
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
                "UPDATE workflow SET title=$1, objective=$2, completion_criteria=$3, \
                 revision=revision+1, updated_at=$4 \
                 WHERE workflow_id=$5 AND owner_id=$6 AND revision=$7",
                p![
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
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: &req.workflow_id,
                event_type: "project.updated",
                actor_type: req.actor_type,
                actor_ref: &req.actor_ref,
                command_id: &req.command_id,
                occurred_at: &req.now,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
                payload: &serde_json::json!({
                    "revision": new_revision,
                    "changed_fields": changed_fields
                })
                .to_string(),
            },
        )?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            Some(req.expected_revision),
            new_revision,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn record_decision(&self, req: RecordDecisionRequest) -> Result<MutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = existing_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }

        let revision: i64 = tx
            .query_one(
                "SELECT revision FROM workflow \
                 WHERE workflow_id = $1 AND owner_id = $2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?
            .get(0);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        for source_ref in &req.source_refs {
            let exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM workflow_event \
                     WHERE workflow_id=$1 AND event_id=$2) \
                     OR EXISTS(SELECT 1 FROM task \
                     WHERE workflow_id=$1 AND task_id=$2)",
                    p![req.workflow_id, source_ref],
                )
                .map_err(storage)?
                .get(0);
            if !exists {
                return Err(KernelError::DependencyUnavailable(format!(
                    "source {source_ref} is not retained in this workflow"
                )));
            }
        }

        let changed = tx
            .execute(
                "UPDATE workflow SET revision=revision+1, updated_at=$1 \
                 WHERE workflow_id=$2 AND owner_id=$3 AND revision=$4",
                p![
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
            .map_err(|error| internal(format!("decision sources serialize: {error}")))?;
        tx.execute(
            "INSERT INTO decision \
             (decision_id, workflow_id, content, author_type, author_ref, created_at, source_refs) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            p![
                req.decision_id,
                req.workflow_id,
                req.content,
                req.actor_type.as_str(),
                req.actor_ref,
                req.now,
                source_refs
            ],
        )
        .map_err(storage)?;

        let decision = Decision {
            decision_id: req.decision_id.clone(),
            content: req.content.clone(),
            author_type: req.actor_type.as_str().to_string(),
            author_ref: req.actor_ref.clone(),
            created_at: req.now.clone(),
            source_refs: req.source_refs.clone(),
        };
        let payload = serde_json::json!({
            "decision": decision,
            "revision": new_revision,
        })
        .to_string();
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: &req.workflow_id,
                event_type: "decision.recorded",
                actor_type: req.actor_type,
                actor_ref: &req.actor_ref,
                command_id: &req.command_id,
                occurred_at: &req.now,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
                payload: &payload,
            },
        )?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            Some(req.expected_revision),
            new_revision,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn issue_approval(&self, req: IssueApprovalRequest) -> Result<ApprovalOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;

        if let Some(row) = tx
            .query_opt(
                "SELECT fingerprint, approval_id, event_id \
                 FROM command_log WHERE command_id=$1",
                p![req.command_id],
            )
            .map_err(storage)?
        {
            let fingerprint: String = row.get(0);
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            let approval_id: Option<String> = row.get(1);
            let event_id: Option<String> = row.get(2);
            let approval_id = approval_id
                .ok_or_else(|| internal("approval command logged without an approval_id"))?;
            let stored = tx
                .query_opt(
                    "SELECT * FROM approval WHERE approval_id=$1",
                    p![approval_id],
                )
                .map_err(storage)?
                .ok_or_else(|| internal("approval row missing for a replayed command"))?;
            let approval = approval_from_row(&stored)?;
            tx.commit().map_err(storage)?;
            return Ok(ApprovalOutcome {
                approval,
                event_id: event_id.unwrap_or_default(),
                replayed: true,
            });
        }

        let row = tx
            .query_opt(
                "SELECT revision FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2 FOR UPDATE",
                p![
                    req.approval.workflow_id.as_deref(),
                    req.approval.principal_id
                ],
            )
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        let revision: i64 = row.get(0);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        let target = serde_json::to_string(&req.approval.target)
            .map_err(|error| internal(format!("approval target serialize: {error}")))?;
        let classes = serde_json::to_string(&req.approval.outbound_data_classes)
            .map_err(|error| internal(format!("approval classes serialize: {error}")))?;
        let consequences = serde_json::to_string(&req.approval.consequences)
            .map_err(|error| internal(format!("approval consequences serialize: {error}")))?;
        tx.execute(
            "INSERT INTO approval \
             (approval_id, principal_id, request_id, workflow_id, action_id, \
              action_fingerprint, capability_id, target, parameters_summary, \
              outbound_data_classes, destination, impact_level, consequences, \
              reversibility, created_at, expires_at, status) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
            p![
                req.approval.approval_id,
                req.approval.principal_id,
                req.approval.request_id,
                req.approval.workflow_id.as_deref(),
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
                req.approval.status.as_str()
            ],
        )
        .map_err(storage)?;

        let payload = serde_json::json!({
            "approval": req.approval,
            "revision": revision,
        })
        .to_string();
        let no_actor: Option<String> = None;
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: req.approval.workflow_id.as_deref().unwrap_or_default(),
                event_type: "approval.issued",
                actor_type: ActorType::Owner,
                actor_ref: &no_actor,
                command_id: &req.command_id,
                occurred_at: &req.approval.created_at,
                payload: &payload,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
            },
        )?;

        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, \
              event_id, approval_id) \
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
            p![
                req.command_id,
                req.fingerprint,
                req.approval.workflow_id.as_deref(),
                revision,
                revision,
                req.event_id,
                req.approval.approval_id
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
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;

        if let Some(row) = tx
            .query_opt(
                "SELECT fingerprint, workflow_id, new_revision \
                 FROM command_log WHERE command_id=$1",
                p![req.command_id],
            )
            .map_err(storage)?
        {
            let fingerprint: String = row.get(0);
            if fingerprint != req.fingerprint {
                return Err(KernelError::IdempotencyConflict);
            }
            let workflow_id: Option<String> = row.get(1);
            let revision: Option<i64> = row.get(2);
            let tombstone = tx
                .query_opt(
                    "SELECT deleted_at FROM deletion_tombstone WHERE workflow_id=$1",
                    p![workflow_id.as_deref()],
                )
                .map_err(storage)?;
            let Some(tombstone) = tombstone else {
                return Err(internal(
                    "deletion receipt missing for a replayed deletion command",
                ));
            };
            tx.commit().map_err(storage)?;
            return Ok(DeletionOutcome {
                workflow_id: workflow_id.unwrap_or_default(),
                deleted_at: tombstone.get(0),
                final_revision: revision.unwrap_or_default(),
                replayed: true,
            });
        }

        let row = tx
            .query_opt(
                "SELECT revision FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?;
        let Some(row) = row else {
            return Err(KernelError::NotFound);
        };
        let revision: i64 = row.get(0);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }

        // Consume the approval in the same transaction as the purge.
        let consumed = tx
            .execute(
                "UPDATE approval SET status='consumed' \
                 WHERE approval_id=$1 AND principal_id=$2 AND action_id=$3 \
                   AND workflow_id=$4 AND action_fingerprint=$5 \
                   AND status='pending' \
                   AND expires_at::timestamptz > $6::timestamptz",
                p![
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

        tx.execute("DELETE FROM task WHERE workflow_id=$1", p![req.workflow_id])
            .map_err(storage)?;
        tx.execute(
            "DELETE FROM decision WHERE workflow_id=$1",
            p![req.workflow_id],
        )
        .map_err(storage)?;
        tx.execute(
            "DELETE FROM workflow_event WHERE workflow_id=$1",
            p![req.workflow_id],
        )
        .map_err(storage)?;
        tx.execute(
            "DELETE FROM command_log WHERE workflow_id=$1 AND command_id<>$2",
            p![req.workflow_id, req.command_id],
        )
        .map_err(storage)?;
        let changed = tx
            .execute(
                "DELETE FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2 AND revision=$3",
                p![req.workflow_id, req.principal_id, req.expected_revision],
            )
            .map_err(storage)?;
        if changed != 1 {
            return Err(KernelError::RevisionConflict);
        }

        tx.execute(
            "INSERT INTO deletion_tombstone \
             (workflow_id, command_id, deleted_at, final_revision) \
             VALUES ($1, $2, $3, $4)",
            p![req.workflow_id, req.command_id, req.now, revision],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO command_log \
             (command_id, fingerprint, workflow_id, base_revision, new_revision, event_id) \
             VALUES ($1, $2, $3, $4, $5, NULL)",
            p![
                req.command_id,
                req.fingerprint,
                req.workflow_id,
                req.expected_revision,
                revision
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;

        Ok(DeletionOutcome {
            workflow_id: req.workflow_id,
            deleted_at: req.now,
            final_revision: revision,
            replayed: false,
        })
    }

    fn transition_project(&self, req: TransitionRequest) -> Result<MutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = existing_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }
        let row = tx
            .query_opt(
                "SELECT status, revision, completion_criteria FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?;
        let current_status = status_parse(&row.get::<_, String>(0))?;
        let revision: i64 = row.get(1);
        let criteria_json: String = row.get(2);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        current_status.require_transition_to(req.target_status)?;
        if !req.allowed_from.contains(&current_status) {
            return Err(KernelError::Forbidden(format!(
                "{} is not allowed from project status {}",
                req.operation,
                status_wire(current_status)
            )));
        }
        if (req.target_status == ProjectStatus::Completed) != req.completion.is_some() {
            return Err(KernelError::DependencyUnavailable(
                "project completion requires criterion evidence".into(),
            ));
        }
        if let Some(completion) = &req.completion {
            let criteria: Vec<String> = serde_json::from_str(&criteria_json)
                .map_err(|error| internal(format!("criteria parse: {error}")))?;
            completion.validate_criteria(&criteria)?;
            for evidence in &completion.completion_evidence {
                for source_ref in &evidence.source_refs {
                    let exists: bool = tx
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM workflow_event \
                             WHERE workflow_id=$1 AND event_id=$2) \
                             OR EXISTS(SELECT 1 FROM task \
                             WHERE workflow_id=$1 AND task_id=$2)",
                            p![req.workflow_id, source_ref],
                        )
                        .map_err(storage)?
                        .get(0);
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
                "UPDATE workflow SET status=$1, revision=revision+1, updated_at=$2 \
                 WHERE workflow_id=$3 AND owner_id=$4 AND revision=$5 AND status=$6",
                p![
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
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: &req.workflow_id,
                event_type: &req.event_type,
                actor_type: req.actor_type,
                actor_ref: &req.actor_ref,
                command_id: &req.command_id,
                occurred_at: &req.now,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
                payload: &serde_json::json!({
                    "from": status_wire(current_status),
                    "to": status_wire(req.target_status),
                    "reason": req.reason,
                    "completion": req.completion,
                    "revision": new_revision
                })
                .to_string(),
            },
        )?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            Some(req.expected_revision),
            new_revision,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(MutationOutcome::Applied {
            workflow_id: req.workflow_id,
            new_revision,
            event_id: req.event_id,
        })
    }

    fn add_task(&self, req: TaskAddRequest) -> Result<TaskMutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = replay_task_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }
        let revision = tx
            .query_opt(
                "SELECT revision FROM workflow WHERE workflow_id=$1 AND owner_id=$2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?
            .get::<_, i64>(0);
        if revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        let tasks = load_tasks(&mut tx, &req.workflow_id)?;
        validate_task_dependencies(&tasks, &req.task_id, &req.input.dependency_ids)?;
        for source_ref in &req.source_refs {
            let exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow_id=$1 AND event_id=$2)",
                    p![req.workflow_id, source_ref],
                )
                .map_err(storage)?
                .get(0);
            if !exists {
                return Err(KernelError::DependencyUnavailable(format!(
                    "source {source_ref} is not retained in this workflow"
                )));
            }
        }
        let changed = tx
            .execute(
                "UPDATE workflow SET revision=revision+1, updated_at=$1 \
                 WHERE workflow_id=$2 AND owner_id=$3 AND revision=$4",
                p![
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
            .map_err(|error| internal(format!("task dependencies serialize: {error}")))?;
        let sources = serde_json::to_string(&task.source_refs)
            .map_err(|error| internal(format!("task sources serialize: {error}")))?;
        tx.execute(
            "INSERT INTO task \
             (task_id, workflow_id, title, description, status, priority, dependency_ids, \
              due_at, source_refs, revision, created_at, updated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,1,$10,$10)",
            p![
                task.task_id,
                req.workflow_id,
                task.title,
                task.description,
                task_status_wire(task.status),
                task_priority_wire(task.priority),
                dependencies,
                task.due_at,
                sources,
                req.now
            ],
        )
        .map_err(storage)?;
        let workflow_revision = revision + 1;
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: &req.workflow_id,
                event_type: "task.proposed",
                actor_type: req.actor_type,
                actor_ref: &req.actor_ref,
                command_id: &req.command_id,
                occurred_at: &req.now,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
                payload: &serde_json::json!({
                    "task": task,
                    "workflow_revision": workflow_revision
                })
                .to_string(),
            },
        )?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            Some(req.expected_revision),
            workflow_revision,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(TaskMutationOutcome {
            task,
            workflow_revision,
            event_id: req.event_id,
            replayed: false,
        })
    }

    fn mutate_task(&self, req: TaskMutationRequest) -> Result<TaskMutationOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;
        if let Some(outcome) = replay_task_mutation(&mut tx, &req.command_id, &req.fingerprint)? {
            return Ok(outcome);
        }
        let workflow_revision = tx
            .query_opt(
                "SELECT revision FROM workflow WHERE workflow_id=$1 AND owner_id=$2 FOR UPDATE",
                p![req.workflow_id, req.principal_id],
            )
            .map_err(storage)?
            .ok_or(KernelError::NotFound)?
            .get::<_, i64>(0);
        if workflow_revision != req.expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        let tasks = load_tasks(&mut tx, &req.workflow_id)?;
        let mut task = tasks
            .iter()
            .find(|task| task.task_id == req.task_id)
            .cloned()
            .ok_or(KernelError::NotFound)?;
        let (event_type, details) = match req.mutation {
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
                if let Some(value) = changes.title {
                    task.title = value;
                }
                if let Some(value) = changes.description {
                    task.description = Some(value);
                }
                if let Some(value) = changes.priority {
                    task.priority = value;
                }
                if let Some(value) = changes.dependency_ids {
                    task.dependency_ids = value;
                }
                if let Some(value) = changes.due_at {
                    task.due_at = Some(value);
                }
                (
                    "task.updated".to_string(),
                    serde_json::json!({"changed_fields": changed_fields}),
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
                        task_status_wire(task.status)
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
                        "completion_note": completion_note
                    }),
                )
            }
        };
        task.revision += 1;
        task.updated_at = req.now.clone();
        let next_workflow_revision = workflow_revision + 1;
        let dependencies = serde_json::to_string(&task.dependency_ids)
            .map_err(|error| internal(format!("task dependencies serialize: {error}")))?;
        let sources = serde_json::to_string(&task.source_refs)
            .map_err(|error| internal(format!("task sources serialize: {error}")))?;
        if tx
            .execute(
                "UPDATE workflow SET revision=revision+1, updated_at=$1 \
             WHERE workflow_id=$2 AND owner_id=$3 AND revision=$4",
                p![
                    req.now,
                    req.workflow_id,
                    req.principal_id,
                    req.expected_revision
                ],
            )
            .map_err(storage)?
            != 1
        {
            return Err(KernelError::RevisionConflict);
        }
        if tx
            .execute(
                "UPDATE task SET title=$1, description=$2, status=$3, priority=$4, \
             dependency_ids=$5, due_at=$6, source_refs=$7, revision=$8, updated_at=$9 \
             WHERE workflow_id=$10 AND task_id=$11 AND revision=$12",
                p![
                    task.title,
                    task.description,
                    task_status_wire(task.status),
                    task_priority_wire(task.priority),
                    dependencies,
                    task.due_at,
                    sources,
                    task.revision,
                    req.now,
                    req.workflow_id,
                    req.task_id,
                    task.revision - 1
                ],
            )
            .map_err(storage)?
            != 1
        {
            return Err(KernelError::RevisionConflict);
        }
        insert_event(
            &mut tx,
            NewEvent {
                event_id: &req.event_id,
                workflow_id: &req.workflow_id,
                event_type: &event_type,
                actor_type: req.actor_type,
                actor_ref: &req.actor_ref,
                command_id: &req.command_id,
                occurred_at: &req.now,
                trace_id: &req.attribution.trace_id,
                proposal_ref: &req.attribution.proposal_ref,
                payload: &serde_json::json!({
                    "task": task,
                    "workflow_revision": next_workflow_revision,
                    "details": details
                })
                .to_string(),
            },
        )?;
        insert_command_log(
            &mut tx,
            &req.command_id,
            &req.fingerprint,
            &req.workflow_id,
            Some(req.expected_revision),
            next_workflow_revision,
            &req.event_id,
        )?;
        tx.commit().map_err(storage)?;
        Ok(TaskMutationOutcome {
            task,
            workflow_revision: next_workflow_revision,
            event_id: req.event_id,
            replayed: false,
        })
    }

    fn import_archive(&self, req: ImportRequest) -> Result<ImportOutcome, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        acquire_command_lock(&mut tx, &req.command_id)?;

        let existing = tx
            .query_opt(
                "SELECT fingerprint FROM command_log WHERE command_id = $1",
                p![req.command_id],
            )
            .map_err(storage)?;
        if let Some(row) = existing {
            if row.get::<_, String>(0) != req.fingerprint {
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

        let held: Vec<String> = tx
            .query("SELECT workflow_id FROM workflow", &[])
            .map_err(storage)?
            .iter()
            .map(|row| row.get(0))
            .collect();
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
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                p![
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
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                    p![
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
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    p![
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
            tx.execute(
                "INSERT INTO workflow_event \
                 (event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
                  command_id, occurred_at, payload, trace_id, proposal_ref) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, NULL)",
                p![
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

        tx.execute(
            "INSERT INTO command_log (command_id, fingerprint) VALUES ($1, $2)",
            p![req.command_id, req.fingerprint],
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
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .map_err(storage)?;
        let Some(row) = tx
            .query_opt(
                "SELECT workflow_id, owner_id, title, objective, completion_criteria, status, \
                 maximum_data_class, revision, created_at, updated_at FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2",
                p![workflow_id, owner_id],
            )
            .map_err(storage)?
        else {
            return Ok(None);
        };
        let workflow = workflow_from_row(row, &mut tx)?;
        tx.commit().map_err(storage)?;
        Ok(Some(workflow))
    }

    fn list_events(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Vec<WorkflowEvent>>, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        let owned: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM workflow \
                 WHERE workflow_id=$1 AND owner_id=$2)",
                p![workflow_id, owner_id],
            )
            .map_err(storage)?
            .get(0);
        if !owned {
            return Ok(None);
        }
        let events = load_events(&mut tx, workflow_id)?;
        tx.commit().map_err(storage)?;
        Ok(Some(events))
    }

    fn snapshot(&self, owner_id: &str) -> Result<Vec<WorkflowSnapshot>, KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .map_err(storage)?;
        let ids: Vec<String> = tx
            .query(
                "SELECT workflow_id FROM workflow WHERE owner_id=$1 ORDER BY workflow_id",
                p![owner_id],
            )
            .map_err(storage)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let mut snapshots = Vec::with_capacity(ids.len());
        for id in ids {
            let row = tx
                .query_one(
                    "SELECT workflow_id, owner_id, title, objective, completion_criteria, \
                     status, maximum_data_class, revision, created_at, updated_at FROM workflow \
                     WHERE workflow_id=$1 AND owner_id=$2",
                    p![id, owner_id],
                )
                .map_err(storage)?;
            let workflow = workflow_from_row(row, &mut tx)?;
            let events = load_events(&mut tx, &id)?;
            snapshots.push(WorkflowSnapshot { workflow, events });
        }
        tx.commit().map_err(storage)?;
        Ok(snapshots)
    }

    fn list_workflows(
        &self,
        req: ListRequest,
    ) -> Result<(Vec<Workflow>, Option<String>), KernelError> {
        let mut client = self.lock()?;
        let mut tx = client.transaction().map_err(storage)?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .map_err(storage)?;
        let status = req.status.map(status_wire);
        let rows = tx
            .query(
                "SELECT workflow_id, owner_id, title, objective, completion_criteria, status, \
                 maximum_data_class, revision, created_at, updated_at FROM workflow \
                 WHERE owner_id=$1 AND ($2::TEXT IS NULL OR status=$2) \
                   AND ($3::TEXT IS NULL OR \
                        strpos(translate(title,'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'), \
                               translate($3,'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'))>0 \
                        OR strpos(translate(objective,'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'), \
                                 translate($3,'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'))>0) \
                   AND ($4::TEXT IS NULL OR workflow_id>$4) \
                 ORDER BY workflow_id LIMIT $5",
                p![req.principal_id, status, req.text_query, req.cursor, req.limit + 1],
            )
            .map_err(storage)?;
        let has_more = rows.len() as i64 > req.limit;
        let workflows = rows
            .into_iter()
            .take(req.limit as usize)
            .map(|row| workflow_from_row(row, &mut tx))
            .collect::<Result<Vec<_>, _>>()?;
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

fn replay_task_mutation(
    tx: &mut Transaction<'_>,
    command_id: &str,
    fingerprint: &str,
) -> Result<Option<TaskMutationOutcome>, KernelError> {
    let Some(row) = tx
        .query_opt(
            "SELECT fingerprint, workflow_id, new_revision, event_id FROM command_log \
             WHERE command_id=$1",
            p![command_id],
        )
        .map_err(storage)?
    else {
        return Ok(None);
    };
    if row.get::<_, String>(0) != fingerprint {
        return Err(KernelError::IdempotencyConflict);
    }
    let workflow_id = row
        .get::<_, Option<String>>(1)
        .ok_or_else(|| internal("task command has no workflow id"))?;
    let revision = row
        .get::<_, Option<i64>>(2)
        .ok_or_else(|| internal("task command has no resulting revision"))?;
    let event_id = row
        .get::<_, Option<String>>(3)
        .ok_or_else(|| internal("task command has no event id"))?;
    let payload: String = tx
        .query_opt(
            "SELECT payload FROM workflow_event WHERE event_id=$1 AND workflow_id=$2",
            p![event_id, workflow_id],
        )
        .map_err(storage)?
        .ok_or_else(|| internal("task event not found for replay"))?
        .get(0);
    let value: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|error| internal(format!("task event payload is invalid: {error}")))?;
    let task = serde_json::from_value(
        value
            .get("task")
            .cloned()
            .ok_or_else(|| internal("task event has no task snapshot"))?,
    )
    .map_err(|error| internal(format!("task event snapshot is invalid: {error}")))?;
    Ok(Some(TaskMutationOutcome {
        task,
        workflow_revision: revision,
        event_id,
        replayed: true,
    }))
}

fn load_events<C: GenericClient>(
    client: &mut C,
    workflow_id: &str,
) -> Result<Vec<WorkflowEvent>, KernelError> {
    client
        .query(
            "SELECT event_id, workflow_id, sequence, event_type, actor_type, actor_ref, \
                    command_id, occurred_at, payload \
             FROM workflow_event WHERE workflow_id=$1 ORDER BY sequence",
            p![workflow_id],
        )
        .map_err(storage)?
        .iter()
        .map(|row| {
            let actor_type: String = row.get(4);
            Ok(WorkflowEvent {
                event_id: row.get(0),
                workflow_id: row.get(1),
                sequence: row.get(2),
                event_type: row.get(3),
                actor_type: ActorType::from_wire(&actor_type).ok_or_else(|| {
                    internal(format!("unknown actor type in store: {actor_type}"))
                })?,
                actor_ref: row.get(5),
                command_id: row.get(6),
                occurred_at: row.get(7),
                payload: serde_json::from_str(&row.get::<_, String>(8))
                    .map_err(|error| internal(format!("event payload parse: {error}")))?,
            })
        })
        .collect()
}

fn workflow_from_row(row: Row, tx: &mut Transaction<'_>) -> Result<Workflow, KernelError> {
    let workflow_id: String = row.get(0);
    let criteria: Vec<String> = serde_json::from_str(&row.get::<_, String>(4))
        .map_err(|error| internal(format!("criteria parse: {error}")))?;
    let tasks = load_tasks(tx, &workflow_id)?;
    let decisions = load_decisions(tx, &workflow_id)?;
    Ok(Workflow {
        tasks,
        workflow_id,
        owner_id: row.get(1),
        title: row.get(2),
        objective: row.get(3),
        completion_criteria: criteria,
        status: status_parse(&row.get::<_, String>(5))?,
        maximum_data_class: class_parse(&row.get::<_, String>(6))?,
        revision: row.get(7),
        created_at: row.get(8),
        updated_at: row.get(9),
        decisions,
        source_refs: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use pad_domain::{KernelCommand, TaskStatus};
    use pad_kernel::ApplicationService;
    use serde_json::{Value, json};

    use super::PostgresStore;

    fn command(
        prefix: &str,
        operation: &str,
        workflow_id: Option<&str>,
        revision: Option<i64>,
        input: Value,
    ) -> KernelCommand {
        let id = format!("{prefix}-{}", std::process::id());
        serde_json::from_value(json!({
            "command_version": "1.0",
            "command_id": id,
            "request_id": format!("req-{id}"),
            "principal_id": "postgres-adapter-test-owner",
            "operation": operation,
            "workflow_id": workflow_id,
            "expected_revision": revision,
            "input": input,
            "source_refs": [],
            "trace_id": format!("trace-{id}")
        }))
        .expect("valid command")
    }

    #[test]
    #[ignore = "requires a disposable PostgreSQL database via PAD_TEST_POSTGRES_URL"]
    fn adapter_runs_the_workflow_and_task_lifecycle() {
        let url = std::env::var("PAD_TEST_POSTGRES_URL")
            .expect("set PAD_TEST_POSTGRES_URL to a disposable PostgreSQL database");
        let store = Arc::new(PostgresStore::connect(&url).expect("connect to PostgreSQL"));
        let service = ApplicationService::new(Arc::clone(&store));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();

        let create = command(
            &format!("pg-create-{nonce}"),
            "project.create",
            None,
            None,
            json!({
                "title": "PostgreSQL adapter integration",
                "objective": "Exercise the persistence contract.",
                "completion_criteria": ["Lifecycle is persisted"],
                "maximum_data_class": "D1"
            }),
        );
        let created = service.execute(&create).expect("create workflow");
        let workflow_id = created.workflow_id.expect("workflow id");
        let update = command(
            &format!("pg-update-{nonce}"),
            "project.update",
            Some(&workflow_id),
            Some(1),
            json!({"changes": {"title": "PostgreSQL adapter integration updated"}}),
        );
        service.execute(&update).expect("update workflow");
        let activate = command(
            &format!("pg-activate-{nonce}"),
            "project.activate",
            Some(&workflow_id),
            Some(2),
            json!({}),
        );
        service.execute(&activate).expect("activate workflow");
        let add = command(
            &format!("pg-add-{nonce}"),
            "task.add",
            Some(&workflow_id),
            Some(3),
            json!({
                "title": "Run adapter lifecycle",
                "priority": "normal",
                "dependency_ids": []
            }),
        );
        let added = service.execute(&add).expect("add task");
        assert_eq!(added.new_revision, Some(4));
        assert!(service.execute(&add).expect("replay task.add").replayed);
        let task_id = added.task.expect("task snapshot").task_id;
        let task_update = command(
            &format!("pg-task-update-{nonce}"),
            "task.update",
            Some(&workflow_id),
            Some(4),
            json!({"task_id": task_id, "changes": {"title": "Lifecycle verified"}}),
        );
        service.execute(&task_update).expect("update task");

        for (index, (operation, revision)) in [
            ("task.ready", 5),
            ("task.start", 6),
            ("task.wait", 7),
            ("task.start", 8),
            ("task.complete", 9),
        ]
        .into_iter()
        .enumerate()
        {
            let transition = command(
                &format!("pg-transition-{nonce}-{index}"),
                operation,
                Some(&workflow_id),
                Some(revision),
                json!({"task_id": task_id}),
            );
            service.execute(&transition).expect(operation);
        }
        let complete = command(
            &format!("pg-complete-{nonce}"),
            "project.complete",
            Some(&workflow_id),
            Some(10),
            json!({
                "completion_note": "All criteria verified.",
                "completion_evidence": [{
                    "criterion_index": 0,
                    "source_refs": [task_id]
                }]
            }),
        );
        service.execute(&complete).expect("complete workflow");

        let read = command(
            &format!("pg-get-{nonce}"),
            "project.get",
            Some(&workflow_id),
            None,
            json!({}),
        );
        let state = service
            .execute(&read)
            .expect("read workflow")
            .state
            .expect("workflow state");
        assert_eq!(state.revision, 11);
        assert_eq!(state.tasks[0].status, TaskStatus::Completed);
        assert_eq!(state.title, "PostgreSQL adapter integration updated");
        assert_eq!(state.status, pad_domain::ProjectStatus::Completed);

        let list = command(
            &format!("pg-list-{nonce}"),
            "project.list",
            None,
            None,
            json!({"limit": 10, "text_query": "POSTGRESQL"}),
        );
        let listed = service.execute(&list).expect("list workflows");
        assert_eq!(listed.workflows.expect("list result").len(), 1);
    }
}

#[cfg(test)]
mod host_guard_tests {
    use super::refuse_unprotected_remote_host;

    #[test]
    fn a_loopback_or_socket_target_is_accepted() {
        for target in [
            "host=localhost user=pad",
            "host=127.0.0.1 dbname=pad",
            "postgres://pad@localhost:5432/pad",
            "host=/var/run/postgresql dbname=pad",
            "dbname=pad",
        ] {
            refuse_unprotected_remote_host(target)
                .unwrap_or_else(|error| panic!("{target} should be accepted, got {error}"));
        }
    }

    #[test]
    fn a_remote_target_is_refused_before_any_connection() {
        for target in [
            "host=db.example.com dbname=pad",
            "host=10.0.0.5 dbname=pad",
            "postgres://pad@db.example.com/pad",
        ] {
            match refuse_unprotected_remote_host(target) {
                Err(pad_domain::KernelError::Forbidden(reason)) => {
                    assert!(reason.contains("no TLS"), "{reason}");
                }
                other => panic!("{target} should be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn one_remote_host_poisons_a_multi_host_target() {
        let target = "host=localhost,db.example.com dbname=pad";
        match refuse_unprotected_remote_host(target) {
            Err(pad_domain::KernelError::Forbidden(reason)) => {
                assert!(reason.contains("db.example.com"), "{reason}");
            }
            other => panic!("a mixed target should be refused, got {other:?}"),
        }
    }
}
