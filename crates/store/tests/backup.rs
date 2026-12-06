//! An encrypted backup carries the database and its deletion ledger, and a
//! restore into a clean location applies the newest ledger before serving.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{Harness, create_with_history};
use pad_domain::KernelError;
use pad_kernel::{ApplicationService, SessionAuthority, Store};
use pad_store::SqliteStore;
use pad_store::backup::{create_backup, restore_backup};
use serde_json::json;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pad-backup-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn store_at(dir: &Path) -> (Arc<SqliteStore>, PathBuf, PathBuf) {
    let db = dir.join("pad.db");
    let ledger = dir.join("ledger.jsonl");
    let mirror = dir.join("ledger.mirror.jsonl");
    let store = Arc::new(
        SqliteStore::open_with_ledger_and_mirror(&db, Some(&ledger), Some(&mirror))
            .expect("open store"),
    );
    (store, db, ledger)
}

fn delete_command(
    command_id: &str,
    workflow_id: &str,
    approval_id: &str,
) -> pad_domain::KernelCommand {
    serde_json::from_value(json!({
        "command_version": "1.0",
        "command_id": command_id,
        "request_id": format!("req-{command_id}"),
        "principal_id": "owner-0001",
        "operation": "project.delete",
        "workflow_id": workflow_id,
        "expected_revision": 3,
        "input": { "confirmation_id": approval_id },
        "source_refs": [],
        "trace_id": format!("trace-{command_id}")
    }))
    .expect("valid project.delete command")
}

fn approve(service: &ApplicationService<Arc<SqliteStore>>, workflow_id: &str) -> String {
    service
        .execute(
            &serde_json::from_value(json!({
                "command_version": "1.0",
                "command_id": format!("cmd-approve-{workflow_id}"),
                "request_id": format!("req-approve-{workflow_id}"),
                "principal_id": "owner-0001",
                "operation": "approval.issue",
                "workflow_id": workflow_id,
                "expected_revision": 3,
                "input": {},
                "source_refs": [],
                "trace_id": format!("trace-approve-{workflow_id}")
            }))
            .expect("approval command"),
        )
        .expect("issue approval")
        .approval
        .expect("approval")
        .approval_id
}

#[test]
fn a_backup_round_trips_to_a_clean_location() {
    let dir = temp_dir("roundtrip");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    let manifest =
        create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");
    assert_eq!(manifest.ledger_sequence, 0);
    let bytes = std::fs::read(&backup).expect("backup bytes");
    assert!(
        !bytes
            .windows(b"Reconcile".len())
            .any(|window| window == b"Reconcile"),
        "the backup does not expose business text"
    );

    let restored_dir = dir.join("restored");
    std::fs::create_dir_all(&restored_dir).expect("restored dir");
    let restored_db = restored_dir.join("pad.db");
    let restored_ledger = restored_dir.join("ledger.jsonl");
    let outcome = restore_backup(
        &backup,
        &restored_db,
        &restored_ledger,
        "backup passphrase",
        None,
        true,
    )
    .expect("restore backup");
    assert_eq!(outcome.manifest.ledger_sequence, 0);

    let restored = SqliteStore::open_with_ledger(&restored_db, Some(&restored_ledger))
        .expect("open restored store");
    let workflow = restored
        .get_workflow("owner-0001", &workflow_id)
        .expect("read")
        .expect("workflow");
    assert_eq!(workflow.title, "Ledger");
}

