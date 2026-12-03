//! The kernel: policy, command validation and application services.
//!
//! The kernel owns truth and policy (constitution principle I). It validates a
//! typed command against the canonical contract, authorizes it against the owner
//! principal, and delegates persistence to a [`Store`] it does not trust for
//! policy.

pub mod archive;
pub mod export;
pub mod service;
pub mod validation;

pub use archive::{
    ArchiveContents, ArchiveDocument, ArchiveImportReport, ArchiveInspection, VerifiedFile,
};
pub use service::{
    ApplicationService, CommandAttribution, CommandResult, CreateRequest, DeleteRequest,
    DeletionReceipt, ExportDocument, IssueApprovalRequest, ListRequest, RecordDecisionRequest,
    TaskAddRequest, TaskMutation, TaskMutationRequest, TransitionRequest, UpdateRequest,
};

pub use pad_domain as domain;

use pad_domain::{Approval, KernelError, MutationOutcome, Task, Workflow, WorkflowEvent};

/// Resolves a presented bearer token to the principal it proves.
///
/// The kernel defines this boundary so that authentication is policy it owns,
/// while the hashing and storage of credentials stay in an adapter. An
/// implementation returns `Unauthenticated` when the token is unknown, expired,
/// revoked or absent, and never guesses a principal.
pub trait SessionAuthority: Send + Sync {
    fn authenticate(&self, token: &str) -> Result<String, KernelError>;
}

#[derive(Debug, Clone)]
pub struct TaskMutationOutcome {
    pub task: Task,
    pub workflow_revision: i64,
    pub event_id: String,
    pub replayed: bool,
}

/// Outcome of an applied or replayed deletion.
#[derive(Debug, Clone)]
pub struct DeletionOutcome {
    pub workflow_id: String,
    pub deleted_at: String,
    pub final_revision: i64,
    pub replayed: bool,
}

/// Outcome of an applied or replayed approval issuance.
#[derive(Debug, Clone)]
pub struct ApprovalOutcome {
    pub approval: Approval,
    pub event_id: String,
    pub replayed: bool,
}

/// One owner's workflow with its retained events, read from a single snapshot.
#[derive(Debug, Clone)]
pub struct WorkflowSnapshot {
    pub workflow: Workflow,
    pub events: Vec<WorkflowEvent>,
}

/// A verified archive handed to the store for one atomic import.
#[derive(Debug, Clone)]
pub struct ImportRequest {
    pub command_id: String,
    pub fingerprint: String,
    /// The owner the imported history is rebound to.
    pub owner_id: String,
    pub workflows: Vec<Workflow>,
    pub events: Vec<WorkflowEvent>,
}

/// What one import wrote, or would have written on an idempotent replay.
#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub workflow_count: usize,
    pub task_count: usize,
    pub decision_count: usize,
    pub event_count: usize,
    pub replayed: bool,
}

/// Trusted persistence-adapter boundary owned and defined by the kernel.
///
/// Implementations are responsible for atomicity and idempotency, but never for
/// policy. The application composes an implementation; capability plugins do
/// not receive this interface or direct access to authoritative storage.
pub trait Store: Send + Sync {
    /// Apply or replay a `project.create` mutation.
    fn create_project(&self, req: CreateRequest) -> Result<MutationOutcome, KernelError>;

    /// Apply or replay a revision-guarded `project.update` mutation.
    fn update_project(&self, req: UpdateRequest) -> Result<MutationOutcome, KernelError>;

    /// Apply or replay a revision-guarded project status transition.
    fn transition_project(&self, req: TransitionRequest) -> Result<MutationOutcome, KernelError>;

    /// Record an owner-confirmed decision on an existing workflow.
    fn record_decision(&self, req: RecordDecisionRequest) -> Result<MutationOutcome, KernelError>;

    /// Persist a kernel-issued approval, its event and its idempotency record.
    fn issue_approval(&self, req: IssueApprovalRequest) -> Result<ApprovalOutcome, KernelError>;

