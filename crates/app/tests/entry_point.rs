//! The deployed entry point must refuse an unproven caller before it reads
//! anything the caller supplies. These tests run the real binary, so the guard
//! is pinned where it ships, not only in the kernel unit tests.

use std::process::Command;

fn pad() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pad-app"))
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
