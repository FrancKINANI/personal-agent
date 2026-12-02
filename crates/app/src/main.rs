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
use pad_kernel::{ApplicationService, Store};
use pad_store::{PostgresStore, SqliteStore};
use serde_json::{Value, json};
use std::sync::Arc;

fn usage() -> ExitCode {
    eprintln!(
        "usage: pad-app <operation> [--backend sqlite|postgres] [--db <path>]\n\
         \t[--command <file> | -] [--out <file>]\n\
         \n\
         Reads a KernelCommand JSON from --command <file> (or stdin with -),\n\
         validates it and applies it. Prints the result JSON to stdout.\n\
         SQLite uses --db <path>. PostgreSQL uses the DATABASE_URL environment variable.\n\
         --out writes the bytes of an `archive.create` result; the default is the\n\
         file name the kernel chose, in the current directory.\n\
         archive.inspect verifies one archive file and needs neither --db nor --command."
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
}

fn parse_args() -> Result<Args, ExitCode> {
    let mut operation = None;
    let mut db = None;
    let mut backend = "sqlite".to_string();
    let mut command = None;
    let mut out = None;
    let mut archive = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--db" => db = it.next(),
            "--backend" => backend = it.next().unwrap_or_default(),
            "--command" => command = it.next(),
            "--out" => out = it.next(),
            "--archive" => archive = it.next(),
            "-h" | "--help" => return Err(usage()),
            other if !other.starts_with('-') && operation.is_none() => {
                operation = Some(other.to_string());
            }
            _ => return Err(usage()),
        }
    }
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
            }),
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
            })
        }
        (Some(operation), "postgres") if db.is_none() => Ok(Args {
            operation,
            backend,
            db,
            command,
            out,
            archive,
        }),
        _ => Err(usage()),
    }
}

fn read_command(source: Option<&str>) -> Result<Value, String> {
    let mut buf = String::new();
    match source {
        Some("-") | None => {
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
        }
        Some(path) => {
            buf = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        }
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

/// Verify one archive file. Reads bytes and reports; the store is never opened.
fn inspect_archive(path: &str) -> ExitCode {
    // The file is untrusted, so it is never read whole before a bound applies:
    // the size is checked first, then the read itself stops one byte past the
    // kernel's ceiling so a file that grows cannot outrun the check.
    let limit = pad_kernel::archive::MAX_CONTAINER_BYTES;
    let declared_len = std::fs::metadata(path).map(|meta| meta.len()).ok();
    if let Some(len) = declared_len
        && len > limit
    {
        let out = error_envelope(
            Some(""),
            Some("archive.inspect"),
            "archive_rejected",
            &format!("the container is {len} bytes, above the {limit}-byte limit"),
            false,
        );
        println!("{out}");
        return ExitCode::from(1);
    }
    let bytes = match std::fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            match file.take(limit + 1).read_to_end(&mut bytes) {
                Ok(_) => bytes,
                Err(error) => {
                    let out = error_envelope(
                        Some(""),
                        Some("archive.inspect"),
                        "dependency_unavailable",
                        &format!("cannot read {path}: {error}"),
                        false,
                    );
                    println!("{out}");
                    return ExitCode::from(1);
                }
            }
        }
        Err(error) => {
            let out = error_envelope(
                Some(""),
                Some("archive.inspect"),
                "dependency_unavailable",
                &format!("cannot read {path}: {error}"),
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

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(code) => return code,
    };
    if args.operation == "archive.inspect" {
        return inspect_archive(args.archive.as_deref().expect("validated by the parser"));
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

    let store: Result<Arc<dyn Store>, pad_domain::KernelError> = match args.backend.as_str() {
        "sqlite" => SqliteStore::open(args.db.as_deref().unwrap_or_default())
            .map(|store| Arc::new(store) as Arc<dyn Store>),
        "postgres" => std::env::var("DATABASE_URL")
            .map_err(|_| {
                pad_domain::KernelError::StorageUnavailable(
                    "DATABASE_URL must be set when --backend postgres is selected".into(),
                )
            })
            .and_then(|url| PostgresStore::connect(&url))
            .map(|store| Arc::new(store) as Arc<dyn Store>),
        _ => unreachable!("backend validated by argument parser"),
    };
    let store = match store {
        Ok(store) => store,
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

    let service = ApplicationService::new(store);
    match service.execute(&command) {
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
