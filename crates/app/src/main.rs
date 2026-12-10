//! `pad-app` — the CLI adapter and composition root around the kernel.
//!
//! Reads one `KernelCommand` as JSON, validates it against the canonical
//! contract, applies it through the kernel and writes one JSON result to
//! stdout. It statically composes SQLite as the trusted persistence adapter;
//! this is not capability-plugin loading. Exit code: 0 applied/replayed,
//! 1 refused, 2 usage error.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use pad_domain::KernelCommand;
use pad_kernel::{ApplicationService, SessionAuthority};
use pad_store::SqliteStore;
use serde_json::{Value, json};
use std::sync::Arc;

fn usage() -> ExitCode {
    eprintln!(
        "usage: pad-app <operation> [--backend sqlite] [--db <path>]\n\
         \t[--command <file> | -] [--out <file>] [--session <token>]\n\
         \n\
         Reads a KernelCommand JSON from --command <file> (or stdin with -),\n\
         validates it and applies it. Prints the result JSON to stdout.\n\
         Every command must carry a live session: pass --session <token> or set\n\
         PAD_SESSION. A token comes from `session.open`.\n\
         \n\
         setup:  owner.bootstrap --db <path>   (passphrase on stdin)\n\
         \tsession.open --db <path>      (passphrase on stdin, prints a token)\n\
         \tsession.close --db <path>     (token on stdin, or --session)\n\
         \towner.rotate --db <path>      (old passphrase, then new one on stdin;\n\
         \t                               a live session proves the caller)\n\
         \n\
         --out writes the bytes of an `archive.create` result; the default is the\n\
         file name the kernel chose, in the current directory.\n\
         archive.inspect verifies one archive file and needs neither --db nor --command.\n\
         archive.import restores one archive file: --archive <path> with a command\n\
         whose input names mode preview|apply and the file's sha256.\n\
         --ledger <path> moves the deletion ledger; the default is <db>.deletion-ledger.\n\
         --ledger-mirror <path> copies every deletion intent to the protected target;\n\
         project.delete fails closed without it. PAD_LEDGER_MIRROR is the fallback.\n\
         backup.create --db <path> --out <file> encrypts a snapshot and its ledger.\n\
         backup.restore --backup <file> --db <path> restores into a clean location;\n\
         --newest-ledger <path> supplies a ledger newer than the backup.\n\
         --accept-embedded-ledger acknowledges that the backup's own ledger is current.\n\
         backup.prune --backup <dir> --keep-days <n> lists expired YYYY-MM-DD.padbak\n\
         generations and removes them only with --apply; the newest one is kept."
    );
    ExitCode::from(2)
}

struct Args {
    operation: String,
    backend: String,
    db: Option<String>,
    command: Option<String>,
    out: Option<String>,
    archive: Option<String>,
    backup: Option<String>,
    ledger: Option<String>,
    ledger_mirror: Option<String>,
    newest_ledger: Option<String>,
    accept_embedded_ledger: bool,
    keep_days: Option<String>,
    apply: bool,
    session: Option<String>,
}