#[test]
fn a_backup_applies_its_own_ledger_when_the_snapshot_predates_a_deletion() {
    let dir = temp_dir("embedded");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    // The crash window: the intent is durable, the snapshot still holds the
    // workflow, and the backup must carry the intent so a restore finishes it.
    let command = delete_command("cmd-crash", &workflow_id, &approval);
    let intent = json!({
        "kind": "intent",
        "sequence": 1,
        "workflow_id": workflow_id,
        "command_id": "cmd-crash",
        "fingerprint": command.fingerprint(),
        "expected_revision": 3,
        "recorded_at": "2026-12-05T00:00:00Z"
    });
    std::fs::write(&ledger, format!("{intent}\n")).expect("write intent");
    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");
    drop(h);
    drop(store);

    let restored_dir = dir.join("restored");
    std::fs::create_dir_all(&restored_dir).expect("restored dir");
    let restored_db = restored_dir.join("pad.db");
    let restored_ledger = restored_dir.join("ledger.jsonl");
    let outcome = restore_backup(
        &backup,
        &restored_db,
        &restored_ledger,
        "backup passphrase",
        None,
        true,
    )
    .expect("restore backup");
    assert_eq!(outcome.manifest.ledger_sequence, 1);

    let restored = SqliteStore::open_with_ledger(&restored_db, Some(&restored_ledger))
        .expect("open restored store");
    assert!(
        restored
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_none(),
        "the embedded ledger purges the deleted workflow"
    );
    let conn = rusqlite::Connection::open(&restored_db).expect("reopen");
    let tombstones: i64 = conn
        .query_row("SELECT COUNT(*) FROM deletion_tombstone", [], |row| {
            row.get(0)
        })
        .expect("tombstones");
    assert_eq!(tombstones, 1);
}

#[test]
fn a_newer_external_ledger_is_applied_and_an_older_one_is_refused() {
    let dir = temp_dir("external");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let approval = approve(&h.service, &workflow_id);

    // The backup already records one deletion, so its ledger high-water is 1.
    let first = create_with_history(&h, "first", "owner-0001");
    let first_approval = approve(&h.service, &first);
    h.service
        .execute(&delete_command("cmd-first", &first, &first_approval))
        .expect("delete first");
    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");

    // A later deletion makes the external ledger strictly newer than the backup.
    h.service
        .execute(&delete_command("cmd-later", &workflow_id, &approval))
        .expect("delete later");
    drop(h);
    drop(store);

    let restored_dir = dir.join("restored");
    std::fs::create_dir_all(&restored_dir).expect("restored dir");
    let restored_db = restored_dir.join("pad.db");
    let restored_ledger = restored_dir.join("ledger.jsonl");
    let outcome = restore_backup(
        &backup,
        &restored_db,
        &restored_ledger,
        "backup passphrase",
        Some(&ledger),
        true,
    )
    .expect("restore with the newest ledger");
    assert_eq!(outcome.manifest.ledger_sequence, 1);

    let restored = SqliteStore::open_with_ledger(&restored_db, Some(&restored_ledger))
        .expect("open restored store");
    assert!(
        restored
            .get_workflow("owner-0001", &workflow_id)
            .expect("read")
            .is_none(),
        "the newer ledger purges the workflow deleted after the backup"
    );

    // An external ledger older than the backup's high-water mark is not
    // authoritative and must not be used.
    let older = dir.join("older.jsonl");
    std::fs::write(&older, "").expect("empty ledger");
    let refused_dir = dir.join("refused");
    std::fs::create_dir_all(&refused_dir).expect("refused dir");
    let refused = restore_backup(
        &backup,
        &refused_dir.join("pad.db"),
        &refused_dir.join("ledger.jsonl"),
        "backup passphrase",
        Some(&older),
        true,
    );
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
}

#[test]
fn restoring_without_acknowledging_the_embedded_ledger_is_refused() {
    let dir = temp_dir("embedded");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");
    let target = dir.join("target");
    std::fs::create_dir_all(&target).expect("target");
    let target_db = target.join("pad.db");
    let target_ledger = target.join("ledger.jsonl");

    let refused = restore_backup(
        &backup,
        &target_db,
        &target_ledger,
        "backup passphrase",
        None,
        false,
    );
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
    assert!(
        !target_db.exists(),
        "no database is written without a choice"
    );
    assert!(
        !target_ledger.exists(),
        "no ledger is written without a choice"
    );
}

