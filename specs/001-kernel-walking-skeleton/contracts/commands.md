# Interface Contract: kernel command path

The canonical machine contract is
`contracts/core-contracts.schema.json`, the vendored copy of
`docs/specs/schemas/core-contracts.schema.json` from the architecture
repository. This document describes the
interface the first adapter exposes; it adds no new invariant.

## Local adapters

Two local adapters exercise the same kernel path: `pad-app` (the scriptable CLI)
and `pad-web` (the loopback owner interface). `pad-web` binds `127.0.0.1` only,
serves server-rendered HTML with no script or frontend framework, uses the same
owner session through the `pad_session` cookie (`HttpOnly; SameSite=Strict`),
requires a derived CSRF token on every authenticated POST, refuses a foreign
`Host` or `Origin`, and holds no policy. Its routes and outcomes are specified in
`SYSTEM_SPEC.md` "Local web interface" and quickstart section 16.

### CLI

The binary reads one `KernelCommand` as JSON (from a file or stdin), validates
it, applies it through the kernel, and writes one JSON result to stdout. Errors
go to stderr and a non-zero exit status.

```
pad-app <operation> --db <path> [--command <file> | -] [--out <file>] [--session <token>]
pad-app owner.bootstrap --db <path>            (passphrase on stdin)
pad-app session.open --db <path>               (passphrase on stdin, prints a token)
pad-app session.close --db <path>              (token on stdin or --session)
pad-app owner.rotate --db <path>               (old then new passphrase on stdin; --session)
pad-app archive.inspect --archive <file>
pad-app archive.import --db <path> --archive <file> --command <file> [--session <token>]
pad-app backup.create --db <path> --out <file> (passphrase on stdin)
pad-app backup.restore --backup <file> --db <path> [--newest-ledger <path> | --accept-embedded-ledger] (passphrase on stdin)
pad-app backup.prune --backup <dir> --keep-days <n> [--apply]
```

- `--db` is the SQLite file. It is created on first use. `--backend postgres`
  selects the optional adapter for ordinary commands, but the CLI refuses it
  because the PostgreSQL adapter has no session store.
- Every ordinary command must present a live session proving the
  `principal_id` it claims, through `--session <token>` or `PAD_SESSION`; the
  session is checked before the command file is read. The passphrase is never
  accepted in `argv`.
- The command JSON is read from `--command <file>` or stdin (`-`).
- `--out` receives the bytes of an `archive.create` result. Without it the
  kernel's suggested name is written in the current directory; that name carries
  a content digest, so two different archives never collide. An existing file at
  an explicit `--out` path is replaced.
- `--ledger <path>` moves the deletion ledger (default `<db>.deletion-ledger`).
  `project.delete` also requires `--ledger-mirror <path>` or
  `PAD_LEDGER_MIRROR` naming the protected target; without a reachable mirror the
  command fails closed with `dependency_unavailable` and the workflow survives.
- `archive.inspect` is the only mode that needs neither `--db`, `--session` nor
  `--command`: it reads one file and touches no store, because verification
  concerns bytes and not recorded state.
- `archive.import` passes the container beside the command; its input carries
  `mode` (`preview` or `apply`) and the container's `sha256`.
- `backup.create`, `backup.restore` and `backup.prune` are operational paths
  outside the command envelope; they mutate no workflow and append no event.
- Exit code 0 means the command was applied, verified, or replayed; non-zero
  means it was refused.

## Result envelope

```json
{
  "status": "completed",
  "command_id": "cmd-0001",
  "operation": "project.create",
  "workflow_id": "wf-...",
  "new_revision": 1,
  "event_id": "evt-...",
  "replayed": false,
  "state": { "...": "rendered authoritative state, for reads" },
  "export": { "format": "markdown", "content": "# ..." },
  "approval": { "approval_id": "apv-...", "status": "pending" },
  "archive": { "file_name": "pad-archive-....zip", "path": "....zip",
               "sha256": "sha256:...", "bytes": 3642 },
  "archive_import": { "applied": true, "inspection": { "...": "verified counts and files" } },
  "deletion": { "workflow_id": "wf-...", "deleted_at": "...", "final_revision": 7 }
}
```

