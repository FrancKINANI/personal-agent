#!/usr/bin/env python3
"""Storage-scale rehearsal of the encrypted backup and clean-location restore.

The script builds a fresh SQLite database, seeds synthetic rows directly through
SQLite so the dataset can reach a production-like size in seconds, then runs the
real `pad-app` binary for `backup.create` and `backup.restore`. It measures wall
time and peak RSS of each child process and checks that the restored row counts
match the source.

This is a storage rehearsal, not a semantic one: the synthetic rows bypass the
kernel, so it proves backup size, memory and RTO, not command correctness. Run it
again on the selected physical medium with the same knobs to record Gate 2
evidence. The rehearsal backup is throwaway: its passphrase is generated in
memory and never written, so do not keep the file as a real backup.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

TIMESTAMP = "2026-12-01T00:00:00Z"
OBJECTIVE = (
    "Rehearsal objective: measure the encrypted backup and the clean-location "
    "restore on a deterministic synthetic dataset. " + "context " * 20
)
MAX_BACKUP_BYTES = 1 << 30

if len(sys.argv) > 1 and sys.argv[1] == "--measure":
    # Internal mode: run exactly one command so RUSAGE_CHILDREN is its peak.
    import resource

    argv = sys.argv[2:]
    started = time.monotonic()
    completed = subprocess.run(
        argv, stdin=sys.stdin, text=True, capture_output=True, check=False
    )
    elapsed = time.monotonic() - started
    rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    print(
        json.dumps(
            {
                "exit": completed.returncode,
                "seconds": elapsed,
                "peak_rss_kib": rss,
                "stdout": completed.stdout,
                "stderr": completed.stderr,
            }
        )
    )
    sys.exit(0)


class RehearsalError(RuntimeError):
    pass


def now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def repo_root() -> Path:
    return Path(__file__).resolve().parents[1]


def resolve_app(explicit: str | None) -> Path:
    candidates = [
        explicit,
        os.environ.get("PAD_APP"),
        repo_root() / "target" / "release" / "pad-app",
        repo_root() / "target" / "debug" / "pad-app",
    ]
    for candidate in candidates:
        if not candidate:
            continue
        path = Path(candidate).expanduser().resolve()
        if path.is_file() and os.access(path, os.X_OK):
            return path
    raise RehearsalError(
        "no pad-app binary found; build it or pass --app, or set PAD_APP"
    )


def git_revision() -> str | None:
    try:
        return subprocess.run(
            ["git", "-C", str(repo_root()), "rev-parse", "HEAD"],
            text=True,
            capture_output=True,
            check=True,
        ).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def run_measured(argv: list[str], secret: str) -> dict:
    """Run one command in a fresh helper process and return its measurement."""
    helper = [sys.executable, str(Path(__file__).resolve()), "--measure", *argv]
    started = time.monotonic()
    completed = subprocess.run(
        helper, input=secret, text=True, capture_output=True, check=False
    )
    wall = time.monotonic() - started
    if completed.returncode != 0:
        raise RehearsalError(f"measurement helper failed: {completed.stderr.strip()}")
    measured = json.loads(completed.stdout)
    measured["wall_seconds"] = wall
    if measured["exit"] != 0:
        raise RehearsalError(
            f"{' '.join(argv)} exited {measured['exit']}: "
            f"{(measured['stdout'] or measured['stderr']).strip()}"
        )
    return measured


def seed_database(db: Path, workflows: int, tasks_per: int, events_per: int) -> None:
    conn = sqlite3.connect(db)
    try:
        conn.execute("PRAGMA synchronous=OFF")
        conn.execute("PRAGMA journal_mode=MEMORY")
        with conn:
            conn.executemany(
                "INSERT INTO workflow (workflow_id, owner_id, title, objective,"
                " completion_criteria, status, maximum_data_class, revision,"
                " created_at, updated_at)"
                " VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    (
                        f"wf-rehearsal-{i:06d}",
                        "owner-0001",
                        f"Rehearsal workflow {i}",
                        OBJECTIVE,
                        '["done"]',
                        "draft",
                        "D1",
                        1,
                        TIMESTAMP,
                        TIMESTAMP,
                    )
                    for i in range(workflows)
                ),
            )
            conn.executemany(
                "INSERT INTO task (task_id, workflow_id, title, description,"
                " status, priority, dependency_ids, due_at, source_refs,"
                " revision, created_at, updated_at)"
                " VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    (
                        f"task-{i:06d}-{j:04d}",
                        f"wf-rehearsal-{i:06d}",
                        f"Rehearsal task {i}/{j}",
                        "measure the storage path",
                        "todo",
                        "medium",
                        "[]",
                        None,
                        "[]",
                        1,
                        TIMESTAMP,
                        TIMESTAMP,
                    )
                    for i in range(workflows)
                    for j in range(tasks_per)
                ),
            )
            conn.executemany(
                "INSERT INTO workflow_event (event_id, workflow_id, sequence,"
                " event_type, actor_type, actor_ref, command_id, occurred_at,"
                " payload, trace_id, proposal_ref)"
                " VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    (
                        f"event-{i:06d}-{j:05d}",
                        f"wf-rehearsal-{i:06d}",
                        j + 1,
                        "workflow.created" if j == 0 else "task.created",
                        "owner",
                        "owner-0001",
                        f"cmd-seed-{i:06d}-{j:05d}",
                        TIMESTAMP,
                        json.dumps(
                            {
                                "rehearsal": True,
                                "workflow_id": f"wf-rehearsal-{i:06d}",
                                "sequence": j + 1,
                            },
                            separators=(",", ":"),
                        ),
                        None,
                        None,
                    )
                    for i in range(workflows)
                    for j in range(events_per)
                ),
            )
        conn.execute("PRAGMA journal_mode=DELETE")
        conn.execute("VACUUM")
    finally:
        conn.close()


def read_counts(db: Path) -> dict:
    conn = sqlite3.connect(db)
    try:
        counts = {
            table: conn.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
            for table in ("workflow", "task", "workflow_event")
        }
        integrity = conn.execute("PRAGMA integrity_check").fetchone()[0]
    finally:
        conn.close()
    counts["integrity_check"] = integrity
    return counts


def contains_plaintext(path: Path, needle: bytes) -> bool:
    overlap = len(needle) - 1
    tail = b""
    with path.open("rb") as handle:
        while chunk := handle.read(1 << 20):
            if needle in tail + chunk:
                return True
            tail = (tail + chunk)[-overlap:] if overlap else b""
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", help="path to pad-app (default: target/release, then debug)")
    parser.add_argument("--work-dir", help="empty directory to use (default: a fresh temp dir)")
    parser.add_argument("--workflows", type=int, default=5_000)
    parser.add_argument("--tasks", type=int, default=10, dest="tasks_per")
    parser.add_argument("--events", type=int, default=50, dest="events_per")
    parser.add_argument("--report", help="write the JSON report here (default: <work-dir>/report.json)")
    args = parser.parse_args()

    for name, value in (
        ("--workflows", args.workflows),
        ("--tasks", args.tasks_per),
        ("--events", args.events_per),
    ):
        if value < 1:
            parser.error(f"{name} must be at least 1")
    if args.workflows > 10_000_000:
        parser.error("--workflows is above the rehearsal range")

    app = resolve_app(args.app)
    if args.work_dir:
        work = Path(args.work_dir).expanduser().resolve()
        work.mkdir(parents=True, exist_ok=True)
        if any(work.iterdir()):
            raise RehearsalError(f"{work} is not empty; use a fresh directory")
    else:
        work = Path(tempfile.mkdtemp(prefix="pad-rehearsal-"))
    db_dir = work / "db"
    db_dir.mkdir()
    db = db_dir / "pad.db"
    ledger = db.with_name(db.name + ".deletion-ledger")
    backup_dir = work / "backups"
    backup_dir.mkdir()
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    backup = backup_dir / f"rehearsal-{stamp}.padbak"
    restored_dir = work / "restored"
    restored_dir.mkdir()
    restored_db = restored_dir / "pad.db"
    restored_ledger = restored_dir / "ledger.jsonl"

    passphrase = secrets.token_urlsafe(24)
    started_at = now()
    run_measured([str(app), "owner.bootstrap", "--db", str(db)], passphrase + "\n")

    seed_started = time.monotonic()
    seed_database(db, args.workflows, args.tasks_per, args.events_per)
    seed_seconds = time.monotonic() - seed_started

    source_counts = read_counts(db)
    database_bytes = db.stat().st_size
    if database_bytes >= MAX_BACKUP_BYTES:
        raise RehearsalError(
            f"the seeded database is {database_bytes} bytes, above the "
            f"{MAX_BACKUP_BYTES}-byte backup limit; lower --workflows, --tasks or --events"
        )

    create = run_measured(
        [
            str(app),
            "backup.create",
            "--db",
            str(db),
            "--ledger",
            str(ledger),
            "--out",
            str(backup),
        ],
        passphrase + "\n",
    )
    backup_bytes = backup.stat().st_size

    restore = run_measured(
        [
            str(app),
            "backup.restore",
            "--backup",
            str(backup),
            "--db",
            str(restored_db),
            "--ledger",
            str(restored_ledger),
            "--accept-embedded-ledger",
        ],
        passphrase + "\n",
    )

    restored_counts = read_counts(restored_db)
    expected = {
        "workflow": args.workflows,
        "task": args.workflows * args.tasks_per,
        "workflow_event": args.workflows * args.events_per,
    }
    checks = {
        table: restored_counts[table] == count for table, count in expected.items()
    }
    checks["integrity_check"] = restored_counts["integrity_check"] == "ok"
    checks["no_plaintext_title"] = not contains_plaintext(
        backup, b"Rehearsal workflow"
    )
    passed = all(checks.values())

    report = {
        "rehearsal": "pad-backup-rehearsal/1",
        "started_at": started_at,
        "finished_at": now(),
        "passed": passed,
        "app": {"path": str(app), "git_revision": git_revision()},
        "host": {
            "node": platform.node(),
            "platform": platform.platform(),
            "cpu_count": os.cpu_count(),
        },
        "dataset": {
            "workflows": args.workflows,
            "tasks_per_workflow": args.tasks_per,
            "events_per_workflow": args.events_per,
            "seed_seconds": round(seed_seconds, 3),
            "database_bytes": database_bytes,
            "rows": expected,
            "source_counts": source_counts,
        },
        "backup": {
            "bytes": backup_bytes,
            "seconds": round(create["seconds"], 3),
            "peak_rss_kib": create["peak_rss_kib"],
            "manifest_ledger_sequence": 0,
        },
        "restore": {
            "seconds": round(restore["seconds"], 3),
            "peak_rss_kib": restore["peak_rss_kib"],
            "restored_counts": restored_counts,
        },
        "rto_seconds": round(restore["seconds"], 3),
        "rpo_target_seconds": 86_400,
        "checks": checks,
        "work_dir": str(work),
        "note": (
            "storage rehearsal only; the passphrase was generated in memory and "
            "the backup is throwaway. RPO is a scheduling target, not measured here."
        ),
    }

    text = json.dumps(report, indent=2, sort_keys=True)
    print(text)
    report_path = Path(args.report).expanduser().resolve() if args.report else work / "report.json"
    report_path.write_text(text + "\n")
    return 0 if passed else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RehearsalError as error:
        print(f"rehearsal: {error}", file=sys.stderr)
        sys.exit(1)
