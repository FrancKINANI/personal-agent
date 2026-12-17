//! `pad-web` — the loopback-only owner interface.
//!
//! Binds `127.0.0.1` only, opens the SQLite store (running migrations) and
//! serves server-rendered pages until interrupted. The port is configurable;
//! the interface is not. No secret is printed or logged.

use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;

use pad_store::SqliteStore;
use pad_web::{Web, serve};

fn usage() -> ExitCode {
    eprintln!(
        "usage: pad-web --db <path> [--port <1-65535>]\n\
         \t[--ledger <path>] [--ledger-mirror <path>]\n\
         \n\
         Serves the local owner interface on 127.0.0.1 only (default port 8787).\n\
         Open http://127.0.0.1:<port>/ to set up the owner or sign in.\n\
         The process runs in the foreground under the owner's account.\n\
         --ledger names the deletion ledger (default <db>.deletion-ledger).\n\
         --ledger-mirror copies every deletion intent to the protected target;\n\
         project.delete fails closed without it. PAD_LEDGER_MIRROR is the fallback."
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut db: Option<String> = None;
    let mut port: u16 = 8787;
    let mut ledger: Option<String> = None;
    let mut ledger_mirror: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--db" => db = args.next(),
            "--port" => match args.next().and_then(|value| value.parse::<u16>().ok()) {
                Some(value) if value > 0 => port = value,
                _ => return usage(),
            },
            "--ledger" => ledger = args.next(),
            "--ledger-mirror" => ledger_mirror = args.next(),
            "-h" | "--help" => return usage(),
            _ => return usage(),
        }
    }
    let Some(db) = db.filter(|value| !value.trim().is_empty()) else {
        return usage();
    };
    let ledger = ledger
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from);
    let ledger_mirror = ledger_mirror
        .or_else(|| std::env::var("PAD_LEDGER_MIRROR").ok())
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from);
    let opened = match (ledger.as_deref(), ledger_mirror.as_deref()) {
        (None, None) => SqliteStore::open(&db),
        (ledger, mirror) => SqliteStore::open_with_ledger_and_mirror(&db, ledger, mirror),
    };
    let store = match opened {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("cannot open the database: {error}");
            return ExitCode::from(1);
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("cannot bind 127.0.0.1:{port}: {error}");
            return ExitCode::from(1);
        }
    };
    let bound = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(error) => {
            eprintln!("cannot read the listener address: {error}");
            return ExitCode::from(1);
        }
    };
    println!("pad-web listening on http://127.0.0.1:{bound} (loopback only)");
    serve(listener, Web::new(store, bound));
    ExitCode::SUCCESS
}
