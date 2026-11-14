//! `project.export` is a read-only, owner-scoped rendering of one workflow.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{ExportFormat, KernelCommand, KernelError};
use pad_kernel::ApplicationService;
use serde_json::{Value, json};

fn export_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    input: Value,
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "project.export",
        "workflow_id": workflow_id,
        "expected_revision": null,
        "input": input,
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.export command")
}

/// Create a workflow with one task and one decision so the export has content
/// in every section.
fn populated(service: &ApplicationService<std::sync::Arc<pad_store::SqliteStore>>) -> String {
    let created = service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.clone().expect("workflow id");
    let created_event = created.event_id.expect("create event");

    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-2",
                "request_id": "req-2",
                "principal_id": "owner-0001",
                "operation": "task.add",
                "workflow_id": workflow_id,
                "expected_revision": 1,
                "input": {
                    "title": "Chart the accounts",
                    "description": "Map every legacy account.",
                    "priority": "high",
                    "dependency_ids": []
                },
                "source_refs": [created_event],
                "trace_id": "trace-2"
            }))
            .expect("task command"),
        )
        .expect("add task");

    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-3",
                "request_id": "req-3",
                "principal_id": "owner-0001",
                "operation": "decision.record",
                "workflow_id": workflow_id,
                "expected_revision": 2,
                "input": { "content": "Keep the legacy chart as reference." },
                "source_refs": [],
                "trace_id": "trace-3"
            }))
            .expect("decision command"),
        )
        .expect("record decision");

    workflow_id
}

#[test]
fn markdown_export_renders_state_tasks_decisions_and_events() {
    let h = harness();
    let workflow_id = populated(&h.service);
    let before = h.store.count_events().expect("events");

    let result = h
        .service
        .execute(&export_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            json!({ "format": "markdown" }),
        ))
        .expect("export markdown");
    assert_eq!(result.new_revision, Some(3));
    assert!(result.state.is_none(), "export does not replay state");
    let export = result.export.expect("export document");
    assert_eq!(export.format, ExportFormat::Markdown);
    let content = export.content;

    assert!(content.starts_with("# Alpha\n"), "{content}");
    assert!(content.contains(&format!("| Workflow | `{workflow_id}` |")));
    assert!(content.contains("| Status | `draft` |"));
    assert!(content.contains("| Data class | `D2` |"));
    assert!(content.contains("| Revision | `3` |"));
    assert!(content.contains("- Chart of accounts migrated"));
    assert!(content.contains("Chart the accounts"));
    assert!(content.contains("Map every legacy account."));
    assert!(content.contains("Keep the legacy chart as reference."));
    assert!(content.contains("project.created"));
    assert!(content.contains("task.proposed"));
    assert!(content.contains("decision.recorded"));

    assert_eq!(
        h.store.count_events().expect("events"),
        before,
        "export writes nothing"
    );
    let state = h
        .service
        .execute(&get_command("cmd-5", "owner-0001", &workflow_id))
        .expect("get")
        .state
        .expect("state");
    assert_eq!(state.revision, 3, "export does not bump the revision");
}

#[test]
fn empty_markdown_sections_stay_well_formed() {
    let h = harness();
    let workflow_id = h
        .service
        .execute(&create_command("cmd-1", "Sparse"))
        .expect("create")
        .workflow_id
        .expect("id");

    let content = h
        .service
        .execute(&export_command(
            "cmd-2",
            "owner-0001",
            &workflow_id,
            json!({ "format": "markdown" }),
        ))
        .expect("export")
        .export
        .expect("document")
        .content;
    assert!(content.contains("_None._\n\n## Decisions"), "{content}");
    assert!(
        content.contains("_None recorded._\n\n## Events"),
        "{content}"
    );
    assert!(content.ends_with("\n"), "{content}");
}

#[test]
fn json_export_is_a_versioned_document() {
    let h = harness();
    let workflow_id = populated(&h.service);

    let export = h
        .service
        .execute(&export_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            json!({ "format": "json" }),
        ))
        .expect("export json")
        .export
        .expect("export document");
    assert_eq!(export.format, ExportFormat::Json);

    let document: Value = serde_json::from_str(&export.content).expect("valid json export");
    assert_eq!(document["export_version"], "1.0");
    assert!(document["exported_at"].is_string());
    assert_eq!(document["workflow"]["workflow_id"], workflow_id.as_str());
    assert_eq!(document["workflow"]["title"], "Alpha");
    assert_eq!(document["workflow"]["revision"], 3);
    assert_eq!(document["workflow"]["maximum_data_class"], "D2");
    assert_eq!(
        document["workflow"]["tasks"][0]["title"],
        "Chart the accounts"
    );
    assert_eq!(
        document["workflow"]["decisions"][0]["content"],
        "Keep the legacy chart as reference."
    );
    assert_eq!(document["events"].as_array().expect("events").len(), 3);
}

#[test]
fn export_is_scoped_to_the_calling_owner() {
    let h = harness();
    let workflow_id = populated(&h.service);
    h.service
        .execute(&create_command("cmd-6", "Beta"))
        .expect("second workflow");

    let err = h
        .service
        .execute(&export_command(
            "cmd-7",
            "owner-0002",
            &workflow_id,
            json!({ "format": "markdown" }),
        ))
        .expect_err("a foreign owner must not export");
    assert!(matches!(err, KernelError::NotFound), "{err:?}");

    let content = h
        .service
        .execute(&export_command(
            "cmd-8",
            "owner-0001",
            &workflow_id,
            json!({ "format": "markdown" }),
        ))
        .expect("owner export")
        .export
        .expect("document")
        .content;
    assert!(content.contains("Alpha"));
    assert!(!content.contains("Beta"), "other workflows stay out");
}

#[test]
fn agent_origin_cannot_export() {
    let h = harness();
    let workflow_id = populated(&h.service);

    let mut command = export_command(
        "cmd-4",
        "owner-0001",
        &workflow_id,
        json!({ "format": "json" }),
    );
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
        .expect_err("an agent must not export data");
    assert!(matches!(err, KernelError::Forbidden(_)), "{err:?}");
}

#[test]
fn export_rejects_unknown_formats_and_fields() {
    let h = harness();
    let workflow_id = populated(&h.service);

    let unsupported = h
        .service
        .execute(&export_command(
            "cmd-4",
            "owner-0001",
            &workflow_id,
            json!({ "format": "pdf" }),
        ))
        .expect_err("unsupported format");
    assert!(matches!(unsupported, KernelError::SchemaViolation(_)));

    let unknown = h
        .service
        .execute(&export_command(
            "cmd-5",
            "owner-0001",
            &workflow_id,
            json!({ "format": "json", "include_secrets": true }),
        ))
        .expect_err("unknown field");
    assert!(matches!(unknown, KernelError::SchemaViolation(_)));

    let missing_id = h
        .service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": "cmd-6",
                "request_id": "req-6",
                "principal_id": "owner-0001",
                "operation": "project.export",
                "workflow_id": null,
                "expected_revision": null,
                "input": { "format": "json" },
                "source_refs": [],
                "trace_id": "trace-6"
            }))
            .expect("command"),
        )
        .expect_err("workflow_id is required");
    assert!(matches!(missing_id, KernelError::SchemaViolation(_)));
}
