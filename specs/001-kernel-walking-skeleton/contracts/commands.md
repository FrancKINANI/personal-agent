# Interface Contract: kernel command path

The canonical machine contract is
`contracts/core-contracts.schema.json`, the vendored copy of
`docs/specs/schemas/core-contracts.schema.json` from the architecture
repository. This document describes the
interface the first adapter exposes; it adds no new invariant.

## Adapter: CLI

The binary reads one `KernelCommand` as JSON (from a file or stdin), validates
it, applies it through the kernel, and writes one JSON result to stdout. Errors
go to stderr and a non-zero exit status.

```
pad-app <operation> --db <path> [--command <file> | -] [--out <file>]
pad-app archive.inspect --archive <file>
```

- `--db` is the SQLite file. It is created on first use.
- The command JSON is read from `--command <file>` or stdin (`-`).
- `--out` receives the bytes of an `archive.create` result. Without it the
  kernel's suggested name is written in the current directory; that name carries
  a content digest, so two different archives never collide. An existing file at
  an explicit `--out` path is replaced.
- `archive.inspect` is the only mode that needs neither `--db` nor `--command`:
  it reads one file and touches no store, because verification concerns bytes and
  not recorded state.
- Exit code 0 means the command was applied or replayed; non-zero means it was
  refused.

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
`unsupported_version`, `forbidden`, `revision_conflict`, `idempotency_conflict`,
`storage_unavailable`, `not_found`, `internal_error`.

## Guarantees

- Validation happens before any storage access.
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
  that is not a pending, unexpired approval of this workflow at this revision.
- `archive.create` reads one consistent snapshot and writes no row or event; a
  repeated `command_id` therefore yields a new archive, not a replay.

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
