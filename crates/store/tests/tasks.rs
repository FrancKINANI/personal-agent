//! Task creation is proposed by default and shares workflow revision control.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::{KernelCommand, KernelError, TaskStatus};
use serde_json::{Value, json};

fn add_task_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    expected_revision: i64,
    input: Value,
    source_refs: Vec<String>,
) -> KernelCommand {
    task_command(
        command_id,
        principal_id,
        workflow_id,
        expected_revision,
        "task.add",
        input,
        source_refs,
    )
}

fn task_command(
    command_id: &str,
    principal_id: &str,
    workflow_id: &str,
    expected_revision: i64,
    operation: &str,
    input: Value,
    source_refs: Vec<String>,
) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": principal_id,
        "operation": operation,
        "workflow_id": workflow_id,
        "expected_revision": expected_revision,
        "input": input,
        "source_refs": source_refs,
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid task.add command")
}

#[test]
fn creates_proposed_task_and_replays_without_side_effects() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");
    let event_id = created.event_id.expect("create event");
    let command = add_task_command(
        "cmd-task",
        "owner-0001",
        &workflow_id,
        1,
        json!({
            "title": "Prepare reconciliation",
            "description": "Collect the required account mappings.",
            "priority": "high",
            "dependency_ids": [],
            "due_at": "2026-12-01T12:00:00Z"
        }),
        vec![event_id],
    );

    let first = h.service.execute(&command).expect("add task");
    let task = first.task.clone().expect("task result");
    assert_eq!(task.status, TaskStatus::Proposed);
    assert_eq!(task.revision, 1);
    assert_eq!(task.priority, pad_domain::TaskPriority::High);
    assert_eq!(first.new_revision, Some(2));
    assert!(!first.replayed);
    assert_eq!(h.store.count_tasks().unwrap(), 1);
    assert_eq!(h.store.count_events().unwrap(), 2);

    let read = h
        .service
        .execute(&get_command("cmd-get-workflow", "owner-0001", &workflow_id))
        .expect("read workflow after adding task");
    let state = read.state.expect("workflow state");
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(
        serde_json::to_value(&state.tasks[0]).unwrap(),
        serde_json::to_value(&task).unwrap()
    );
    pad_kernel::validation::validate_instance(&serde_json::to_value(state).unwrap())
        .expect("rendered workflow matches the canonical contract");

    let replay = h.service.execute(&command).expect("replay task.add");
    assert!(replay.replayed);
    assert_eq!(replay.task.expect("replayed task"), task);
    assert_eq!(replay.event_id, first.event_id);
    assert_eq!(h.store.count_tasks().unwrap(), 1);
    assert_eq!(h.store.count_events().unwrap(), 2);

    let conflict = h
        .service
        .execute(&add_task_command(
            "cmd-task",
            "owner-0001",
            &workflow_id,
            1,
            json!({
                "title": "Changed title",
                "priority": "high",
                "dependency_ids": [],
                "due_at": "2026-12-01T12:00:00Z"
            }),
            vec![task.source_refs[0].clone()],
        ))
        .expect_err("same command ID with changed content");
    assert!(matches!(conflict, KernelError::IdempotencyConflict));
    assert_eq!(h.store.count_tasks().unwrap(), 1);
    assert_eq!(h.store.count_events().unwrap(), 2);
}

#[test]
fn rejects_stale_revision_and_cross_workflow_dependencies() {
    let h = harness();
    let first = h
        .service
        .execute(&create_command("cmd-first", "First"))
        .expect("create first");
    let first_id = first.workflow_id.expect("first workflow id");
    let task = h
        .service
        .execute(&add_task_command(
            "cmd-task",
            "owner-0001",
            &first_id,
            1,
            json!({"title": "Task one", "priority": "normal", "dependency_ids": []}),
            vec![],
        ))
        .expect("add task");
    let task_id = task.task.expect("task").task_id;

    let stale = h
        .service
        .execute(&add_task_command(
            "cmd-stale",
            "owner-0001",
            &first_id,
            1,
            json!({"title": "Stale", "priority": "low", "dependency_ids": []}),
            vec![],
        ))
        .expect_err("stale aggregate revision");
    assert!(matches!(stale, KernelError::RevisionConflict));

    let second = h
        .service
        .execute(&create_command("cmd-second", "Second"))
        .expect("create second");
    let second_id = second.workflow_id.expect("second workflow id");
    let cross_workflow = h
        .service
        .execute(&add_task_command(
            "cmd-cross",
            "owner-0001",
            &second_id,
            1,
            json!({
                "title": "Invalid dependency",
                "priority": "normal",
                "dependency_ids": [task_id]
            }),
            vec![],
        ))
        .expect_err("cross-workflow dependency");
    assert!(matches!(
        cross_workflow,
        KernelError::DependencyUnavailable(_)
    ));
    assert_eq!(h.store.count_tasks().unwrap(), 1);
}

