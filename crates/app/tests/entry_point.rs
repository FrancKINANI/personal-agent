//! The deployed entry point must refuse an unproven caller before it reads
//! anything the caller supplies. These tests run the real binary, so the guard
//! is pinned where it ships, not only in the kernel unit tests.

use std::io::Write;
use std::process::{Command, Output, Stdio};

const OLD_PASS: &str = "correct horse battery staple";
const NEW_PASS: &str = "a different correct horse battery staple";

fn pad() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pad-app"))
}

/// Run the real binary with the given stdin, so secret-reading paths are
/// exercised exactly as a script would drive them.
fn run(mut command: Command, stdin: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pad-app");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for pad-app")
}

fn token_from(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("not JSON: {stdout}"));
    value
        .get("token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("no token in {stdout}"))
        .to_string()
}

fn identity(db: &std::path::Path, operation: &str, stdin: &str, session: Option<&str>) -> Output {
    let mut command = pad();
    command.arg(operation).arg("--db").arg(db);
    command.env_remove("PAD_SESSION");
    if let Some(token) = session {
        command.args(["--session", token]);
    }
    run(command, stdin)
}

#[test]
fn a_command_without_a_session_is_refused_before_the_command_file_is_read() {
    let dir = std::env::temp_dir().join(format!("pad-entry-{}-no-session", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let output = pad()
        .args(["project.create", "--db"])
        .arg(dir.join("pad.db"))
        // The path does not exist: reading it first would report an invalid
        // command instead of an unauthenticated caller.
        .args(["--command", "/nonexistent/attacker-controlled.json"])
        .env_remove("PAD_SESSION")
        .output()
        .expect("run pad-app");
    assert_eq!(output.status.code(), Some(1), "a refusal exits non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"code\":\"unauthenticated\""),
        "got {stdout}"
    );
    assert!(
        !stdout.contains("invalid_envelope"),
        "the command file must not be read before identity: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_foreign_backend_is_refused_because_it_has_no_session_store() {
    let output = pad()
        .args([
            "project.create",
            "--backend",
            "postgres",
            "--command",
            "/nonexistent/attacker-controlled.json",
        ])
        .env_remove("PAD_SESSION")
        .output()
        .expect("run pad-app");
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"code\":\"forbidden\""), "got {stdout}");
    assert!(
        !stdout.contains("invalid_envelope"),
        "the command file must not be read before the backend check: {stdout}"
    );
}

#[test]
fn rotation_refuses_before_reading_either_passphrase() {
    let dir =
        std::env::temp_dir().join(format!("pad-entry-{}-rotate-precheck", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("pad.db");
    let boot = identity(&db, "owner.bootstrap", OLD_PASS, None);
    assert_eq!(boot.status.code(), Some(0));

    // Empty stdin: reading a secret first would report a missing passphrase.
    let output = identity(&db, "owner.rotate", "", None);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"code\":\"unauthenticated\""),
        "got {stdout}"
    );
    assert!(
        !stdout.contains("passphrase"),
        "the passphrase must not be read before the caller is proven: {stdout}"
    );

    let output = identity(&db, "owner.rotate", "", Some("sess_unknown"));
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("unknown session"), "got {stdout}");
    assert!(!stdout.contains("passphrase"), "got {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rotation_rehashes_the_passphrase_and_revokes_other_sessions() {
    let dir = std::env::temp_dir().join(format!("pad-entry-{}-rotate", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("pad.db");
    assert_eq!(
        identity(&db, "owner.bootstrap", OLD_PASS, None)
            .status
            .code(),
        Some(0)
    );
    let acting = token_from(&identity(&db, "session.open", OLD_PASS, None));

    let wrong = identity(
        &db,
        "owner.rotate",
        &format!("not the old passphrase\n{NEW_PASS}\n"),
        Some(&acting),
    );
    assert_eq!(wrong.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&wrong.stdout);
    assert!(stdout.contains("old passphrase"), "got {stdout}");
    // This successful re-open is also the second session rotation must revoke.
    let other = token_from(&identity(&db, "session.open", OLD_PASS, None));

    let rotated = identity(
        &db,
        "owner.rotate",
        &format!("{OLD_PASS}\n{NEW_PASS}\n"),
        Some(&acting),
    );
    assert_eq!(rotated.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&rotated.stdout);
    assert!(stdout.contains("\"status\":\"rotated\""), "got {stdout}");
    assert!(stdout.contains("\"revoked_sessions\":1"), "got {stdout}");
    assert!(
        !stdout.contains(NEW_PASS),
        "the new secret must never be echoed"
    );

    assert_eq!(
        identity(&db, "session.open", OLD_PASS, None).status.code(),
        Some(1),
        "the old passphrase must stop working"
    );
    assert_eq!(
        identity(&db, "session.open", NEW_PASS, None).status.code(),
        Some(0)
    );
    let revoked = identity(
        &db,
        "owner.rotate",
        &format!("{NEW_PASS}\n{OLD_PASS}\n"),
        Some(&other),
    );
    assert_eq!(revoked.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&revoked.stdout).contains("revoked"),
        "got {}",
        String::from_utf8_lossy(&revoked.stdout)
    );

    // The acting session survives, so it can rotate again without re-opening.
    let back = identity(
        &db,
        "owner.rotate",
        &format!("{NEW_PASS}\n{OLD_PASS}\n"),
        Some(&acting),
    );
    assert_eq!(back.status.code(), Some(0));
    assert_eq!(
        identity(&db, "session.open", OLD_PASS, None).status.code(),
        Some(0)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
