//! Project listing is owner-scoped, filterable and stably paginated.

use pad_domain::KernelCommand;
use pad_kernel::ApplicationService;
use pad_store::SqliteStore;
use serde_json::{Value, json};

fn service() -> ApplicationService<SqliteStore> {
    ApplicationService::unauthenticated(
        SqliteStore::open_in_memory().expect("open in-memory store"),
    )
}

fn list_command(command_id: &str, principal_id: &str, input: Value) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "project.list",
        "workflow_id": null,
        "expected_revision": null,
        "input": input,
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.list command")
}

fn create_for_owner(command_id: &str, owner_id: &str, title: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": owner_id,
        "operation": "project.create",
        "workflow_id": null,
        "expected_revision": null,
        "input": {
            "title": title,
            "objective": format!("Objective for {title}"),
            "completion_criteria": ["Done"],
            "maximum_data_class": "D1"
        },
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.create command")
}

#[test]
fn list_filters_to_owner_and_searches_title_and_objective() {
    let service = service();
    service
        .execute(&create_for_owner("cmd-alpha", "owner-0001", "Alpha"))
        .expect("create Alpha");
    service
        .execute(&create_for_owner("cmd-beta", "owner-0001", "Beta"))
        .expect("create Beta");
    service
        .execute(&create_for_owner(
            "cmd-other",
            "owner-9999",
            "Private beta project",
        ))
        .expect("create other owner's workflow");

    let result = service
        .execute(&list_command(
            "cmd-search",
            "owner-0001",
            json!({ "text_query": "BETA" }),
        ))
        .expect("list");
    let workflows = result.workflows.expect("list results");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0].title, "Beta");
    assert_eq!(result.next_cursor, None);

    let objective_match = service
        .execute(&list_command(
            "cmd-objective-search",
            "owner-0001",
            json!({ "text_query": "OBJECTIVE FOR ALPHA" }),
        ))
        .expect("search objective");
    assert_eq!(
        objective_match.workflows.expect("list results")[0].title,
        "Alpha"
    );

    let status_match = service
        .execute(&list_command(
            "cmd-status-filter",
            "owner-0001",
            json!({ "status": "draft" }),
        ))
        .expect("filter status");
    assert_eq!(status_match.workflows.expect("list results").len(), 2);

    let other_owner = service
        .execute(&list_command("cmd-other-list", "owner-9999", json!({})))
        .expect("other owner's list");
    assert_eq!(
        other_owner.workflows.expect("list results").len(),
        1,
        "one owner must never see another owner's projects"
    );
}

#[test]
fn list_cursor_pages_without_duplicates_and_with_stable_order() {
    let service = service();
    for (id, title) in [("cmd-a", "Alpha"), ("cmd-b", "Beta"), ("cmd-c", "Gamma")] {
        service
            .execute(&create_for_owner(id, "owner-0001", title))
            .expect("create");
    }

    let first = service
        .execute(&list_command(
            "cmd-list-1",
            "owner-0001",
            json!({ "limit": 2 }),
        ))
        .expect("first page");
    let first_rows = first.workflows.expect("first page results");
    assert_eq!(first_rows.len(), 2);
    let cursor = first
        .next_cursor
        .expect("more rows should produce a cursor");
    assert!(first_rows[0].workflow_id < first_rows[1].workflow_id);

    let second = service
        .execute(&list_command(
            "cmd-list-2",
            "owner-0001",
            json!({ "limit": 2, "cursor": cursor }),
        ))
        .expect("second page");
    let second_rows = second.workflows.expect("second page results");
    assert_eq!(second_rows.len(), 1);
    assert_eq!(second.next_cursor, None);
    assert!(
        first_rows
            .iter()
            .all(|first| first.workflow_id != second_rows[0].workflow_id)
    );
}
