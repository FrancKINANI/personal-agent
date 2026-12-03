//! Pure domain types for the personal-agent kernel.
//!
//! This crate has no I/O and no policy authority. It defines the canonical
//! shapes, the project state machine and the error taxonomy that the kernel and
//! the store share. Field names mirror
//! `contracts/core-contracts.schema.json` (vendored from the
//! `personal-agent-architecture` repository).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Contract version this build speaks.
pub const COMMAND_VERSION: &str = "1.0";

/// Data sensitivity classes, most restrictive last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataClass {
    #[serde(rename = "D0")]
    D0,
    #[serde(rename = "D1")]
    D1,
    #[serde(rename = "D2")]
    D2,
    #[serde(rename = "D3")]
    D3,
    #[serde(rename = "unknown")]
    Unknown,
}

impl DataClass {
    /// Rank by restrictiveness, used to take the most restrictive of a set.
    pub fn rank(self) -> u8 {
        match self {
            DataClass::D0 => 0,
            DataClass::D1 => 1,
            DataClass::D2 => 2,
            DataClass::D3 => 3,
            DataClass::Unknown => 4,
        }
    }
}

/// Who authored a command or event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorType {
    Owner,
    Kernel,
    Module,
    Agent,
    Adapter,
}

impl ActorType {
    /// Canonical wire representation stored in events and decisions.
    pub fn as_str(self) -> &'static str {
        match self {
            ActorType::Owner => "owner",
            ActorType::Kernel => "kernel",
            ActorType::Module => "module",
            ActorType::Agent => "agent",
            ActorType::Adapter => "adapter",
        }
    }

    /// Parse the wire representation; `None` when the value is unknown.
    pub fn from_wire(value: &str) -> Option<ActorType> {
        Some(match value {
            "owner" => ActorType::Owner,
            "kernel" => ActorType::Kernel,
            "module" => ActorType::Module,
            "agent" => ActorType::Agent,
            "adapter" => ActorType::Adapter,
            _ => return None,
        })
    }
}

/// Attribution for a command whose author differs from the owner principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub actor_type: ActorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_ref: Option<String>,
}

/// Project lifecycle states (see `state-transitions.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectStatus {
    Draft,
    Active,
    Waiting,
    Blocked,
    Completed,
    Cancelled,
    Archived,
}

impl ProjectStatus {
    /// Whether the project state machine allows a direct transition.
    pub fn can_transition_to(self, to: ProjectStatus) -> bool {
        use ProjectStatus::*;
        matches!(
            (self, to),
            (Draft, Active)
                | (Draft, Cancelled)
                | (Active, Waiting)
                | (Active, Blocked)
                | (Active, Completed)
                | (Active, Cancelled)
                | (Active, Archived)
                | (Waiting, Active)
                | (Waiting, Blocked)
                | (Waiting, Cancelled)
                | (Blocked, Active)
                | (Blocked, Cancelled)
                | (Completed, Archived)
                | (Cancelled, Archived)
        )
    }

    /// Refuse an edge the canonical matrix does not allow.
    pub fn require_transition_to(self, to: ProjectStatus) -> Result<(), KernelError> {
        if self.can_transition_to(to) {
            Ok(())
        } else {
            Err(KernelError::Forbidden(format!(
                "project transition {self:?} -> {to:?} is not allowed"
            )))
        }
    }
}

/// The command envelope. `workflow_id` and `expected_revision` live here and
/// nowhere else; `input` carries operation payload only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelCommand {
    pub command_version: String,
    pub command_id: String,
    pub request_id: String,
    pub principal_id: String,
    pub operation: String,
    pub workflow_id: Option<String>,
    pub expected_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    pub input: Value,
    #[serde(default)]
    pub source_refs: Vec<String>,
    pub trace_id: String,
    /// Versioned extension space allowed by the canonical schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Value>,
}

impl KernelCommand {
    /// Canonical request fingerprint over every semantically relevant field.
    ///
    /// `serde_json` serializes object keys in sorted order, so this
    /// serialization is stable for a given value.
    pub fn fingerprint(&self) -> String {
        let canonical = serde_json::json!({
            "principal_id": self.principal_id,
            "origin": self.origin,
            "operation": self.operation,
            "workflow_id": self.workflow_id,
            "expected_revision": self.expected_revision,
            "input": self.input,
            "source_refs": self.source_refs,
            "extensions": self.extensions,
        });
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        format!("sha256:{digest:x}")
    }

