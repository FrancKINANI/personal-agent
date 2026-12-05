//! Application services: the kernel's command path.

use pad_domain::{
    ActorType, Approval, ApprovalIssueInput, ApprovalStatus, ArchiveCreateInput,
    ArchiveImportInput, ArchiveImportMode, COMMAND_VERSION, DELETION_ACTION, DataClass,
    DecisionRecordInput, ExportFormat, ImpactLevel, KernelCommand, KernelError, MutationOutcome,
    ProjectCompleteInput, ProjectCreateInput, ProjectDeleteInput, ProjectExportInput,
    ProjectListInput, ProjectStatus, ProjectTransitionInput, ProjectUpdateChanges,
    ProjectUpdateInput, Task, TaskActionInput, TaskAddInput, TaskStatus, TaskTransitionInput,
    TaskUpdateChanges, TaskUpdateInput, Workflow, approval_expires_at, approval_fingerprint,
    new_id, now_rfc3339,
};

use crate::archive::{ArchiveContents, ArchiveDocument, ArchiveImportReport};
use crate::export::render;
use crate::validation;
use crate::{ImportOutcome, ImportRequest, Store, TaskMutationOutcome};

/// Trace and proposal references recorded on the audit event.
#[derive(Debug, Clone)]
pub struct CommandAttribution {
    pub trace_id: String,
    pub proposal_ref: Option<String>,
}

fn attribution(cmd: &KernelCommand) -> CommandAttribution {
    CommandAttribution {
        trace_id: cmd.trace_id.clone(),
        proposal_ref: cmd.origin.as_ref().and_then(|o| o.proposal_ref.clone()),
    }
}

/// A non-owner origin must identify a concrete, versioned actor; an agent
/// proposal must also name the proposal it came from.
fn validate_origin(cmd: &KernelCommand) -> Result<(), KernelError> {
    let Some(origin) = &cmd.origin else {
        return Ok(());
    };
    if origin.actor_type == ActorType::Owner {
        return Ok(());
    }
    let identified = origin
        .actor_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
        && origin
            .actor_version
            .as_deref()
            .is_some_and(|version| !version.trim().is_empty());
    if !identified {
        return Err(KernelError::InvalidEnvelope(
            "a non-owner origin requires actor_id and actor_version".into(),
        ));
    }
    if origin.actor_type == ActorType::Agent && origin.proposal_ref.is_none() {
        return Err(KernelError::InvalidEnvelope(
            "an agent origin requires proposal_ref".into(),
        ));
    }
    Ok(())
}

/// A validated, authorized `project.create` request handed to the store.
#[derive(Debug, Clone)]
pub struct CreateRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub event_id: String,
    pub title: String,
    pub objective: String,
    pub completion_criteria: Vec<String>,
    pub maximum_data_class: DataClass,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

/// A validated, authorized `project.update` request handed to the store.
#[derive(Debug, Clone)]
pub struct UpdateRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub event_id: String,
    pub changes: ProjectUpdateChanges,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

/// A validated, authorized `project.delete` request handed to the store.
///
/// The kernel has already checked the owner origin and the confirmation token;
/// the store only performs the guarded purge and receipt write.
#[derive(Debug, Clone)]
pub struct DeleteRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub approval_id: String,
    pub approval_fingerprint: String,
    pub now: String,
}

/// A kernel-issued approval handed to the store for persistence.
#[derive(Debug, Clone)]
pub struct IssueApprovalRequest {
    pub command_id: String,
    pub fingerprint: String,
    pub event_id: String,
    pub approval: Approval,
    pub expected_revision: i64,
    pub attribution: CommandAttribution,
}

/// A validated, authorized project transition handed to the store.
#[derive(Debug, Clone)]
pub struct TransitionRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub event_id: String,
    pub operation: String,
    pub event_type: String,
    pub target_status: ProjectStatus,
    pub allowed_from: Vec<ProjectStatus>,
    pub reason: Option<String>,
    pub completion: Option<ProjectCompleteInput>,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

/// A validated, authorized `decision.record` request handed to the store.
#[derive(Debug, Clone)]
pub struct RecordDecisionRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub event_id: String,
    pub decision_id: String,
    pub content: String,
    pub source_refs: Vec<String>,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