fn parse_args() -> Result<Args, ExitCode> {
    let mut operation = None;
    let mut db = None;
    let mut backend = "sqlite".to_string();
    let mut command = None;
    let mut out = None;
    let mut archive = None;
    let mut backup = None;
    let mut ledger = None;
    let mut ledger_mirror = None;
    let mut newest_ledger = None;
    let mut accept_embedded_ledger = false;
    let mut keep_days = None;
    let mut apply = false;
    let mut session = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--db" => db = it.next(),
            "--backend" => backend = it.next().unwrap_or_default(),
            "--command" => command = it.next(),
            "--out" => out = it.next(),
            "--archive" => archive = it.next(),
            "--backup" => backup = it.next(),
            "--ledger" => ledger = it.next(),
            "--ledger-mirror" => ledger_mirror = it.next(),
            "--newest-ledger" => newest_ledger = it.next(),
            "--accept-embedded-ledger" => accept_embedded_ledger = true,
            "--keep-days" => keep_days = it.next(),
            "--apply" => apply = true,
            "--session" => session = it.next(),
            "-h" | "--help" => return Err(usage()),
            other if !other.starts_with('-') && operation.is_none() => {
                operation = Some(other.to_string());
            }
            _ => return Err(usage()),
        }
    }
    // The CLI flag wins; the environment variable keeps scripts from repeating
    // the protected path on every command.
    let ledger_mirror = ledger_mirror
        .or_else(|| std::env::var("PAD_LEDGER_MIRROR").ok())
        .filter(|value| !value.trim().is_empty());
    // Verification reads one file and touches no store, so it is the only mode
    // that needs neither a database nor a command.
    if operation.as_deref() == Some("archive.inspect") {
        return match archive.as_ref() {
            Some(path) if !path.trim().is_empty() => Ok(Args {
                operation: "archive.inspect".to_string(),
                backend,
                db,
                command,
                out,
                archive,
                backup,
                ledger,
                ledger_mirror,
                newest_ledger,
                accept_embedded_ledger,
                keep_days,
                apply,
                session,
            }),
            _ => Err(usage()),
        };
    }
    // The identity subcommands read a secret from stdin and never take a
    // command file. They are local-only because they need the SQLite store.
    if matches!(
        operation.as_deref(),
        Some("owner.bootstrap" | "owner.rotate" | "session.open" | "session.close")
    ) {
        return match (backend.as_str(), db.as_deref()) {
            ("sqlite", Some(path)) if !path.trim().is_empty() => Ok(Args {
                operation: operation.unwrap_or_default(),
                backend,
                db,
                command,
                out,
                archive,
                backup,
                ledger,
                ledger_mirror,
                newest_ledger,
                accept_embedded_ledger,
                keep_days,
                apply,
                session,
            }),
            _ => Err(usage()),
        };
    }
    // Backups are operational: they read a passphrase from stdin, never a
    // command file, and they never touch the kernel's command journal. Pruning
    // works on a directory and needs no database or passphrase.
    if matches!(
        operation.as_deref(),
        Some("backup.create" | "backup.restore" | "backup.prune")
    ) {
        let valid = if operation.as_deref() == Some("backup.prune") {
            backend == "sqlite"
                && backup
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
                && keep_days
                    .as_deref()
                    .and_then(|value| value.parse::<u64>().ok())
                    .is_some_and(|days| days > 0)
        } else {
            match (backend.as_str(), db.as_deref()) {
                ("sqlite", Some(path)) if !path.trim().is_empty() => match operation.as_deref() {
                    Some("backup.create") => {
                        out.as_deref().is_some_and(|value| !value.trim().is_empty())
                    }
                    _ => backup
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()),
                },
                _ => false,
            }
        };
        if !valid {
            return Err(usage());
        }
        return Ok(Args {
            operation: operation.unwrap_or_default(),
            backend,
            db,
            command,
            out,
            archive,
            backup,
            ledger,
            ledger_mirror,
            newest_ledger,
            accept_embedded_ledger,
            keep_days,
            apply,
            session,
        });
    }
    // Import reads the untrusted container from a file beside the command.
    if operation.as_deref() == Some("archive.import") {
        return match (backend.as_str(), db.as_deref(), archive.as_deref()) {
            ("sqlite", Some(path), Some(source))
                if !path.trim().is_empty() && !source.trim().is_empty() =>
            {
                Ok(Args {
                    operation: "archive.import".to_string(),
                    backend,
                    db,
                    command,
                    out,
                    archive,
                    backup,
                    ledger,
                    ledger_mirror,
                    newest_ledger,
                    accept_embedded_ledger,
                    keep_days,
                    apply,
                    session,
                })
            }
            _ => Err(usage()),
        };
    }
    // An empty path would open a throwaway temporary database, so the command
    // would report success without persisting anything. Refuse it instead.
    match (operation, backend.as_str()) {
        (Some(operation), "sqlite")
            if db.as_deref().is_some_and(|path| !path.trim().is_empty()) =>
        {
            Ok(Args {
                operation,
                backend,
                db,
                command,
                out,
                archive,
                backup,
                ledger,
                ledger_mirror,
                newest_ledger,
                accept_embedded_ledger,
                keep_days,
                apply,
                session,
            })
        }
        (Some(operation), "postgres") if db.is_none() => Ok(Args {
            operation,
            backend,
            db,
            command,
            out,
            archive,
            backup,
            ledger,
            ledger_mirror,
            newest_ledger,
            accept_embedded_ledger,
            keep_days,
            apply,
            session,
        }),
        _ => Err(usage()),
    }
}