#[test]
fn a_wrong_passphrase_or_a_tampered_backup_is_refused() {
    let dir = temp_dir("tamper");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");

    let target = dir.join("wrong");
    std::fs::create_dir_all(&target).expect("target");
    let wrong = restore_backup(
        &backup,
        &target.join("pad.db"),
        &target.join("ledger.jsonl"),
        "wrong passphrase",
        None,
        true,
    );
    assert!(
        matches!(wrong, Err(KernelError::DependencyUnavailable(_))),
        "got {wrong:?}"
    );

    let mut bytes = std::fs::read(&backup).expect("backup bytes");
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    let tampered = dir.join("tampered.padbak");
    std::fs::write(&tampered, &bytes).expect("tampered backup");
    let target = dir.join("tampered-target");
    std::fs::create_dir_all(&target).expect("target");
    let refused = restore_backup(
        &tampered,
        &target.join("pad.db"),
        &target.join("ledger.jsonl"),
        "backup passphrase",
        None,
        true,
    );
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
}

#[test]
fn a_restore_invalidates_sessions_and_pending_approvals() {
    let dir = temp_dir("authority");
    let (store, db, ledger) = store_at(&dir);
    store
        .bootstrap_owner("correct horse battery staple")
        .expect("bootstrap");
    let session = store
        .open_session("correct horse battery staple")
        .expect("session");
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    let workflow_id = create_with_history(&h, "own", "owner-0001");
    let _approval = approve(&h.service, &workflow_id);
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");
    let restored_dir = dir.join("restored");
    std::fs::create_dir_all(&restored_dir).expect("restored dir");
    let restored_db = restored_dir.join("pad.db");
    let restored_ledger = restored_dir.join("ledger.jsonl");
    restore_backup(
        &backup,
        &restored_db,
        &restored_ledger,
        "backup passphrase",
        None,
        true,
    )
    .expect("restore backup");

    let restored = SqliteStore::open_with_ledger(&restored_db, Some(&restored_ledger))
        .expect("open restored store");
    assert!(
        restored.authenticate(&session.token).is_err(),
        "a session from the snapshot is not live after a restore"
    );
    let conn = rusqlite::Connection::open(&restored_db).expect("reopen");
    let (live_sessions, pending): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM session WHERE revoked_at IS NULL), \
                    (SELECT COUNT(*) FROM approval WHERE status = 'pending')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counts");
    assert_eq!(live_sessions, 0);
    assert_eq!(pending, 0);
    let status: String = conn
        .query_row("SELECT status FROM approval LIMIT 1", [], |row| row.get(0))
        .expect("approval");
    assert_eq!(status, "expired");
}

#[test]
fn a_restore_refuses_to_overwrite_an_existing_target() {
    let dir = temp_dir("exists");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");

    let outcome = restore_backup(&backup, &db, &ledger, "backup passphrase", None, true);
    assert!(
        matches!(outcome, Err(KernelError::DependencyUnavailable(_))),
        "got {outcome:?}"
    );
}

#[test]
fn the_manifest_describes_the_encrypted_container() {
    let dir = temp_dir("manifest");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    let manifest =
        create_backup(&db, &ledger, &backup, "backup passphrase").expect("create backup");
    assert_eq!(manifest.format, "pad-backup/1");
    assert!(
        manifest.database_sha256.starts_with("sha256:")
            && manifest.ledger_sha256.starts_with("sha256:")
    );
    assert!(manifest.created_at.ends_with('Z'));
    let bytes = std::fs::read(&backup).expect("backup bytes");
    assert_eq!(&bytes[..8], b"PADBAK01");
    assert_eq!(manifest.ledger_sequence, 0);
}

#[test]
fn a_short_backup_passphrase_is_refused() {
    let dir = temp_dir("short");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    let backup = dir.join("instance.padbak");
    let refused = create_backup(&db, &ledger, &backup, "short");
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
    assert!(!backup.exists());
}