/// A validated `project.list` query.
#[derive(Debug, Clone)]
pub struct ListRequest {
    pub principal_id: String,
    pub status: Option<ProjectStatus>,
    pub text_query: Option<String>,
    pub limit: i64,
    pub cursor: Option<String>,
}

/// A validated, authorized `task.add` request handed to the store.
#[derive(Debug, Clone)]
pub struct TaskAddRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub task_id: String,
    pub event_id: String,
    pub input: TaskAddInput,
    pub source_refs: Vec<String>,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

#[derive(Debug, Clone)]
pub struct TaskMutationRequest {
    pub command_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub workflow_id: String,
    pub expected_revision: i64,
    pub task_id: String,
    pub event_id: String,
    pub mutation: TaskMutation,
    pub actor_type: ActorType,
    pub actor_ref: Option<String>,
    pub now: String,
    pub attribution: CommandAttribution,
}

#[derive(Debug, Clone)]
pub enum TaskMutation {
    Update(TaskUpdateChanges),
    Transition {
        operation: String,
        event_type: String,
        target_status: TaskStatus,
        allowed_from: Vec<TaskStatus>,
        require_completed_dependencies: bool,
        reason: Option<String>,
        completion_note: Option<String>,
    },
}

/// A rendered `project.export` document.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportDocument {
    pub format: ExportFormat,
    pub content: String,
}

/// The minimal receipt returned by `project.delete`.
///
/// No business event survives a deletion, so the receipt is the only record a
/// caller gets. `final_revision` is the revision destroyed by the command.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeletionReceipt {
    pub workflow_id: String,
    pub deleted_at: String,
    pub final_revision: i64,
}

/// Stable, serializable result of a command.
#[derive(Debug, Clone)]
pub struct CommandResult {
    pub status: &'static str,
    pub command_id: String,
    pub operation: String,
    pub workflow_id: Option<String>,
    pub new_revision: Option<i64>,
    pub event_id: Option<String>,
    pub replayed: bool,
    pub state: Option<Workflow>,
    pub task: Option<Task>,
    pub workflows: Option<Vec<Workflow>>,
    pub next_cursor: Option<String>,
    pub export: Option<ExportDocument>,
    pub approval: Option<Approval>,
    pub archive: Option<ArchiveDocument>,
    pub archive_import: Option<ArchiveImportReport>,
    pub deletion: Option<DeletionReceipt>,
}

/// One explicit project transition command and the edges it may take.
struct ProjectTransition {
    operation: &'static str,
    target: ProjectStatus,
    event_type: &'static str,
    allowed_from: &'static [ProjectStatus],
}

const PROJECT_TRANSITIONS: &[ProjectTransition] = &[
    ProjectTransition {
        operation: "project.activate",
        target: ProjectStatus::Active,
        event_type: "project.activated",
        allowed_from: &[ProjectStatus::Draft],
    },
    ProjectTransition {
        operation: "project.pause",
        target: ProjectStatus::Waiting,
        event_type: "project.paused",
        allowed_from: &[ProjectStatus::Active],
    },
    ProjectTransition {
        operation: "project.resume",
        target: ProjectStatus::Active,
        event_type: "project.resumed",
        allowed_from: &[ProjectStatus::Waiting],
    },
    ProjectTransition {
        operation: "project.block",
        target: ProjectStatus::Blocked,
        event_type: "project.blocked",
        allowed_from: &[ProjectStatus::Active, ProjectStatus::Waiting],
    },
    ProjectTransition {
        operation: "project.unblock",
        target: ProjectStatus::Active,
        event_type: "project.unblocked",
        allowed_from: &[ProjectStatus::Blocked],
    },
    ProjectTransition {
        operation: "project.complete",
        target: ProjectStatus::Completed,
        event_type: "project.completed",
        allowed_from: &[ProjectStatus::Active],
    },
    ProjectTransition {
        operation: "project.cancel",
        target: ProjectStatus::Cancelled,
        event_type: "project.cancelled",
        allowed_from: &[
            ProjectStatus::Draft,
            ProjectStatus::Active,
            ProjectStatus::Waiting,
            ProjectStatus::Blocked,
        ],
    },
    ProjectTransition {
        operation: "project.archive",
        target: ProjectStatus::Archived,
        event_type: "project.archived",
        allowed_from: &[
            ProjectStatus::Active,
            ProjectStatus::Completed,
            ProjectStatus::Cancelled,
        ],
    },
];

