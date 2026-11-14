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
pad-app <operation> --db <path> [--command <file> | -]
```

- `--db` is the SQLite file. It is created on first use.
- The command JSON is read from `--command <file>` or stdin (`-`).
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
  "deletion": { "workflow_id": "wf-...", "deleted_at": "...", "final_revision": 7 }
}
```

- `replayed` is `true` when an identical command was returned from the command
  log rather than re-executed.
- `state` is present for reads (`project.get`); for `project.create` only the
  identifiers, revision and event are returned.
- `export` is present for `project.export` only. `format` is `markdown` or
  `json`; `content` is the rendered document. The command writes nothing.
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
  receipt; the tombstone keeps no business text.