- `replayed` is `true` when an identical command was returned from the command
  log rather than re-executed.
- `state` is present for reads (`project.get`); for `project.create` only the
  identifiers, revision and event are returned.
- `export` is present for `project.export` only. `format` is `markdown` or
  `json`; `content` is the rendered document. The command writes nothing.
- `approval` is present for `approval.issue` only. It is the pending approval the
  owner must show and then name as `confirmation_id`.
- `archive` is present for `archive.create` only. The bytes are written to
  `--out`; only the file identity and digest reach stdout, so a caller can
  record the archive without parsing it.
- `archive_import` is present for `archive.import` only. It carries `applied`
  (`false` for preview, `true` after a committed apply) and the verification
  inspection report.
- `deletion` is present for `project.delete` only. It carries the minimal
  receipt (`workflow_id`, `deleted_at`, `final_revision`); `event_id` is null
  because no business event survives the purge.

## Error result

```json
{
  "status": "failed",
  "command_id": "cmd-0001",
  "errors": [
    { "code": "revision_conflict", "message": "...", "retryable": false, "correlation_id": "..." }
  ]
}
```

Normalized codes used in this slice: `invalid_envelope`, `schema_violation`,
`unsupported_version`, `unauthenticated`, `forbidden`, `revision_conflict`,
`idempotency_conflict`, `dependency_unavailable`, `storage_unavailable`,
`not_found`, `archive_rejected`, `internal_error`.

## Guarantees

- Validation happens before any storage access, and an unauthenticated caller
  is refused before the command payload is read.
- A mutation's state, revision and event are committed together.
- A repeated `command_id` with identical content returns the stored result
  (`replayed: true`) and changes nothing.
- A repeated `command_id` with different content returns `idempotency_conflict`.
- A mutation whose `expected_revision` does not match returns
  `revision_conflict` and changes nothing.
- `project.delete` purges the workflow, its tasks, decisions, events and earlier
  command-log rows in one transaction, then keeps only a content-free tombstone
  and the deletion receipt. Repeating it with the same content replays the
  receipt; the tombstone keeps no business text. It refuses a `confirmation_id`
  that is not a pending, unexpired approval of this workflow at this revision,
  and fails closed with `dependency_unavailable` when the ledger or its mandatory
  mirror cannot be written.
- `archive.create` reads one consistent snapshot and writes no row or event; a
  repeated `command_id` therefore yields a new archive, not a replay.
- `archive.import` verifies the container again on every call; the same
  `command_id` with the same fingerprint replays its summary, and a different
  fingerprint is an idempotency conflict. It refuses a non-empty instance,
  identifier collisions, or bytes that disagree with the announced digest.

## Verifying an archive

`archive.inspect` refuses to believe the manifest. It reports:

```json
{
  "status": "verified",
  "operation": "archive.inspect",
  "archive": {
    "sha256": "sha256:3e40a9d392408109b8de3759ae115197277ee6b892bd3c62c4cdd65820d5e203",
    "bytes": 1743,
    "archive_version": "1.0",
    "created_at": "2026-12-01T17:40:30.620956742Z",
    "producer": "pad-kernel/0.1.0",
    "workflow_count": 1,
    "task_count": 0,
    "decision_count": 0,
    "event_count": 1,
    "maximum_data_class": "D2",
    "files": [
      { "path": "workflows.json", "bytes": 497, "sha256": "sha256:e8704cf925bb50702877a756d30465e24ff7c0a454076f70166656f042b7a867" },
      { "path": "events.json", "bytes": 367, "sha256": "sha256:d9c4cc7d64b7f3695d61088eeb0ddb76ac937a12b885ddfc3ebbaf48c4a3a2b8" }
    ]
  }
}
```

Exit code 0 means verified; 1 means rejected, with an `archive_rejected` error
naming the offending entry, count, class, record or history defect. The
`archive.sha256` field is the digest of the file itself and matches
`sha256sum`; compare it with a value received out of band if the question is
whether this is the expected archive rather than whether it is intact. A file at
`--archive` that cannot be read is reported as `dependency_unavailable`.