    /// Actor kind recorded on the produced event.
    pub fn actor_type(&self) -> ActorType {
        self.origin
            .as_ref()
            .map(|o| o.actor_type)
            .unwrap_or(ActorType::Owner)
    }

    /// Actor reference (`id@version`) recorded on the produced event.
    pub fn actor_ref(&self) -> Option<String> {
        let o = self.origin.as_ref()?;
        match (&o.actor_id, &o.actor_version) {
            (Some(id), Some(v)) => Some(format!("{id}@{v}")),
            (Some(id), None) => Some(id.clone()),
            _ => None,
        }
    }
}

/// The `project.create` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCreateInput {
    pub title: String,
    pub objective: String,
    pub completion_criteria: Vec<String>,
    pub maximum_data_class: DataClass,
}

/// Whitelisted fields that `project.update` may change.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectUpdateChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_criteria: Option<Vec<String>>,
}

/// The `project.update` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectUpdateInput {
    pub changes: ProjectUpdateChanges,
}

/// Payload accepted by project status-transition commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectTransitionInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The `decision.record` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecordInput {
    pub content: String,
}

/// Output format of a `project.export` document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Markdown,
    Json,
}

/// The `project.export` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectExportInput {
    pub format: ExportFormat,
}

/// The `project.delete` payload extracted after validation.
///
/// `confirmation_id` is the `approval_id` returned by `approval.issue`, not the
/// target workflow: the owner confirms a scope the kernel generated.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDeleteInput {
    pub confirmation_id: String,
}

/// The `approval.issue` payload extracted after validation.
///
/// The target workflow and the reviewed revision live on the command envelope,
/// so the payload is empty; the kernel decides which action is being approved.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalIssueInput {}

/// The `archive.create` payload extracted after validation.
///
/// An archive always covers the whole owner's instance, so the caller has no
/// scope to choose and the payload is empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveCreateInput {}

/// How an archive import is requested: verify only, or verify and write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveImportMode {
    Preview,
    Apply,
}

/// The `archive.import` payload extracted after validation.
///
/// The container bytes arrive beside the command, like the session token; the
/// digest binds the command to exactly the bytes the owner verified.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveImportInput {
    pub mode: ArchiveImportMode,
    pub sha256: String,
}

/// Declared impact of an action, from local computation to a high-consequence
/// external effect (see `ACTION_IMPACT_AND_APPROVAL.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImpactLevel {
    #[serde(rename = "I0")]
    I0,
    #[serde(rename = "I1")]
    I1,
    #[serde(rename = "I2")]
    I2,
    #[serde(rename = "I3")]
    I3,
    #[serde(rename = "I4")]
    I4,
}

/// Lifecycle of an approval token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Revoked,
    Consumed,
}

impl ApprovalStatus {
    /// Wire and storage spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
            ApprovalStatus::Expired => "expired",
            ApprovalStatus::Revoked => "revoked",
            ApprovalStatus::Consumed => "consumed",
        }
    }

    /// Parse a stored or received status.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(ApprovalStatus::Pending),
            "approved" => Some(ApprovalStatus::Approved),
            "rejected" => Some(ApprovalStatus::Rejected),
            "expired" => Some(ApprovalStatus::Expired),
            "revoked" => Some(ApprovalStatus::Revoked),
            "consumed" => Some(ApprovalStatus::Consumed),
            _ => None,
        }
    }
}

impl ImpactLevel {
    /// Wire and storage spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            ImpactLevel::I0 => "I0",
            ImpactLevel::I1 => "I1",
            ImpactLevel::I2 => "I2",
            ImpactLevel::I3 => "I3",
            ImpactLevel::I4 => "I4",
        }
    }

    /// Parse a stored or received impact level.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "I0" => Some(ImpactLevel::I0),
            "I1" => Some(ImpactLevel::I1),
            "I2" => Some(ImpactLevel::I2),
            "I3" => Some(ImpactLevel::I3),
            "I4" => Some(ImpactLevel::I4),
            _ => None,
        }
    }
}

/// The action the kernel can currently issue an approval for.
pub const DELETION_ACTION: &str = "project.delete";

