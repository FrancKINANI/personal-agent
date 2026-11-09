//! User Story 1: a valid create persists a draft workflow at revision 1 with
//! its event, and reads back deterministically.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::ProjectStatus;

#[test]
fn create_persists_state_and_event_together() {
    let h = harness();

    let created = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create");
    assert_eq!(created.new_revision, Some(1));
    assert!(!created.replayed);
    let workflow_id = created.workflow_id.clone().expect("workflow id");
    assert!(created.event_id.is_some(), "create must produce an event");

    assert_eq!(h.store.count_workflows().unwrap(), 1);
    assert_eq!(h.store.count_events().unwrap(), 1);

    let read = h
        .service
        .execute(&get_command("cmd-2", "owner-0001", &workflow_id))
        .expect("get");
    let state = read.state.expect("state present for a read");
    assert_eq!(state.title, "Alpha");
    assert_eq!(state.revision, 1);
    assert_eq!(state.status, ProjectStatus::Draft);
    assert_eq!(
        state.completion_criteria,
        vec!["Chart of accounts migrated"]
    );
}

#[test]
fn unknown_workflow_is_not_found() {
    let h = harness();
    let err = h
        .service
        .execute(&get_command("cmd-2", "owner-0001", "wf-does-not-exist"))
        .expect_err("must be not found");
    assert!(matches!(err, pad_domain::KernelError::NotFound));
}