#[test]
fn task_add_is_scoped_to_the_authenticated_owner_identifier() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&add_task_command(
            "cmd-other-owner",
            "owner-0002",
            &workflow_id,
            1,
            json!({"title": "Unauthorized", "priority": "normal", "dependency_ids": []}),
            vec![],
        ))
        .expect_err("another owner cannot add tasks");
    assert!(matches!(err, KernelError::NotFound));
    assert_eq!(h.store.count_tasks().unwrap(), 0);
    assert_eq!(h.store.count_events().unwrap(), 1);
}

#[test]
fn task_source_references_must_resolve_in_the_same_workflow() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");

    let err = h
        .service
        .execute(&add_task_command(
            "cmd-unresolved-source",
            "owner-0001",
            &workflow_id,
            1,
            json!({"title": "Task", "priority": "normal", "dependency_ids": []}),
            vec!["evt-missing".into()],
        ))
        .expect_err("unresolved source");
    assert!(matches!(err, KernelError::DependencyUnavailable(_)));
    assert_eq!(h.store.count_tasks().unwrap(), 0);
    assert_eq!(h.store.count_events().unwrap(), 1);
}

#[test]
fn task_transitions_follow_the_matrix_and_guard_dependencies() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");
    let prerequisite = h
        .service
        .execute(&add_task_command(
            "cmd-prerequisite",
            "owner-0001",
            &workflow_id,
            1,
            json!({"title": "Prerequisite", "priority": "normal", "dependency_ids": []}),
            vec![],
        ))
        .expect("add prerequisite")
        .task
        .expect("prerequisite task");
    let dependent = h
        .service
        .execute(&add_task_command(
            "cmd-dependent",
            "owner-0001",
            &workflow_id,
            2,
            json!({
                "title": "Dependent",
                "priority": "normal",
                "dependency_ids": [prerequisite.task_id]
            }),
            vec![],
        ))
        .expect("add dependent")
        .task
        .expect("dependent task");

    let blocked = h
        .service
        .execute(&task_command(
            "cmd-dependent-ready-early",
            "owner-0001",
            &workflow_id,
            3,
            "task.ready",
            json!({"task_id": dependent.task_id}),
            vec![],
        ))
        .expect_err("dependency must be completed before ready");
    assert!(matches!(blocked, KernelError::DependencyUnavailable(_)));
    assert_eq!(h.store.count_events().unwrap(), 3);

    let ready = task_command(
        "cmd-prerequisite-ready",
        "owner-0001",
        &workflow_id,
        3,
        "task.ready",
        json!({"task_id": prerequisite.task_id}),
        vec![],
    );
    let ready_result = h.service.execute(&ready).expect("ready prerequisite");
    assert_eq!(
        ready_result.task.as_ref().unwrap().status,
        TaskStatus::Ready
    );
    let replay = h.service.execute(&ready).expect("replay task.ready");
    assert!(replay.replayed);
    assert_eq!(replay.event_id, ready_result.event_id);

    let started = h
        .service
        .execute(&task_command(
            "cmd-prerequisite-start",
            "owner-0001",
            &workflow_id,
            4,
            "task.start",
            json!({"task_id": prerequisite.task_id}),
            vec![],
        ))
        .expect("start prerequisite");
    assert_eq!(
        started.task.as_ref().unwrap().status,
        TaskStatus::InProgress
    );
    let completed = h
        .service
        .execute(&task_command(
            "cmd-prerequisite-complete",
            "owner-0001",
            &workflow_id,
            5,
            "task.complete",
            json!({"task_id": prerequisite.task_id, "completion_note": "Done."}),
            vec![],
        ))
        .expect("complete prerequisite");
    assert_eq!(
        completed.task.as_ref().unwrap().status,
        TaskStatus::Completed
    );

    for (command_id, revision, operation, expected) in [
        ("cmd-dependent-ready", 6, "task.ready", TaskStatus::Ready),
        (
            "cmd-dependent-start",
            7,
            "task.start",
            TaskStatus::InProgress,
        ),
        ("cmd-dependent-wait", 8, "task.wait", TaskStatus::Waiting),
        (
            "cmd-dependent-resume-ready",
            9,
            "task.ready",
            TaskStatus::Ready,
        ),
        (
            "cmd-dependent-resume",
            10,
            "task.start",
            TaskStatus::InProgress,
        ),
        (
            "cmd-dependent-complete",
            11,
            "task.complete",
            TaskStatus::Completed,
        ),
    ] {
        let result = h
            .service
            .execute(&task_command(
                command_id,
                "owner-0001",
                &workflow_id,
                revision,
                operation,
                json!({"task_id": dependent.task_id}),
                vec![],
            ))
            .expect("valid dependent task transition");
        assert_eq!(result.task.as_ref().unwrap().status, expected);
    }
    assert_eq!(h.store.count_events().unwrap(), 12);
}