/// How long an issued approval stays usable.
///
/// A destructive confirmation is requested immediately before the effect, so
/// the window is minutes, not hours.
pub const APPROVAL_TTL_SECONDS: i64 = 600;

/// A kernel-issued approval: the single-use authority behind one destructive
/// action, shown to the owner before it is consumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub approval_id: String,
    pub principal_id: String,
    pub request_id: String,
    pub workflow_id: Option<String>,
    pub action_id: String,
    pub action_fingerprint: String,
    pub capability_id: String,
    pub target: Value,
    pub parameters_summary: String,
    pub outbound_data_classes: Vec<DataClass>,
    pub destination: Option<String>,
    pub impact_level: ImpactLevel,
    pub consequences: Vec<String>,
    pub reversibility: String,
    pub created_at: String,
    pub expires_at: String,
    pub status: ApprovalStatus,
}

/// Canonical fingerprint of what an approval authorizes.
///
/// Every retained mutation bumps the workflow revision, so the revision names
/// the exact state the owner reviewed. Binding the action, target, owner and
/// revision is enough to reject a stale approval.
pub fn approval_fingerprint(
    principal_id: &str,
    action_id: &str,
    workflow_id: &str,
    revision: i64,
) -> String {
    let canonical = serde_json::json!({
        "action_id": action_id,
        "principal_id": principal_id,
        "revision": revision,
        "workflow_id": workflow_id,
    });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    format!("sha256:{:x}", Sha256::digest(&bytes))
}

/// Deadline of an approval issued at `created_at`.
pub fn approval_expires_at(created_at: &str) -> String {
    let parsed =
        time::OffsetDateTime::parse(created_at, &time::format_description::well_known::Rfc3339)
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    (parsed + time::Duration::seconds(APPROVAL_TTL_SECONDS))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:10Z".to_string())
}

/// Evidence attached to one project completion criterion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCompletionEvidence {
    pub criterion_index: usize,
    pub source_refs: Vec<String>,
}

/// Payload for `project.complete`, confirmed explicitly by the owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCompleteInput {
    pub completion_note: String,
    pub completion_evidence: Vec<ProjectCompletionEvidence>,
}

impl ProjectCompleteInput {
    /// Ensure evidence covers each criterion exactly once.
    pub fn validate_criteria(&self, criteria: &[String]) -> Result<(), KernelError> {
        let mut covered = vec![false; criteria.len()];
        for evidence in &self.completion_evidence {
            let Some(slot) = covered.get_mut(evidence.criterion_index) else {
                return Err(KernelError::DependencyUnavailable(format!(
                    "completion evidence references unknown criterion {}",
                    evidence.criterion_index
                )));
            };
            if *slot {
                return Err(KernelError::DependencyUnavailable(format!(
                    "completion criterion {} has duplicate evidence entries",
                    evidence.criterion_index
                )));
            }
            if evidence.source_refs.is_empty() {
                return Err(KernelError::DependencyUnavailable(format!(
                    "completion criterion {} has no evidence sources",
                    evidence.criterion_index
                )));
            }
            *slot = true;
        }
        if covered.iter().any(|is_covered| !is_covered) {
            return Err(KernelError::DependencyUnavailable(
                "completion evidence is missing for one or more criteria".into(),
            ));
        }
        Ok(())
    }
}

/// Filters and pagination for `project.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectListInput {
    #[serde(default)]
    pub status: Option<ProjectStatus>,
    #[serde(default)]
    pub text_query: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Statuses used by the task state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Proposed,
    Ready,
    InProgress,
    Waiting,
    Completed,
    Cancelled,
}

/// Relative urgency assigned to a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskPriority {
    Low,
    Normal,
    High,
    Urgent,
}

/// The `task.add` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskAddInput {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub priority: TaskPriority,
    pub dependency_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
}

/// Fields that `task.update` may change.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskUpdateChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<TaskPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
}

/// The `task.update` payload extracted after validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskUpdateInput {
    pub task_id: String,
    pub changes: TaskUpdateChanges,
}

/// Payload for non-terminal task transition commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTransitionInput {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Payload for task completion or cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskActionInput {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Authoritative task state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub task_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: TaskStatus,
    pub priority: TaskPriority,
    pub dependency_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    pub source_refs: Vec<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Validate that a task's proposed dependency list stays inside its workflow
