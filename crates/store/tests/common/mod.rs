//! Shared harness: an in-memory store behind a kernel service.

use std::sync::Arc;

use pad_domain::KernelCommand;
use pad_kernel::ApplicationService;
use pad_store::SqliteStore;
use serde_json::json;

pub struct Harness {
    #[allow(dead_code)]
    pub store: Arc<SqliteStore>,
    pub service: ApplicationService<Arc<SqliteStore>>,
}

#[allow(dead_code)]
pub fn harness() -> Harness {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let ledger = std::env::temp_dir().join(format!(
        "pad-harness-ledger-{}-{nanos}.jsonl",
        std::process::id()
    ));
    let store = Arc::new(
        SqliteStore::open_in_memory_with_ledger_and_mirror(
            &ledger,
            std::env::temp_dir().join(format!(
                "pad-harness-mirror-{}-{nanos}.jsonl",
                std::process::id()
            )),
        )
        .expect("open in-memory store"),
    );
    let service = ApplicationService::unauthenticated(store.clone());
    Harness { store, service }
}

pub fn create_command(command_id: &str, title: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": "req-1",
        "principal_id": "owner-0001",
        "operation": "project.create",
        "workflow_id": null,
        "expected_revision": null,
        "input": {
            "title": title,
            "objective": "Migrate before the closing.",
            "completion_criteria": ["Chart of accounts migrated"],
            "maximum_data_class": "D2"
        },
        "source_refs": [],
        "trace_id": "trace-1"
    }))
    .expect("valid project.create command")
}

#[allow(dead_code)]
pub fn get_command(command_id: &str, principal_id: &str, workflow_id: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": "req-2",
        "principal_id": principal_id,
        "operation": "project.get",
        "workflow_id": workflow_id,
        "expected_revision": null,
        "input": {},
        "source_refs": [],
        "trace_id": "trace-2"
    }))
    .expect("valid project.get command")
}

/// `archive.create` command: no target, empty payload, owner principal.
#[allow(dead_code)]
pub fn archive_command(command_id: &str, principal_id: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": "archive.create",
        "workflow_id": null,
        "expected_revision": null,
        "input": {},
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid archive.create command")
}

/// Create one workflow with a task and a decision, so its history has body.
#[allow(dead_code)]
pub fn create_with_history(h: &Harness, tag: &str, principal_id: &str) -> String {
    let mut create = create_command(&format!("{tag}-1"), "Ledger");
    create.principal_id = principal_id.to_string();
    let workflow_id = h
        .service
        .execute(&create)
        .expect("create")
        .workflow_id
        .expect("workflow id");

    let task: KernelCommand = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": format!("{tag}-2"),
        "request_id": "req-2",
        "principal_id": principal_id,
        "operation": "task.add",
        "workflow_id": workflow_id,
        "expected_revision": 1,
        "input": { "title": "Reconcile", "priority": "normal", "dependency_ids": [] },
        "source_refs": [],
        "trace_id": "trace-2"
    }))
    .expect("task command");
    h.service.execute(&task).expect("add task");

    let decision: KernelCommand = serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": format!("{tag}-3"),
        "request_id": "req-3",
        "principal_id": principal_id,
        "operation": "decision.record",
        "workflow_id": workflow_id,
        "expected_revision": 2,
        "input": { "content": "Keep the ledger exported weekly." },
        "source_refs": [],
        "trace_id": "trace-3"
    }))
    .expect("decision command");
    h.service.execute(&decision).expect("record decision");

    workflow_id
}