#[test]
fn task_update_is_revision_guarded_and_rejects_dependency_cycles() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");
    let first = h
        .service
        .execute(&add_task_command(
            "cmd-first-task",
            "owner-0001",
            &workflow_id,
            1,
            json!({"title": "First", "priority": "normal", "dependency_ids": []}),
            vec![],
        ))
        .expect("add first")
        .task
        .expect("first task");
    let second = h
        .service
        .execute(&add_task_command(
            "cmd-second-task",
            "owner-0001",
            &workflow_id,
            2,
            json!({
                "title": "Second",
                "priority": "normal",
                "dependency_ids": [first.task_id]
            }),
            vec![],
        ))
        .expect("add second")
        .task
        .expect("second task");

    let cycle = h
        .service
        .execute(&task_command(
            "cmd-cycle",
            "owner-0001",
            &workflow_id,
            3,
            "task.update",
            json!({
                "task_id": first.task_id,
                "changes": {"dependency_ids": [second.task_id]}
            }),
            vec![],
        ))
        .expect_err("dependency update must reject a cycle");
    assert!(matches!(cycle, KernelError::DependencyUnavailable(_)));
    assert_eq!(h.store.count_events().unwrap(), 3);

    h.service
        .execute(&task_command(
            "cmd-first-ready",
            "owner-0001",
            &workflow_id,
            3,
            "task.ready",
            json!({"task_id": first.task_id}),
            vec![],
        ))
        .expect("move first task to ready");
    let changed_ready_dependencies = h
        .service
        .execute(&task_command(
            "cmd-change-ready-dependencies",
            "owner-0001",
            &workflow_id,
            4,
            "task.update",
            json!({
                "task_id": first.task_id,
                "changes": {"dependency_ids": [second.task_id]}
            }),
            vec![],
        ))
        .expect_err("dependencies are fixed after leaving proposed");
    assert!(matches!(
        changed_ready_dependencies,
        KernelError::Forbidden(_)
    ));
    assert_eq!(h.store.count_events().unwrap(), 4);

    let update = task_command(
        "cmd-task-update",
        "owner-0001",
        &workflow_id,
        4,
        "task.update",
        json!({
            "task_id": second.task_id,
            "changes": {
                "title": "Updated second",
                "description": "Details",
                "priority": "urgent",
                "due_at": "2026-12-01T12:00:00Z"
            }
        }),
        vec![],
    );
    let result = h.service.execute(&update).expect("update task");
    let updated = result.task.clone().expect("updated task");
    assert_eq!(updated.title, "Updated second");
    assert_eq!(updated.description.as_deref(), Some("Details"));
    assert_eq!(updated.priority, pad_domain::TaskPriority::Urgent);
    assert_eq!(updated.revision, 2);
    assert_eq!(result.new_revision, Some(5));

    let replay = h.service.execute(&update).expect("replay task.update");
    assert!(replay.replayed);
    assert_eq!(replay.task, Some(updated));

    let conflict = h
        .service
        .execute(&task_command(
            "cmd-task-update",
            "owner-0001",
            &workflow_id,
            4,
            "task.update",
            json!({"task_id": second.task_id, "changes": {"title": "Different"}}),
            vec![],
        ))
        .expect_err("same command ID with changed update must conflict");
    assert!(matches!(conflict, KernelError::IdempotencyConflict));

    let stale = h
        .service
        .execute(&task_command(
            "cmd-stale-update",
            "owner-0001",
            &workflow_id,
            3,
            "task.update",
            json!({"task_id": second.task_id, "changes": {"title": "Stale"}}),
            vec![],
        ))
        .expect_err("task update requires the latest workflow revision");
    assert!(matches!(stale, KernelError::RevisionConflict));
}

#[test]
fn task_cancel_is_explicit_and_invalid_transitions_do_not_write() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-workflow", "Alpha"))
        .expect("create workflow");
    let workflow_id = created.workflow_id.expect("workflow id");
    let task = h
        .service
        .execute(&add_task_command(
            "cmd-task",
            "owner-0001",
            &workflow_id,
            1,
            json!({"title": "Task", "priority": "normal", "dependency_ids": []}),
            vec![],
        ))
        .expect("add task")
        .task
        .expect("task");

    let invalid = h
        .service
        .execute(&task_command(
            "cmd-invalid-start",
            "owner-0001",
            &workflow_id,
            2,
            "task.start",
            json!({"task_id": task.task_id}),
            vec![],
        ))
        .expect_err("proposed task cannot start directly");
    assert!(matches!(invalid, KernelError::Forbidden(_)));
    assert_eq!(h.store.count_events().unwrap(), 2);

    let cancelled = h
        .service
        .execute(&task_command(
            "cmd-cancel",
            "owner-0001",
            &workflow_id,
            2,
            "task.cancel",
            json!({"task_id": task.task_id, "reason": "No longer needed"}),
            vec![],
        ))
        .expect("cancel task");
    assert_eq!(
        cancelled.task.expect("cancelled task").status,
        TaskStatus::Cancelled
    );
    assert_eq!(cancelled.new_revision, Some(3));
}