    /// Purge an owner's workflow and return its minimal deletion receipt.
    fn delete_workflow(&self, req: DeleteRequest) -> Result<DeletionOutcome, KernelError>;

    /// Add a proposed task to an existing workflow.
    fn add_task(&self, req: TaskAddRequest) -> Result<TaskMutationOutcome, KernelError>;

    /// Update or transition a task with the workflow's aggregate revision.
    fn mutate_task(&self, req: TaskMutationRequest) -> Result<TaskMutationOutcome, KernelError>;

    /// Read authoritative state for one owner's workflow.
    fn get_workflow(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Workflow>, KernelError>;

    /// List an owner's workflows in stable order with optional filters.
    fn list_workflows(
        &self,
        req: ListRequest,
    ) -> Result<(Vec<Workflow>, Option<String>), KernelError>;

    /// Read an owner's workflow events in sequence order.
    ///
    /// Returns `None` when the workflow does not belong to the owner; the
    /// distinction with an empty list never leaks whether a foreign workflow
    /// exists.
    fn list_events(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Vec<WorkflowEvent>>, KernelError>;

    /// Persist one verified archive in a single transaction.
    ///
    /// The store only performs the guarded write; the kernel has already
    /// verified every record and rebound its owner.
    fn import_archive(&self, req: ImportRequest) -> Result<ImportOutcome, KernelError>;

    /// Read an owner's complete retained history in one consistent snapshot.
    ///
    /// Used by the portable archive: every workflow and its events must come
    /// from the same committed instant, or the archive would record an event
    /// newer than the state it belongs to.
    fn snapshot(&self, owner_id: &str) -> Result<Vec<WorkflowSnapshot>, KernelError>;
}

/// Let a shared handle be used wherever a store is expected, so tests and the
/// composition root can keep a reference for inspection.
impl<T: Store + ?Sized> Store for std::sync::Arc<T> {
    fn create_project(&self, req: CreateRequest) -> Result<MutationOutcome, KernelError> {
        (**self).create_project(req)
    }

    fn update_project(&self, req: UpdateRequest) -> Result<MutationOutcome, KernelError> {
        (**self).update_project(req)
    }

    fn transition_project(&self, req: TransitionRequest) -> Result<MutationOutcome, KernelError> {
        (**self).transition_project(req)
    }

    fn record_decision(&self, req: RecordDecisionRequest) -> Result<MutationOutcome, KernelError> {
        (**self).record_decision(req)
    }

    fn issue_approval(&self, req: IssueApprovalRequest) -> Result<ApprovalOutcome, KernelError> {
        (**self).issue_approval(req)
    }

    fn delete_workflow(&self, req: DeleteRequest) -> Result<DeletionOutcome, KernelError> {
        (**self).delete_workflow(req)
    }

    fn add_task(&self, req: TaskAddRequest) -> Result<TaskMutationOutcome, KernelError> {
        (**self).add_task(req)
    }

    fn mutate_task(&self, req: TaskMutationRequest) -> Result<TaskMutationOutcome, KernelError> {
        (**self).mutate_task(req)
    }

    fn get_workflow(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Workflow>, KernelError> {
        (**self).get_workflow(owner_id, workflow_id)
    }

    fn list_workflows(
        &self,
        req: ListRequest,
    ) -> Result<(Vec<Workflow>, Option<String>), KernelError> {
        (**self).list_workflows(req)
    }

    fn list_events(
        &self,
        owner_id: &str,
        workflow_id: &str,
    ) -> Result<Option<Vec<WorkflowEvent>>, KernelError> {
        (**self).list_events(owner_id, workflow_id)
    }

    fn import_archive(&self, req: ImportRequest) -> Result<ImportOutcome, KernelError> {
        (**self).import_archive(req)
    }

    fn snapshot(&self, owner_id: &str) -> Result<Vec<WorkflowSnapshot>, KernelError> {
        (**self).snapshot(owner_id)
    }
}
