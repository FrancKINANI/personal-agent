//! Read-only rendering of one workflow's export document.
//!
//! The export is a rendering of authoritative state, never a second source of
//! truth: it changes no row, appends no event and writes no command-log entry.

use pad_domain::{ExportFormat, KernelError, Workflow, WorkflowEvent, now_rfc3339};

/// Current version of the export document layout.
pub const EXPORT_VERSION: &str = "1.0";

/// Render the authorized workflow into the requested format.
pub fn render(
    format: ExportFormat,
    workflow: &Workflow,
    events: &[WorkflowEvent],
) -> Result<String, KernelError> {
    match format {
        ExportFormat::Markdown => Ok(markdown(workflow, events)),
        ExportFormat::Json => serde_json::to_string_pretty(&serde_json::json!({
            "export_version": EXPORT_VERSION,
            "exported_at": now_rfc3339(),
            "workflow": workflow,
            "events": events,
        }))
        .map_err(|error| KernelError::Internal(format!("export serialization: {error}"))),
    }
}

/// Canonical lowercase wire label of an enum value (`draft`, `D2`, ...).
fn label<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Keep user text inside one Markdown table cell.
fn cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

fn markdown(workflow: &Workflow, events: &[WorkflowEvent]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", workflow.title));
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Workflow | `{}` |\n", workflow.workflow_id));
    out.push_str(&format!("| Owner | `{}` |\n", workflow.owner_id));
    out.push_str(&format!("| Status | `{}` |\n", label(&workflow.status)));
    out.push_str(&format!(
        "| Data class | `{}` |\n",
        label(&workflow.maximum_data_class)
    ));
    out.push_str(&format!("| Revision | `{}` |\n", workflow.revision));
    out.push_str(&format!("| Created | `{}` |\n", workflow.created_at));
    out.push_str(&format!("| Updated | `{}` |\n", workflow.updated_at));
    out.push_str(&format!("| Export version | `{EXPORT_VERSION}` |\n"));

    out.push_str("\n## Objective\n\n");
    out.push_str(workflow.objective.trim());
    out.push('\n');

    out.push_str("\n## Completion criteria\n\n");
    if workflow.completion_criteria.is_empty() {
        out.push_str("_None._\n");
    } else {
        for criterion in &workflow.completion_criteria {
            out.push_str(&format!("- {criterion}\n"));
        }
    }

    out.push_str("\n## Tasks\n\n");
    if workflow.tasks.is_empty() {
        out.push_str("_None._\n");
    } else {
        out.push_str("| Task | Title | Status | Priority | Dependencies | Due |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        for task in &workflow.tasks {
            let dependencies = if task.dependency_ids.is_empty() {
                "—".to_string()
            } else {
                task.dependency_ids
                    .iter()
                    .map(|id| format!("`{id}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} |\n",
                task.task_id,
                cell(&task.title),
                label(&task.status),
                label(&task.priority),
                dependencies,
                task.due_at.as_deref().unwrap_or("—"),
            ));
        }
        let described = workflow
            .tasks
            .iter()
            .filter(|task| task.description.is_some())
            .collect::<Vec<_>>();
        if !described.is_empty() {
            out.push_str("\n### Task details\n");
            for task in described {
                out.push_str(&format!("\n**`{}`** — {}\n\n", task.task_id, task.title));
                out.push_str(task.description.as_deref().unwrap_or_default().trim());
                out.push('\n');
            }
        }
    }

    out.push_str("\n## Decisions\n\n");
    if workflow.decisions.is_empty() {
        out.push_str("_None recorded._\n\n");
    } else {
        for decision in &workflow.decisions {
            let author = match &decision.author_ref {
                Some(reference) => format!("{} `{reference}`", decision.author_type),
                None => decision.author_type.clone(),
            };
            out.push_str(&format!(
                "### `{}` — {author} at {}\n\n{}\n",
                decision.decision_id,
                decision.created_at,
                decision.content.trim()
            ));
            if !decision.source_refs.is_empty() {
                let sources = decision
                    .source_refs
                    .iter()
                    .map(|id| format!("`{id}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!("\nSources: {sources}\n"));
            }
            out.push('\n');
        }
    }

    out.push_str("## Events\n\n");
    if events.is_empty() {
        out.push_str("_None._\n");
    } else {
        out.push_str("| # | Type | Actor | Command | Occurred |\n");
        out.push_str("|---|---|---|---|---|\n");
        for event in events {
            let actor = match &event.actor_ref {
                Some(reference) => {
                    format!("{} `{reference}`", event.actor_type.as_str())
                }
                None => event.actor_type.as_str().to_string(),
            };
            out.push_str(&format!(
                "| {} | {} | {actor} | `{}` | {} |\n",
                event.sequence, event.event_type, event.command_id, event.occurred_at
            ));
        }
    }

    out
}