#[test]
fn a_concurrent_deletion_never_leaves_a_backup_without_evidence() {
    use std::thread;

    // A stress check, not a deterministic interleaving: whichever side wins, a
    // backup whose snapshot no longer shows the workflow must carry the ledger
    // record that explains where it went.
    for _ in 0..4 {
        let dir = temp_dir("concurrent-evidence");
        let (store, db, ledger) = store_at(&dir);
        let service = ApplicationService::unauthenticated(store.clone());
        let h = Harness {
            store: store.clone(),
            service,
        };
        let workflow_id = create_with_history(&h, "own", "owner-0001");
        let approval = approve(&h.service, &workflow_id);
        drop(h);

        let deleter = {
            let store = store.clone();
            let workflow_id = workflow_id.clone();
            let approval = approval.clone();
            thread::spawn(move || {
                let command = delete_command("cmd-race", &workflow_id, &approval);
                ApplicationService::unauthenticated(store).execute(&command)
            })
        };
        let backer = {
            let db = db.clone();
            let ledger = ledger.clone();
            let backup = dir.join("race.padbak");
            thread::spawn(move || create_backup(&db, &ledger, &backup, "backup passphrase"))
        };

        deleter.join().expect("delete thread").expect("delete");
        backer.join().expect("backup thread").expect("backup");

        let restored_dir = dir.join("restored");
        std::fs::create_dir_all(&restored_dir).expect("restored dir");
        let outcome = restore_backup(
            &dir.join("race.padbak"),
            &restored_dir.join("pad.db"),
            &restored_dir.join("ledger.jsonl"),
            "backup passphrase",
            None,
            true,
        )
        .expect("restore");
        if outcome.workflows == 0 {
            assert!(
                outcome.manifest.ledger_sequence >= 1,
                "a backup with no workflow must record why it is gone"
            );
        }
    }
}

#[test]
fn a_backup_above_the_size_limit_is_refused_before_reading() {
    let dir = temp_dir("oversize");
    let backup = dir.join("big.padbak");
    // A sparse file is large by metadata but costs no disk blocks; the length
    // check must reject it before the file is read into memory.
    let file = std::fs::File::create(&backup).expect("create sparse backup");
    file.set_len((1u64 << 30) + 1).expect("make it oversize");
    drop(file);

    let target = dir.join("target");
    std::fs::create_dir_all(&target).expect("target");
    let target_db = target.join("pad.db");
    let target_ledger = target.join("ledger.jsonl");
    let refused = restore_backup(
        &backup,
        &target_db,
        &target_ledger,
        "backup passphrase",
        None,
        true,
    );
    match refused {
        Err(KernelError::DependencyUnavailable(message)) => {
            assert!(message.contains("above the"), "got {message}")
        }
        other => panic!("an oversize backup must be refused before reading, got {other:?}"),
    }
    assert!(!target_db.exists());
}

#[test]
fn a_failed_backup_leaves_no_target() {
    let dir = temp_dir("failed-create");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    // A target whose directory does not exist fails, and the atomic write must
    // not leave a partial file behind.
    let target = dir.join("missing").join("instance.padbak");
    let refused = create_backup(&db, &ledger, &target, "backup passphrase");
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
    assert!(!target.exists());
}

#[test]
fn a_backup_with_a_corrupt_ledger_is_refused() {
    let dir = temp_dir("corrupt");
    let (store, db, ledger) = store_at(&dir);
    let service = ApplicationService::unauthenticated(store.clone());
    let h = Harness {
        store: store.clone(),
        service,
    };
    create_with_history(&h, "own", "owner-0001");
    drop(h);
    drop(store);

    std::fs::write(&ledger, "not a ledger record\n").expect("corrupt ledger");
    let backup = dir.join("instance.padbak");
    let refused = create_backup(&db, &ledger, &backup, "backup passphrase");
    assert!(
        matches!(refused, Err(KernelError::DependencyUnavailable(_))),
        "got {refused:?}"
    );
    assert!(!backup.exists(), "a refused backup leaves no file");
}
