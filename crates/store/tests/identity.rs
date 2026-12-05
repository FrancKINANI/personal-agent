//! The kernel may only act as the principal a live session proves. These tests
//! pin the local profile: one owner, an argon2id hash, opaque tokens stored as
//! digests, and a gate the application service cannot skip.

use std::sync::Arc;

use pad_domain::{KernelCommand, KernelError};
use pad_kernel::{ApplicationService, SessionAuthority};
use pad_store::SqliteStore;
use serde_json::json;

const PASSPHRASE: &str = "correct horse battery staple";

fn command(principal_id: &str) -> KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": "cmd-identity-1",
        "request_id": "req-identity-1",
        "principal_id": principal_id,
        "operation": "project.create",
        "workflow_id": null,
        "expected_revision": null,
        "input": {
            "title": "Identity slice",
            "objective": "Prove who is asking.",
            "completion_criteria": ["The gate refuses an unproven principal"],
            "maximum_data_class": "D2"
        },
        "source_refs": [],
        "trace_id": "trace-identity-1"
    }))
    .expect("valid project.create command")
}

#[test]
fn bootstrap_registers_one_owner_and_returns_its_identifier() {
    let store = SqliteStore::open_in_memory().expect("store");
    let owner = store.bootstrap_owner(PASSPHRASE).expect("bootstrap");
    assert!(owner.starts_with("owner-"), "{owner}");

    // Setup on its own grants nothing: a token is still required.
    assert!(matches!(
        store.authenticate("sess_not-a-real-token"),
        Err(KernelError::Unauthenticated(_))
    ));
}

#[test]
fn a_second_bootstrap_is_refused_and_keeps_the_first_owner() {
    let store = SqliteStore::open_in_memory().expect("store");
    let first = store.bootstrap_owner(PASSPHRASE).expect("first bootstrap");
    match store.bootstrap_owner("another owner passphrase") {
        Err(KernelError::Unauthenticated(reason)) | Err(KernelError::Forbidden(reason)) => {
            assert!(reason.contains("already"), "{reason}");
        }
        other => panic!("a second owner must be refused, got {other:?}"),
    }
    let session = store
        .open_session(PASSPHRASE)
        .expect("first owner still works");
    assert_eq!(session.principal_id, first);
}

#[test]
fn a_weak_passphrase_is_refused_before_anything_is_stored() {
    let store = SqliteStore::open_in_memory().expect("store");
    match store.bootstrap_owner("short") {
        Err(KernelError::Forbidden(reason)) => assert!(reason.contains("15"), "{reason}"),
        other => panic!("a weak passphrase must be refused, got {other:?}"),
    }
    // Nothing was half-written: a real passphrase still bootstraps.
    store
        .bootstrap_owner(PASSPHRASE)
        .expect("bootstrap after refusal");
}

#[test]
fn the_stored_secret_is_an_argon2id_hash_of_the_passphrase() {
    let path = std::env::temp_dir().join(format!("pad-identity-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = SqliteStore::open(&path).expect("store");
    store.bootstrap_owner(PASSPHRASE).expect("bootstrap");

    // Read the column directly: the adapter must persist a PHC string, never
    // the passphrase, and never anything reversible.
    let raw = rusqlite::Connection::open(&path).expect("raw connection");
    let stored: String = raw
        .query_row("SELECT passphrase_hash FROM principal LIMIT 1", [], |row| {
            row.get(0)
        })
        .expect("stored hash");
    assert!(stored.starts_with("$argon2id$"), "{stored}");
    assert!(
        !stored.contains(PASSPHRASE),
        "the passphrase leaked: {stored}"
    );

    // The token is stored as a digest too, not as the bearer value.
    let session = store.open_session(PASSPHRASE).expect("session");
    let token_rows: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM session WHERE token_hash = ?1",
            [&session.token],
            |row| row.get(0),
        )
        .expect("token lookup");
    assert_eq!(token_rows, 0, "the bearer token must not be stored");

    drop(raw);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_right_passphrase_opens_a_session_and_the_wrong_one_does_not() {
    let store = SqliteStore::open_in_memory().expect("store");
    let owner = store.bootstrap_owner(PASSPHRASE).expect("bootstrap");

    assert!(matches!(
        store.open_session("wrong passphrase"),
        Err(KernelError::Unauthenticated(_))
    ));

    let session = store.open_session(PASSPHRASE).expect("session");
    assert_eq!(session.principal_id, owner);
    assert!(session.token.starts_with("sess_"), "{}", session.token);
    assert_eq!(
        store.authenticate(&session.token).expect("authenticate"),
        owner
    );
}

#[test]
fn closing_a_session_stops_it_authenticating() {
    let store = SqliteStore::open_in_memory().expect("store");
    store.bootstrap_owner(PASSPHRASE).expect("bootstrap");
    let session = store.open_session(PASSPHRASE).expect("session");

    store.close_session(&session.token).expect("close");
    assert!(matches!(
        store.authenticate(&session.token),
        Err(KernelError::Unauthenticated(_))
    ));

    // Closing twice is not an error: revocation is idempotent.
    store
        .close_session(&session.token)
        .expect("idempotent close");
}

#[test]
fn a_session_proves_one_principal_and_the_service_enforces_it() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let owner = store.bootstrap_owner(PASSPHRASE).expect("bootstrap");

    // No token: the service refuses before it reads the command.
    let anonymous = ApplicationService::authenticated(store.clone(), store.clone(), "");
    assert!(matches!(
        anonymous.execute(&command(&owner)),
        Err(KernelError::Unauthenticated(_))
    ));

    // A command with an invalid version and an empty payload still stops at the
    // gate: identity is checked before the envelope is read.
    let mut broken = command(&owner);
    broken.command_version = "0.0".to_string();
    broken.input = json!({});
    assert!(matches!(
        anonymous.execute(&broken),
        Err(KernelError::Unauthenticated(_))
    ));

    let session = store.open_session(PASSPHRASE).expect("session");
    let service =
        ApplicationService::authenticated(store.clone(), store.clone(), session.token.clone());

    // The session proves the owner, so a command claiming another principal is
    // refused even though the token itself is valid.
    assert!(matches!(
        service.execute(&command("owner-someone-else")),
        Err(KernelError::Forbidden(_))
    ));

    // The honest command goes through, and the store records the proven owner.
    let result = service.execute(&command(&owner)).expect("applied");
    assert_eq!(result.status, "completed");
}
