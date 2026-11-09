//! User Story 3 (testable part): idempotency conflicts and owner scoping.
//!
//! Revision conflicts require a mutation operation that already exists; they
//! arrive with the first update operation and are noted in tasks.md.

mod common;

use common::{create_command, get_command, harness};
use pad_domain::KernelError;

#[test]
fn same_command_id_with_different_content_is_conflict() {
    let h = harness();

    h.service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("first");
    let err = h
        .service
        .execute(&create_command("cmd-1", "Beta"))
        .expect_err("must conflict");

    assert!(matches!(err, KernelError::IdempotencyConflict));
    assert_eq!(
        h.store.count_workflows().unwrap(),
        1,
        "nothing new persisted"
    );
    assert_eq!(h.store.count_events().unwrap(), 1, "nothing new persisted");
}

#[test]
fn another_owner_cannot_read_the_workflow() {
    let h = harness();
    let created = h
        .service
        .execute(&create_command("cmd-1", "Alpha"))
        .expect("create");
    let workflow_id = created.workflow_id.expect("id");

    let err = h
        .service
        .execute(&get_command("cmd-2", "owner-9999", &workflow_id))
        .expect_err("must not read another owner's workflow");

    assert!(matches!(err, KernelError::NotFound));
}