/// Command envelopes are small; cap the read so a hostile file or pipe cannot
/// exhaust memory before the kernel validates it.
const MAX_COMMAND_BYTES: u64 = 1 << 20;

fn read_command(source: Option<&str>) -> Result<Value, String> {
    let mut buf = String::new();
    match source {
        Some("-") | None => {
            let stdin = std::io::stdin();
            stdin
                .lock()
                .take(MAX_COMMAND_BYTES + 1)
                .read_to_string(&mut buf)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
        }
        Some(path) => {
            let declared = std::fs::metadata(path)
                .map_err(|e| format!("cannot read {path}: {e}"))?
                .len();
            if declared > MAX_COMMAND_BYTES {
                return Err(format!(
                    "command exceeds the {MAX_COMMAND_BYTES}-byte limit"
                ));
            }
            std::fs::File::open(path)
                .map_err(|e| format!("cannot read {path}: {e}"))?
                .take(MAX_COMMAND_BYTES + 1)
                .read_to_string(&mut buf)
                .map_err(|e| format!("cannot read {path}: {e}"))?;
        }
    }
    if buf.len() as u64 > MAX_COMMAND_BYTES {
        return Err(format!(
            "command exceeds the {MAX_COMMAND_BYTES}-byte limit"
        ));
    }
    serde_json::from_str(&buf).map_err(|e| format!("command is not valid JSON: {e}"))
}

fn error_envelope(
    command_id: Option<&str>,
    operation: Option<&str>,
    code: &str,
    message: &str,
    retryable: bool,
) -> Value {
    json!({
        "status": "failed",
        "command_id": command_id.unwrap_or(""),
        "operation": operation.unwrap_or(""),
        "errors": [{
            "code": code,
            "message": message,
            "retryable": retryable,
            "correlation_id": command_id.unwrap_or("")
        }]
    })
}

/// One bounded-read failure, split by the wire code the caller should see.
struct ReadFailure {
    code: &'static str,
    message: String,
}

/// Read one untrusted archive with the kernel's ceiling applied before and
/// during the read: a file that grows cannot outrun the check.
fn read_archive_file(path: &str) -> Result<Vec<u8>, ReadFailure> {
    let limit = pad_kernel::archive::MAX_CONTAINER_BYTES;
    let declared_len = std::fs::metadata(path).map(|meta| meta.len()).ok();
    if let Some(len) = declared_len
        && len > limit
    {
        return Err(ReadFailure {
            code: "archive_rejected",
            message: format!("the container is {len} bytes, above the {limit}-byte limit"),
        });
    }
    let file = std::fs::File::open(path).map_err(|error| ReadFailure {
        code: "dependency_unavailable",
        message: format!("cannot read {path}: {error}"),
    })?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ReadFailure {
            code: "dependency_unavailable",
            message: format!("cannot read {path}: {error}"),
        })?;
    Ok(bytes)
}