/// and cannot form a cycle. Pure: the caller supplies the workflow's tasks.
pub fn validate_task_dependencies(
    tasks: &[Task],
    task_id: &str,
    dependency_ids: &[String],
) -> Result<(), KernelError> {
    let by_id: HashMap<&str, &Task> = tasks
        .iter()
        .map(|task| (task.task_id.as_str(), task))
        .collect();

    for dependency_id in dependency_ids {
        if dependency_id == task_id {
            return Err(KernelError::DependencyUnavailable(
                "a task cannot depend on itself".into(),
            ));
        }
        if !by_id.contains_key(dependency_id.as_str()) {
            return Err(KernelError::DependencyUnavailable(format!(
                "dependency {dependency_id} is not part of this workflow"
            )));
        }
        let mut pending = vec![dependency_id.as_str()];
        let mut visited = HashSet::new();
        while let Some(current) = pending.pop() {
            if current == task_id {
                return Err(KernelError::DependencyUnavailable(
                    "task dependency would create a cycle".into(),
                ));
            }
            if !visited.insert(current) {
                continue;
            }
            if let Some(task) = by_id.get(current) {
                pending.extend(task.dependency_ids.iter().map(String::as_str));
            }
        }
    }
    Ok(())
}

/// Ensure every mandatory dependency is already completed.
pub fn completed_dependencies(
    tasks: &[Task],
    dependency_ids: &[String],
) -> Result<(), KernelError> {
    let by_id: HashMap<&str, &Task> = tasks
        .iter()
        .map(|task| (task.task_id.as_str(), task))
        .collect();
    for dependency_id in dependency_ids {
        let task = by_id.get(dependency_id.as_str()).ok_or_else(|| {
            KernelError::DependencyUnavailable(format!(
                "dependency {dependency_id} is not part of this workflow"
            ))
        })?;
        if task.status != TaskStatus::Completed {
            return Err(KernelError::DependencyUnavailable(format!(
                "dependency {dependency_id} is not completed"
            )));
        }
    }
    Ok(())
}

/// Authoritative project state, as persisted and rendered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub workflow_id: String,
    pub owner_id: String,
    pub title: String,
    pub objective: String,
    pub completion_criteria: Vec<String>,
    pub status: ProjectStatus,
    pub maximum_data_class: DataClass,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub tasks: Vec<Task>,
    pub decisions: Vec<Decision>,
    pub source_refs: Vec<String>,
}

/// An owner-confirmed or observed workflow decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub decision_id: String,
    pub content: String,
    pub author_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_ref: Option<String>,
    pub created_at: String,
    pub source_refs: Vec<String>,
}

/// An append-only, attributed audit event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowEvent {
    pub event_id: String,
    pub workflow_id: String,
    pub sequence: i64,
    pub event_type: String,
    pub actor_type: ActorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_ref: Option<String>,
    pub command_id: String,
    pub occurred_at: String,
    pub payload: Value,
}

/// Outcome of an applied or replayed mutation.
#[derive(Debug, Clone)]
pub enum MutationOutcome {
    Applied {
        workflow_id: String,
        new_revision: i64,
        event_id: String,
    },
    Replayed {
        workflow_id: String,
        new_revision: i64,
        event_id: String,
    },
}

/// Normalized kernel error taxonomy. Each maps to a stable wire code.
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error("invalid envelope: {0}")]
    InvalidEnvelope(String),
    #[error("schema violation: {0}")]
    SchemaViolation(String),
    #[error("unsupported version: {0}")]
    UnsupportedVersion(String),
    /// The caller did not present a token that proves the principal it claims.
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("revision conflict")]
    RevisionConflict,
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("dependency unavailable: {0}")]
    DependencyUnavailable(String),
    #[error("storage unavailable: {0}")]
    StorageUnavailable(String),
    #[error("not found")]
    NotFound,
    #[error("archive rejected: {0}")]
    ArchiveRejected(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl KernelError {
    /// Stable wire code for this error.
    pub fn code(&self) -> &'static str {
        match self {
            KernelError::InvalidEnvelope(_) => "invalid_envelope",
            KernelError::SchemaViolation(_) => "schema_violation",
            KernelError::UnsupportedVersion(_) => "unsupported_version",
            KernelError::Unauthenticated(_) => "unauthenticated",
            KernelError::Forbidden(_) => "forbidden",
            KernelError::RevisionConflict => "revision_conflict",
            KernelError::IdempotencyConflict => "idempotency_conflict",
            KernelError::DependencyUnavailable(_) => "dependency_unavailable",
            KernelError::StorageUnavailable(_) => "storage_unavailable",
            KernelError::NotFound => "not_found",
            KernelError::ArchiveRejected(_) => "archive_rejected",
            KernelError::Internal(_) => "internal_error",
        }
    }

    /// Whether a caller may sensibly retry. Never implies an automatic retry.
    pub fn retryable(&self) -> bool {
        matches!(self, KernelError::StorageUnavailable(_))
    }
}