/// Executes commands against a store. Holds no authoritative state itself.
pub struct ApplicationService<S: Store> {
    store: S,
    gate: Option<Gate>,
}

/// The credential a caller presents with every command, once authentication is
/// configured. Kept beside the store rather than inside the command envelope:
/// a command is caller data and must never be able to carry its own proof.
struct Gate {
    authority: std::sync::Arc<dyn crate::SessionAuthority>,
    token: String,
}

/// Resolve the presented token and require it to prove the claimed principal.
///
/// This is deliberately not a bypassable `if`: once a gate is configured, every
/// command is checked before its version, schema or payload is even read, so an
/// unauthenticated caller learns nothing from a malformed command.
fn assert_session(gate: &Gate, cmd: &KernelCommand) -> Result<(), KernelError> {
    let proven = gate.authority.authenticate(&gate.token)?;
    if proven != cmd.principal_id {
        return Err(KernelError::Forbidden(format!(
            "the session proves {proven}, the command claims {}",
            cmd.principal_id
        )));
    }
    Ok(())
}

impl<S: Store> ApplicationService<S> {
    /// Build a service with no session gate. This deliberately has an alarming
    /// name: it is for in-process tests and trusted internal composition only,
    /// never for a deployed entry point. The composition root must use
    /// [`ApplicationService::authenticated`].
    pub fn unauthenticated(store: S) -> Self {
        Self { store, gate: None }
    }

