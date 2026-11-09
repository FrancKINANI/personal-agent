//! Shared harness: an in-memory store behind a kernel service.

use std::sync::Arc;

use pad_domain::KernelCommand;
use pad_kernel::ApplicationService;
use pad_store::SqliteStore;
use serde_json::json;

pub struct Harness {
    pub store: Arc<SqliteStore>,
    pub service: ApplicationService<Arc<SqliteStore>>,
}

pub fn harness() -> Harness {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory store"));
    let service = ApplicationService::new(store.clone());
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