/// Generate an opaque, prefixed identifier.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4())
}

/// Current UTC time as an RFC 3339 timestamp.
pub fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd() -> KernelCommand {
        serde_json::from_value(serde_json::json!({
            "command_version": "1.0",
            "command_id": "cmd-1",
            "request_id": "req-1",
            "principal_id": "owner-1",
            "operation": "project.create",
            "workflow_id": null,
            "expected_revision": null,
            "input": {"title": "t", "objective": "o", "completion_criteria": ["c"], "maximum_data_class": "D2"},
            "source_refs": [],
            "trace_id": "trace-1"
        }))
        .unwrap()
    }

    #[test]
    fn fingerprint_is_stable_and_covers_provenance() {
        let a = cmd();
        assert_eq!(a.fingerprint(), cmd().fingerprint());

        let mut b = cmd();
        b.source_refs.push("evt-9".into());
        assert_ne!(
            a.fingerprint(),
            b.fingerprint(),
            "provenance must affect the fingerprint"
        );

        let mut c = cmd();
        c.origin = Some(Origin {
            actor_type: ActorType::Agent,
            actor_id: Some("agent-x".into()),
            actor_version: Some("1.0.0".into()),
            proposal_ref: None,
        });
        assert_ne!(
            a.fingerprint(),
            c.fingerprint(),
            "origin must affect the fingerprint"
        );

        let mut d = cmd();
        d.extensions = Some(serde_json::json!({"vendor": {"v": 1}}));
        assert_ne!(
            a.fingerprint(),
            d.fingerprint(),
            "extensions must affect the fingerprint"
        );
        assert_eq!(d.fingerprint(), d.fingerprint());
    }

    #[test]
    fn project_state_machine_matches_matrix() {
        assert!(ProjectStatus::Draft.can_transition_to(ProjectStatus::Active));
        assert!(ProjectStatus::Active.can_transition_to(ProjectStatus::Archived));
        assert!(!ProjectStatus::Draft.can_transition_to(ProjectStatus::Completed));
        assert!(!ProjectStatus::Archived.can_transition_to(ProjectStatus::Active));
    }

    fn task(task_id: &str, status: TaskStatus, dependencies: &[&str]) -> Task {
        Task {
            task_id: task_id.into(),
            title: task_id.into(),
            description: None,
            status,
            priority: TaskPriority::Normal,
            dependency_ids: dependencies.iter().map(|id| id.to_string()).collect(),
            due_at: None,
            source_refs: vec![],
            revision: 1,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn task_dependency_guards_are_workflow_local_and_acyclic() {
        let tasks = vec![
            task("a", TaskStatus::Proposed, &["b"]),
            task("b", TaskStatus::Proposed, &["c"]),
            task("c", TaskStatus::Proposed, &[]),
        ];
        assert!(validate_task_dependencies(&tasks, "a", &["b".into()]).is_ok());
        assert!(validate_task_dependencies(&tasks, "c", &["a".into()]).is_err());
        assert!(validate_task_dependencies(&tasks, "a", &["a".into()]).is_err());
        assert!(validate_task_dependencies(&tasks, "a", &["zzz".into()]).is_err());

        let tasks = vec![
            task("done", TaskStatus::Completed, &[]),
            task("open", TaskStatus::InProgress, &[]),
        ];
        assert!(completed_dependencies(&tasks, &["done".into()]).is_ok());
        assert!(completed_dependencies(&tasks, &["open".into()]).is_err());
        assert!(completed_dependencies(&tasks, &["missing".into()]).is_err());
    }
}