    /// Build a service that refuses any command whose principal the presented
    /// token does not prove. This is the only constructor a real entry point may
    /// use; without it, `execute` runs with no caller check at all.
    pub fn authenticated(
        store: S,
        authority: std::sync::Arc<dyn crate::SessionAuthority>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            store,
            gate: Some(Gate {
                authority,
                token: token.into(),
            }),
        }
    }

    /// Validate, authorize and dispatch one command.
    pub fn execute(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        self.prepare(cmd)?;
        match cmd.operation.as_str() {
            "project.create" => self.create_project(cmd),
            "project.get" => self.get_project(cmd),
            "project.list" => self.list_projects(cmd),
            "project.update" => self.update_project(cmd),
            "project.export" => self.export_project(cmd),
            "project.delete" => self.delete_project(cmd),
            "approval.issue" => self.issue_approval(cmd),
            "archive.create" => self.create_archive(cmd),
            "archive.import" => Err(KernelError::InvalidEnvelope(
                "archive.import carries its container beside the command; call import_archive"
                    .into(),
            )),
            "decision.record" => self.record_decision(cmd),
            "task.add" => self.add_task(cmd),
            "task.update" => self.update_task(cmd),
            "task.ready" | "task.start" | "task.wait" | "task.complete" | "task.cancel" => {
                self.transition_task(cmd)
            }
            "project.activate" | "project.pause" | "project.resume" | "project.block"
            | "project.unblock" | "project.cancel" | "project.archive" | "project.complete" => {
                self.transition_project(cmd)
            }
            other => Err(KernelError::Forbidden(format!(
                "operation not implemented in this slice: {other}"
            ))),
        }
    }

    /// Apply the same gate, version, schema and origin checks `execute` applies.
    ///
    /// Import is the one command whose payload arrives beside the envelope, so
    /// it gets its own entry point without a weaker path to the store.
    fn prepare(&self, cmd: &KernelCommand) -> Result<(), KernelError> {
        if let Some(gate) = &self.gate {
            assert_session(gate, cmd)?;
        }
        if cmd.command_version != COMMAND_VERSION {
            return Err(KernelError::UnsupportedVersion(cmd.command_version.clone()));
        }
        validation::validate_command(cmd)?;
        validate_origin(cmd)?;
        Ok(())
    }

    /// Verify one `archive.import` container and, in `apply` mode, restore it.
    ///
    /// The bytes travel beside the command, like a session token: the command's
    /// `sha256` is the owner's exact confirmation of the container it reviewed.
    /// Verification runs on every call, including an idempotent replay, so a
    /// container that changed after the preview can never ride an old command.
    pub fn import_archive(
        &self,
        cmd: &KernelCommand,
        bytes: &[u8],
    ) -> Result<CommandResult, KernelError> {
        self.prepare(cmd)?;
        if cmd.operation != "archive.import" {
            return Err(KernelError::InvalidEnvelope(format!(
                "import_archive accepts only archive.import, not {}",
                cmd.operation
            )));
        }
        self.apply_import(cmd, bytes)
    }

    fn apply_import(
        &self,
        cmd: &KernelCommand,
        bytes: &[u8],
    ) -> Result<CommandResult, KernelError> {
        let input: ArchiveImportInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("archive.import input: {e}")))?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "archive.import is an explicit owner action".into(),
            ));
        }

        let ArchiveContents {
            inspection,
            workflows,
            events,
        } = crate::archive::verify(bytes)?;
        if inspection.sha256 != input.sha256 {
            return Err(KernelError::ArchiveRejected(format!(
                "the container digest is {}, the command names {}; preview the same bytes before applying",
                inspection.sha256, input.sha256
            )));
        }

        let outcome = match input.mode {
            ArchiveImportMode::Preview => ImportOutcome {
                workflow_count: inspection.workflow_count,
                task_count: inspection.task_count,
                decision_count: inspection.decision_count,
                event_count: inspection.event_count,
                replayed: false,
            },
            ArchiveImportMode::Apply => {
                // A restore onto a freshly bootstrapped instance mints a new
                // owner id; the request binds the history to the importing
                // principal, which is what makes the restored data reachable.
                self.store.import_archive(ImportRequest {
                    command_id: cmd.command_id.clone(),
                    fingerprint: cmd.fingerprint(),
                    owner_id: cmd.principal_id.clone(),
                    workflows,
                    events,
                })?
            }
        };

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: None,
            new_revision: None,
            event_id: None,
            replayed: outcome.replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            archive_import: Some(ArchiveImportReport {
                applied: input.mode == ArchiveImportMode::Apply,
                inspection,
            }),
            deletion: None,
        })
    }

    fn task_mutation_result(
        cmd: &KernelCommand,
        workflow_id: String,
        outcome: TaskMutationOutcome,
    ) -> CommandResult {
        CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(outcome.workflow_revision),
            event_id: Some(outcome.event_id),
            replayed: outcome.replayed,
            state: None,
            task: Some(outcome.task),
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        }
    }

    fn create_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let input: ProjectCreateInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("project.create input: {e}")))?;

        let request = CreateRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id: new_id("wf"),
            event_id: new_id("evt"),
            title: input.title,
            objective: input.objective,
            completion_criteria: input.completion_criteria,
            maximum_data_class: input.maximum_data_class,
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        };

        let outcome = self.store.create_project(request)?;
        let (workflow_id, new_revision, event_id, replayed) = match outcome {
            MutationOutcome::Applied {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, false),
            MutationOutcome::Replayed {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, true),
        };

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(new_revision),
            event_id: Some(event_id),
            replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }

    fn get_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("project.get requires workflow_id".into())
        })?;

        let state = self
            .store
            .get_workflow(&cmd.principal_id, &workflow_id)?
            .ok_or(KernelError::NotFound)?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(state.revision),
            event_id: None,
            replayed: false,
            state: Some(state),
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }

    /// Export one authorized workflow as a readable, read-only document.
    ///
    /// Portability is an explicit owner action: an agent-originated command is
    /// refused even when it carries the owner's principal, and only the
    /// caller's own workflow is readable.
    fn export_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("project.export requires workflow_id".into())
        })?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "project.export is an explicit owner action".into(),
            ));
        }
        let input: ProjectExportInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("project.export input: {e}")))?;

        let state = self
            .store
            .get_workflow(&cmd.principal_id, &workflow_id)?
            .ok_or(KernelError::NotFound)?;
        let events = self
            .store
            .list_events(&cmd.principal_id, &workflow_id)?
            .ok_or(KernelError::NotFound)?;
        let content = render(input.format, &state, &events)?;
        let revision = state.revision;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(revision),
            event_id: None,
            replayed: false,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: Some(ExportDocument {
                format: input.format,
                content,
            }),
            deletion: None,
            archive_import: None,
        })
    }

    /// Issue the single-use owner confirmation for one destructive action.
    ///
    /// The kernel, not the adapter, computes the scope: it loads the workflow
    /// the owner asked about, binds the approval to that revision and returns
    /// the summary the owner must see before confirming.
    fn issue_approval(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let _input: ApprovalIssueInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("approval.issue input: {e}")))?;
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("approval.issue requires workflow_id".into())
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope("approval.issue requires expected_revision".into())
        })?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "approval.issue is an explicit owner action".into(),
            ));
        }

        let state = self
            .store
            .get_workflow(&cmd.principal_id, &workflow_id)?
            .ok_or(KernelError::NotFound)?;
        if state.revision != expected_revision {
            return Err(KernelError::RevisionConflict);
        }
        let events = self
            .store
            .list_events(&cmd.principal_id, &workflow_id)?
            .ok_or(KernelError::NotFound)?;

        let created_at = now_rfc3339();
        let approval = Approval {
            approval_id: new_id("apv"),
            principal_id: cmd.principal_id.clone(),
            request_id: cmd.request_id.clone(),
            workflow_id: Some(workflow_id.clone()),
            action_id: DELETION_ACTION.to_string(),
            action_fingerprint: approval_fingerprint(
                &cmd.principal_id,
                DELETION_ACTION,
                &workflow_id,
                state.revision,
            ),
            capability_id: "kernel".to_string(),
            target: serde_json::json!({
                "workflow_id": workflow_id,
                "revision": state.revision,
            }),
            parameters_summary: format!(
                "Permanently delete workflow {workflow_id} at revision {}: \
                 tasks {}, decisions {}, events {}.",
                state.revision,
                state.tasks.len(),
                state.decisions.len(),
                events.len()
            ),
            outbound_data_classes: Vec::new(),
            destination: None,
            impact_level: ImpactLevel::I4,
            consequences: vec![
                "The workflow, its tasks, its decisions and its event history are removed \
                 from the local store."
                    .to_string(),
                "A content-free tombstone and the deletion receipt remain.".to_string(),
                "A durable local deletion ledger records the intent before the purge; \
                 off-host ledger synchronization and backup purge remain gated."
                    .to_string(),
            ],
            reversibility: "Irreversible in the local store; no restore path is implemented."
                .to_string(),
            expires_at: approval_expires_at(&created_at),
            created_at,
            status: ApprovalStatus::Pending,
        };

        let outcome = self.store.issue_approval(IssueApprovalRequest {
            command_id: cmd.command_id.clone(),
            fingerprint: cmd.fingerprint(),
            event_id: new_id("evt"),
            approval,
            expected_revision,
            attribution: attribution(cmd),
        })?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: outcome.approval.workflow_id.clone(),
            new_revision: None,
            event_id: Some(outcome.event_id),
            replayed: outcome.replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            export: None,
            approval: Some(outcome.approval),
            archive: None,
            deletion: None,
            archive_import: None,
        })
    }

    /// Build the portable archive of one owner's whole instance.
    ///
    /// This is a read: no event, no command-log row, no revision. The manifest
    /// counts what is inside, and the file name carries the instant so two
    /// archives never overwrite each other by accident.
    fn create_archive(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let _input: ArchiveCreateInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("archive.create input: {e}")))?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "archive.create is an explicit owner action".into(),
            ));
        }

        let snapshots = self.store.snapshot(&cmd.principal_id)?;
        let created_at = now_rfc3339();
        let archive = crate::archive::build(&snapshots, &created_at)?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: None,
            new_revision: None,
            event_id: None,
            replayed: false,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            export: None,
            approval: None,
            archive: Some(archive),
            deletion: None,
            archive_import: None,
        })
    }

    /// Purge one authorized workflow and return its minimal receipt.
    ///
    /// Deletion is an explicit owner action confirmed by an approval the kernel
    /// issued for this workflow at this revision. The store consumes the
    /// approval atomically with the purge, so a token authorizes one deletion.
    fn delete_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("project.delete requires workflow_id".into())
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope("project.delete requires expected_revision".into())
        })?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "project.delete is an explicit owner action".into(),
            ));
        }
        let input: ProjectDeleteInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("project.delete input: {e}")))?;

        let outcome = self.store.delete_workflow(DeleteRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            approval_fingerprint: approval_fingerprint(
                &cmd.principal_id,
                DELETION_ACTION,
                &workflow_id,
                expected_revision,
            ),
            workflow_id: workflow_id.clone(),
            expected_revision,
            approval_id: input.confirmation_id,
            now: now_rfc3339(),
        })?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(outcome.workflow_id.clone()),
            new_revision: None,
            event_id: None,
            replayed: outcome.replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            archive_import: None,
            deletion: Some(DeletionReceipt {
                workflow_id: outcome.workflow_id,
                deleted_at: outcome.deleted_at,
                final_revision: outcome.final_revision,
            }),
        })
    }

    fn list_projects(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let input: ProjectListInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("project.list input: {e}")))?;
        let limit = input.limit.unwrap_or(50);
        let (workflows, next_cursor) = self.store.list_workflows(ListRequest {
            principal_id: cmd.principal_id.clone(),
            status: input.status,
            text_query: input.text_query,
            limit,
            cursor: input.cursor,
        })?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: None,
            new_revision: None,
            event_id: None,
            replayed: false,
            state: None,
            task: None,
            workflows: Some(workflows),
            next_cursor,
            export: None,
            approval: None,
            archive: None,
            deletion: None,
            archive_import: None,
        })
    }

    fn update_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("project.update requires workflow_id".into())
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope("project.update requires expected_revision".into())
        })?;
        let input: ProjectUpdateInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("project.update input: {e}")))?;

        let outcome = self.store.update_project(UpdateRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id,
            expected_revision,
            event_id: new_id("evt"),
            changes: input.changes,
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        })?;
        let (workflow_id, new_revision, event_id, replayed) = match outcome {
            MutationOutcome::Applied {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, false),
            MutationOutcome::Replayed {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, true),
        };

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(new_revision),
            event_id: Some(event_id),
            replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }

    fn record_decision(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope("decision.record requires workflow_id".into())
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope("decision.record requires expected_revision".into())
        })?;
        if cmd.actor_type() != ActorType::Owner {
            return Err(KernelError::Forbidden(
                "decision.record records owner-confirmed decisions; an agent proposal alone is \
                 not enough"
                    .into(),
            ));
        }
        let input: DecisionRecordInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("decision.record input: {e}")))?;

        let outcome = self.store.record_decision(RecordDecisionRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id,
            expected_revision,
            event_id: new_id("evt"),
            decision_id: new_id("dec"),
            content: input.content,
            source_refs: cmd.source_refs.clone(),
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        })?;
        let (workflow_id, new_revision, event_id, replayed) = match outcome {
            MutationOutcome::Applied {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, false),
            MutationOutcome::Replayed {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, true),
        };

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(new_revision),
            event_id: Some(event_id),
            replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }

    fn add_task(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd
            .workflow_id
            .clone()
            .ok_or_else(|| KernelError::InvalidEnvelope("task.add requires workflow_id".into()))?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope("task.add requires expected_revision".into())
        })?;
        let input: TaskAddInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("task.add input: {e}")))?;
        let outcome = self.store.add_task(TaskAddRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id: workflow_id.clone(),
            expected_revision,
            task_id: new_id("task"),
            event_id: new_id("evt"),
            input,
            source_refs: cmd.source_refs.clone(),
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        })?;

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(outcome.workflow_revision),
            event_id: Some(outcome.event_id),
            replayed: outcome.replayed,
            state: None,
            task: Some(outcome.task),
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }

    fn update_task(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let input: TaskUpdateInput = serde_json::from_value(cmd.input.clone())
            .map_err(|e| KernelError::SchemaViolation(format!("task.update input: {e}")))?;
        let changes = &input.changes;
        if changes.title.is_none()
            && changes.description.is_none()
            && changes.priority.is_none()
            && changes.dependency_ids.is_none()
            && changes.due_at.is_none()
        {
            return Err(KernelError::SchemaViolation(
                "task.update changes must contain at least one field".into(),
            ));
        }
        self.mutate_task(cmd, &input.task_id, TaskMutation::Update(input.changes))
    }

    fn transition_task(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let (task_id, mutation) = match cmd.operation.as_str() {
            "task.ready" | "task.start" | "task.wait" => {
                let input: TaskTransitionInput = serde_json::from_value(cmd.input.clone())
                    .map_err(|e| {
                        KernelError::SchemaViolation(format!("{} input: {e}", cmd.operation))
                    })?;
                let (target_status, event_type, allowed_from, require_dependencies) =
                    match cmd.operation.as_str() {
                        "task.ready" => (
                            TaskStatus::Ready,
                            "task.ready",
                            vec![TaskStatus::Proposed, TaskStatus::Waiting],
                            true,
                        ),
                        "task.start" => (
                            TaskStatus::InProgress,
                            "task.started",
                            vec![TaskStatus::Ready, TaskStatus::Waiting],
                            true,
                        ),
                        "task.wait" => (
                            TaskStatus::Waiting,
                            "task.waiting",
                            vec![TaskStatus::Ready, TaskStatus::InProgress],
                            false,
                        ),
                        _ => unreachable!(),
                    };
                (
                    input.task_id,
                    TaskMutation::Transition {
                        operation: cmd.operation.clone(),
                        event_type: event_type.into(),
                        target_status,
                        allowed_from,
                        require_completed_dependencies: require_dependencies,
                        reason: input.reason,
                        completion_note: None,
                    },
                )
            }
            "task.complete" | "task.cancel" => {
                let input: TaskActionInput =
                    serde_json::from_value(cmd.input.clone()).map_err(|e| {
                        KernelError::SchemaViolation(format!("{} input: {e}", cmd.operation))
                    })?;
                let (target_status, event_type, allowed_from, require_dependencies) =
                    if cmd.operation == "task.complete" {
                        (
                            TaskStatus::Completed,
                            "task.completed",
                            vec![TaskStatus::InProgress],
                            true,
                        )
                    } else {
                        (
                            TaskStatus::Cancelled,
                            "task.cancelled",
                            vec![
                                TaskStatus::Proposed,
                                TaskStatus::Ready,
                                TaskStatus::InProgress,
                                TaskStatus::Waiting,
                            ],
                            false,
                        )
                    };
                (
                    input.task_id,
                    TaskMutation::Transition {
                        operation: cmd.operation.clone(),
                        event_type: event_type.into(),
                        target_status,
                        allowed_from,
                        require_completed_dependencies: require_dependencies,
                        reason: input.reason,
                        completion_note: input.completion_note,
                    },
                )
            }
            _ => unreachable!("dispatch only calls transition_task for task transitions"),
        };
        self.mutate_task(cmd, &task_id, mutation)
    }

    fn mutate_task(
        &self,
        cmd: &KernelCommand,
        task_id: &str,
        mutation: TaskMutation,
    ) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope(format!("{} requires workflow_id", cmd.operation))
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope(format!("{} requires expected_revision", cmd.operation))
        })?;
        let outcome = self.store.mutate_task(TaskMutationRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id: workflow_id.clone(),
            expected_revision,
            task_id: task_id.into(),
            event_id: new_id("evt"),
            mutation,
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        })?;
        Ok(Self::task_mutation_result(cmd, workflow_id, outcome))
    }

    fn transition_project(&self, cmd: &KernelCommand) -> Result<CommandResult, KernelError> {
        let workflow_id = cmd.workflow_id.clone().ok_or_else(|| {
            KernelError::InvalidEnvelope(format!("{} requires workflow_id", cmd.operation))
        })?;
        let expected_revision = cmd.expected_revision.ok_or_else(|| {
            KernelError::InvalidEnvelope(format!("{} requires expected_revision", cmd.operation))
        })?;
        let (reason, completion) = if cmd.operation == "project.complete" {
            let input: ProjectCompleteInput =
                serde_json::from_value(cmd.input.clone()).map_err(|e| {
                    KernelError::SchemaViolation(format!("{} input: {e}", cmd.operation))
                })?;
            (None, Some(input))
        } else {
            let input: ProjectTransitionInput =
                serde_json::from_value(cmd.input.clone()).map_err(|e| {
                    KernelError::SchemaViolation(format!("{} input: {e}", cmd.operation))
                })?;
            (input.reason, None)
        };
        let transition = PROJECT_TRANSITIONS
            .iter()
            .find(|transition| transition.operation == cmd.operation)
            .ok_or_else(|| {
                KernelError::Internal(format!(
                    "unknown project transition operation: {}",
                    cmd.operation
                ))
            })?;

        let outcome = self.store.transition_project(TransitionRequest {
            command_id: cmd.command_id.clone(),
            principal_id: cmd.principal_id.clone(),
            fingerprint: cmd.fingerprint(),
            workflow_id,
            expected_revision,
            event_id: new_id("evt"),
            operation: cmd.operation.clone(),
            event_type: transition.event_type.to_string(),
            target_status: transition.target,
            allowed_from: transition.allowed_from.to_vec(),
            reason,
            completion,
            actor_type: cmd.actor_type(),
            actor_ref: cmd.actor_ref(),
            now: now_rfc3339(),
            attribution: attribution(cmd),
        })?;
        let (workflow_id, new_revision, event_id, replayed) = match outcome {
            MutationOutcome::Applied {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, false),
            MutationOutcome::Replayed {
                workflow_id,
                new_revision,
                event_id,
            } => (workflow_id, new_revision, event_id, true),
        };

        Ok(CommandResult {
            status: "completed",
            command_id: cmd.command_id.clone(),
            operation: cmd.operation.clone(),
            workflow_id: Some(workflow_id),
            new_revision: Some(new_revision),
            event_id: Some(event_id),
            replayed,
            state: None,
            task: None,
            workflows: None,
            next_cursor: None,
            approval: None,
            archive: None,
            export: None,
            deletion: None,
            archive_import: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_table_matches_the_canonical_matrix() {
        for (index, transition) in PROJECT_TRANSITIONS.iter().enumerate() {
            assert!(
                !transition.allowed_from.is_empty(),
                "{} has no allowed source state",
                transition.operation
            );
            assert!(
                !PROJECT_TRANSITIONS[..index]
                    .iter()
                    .any(|other| other.operation == transition.operation),
                "{} is declared twice",
                transition.operation
            );
            for from in transition.allowed_from {
                assert!(
                    from.can_transition_to(transition.target),
                    "{} allows {:?} -> {:?}, not in the matrix",
                    transition.operation,
                    from,
                    transition.target
                );
            }
        }
    }

    fn command(origin: serde_json::Value) -> KernelCommand {
        serde_json::from_value(serde_json::json!({
            "command_version": "1.0",
            "command_id": "cmd-1",
            "request_id": "req-1",
            "principal_id": "owner-1",
            "operation": "project.create",
            "workflow_id": null,
            "expected_revision": null,
            "origin": origin,
            "input": {
                "title": "t",
                "objective": "o",
                "completion_criteria": ["c"],
                "maximum_data_class": "D2"
            },
            "source_refs": [],
            "trace_id": "trace-1"
        }))
        .unwrap()
    }

    #[test]
    fn a_configured_gate_refuses_an_unproven_principal() {
        use crate::SessionAuthority;
        use std::sync::Arc;

        struct Only(&'static str);
        impl SessionAuthority for Only {
            fn authenticate(&self, token: &str) -> Result<String, KernelError> {
                if token == "good" {
                    Ok(self.0.to_string())
                } else {
                    Err(KernelError::Unauthenticated("unknown session".into()))
                }
            }
        }

        let gate = |token: &str| Gate {
            authority: Arc::new(Only("owner-1")) as Arc<dyn SessionAuthority>,
            token: token.to_string(),
        };

        // A missing or unknown token is refused before anything else runs.
        assert!(matches!(
            assert_session(
                &gate(""),
                &command(serde_json::json!({"actor_type": "owner"}))
            ),
            Err(KernelError::Unauthenticated(_))
        ));

        // A valid token cannot lend its authority to another principal.
        let mut other = command(serde_json::json!({"actor_type": "owner"}));
        other.principal_id = "owner-intruder".into();
        assert!(matches!(
            assert_session(&gate("good"), &other),
            Err(KernelError::Forbidden(_))
        ));

        // The honest pair passes.
        assert!(
            assert_session(
                &gate("good"),
                &command(serde_json::json!({"actor_type": "owner"}))
            )
            .is_ok()
        );
    }

    #[test]
    fn non_owner_origins_must_identify_a_versioned_actor() {
        assert!(validate_origin(&command(serde_json::json!({"actor_type": "owner"}))).is_ok());

        let incomplete = command(serde_json::json!({"actor_type": "agent", "actor_id": "agent-x"}));
        assert!(matches!(
            validate_origin(&incomplete),
            Err(KernelError::InvalidEnvelope(_))
        ));

        let no_proposal = command(serde_json::json!({
            "actor_type": "agent",
            "actor_id": "agent-x",
            "actor_version": "1.0.0"
        }));
        assert!(matches!(
            validate_origin(&no_proposal),
            Err(KernelError::InvalidEnvelope(_))
        ));

        let complete = command(serde_json::json!({
            "actor_type": "agent",
            "actor_id": "agent-x",
            "actor_version": "1.0.0",
            "proposal_ref": "proposal-1"
        }));
        assert!(validate_origin(&complete).is_ok());
    }
}