/// Verify one archive file. Reads bytes and reports; the store is never opened.
fn inspect_archive(path: &str) -> ExitCode {
    let bytes = match read_archive_file(path) {
        Ok(bytes) => bytes,
        Err(failure) => {
            let out = error_envelope(
                Some(""),
                Some("archive.inspect"),
                failure.code,
                &failure.message,
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };
    match pad_kernel::archive::inspect(&bytes) {
        Ok(report) => {
            println!(
                "{}",
                json!({
                    "status": "verified",
                    "operation": "archive.inspect",
                    "archive": report,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            let out = error_envelope(
                Some(""),
                Some("archive.inspect"),
                error.code(),
                &error.to_string(),
                error.retryable(),
            );
            println!("{out}");
            ExitCode::from(1)
        }
    }
}

/// Read one secret from stdin. In a terminal the prompt is written without
/// echo; with piped input it is read as one line. The secret never appears in
/// `argv`, where any local process could read it from the process list.
fn read_secret(what: &str) -> Result<String, String> {
    use std::io::IsTerminal;
    let value = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{what}: "))
            .map_err(|error| format!("cannot read the {what}: {error}"))?
    } else {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|error| format!("cannot read the {what}: {error}"))?;
        line
    };
    let value = value.trim_end_matches(['\r', '\n']).to_string();
    if value.is_empty() {
        return Err(format!("no {what} was provided"));
    }
    Ok(value)
}

/// Report one identity operation's failure in the same envelope as a command.
fn local_failure(operation: &str, error: &pad_domain::KernelError) -> ExitCode {
    let out = error_envelope(
        Some(""),
        Some(operation),
        error.code(),
        &error.to_string(),
        error.retryable(),
    );
    println!("{out}");
    ExitCode::from(1)
}

/// Create the single local owner. The passphrase is read from stdin and only
/// its Argon2id hash is stored.
fn bootstrap_owner(db: &str) -> ExitCode {
    let passphrase = match read_secret("owner passphrase") {
        Ok(value) => value,
        Err(message) => {
            let out = error_envelope(
                Some(""),
                Some("owner.bootstrap"),
                "invalid_envelope",
                &message,
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };
    let store = match SqliteStore::open(db) {
        Ok(store) => store,
        Err(error) => return local_failure("owner.bootstrap", &error),
    };
    match store.bootstrap_owner(&passphrase) {
        Ok(principal_id) => {
            println!(
                "{}",
                json!({
                    "status": "bootstrapped",
                    "operation": "owner.bootstrap",
                    "principal_id": principal_id,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("owner.bootstrap", &error),
    }
}

/// Verify the passphrase and print a fresh opaque session token.
fn open_session(db: &str) -> ExitCode {
    let passphrase = match read_secret("owner passphrase") {
        Ok(value) => value,
        Err(message) => {
            let out = error_envelope(
                Some(""),
                Some("session.open"),
                "invalid_envelope",
                &message,
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };
    let store = match SqliteStore::open(db) {
        Ok(store) => store,
        Err(error) => return local_failure("session.open", &error),
    };
    match store.open_session(&passphrase) {
        Ok(session) => {
            println!(
                "{}",
                json!({
                    "status": "opened",
                    "operation": "session.open",
                    "principal_id": session.principal_id,
                    "token": session.token,
                    "expires_at": session.expires_at,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("session.open", &error),
    }
}

/// Replace the owner passphrase.
///
/// The acting session is resolved from `--session` or `PAD_SESSION` and is
/// checked by the store before any secret is read, so an unproven caller
/// cannot make the CLI consume two lines of attacker-supplied stdin. The old
/// passphrase is re-proved inside the same transaction that installs the new
/// hash and revokes the owner's other sessions.
fn rotate_owner(db: &str, session: Option<&str>) -> ExitCode {
    let token = match session {
        Some(token) if !token.trim().is_empty() => token.to_string(),
        _ => std::env::var("PAD_SESSION").unwrap_or_default(),
    };
    if token.trim().is_empty() {
        let out = error_envelope(
            Some(""),
            Some("owner.rotate"),
            "unauthenticated",
            "no session token; run `session.open` and pass --session or set PAD_SESSION",
            false,
        );
        println!("{out}");
        return ExitCode::from(1);
    }
    let store = match SqliteStore::open(db) {
        Ok(store) => store,
        Err(error) => return local_failure("owner.rotate", &error),
    };
    // Prove the caller before consuming two lines of stdin: an unproven caller
    // must not be able to make the CLI read secrets on its behalf. The store
    // proves the session again inside the rotation transaction.
    if let Err(error) = store.authenticate(&token) {
        return local_failure("owner.rotate", &error);
    }
    let old = match read_secret("old owner passphrase") {
        Ok(value) => value,
        Err(message) => return secret_failure("owner.rotate", &message),
    };
    let new = match read_secret("new owner passphrase") {
        Ok(value) => value,
        Err(message) => return secret_failure("owner.rotate", &message),
    };
    match store.rotate_passphrase(&token, &old, &new) {
        Ok(rotation) => {
            println!(
                "{}",
                json!({
                    "status": "rotated",
                    "operation": "owner.rotate",
                    "principal_id": rotation.principal_id,
                    "revoked_sessions": rotation.revoked_sessions,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("owner.rotate", &error),
    }
}

/// Report a refused secret read before any store work starts.
fn secret_failure(operation: &str, message: &str) -> ExitCode {
    let out = error_envelope(
        Some(""),
        Some(operation),
        "invalid_envelope",
        message,
        false,
    );
    println!("{out}");
    ExitCode::from(1)
}

/// Revoke a session. The token is read from `--session` or stdin.
fn close_session(db: &str, session: Option<&str>) -> ExitCode {
    let token = match session {
        Some(token) if !token.trim().is_empty() => token.to_string(),
        _ => match read_secret("session token") {
            Ok(value) => value,
            Err(message) => {
                let out = error_envelope(
                    Some(""),
                    Some("session.close"),
                    "invalid_envelope",
                    &message,
                    false,
                );
                println!("{out}");
                return ExitCode::from(1);
            }
        },
    };
    let store = match SqliteStore::open(db) {
        Ok(store) => store,
        Err(error) => return local_failure("session.close", &error),
    };
    match store.close_session(&token) {
        Ok(()) => {
            println!(
                "{}",
                json!({"status": "closed", "operation": "session.close"})
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("session.close", &error),
    }
}

/// List, and optionally remove, expired daily backup generations.
///
/// The command is a preview unless `--apply` is present. It never deletes the
/// newest generation and never follows a name it did not create itself.
fn backup_prune(dir: &str, keep_days: &str, apply: bool) -> ExitCode {
    let days: u64 = keep_days.parse().expect("validated by the parser");
    match pad_store::backup::prune_backups(std::path::Path::new(dir), days, apply) {
        Ok(outcome) => {
            let paths = |items: &[std::path::PathBuf]| {
                items
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
            };
            let out = json!({
                "operation": "backup.prune",
                "status": if apply { "pruned" } else { "preview" },
                "keep_days": days,
                "kept": paths(&outcome.kept),
                "expired": paths(&outcome.expired),
            });
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("backup.prune", &error),
    }
}

/// Write an encrypted backup and print its manifest. The passphrase is read
/// from stdin; the backup target must not already exist.
fn backup_create(db: &str, ledger: Option<&str>, out: &str) -> ExitCode {
    let passphrase = match read_secret("backup passphrase") {
        Ok(value) => value,
        Err(message) => {
            let out = error_envelope(
                Some(""),
                Some("backup.create"),
                "invalid_envelope",
                &message,
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };
    let ledger = ledger
        .map(PathBuf::from)
        .unwrap_or_else(|| pad_store::default_ledger_path(std::path::Path::new(db)));
    match pad_store::backup::create_backup(
        std::path::Path::new(db),
        &ledger,
        std::path::Path::new(out),
        &passphrase,
    ) {
        Ok(manifest) => {
            let bytes = std::fs::metadata(out).map(|meta| meta.len()).unwrap_or(0);
            println!(
                "{}",
                json!({
                    "status": "created",
                    "operation": "backup.create",
                    "backup": {
                        "path": out,
                        "bytes": bytes,
                        "format": manifest.format,
                        "created_at": manifest.created_at,
                        "database_sha256": manifest.database_sha256,
                        "ledger_sha256": manifest.ledger_sha256,
                        "ledger_sequence": manifest.ledger_sequence,
                    }
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("backup.create", &error),
    }
}

/// Restore an encrypted backup into a clean location. A newer ledger may be
/// supplied when deletions happened after the backup was written.
fn backup_restore(
    backup: &str,
    db: &str,
    ledger: Option<&str>,
    newest_ledger: Option<&str>,
    accept_embedded: bool,
) -> ExitCode {
    let passphrase = match read_secret("backup passphrase") {
        Ok(value) => value,
        Err(message) => {
            let out = error_envelope(
                Some(""),
                Some("backup.restore"),
                "invalid_envelope",
                &message,
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };
    let ledger = ledger
        .map(PathBuf::from)
        .unwrap_or_else(|| pad_store::default_ledger_path(std::path::Path::new(db)));
    let newest = newest_ledger.map(std::path::Path::new);
    match pad_store::backup::restore_backup(
        std::path::Path::new(backup),
        std::path::Path::new(db),
        &ledger,
        &passphrase,
        newest,
        accept_embedded,
    ) {
        Ok(outcome) => {
            println!(
                "{}",
                json!({
                    "status": "restored",
                    "operation": "backup.restore",
                    "database": db,
                    "ledger": ledger,
                    "backup": {
                        "format": outcome.manifest.format,
                        "created_at": outcome.manifest.created_at,
                        "database_sha256": outcome.manifest.database_sha256,
                        "ledger_sha256": outcome.manifest.ledger_sha256,
                        "ledger_sequence": outcome.manifest.ledger_sequence,
                    },
                    "workflows": outcome.workflows,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => local_failure("backup.restore", &error),
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(code) => return code,
    };
    if args.operation == "backup.prune" {
        return backup_prune(
            args.backup.as_deref().expect("validated by the parser"),
            args.keep_days.as_deref().expect("validated by the parser"),
            args.apply,
        );
    }
    if args.operation == "backup.create" {
        return backup_create(
            args.db.as_deref().expect("validated by the parser"),
            args.ledger.as_deref(),
            args.out.as_deref().expect("validated by the parser"),
        );
    }
    if args.operation == "backup.restore" {
        return backup_restore(
            args.backup.as_deref().expect("validated by the parser"),
            args.db.as_deref().expect("validated by the parser"),
            args.ledger.as_deref(),
            args.newest_ledger.as_deref(),
            args.accept_embedded_ledger,
        );
    }
    if args.operation == "archive.inspect" {
        return inspect_archive(args.archive.as_deref().expect("validated by the parser"));
    }
    if args.operation == "owner.bootstrap" {
        return bootstrap_owner(args.db.as_deref().expect("validated by the parser"));
    }
    if args.operation == "owner.rotate" {
        return rotate_owner(
            args.db.as_deref().expect("validated by the parser"),
            args.session.as_deref(),
        );
    }
    if args.operation == "session.open" {
        return open_session(args.db.as_deref().expect("validated by the parser"));
    }
    if args.operation == "session.close" {
        return close_session(
            args.db.as_deref().expect("validated by the parser"),
            args.session.as_deref(),
        );
    }

    // Identity and backend are established before the command file is read:
    // the operation comes from the command line, so an unauthenticated caller
    // must not be able to make the CLI parse attacker-controlled JSON.
    // A remote PostgreSQL target has no session table, so it cannot
    // authenticate a caller and must not run commands unauthenticated.
    if args.backend != "sqlite" {
        let out = error_envelope(
            None,
            Some(&args.operation),
            "forbidden",
            "the PostgreSQL backend has no session store; identity is local SQLite only",
            false,
        );
        println!("{out}");
        return ExitCode::from(1);
    }
    // The token travels beside the command, never inside it: a command that
    // could carry its own proof would be able to forge it. `--session` is
    // visible in the process list, so the environment variable is preferred
    // for anything scripted.
    let token = args
        .session
        .clone()
        .or_else(|| std::env::var("PAD_SESSION").ok())
        .unwrap_or_default();
    if token.is_empty() {
        let out = error_envelope(
            None,
            Some(&args.operation),
            "unauthenticated",
            "no session token; run `session.open` and pass --session or set PAD_SESSION",
            false,
        );
        println!("{out}");
        return ExitCode::from(1);
    }

    let raw = match read_command(args.command.as_deref()) {
        Ok(v) => v,
        Err(message) => {
            let out = error_envelope(None, None, "invalid_envelope", &message, false);
            println!("{out}");
            return ExitCode::from(1);
        }
    };

    let command_id = raw
        .get("command_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let operation = raw
        .get("operation")
        .and_then(Value::as_str)
        .map(str::to_string);

    let command: KernelCommand = match serde_json::from_value(raw) {
        Ok(c) => c,
        Err(e) => {
            let out = error_envelope(
                command_id.as_deref(),
                operation.as_deref(),
                "invalid_envelope",
                &e.to_string(),
                false,
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };

    // The CLI operation argument must agree with the command's own operation.
    if command.operation != args.operation {
        let out = error_envelope(
            Some(&command.command_id),
            Some(&command.operation),
            "invalid_envelope",
            "operation argument does not match command operation",
            false,
        );
        println!("{out}");
        return ExitCode::from(1);
    }

    // The backend and the token were checked before the command was read.
    let db = args.db.as_deref().unwrap_or_default();
    let default_ledger;
    let ledger = match args.ledger.as_deref() {
        Some(path) => Some(std::path::Path::new(path)),
        None if args.ledger_mirror.is_some() => {
            default_ledger = pad_store::default_ledger_path(std::path::Path::new(db));
            Some(default_ledger.as_path())
        }
        None => None,
    };
    let mirror = args.ledger_mirror.as_deref().map(std::path::Path::new);
    let opened = match (ledger, mirror) {
        (None, None) => SqliteStore::open(db),
        (ledger, mirror) => SqliteStore::open_with_ledger_and_mirror(db, ledger, mirror),
    };
    let store = match opened {
        Ok(store) => Arc::new(store),
        Err(e) => {
            let out = error_envelope(
                Some(&command.command_id),
                Some(&command.operation),
                e.code(),
                &e.to_string(),
                e.retryable(),
            );
            println!("{out}");
            return ExitCode::from(1);
        }
    };

    // `authenticated` is the whole gate: the kernel refuses any command whose
    // principal this session does not prove, before it reads the payload.
    let service = ApplicationService::authenticated(store.clone(), store.clone(), token);
    let outcome = if command.operation == "archive.import" {
        let path = args.archive.as_deref().expect("validated by the parser");
        match read_archive_file(path) {
            Ok(bytes) => service.import_archive(&command, &bytes),
            Err(failure) => {
                let out = error_envelope(
                    Some(&command.command_id),
                    Some(&command.operation),
                    failure.code,
                    &failure.message,
                    false,
                );
                println!("{out}");
                return ExitCode::from(1);
            }
        }
    } else {
        service.execute(&command)
    };
    match outcome {
        Ok(result) => {
            // The archive is bytes, not JSON: it goes to `--out`, and stdout
            // only carries its identity so a caller can record the digest.
            let archive = match result.archive {
                Some(document) => {
                    let path = args
                        .out
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from(&document.file_name));
                    if let Err(error) = std::fs::write(&path, &document.bytes) {
                        let out = error_envelope(
                            Some(&result.command_id),
                            Some(&result.operation),
                            "storage_unavailable",
                            &format!("cannot write archive {}: {error}", path.display()),
                            false,
                        );
                        println!("{out}");
                        return ExitCode::from(1);
                    }
                    Some(json!({
                        "file_name": document.file_name,
                        "path": path.display().to_string(),
                        "sha256": document.sha256,
                        "bytes": document.bytes.len(),
                    }))
                }
                None => None,
            };
            let out = json!({
                "status": result.status,
                "command_id": result.command_id,
                "operation": result.operation,
                "workflow_id": result.workflow_id,
                "new_revision": result.new_revision,
                "event_id": result.event_id,
                "replayed": result.replayed,
                "state": result.state,
                "task": result.task,
                "workflows": result.workflows,
                "next_cursor": result.next_cursor,
                "export": result.export,
                "approval": result.approval,
                "archive": archive,
                "archive_import": result.archive_import,
                "deletion": result.deletion,
            });
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let out = error_envelope(
                Some(&command.command_id),
                Some(&command.operation),
                err.code(),
                &err.to_string(),
                err.retryable(),
            );
            println!("{out}");
            ExitCode::from(1)
        }
    }
}
