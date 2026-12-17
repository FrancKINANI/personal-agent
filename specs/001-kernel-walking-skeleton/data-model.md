# Phase 1 Data Model: Kernel Walking Skeleton

Field names and constraints mirror `contracts/core-contracts.schema.json`
(vendored from `docs/specs/schemas/` in `personal-agent-architecture`) and
`docs/specs/TRANSACTION_AND_RECOVERY_PROTOCOL.md` in the same repository.

## KernelCommand (envelope)

| Field | Type | Constraint |
|---|---|---|
| `command_version` | string | const `"1.0"` |
| `command_id` | id | required, opaque, unique |
| `request_id` | id | required |
| `principal_id` | id | required; the owner principal |
| `operation` | enum | one of the implemented operations |
| `workflow_id` | string \| null | target; **envelope only** |
| `expected_revision` | integer \| null | concurrency precondition; **envelope only** |
| `origin` | object \| null | optional; `actor_type` plus `actor_id`/`actor_version` for a non-owner, `proposal_ref` for an agent |
| `input` | object | operation payload only |
| `source_refs` | id[] | provenance |
| `trace_id` | id | required; persisted on the audit event |
| `extensions` | object \| null | optional versioned extension space; part of the fingerprint |

## Operation payloads (input)

- **project.create**: `title` (1..512), `objective` (0..10000),
  `completion_criteria` (1..100 strings), `maximum_data_class` (contract: `D0`,
  `D1` or `D2`). Schema validation refuses `D3` and `unknown` before
  persistence; the initial profile accepts only D0, D1 and D2 workflows.
- **project.get**: empty object.
- **project.update**: `changes` with at least one of `title`, `objective`, or
  `completion_criteria`; no other workflow fields may be changed by this
  operation.
- **project.list**: optional `status`, `text_query`, `limit` (default 50,
  maximum 100), and exclusive `cursor` (`workflow_id` from the preceding
  page). Results are ordered by `workflow_id` and scoped to the principal.
- **task.add**: `title`, optional `description`, `priority`, `dependency_ids`,
  and optional `due_at`; the envelope's `source_refs` carries provenance. New
  tasks start `proposed`; dependencies and source references must resolve
  within the target workflow.
- **task.update**: `task_id` plus non-empty `changes` limited to title,
  description, priority, dependencies and due date. Dependency changes are
  allowed only in `proposed` and reject unknown, cross-workflow and cyclic
  references.
- **task.ready**, **task.start**, **task.wait**, **task.complete** and
  **task.cancel**: `task_id` and optional reason/note as defined by the
  canonical schema. Dependency guards are checked against current task state.
- **decision.record**: `content` (1..10000). Every envelope `source_ref` must
  resolve to a retained event or task of the same workflow.
- **approval.issue**: empty object. The envelope must carry `workflow_id` and
  `expected_revision`; the kernel derives the action, the target and the scope
  from the stored workflow, so the caller cannot choose what it approves.
- **project.export**: `format` (`markdown` or `json`).
- **project.delete**: `confirmation_id`, the `approval_id` returned by
  `approval.issue`.
- **archive.create**: empty object. The envelope carries neither
  `workflow_id` nor `expected_revision`: an archive always covers the whole
  owner's instance.
- **archive.import**: `mode` (`preview` or `apply`) and `sha256` of the container
  whose bytes travel beside the command. The envelope carries neither
  `workflow_id` nor `expected_revision`.

## Workflow (persisted)

| Field | Type | Rule |
|---|---|---|
| `workflow_id` | id | primary key |
| `owner_id` | id | the owner principal |
| `title` | string | required |
| `objective` | string | required |
| `completion_criteria` | string[] | at least one |
| `status` | enum | `draft`…`archived`; created as `draft` |
| `maximum_data_class` | enum | `D0`, `D1` or `D2` |
| `revision` | integer | starts at 1, monotonic |
| `created_at` / `updated_at` | timestamp | RFC 3339 UTC |
| `tasks` | `Task[]` | persisted tasks in stable task-ID order |
| `decisions` | `Decision[]` | persisted confirmed decisions |
| `source_refs` | `id[]` | retained workflow source references |

`task.add` increments the workflow aggregate revision and creates a task at
local revision 1. It records the task, event and command result atomically.
Every task update or transition increments the task-local revision and workflow
aggregate revision, with its event and idempotency result committed atomically.

## WorkflowEvent (persisted, append-only)

| Field | Type | Rule |
|---|---|---|
| `event_id` | id | primary key |
| `workflow_id` | id | foreign key (during workflow lifetime) |
| `sequence` | integer | 1.., `UNIQUE(workflow_id, sequence)` |
| `event_type` | string | e.g. `project.created` |
| `actor_type` | enum | `owner`/`kernel`/`module`/`agent`/`adapter` |
| `actor_ref` | string | actor id@version when applicable |
| `command_id` | id | the command that produced it |
| `occurred_at` | timestamp | RFC 3339 UTC |
| `payload` | object | minimal |
| `trace_id` | string | correlation id of the producing command |
| `proposal_ref` | string \| null | agent proposal that produced the command |

## Decision (persisted, append-only)

| Field | Type | Rule |
|---|---|---|
| `decision_id` | id | primary key |
| `workflow_id` | id | foreign key to the workflow |
| `content` | string | required, 1..10000 characters |
| `author_type` | enum | `owner` for the current slice |
| `author_ref` | string \| null | actor id@version when applicable |
| `created_at` | timestamp | RFC 3339 UTC |
| `source_refs` | `id[]` | retained events or tasks of the same workflow |

Decisions are listed in `(created_at, decision_id)` order. Recording one
increments the workflow revision, appends a `decision.recorded` event and the
command-log row in the same transaction. The kernel accepts only an
owner-confirmed command: a non-owner origin is refused because an agent
proposal alone is not a decision.

## Export (read-only, not persisted)

`project.export` renders one authorized workflow without writing any row. The
`json` format is a versioned document (`export_version`, `exported_at`,
`workflow`, `events`); the `markdown` format renders the same data as headings,
tables and lists. Both include the workflow state, tasks, decisions, revision,
data class and the workflow's events. The export never includes sessions,
secrets or another workflow, and the read paths stay owner-scoped.

## Portable archive (produced, not persisted)

`archive.create` renders the owner's whole instance as a ZIP container built in
memory. The kernel returns the bytes and their SHA-256; the adapter decides
where the file lands and never parses it.

| Entry | Content |
|---|---|
| `manifest.json` | `ArchiveManifest`: `archive_version` `"1.0"`, `created_at`, `producer`, record counts, `maximum_data_class` (`D0` for an empty instance), and one `{path, sha256, bytes}` entry per file |
| `workflows.json` | `WorkflowState[]` — state, tasks and decisions — for every workflow of the owner |
| `events.json` | `WorkflowEvent[]` for those workflows, in `(workflow_id, sequence)` order |

The kernel validates its own manifest against the canonical contract before
writing, so no archive is produced that the same contract would reject. Reading
happens in one snapshot transaction, so an event is never recorded without the
state it belongs to. There is no approval record, tombstone, command-log row,
secret or foreign workflow. `events.json` is the workflow history verbatim, so an
`approval.issued` event archived while its approval was pending still carries
that approval's identifier and scope: the archive holds history, never a pending
approval a restore could consume. The archive is plaintext; the encrypted
backup in `backup.create` is a separate container that also carries the deletion
ledger.

## Archive verification (computed, not persisted)

`archive.inspect` reads one container from a filesystem and returns a report; the
kernel keeps no state and opens no store. It derives every fact from the bytes:

| Check | Refusal when |
|---|---|
| manifest contract | `manifest.json` is not an `ArchiveManifest`, or `archive_version` is not `1.0` |
| entry set | the container holds an entry the manifest does not cover, a declared path is absent, or a path appears twice |
| file integrity | a declared file's size or SHA-256 disagrees with the bytes |
| record contract | a workflow or event is not a canonical document |
| counts | a declared count differs from the records held |
| history | an event names an absent workflow, or a workflow's sequences are not `1..n` |
| data class | `maximum_data_class` ranks below the class of the records |

The report carries the manifest facts, one verified entry per file, and the
digest and size of the container. The digest matches `sha256sum`; it identifies
the file but proves nothing about who produced it.

## Archive import (write path into an empty instance)

`archive.import` carries `mode` (`preview` or `apply`) and the container's
`sha256` in the command input; the container bytes travel beside the command
like a session token. The kernel verifies the bytes with the same pass that
`archive.inspect` uses and refuses any mismatch with the announced digest before
touching storage. `preview` writes nothing and returns `applied: false` with the
inspection report. `apply` re-runs verification and restores `workflows.json`
and `events.json` in one transaction only into an empty instance, refuses any
identifier collision by naming the colliding workflow, rebinds restored
workflows to the importing principal, and imports no session, grant, approval
row or command journal. The import's own idempotency lives in the command
journal; the archived `events.json` remains history verbatim and any archived
`approval.issued` event cannot become a consumable confirmation.

## Principal and Session (persisted)

| Field | Type | Rule |
|---|---|---|
| `principal_id` | id | primary key; exactly one row enforced by `singleton UNIQUE CHECK (singleton = 1)` |
| `passphrase_hash` | string | Argon2id PHC string; the passphrase itself is never stored |
| `created_at` | timestamp | RFC 3339 UTC |

| Field | Type | Rule |
|---|---|---|
| `token_hash` | string | primary key; SHA-256 of the opaque 256-bit session token, never the token |
| `principal_id` | id | foreign key to the single principal |
| `created_at` / `expires_at` | timestamp | RFC 3339 UTC; lifetime 12 hours |
| `revoked_at` | timestamp \| null | set on sign-out or passphrase rotation for other sessions |

`owner.rotate` re-verifies the old passphrase and installs a new hash while
revoking every other live session in the same transaction. Recovery is offline:
delete the `session` and `principal` rows and bootstrap a new owner.

## Deletion ledger and backup

`project.delete` appends a minimal intent (`workflow_id`, `command_id`,
fingerprint, `expected_revision`, sequence) to an append-only JSONL ledger,
copies it to the mandatory off-host mirror with a private `0600` temporary file,
`fsync` and atomic rename, and only then purges; a completion record follows the
commit. Each ledger cycle takes an exclusive lock on `<ledger>.lock`, reloads
the file and ignores a torn trailing fragment. Every store open replays the
ledger so a restored snapshot cannot resurrect a deleted workflow. The ledger
holds no business text. The physical mirror medium and its 30-day retention
remain gate 2 evidence.

`backup.create` seals a consistent `VACUUM INTO` snapshot and the ledger in a
`PADBAK01` container with Argon2id-derived ChaCha20-Poly1305; the manifest
records both SHA-256 digests and the ledger high-water sequence. `backup.restore`
refuses a non-clean target, applies a supplied newer ledger or an explicitly
acknowledged embedded ledger, then revokes snapshot sessions and expires pending
approvals. `backup.prune` previews by default and removes only expired regular
files named `YYYY-MM-DD.padbak`, always keeping the newest generation.

## DeletionTombstone (persisted, no foreign key)

| Field | Type | Rule |
|---|---|---|
| `workflow_id` | id | primary key; the opaque identifier of the destroyed workflow |
| `command_id` | id | unique; the deletion command that produced it |
| `deleted_at` | timestamp | RFC 3339 UTC |
| `final_revision` | integer | the revision destroyed by the command |

The tombstone outlives the workflow and keeps no business text, task, decision
or event. It is the durable trace of a deletion, not a business event.

## Approval (persisted, no foreign key)

| Field | Type | Rule |
|---|---|---|
| `approval_id` | id | primary key |
| `principal_id` | id | the owner who may consume it |
| `request_id` | id | the request that issued it |
| `workflow_id` | id \| null | the target workflow; `NULL` for an action outside a workflow |
| `action_id` | string | `project.delete` in this slice |
| `action_fingerprint` | string | SHA-256 over `(principal_id, action_id, workflow_id, revision)` |
| `capability_id` | string | `kernel`; nothing leaves the host |
| `target` | object | the opaque target identifiers and the reviewed revision |
| `parameters_summary` | string | counted scope for display: ids, revision, object counts; no business text |
| `outbound_data_classes` | enum[] | empty in this profile |
| `destination` | string \| null | `null` in this profile |
| `impact_level` | enum | `I4` for irreversible local destruction |
| `consequences` | string[] | what the owner accepts |
| `reversibility` | string | why it cannot be undone locally |
| `created_at` / `expires_at` | timestamp | RFC 3339 UTC; the deadline is `created_at` + 600 s |
| `status` | enum | `pending`, `consumed` or `expired` |

An approval is single-use. `approval.issue` inserts it as `pending` and appends
an `approval.issued` event without bumping the workflow revision; the event is
purged with the workflow. `project.delete` consumes it with one conditional
update in the purge transaction, so a rolled-back attempt leaves it `pending`
and a consumed row cannot authorize a second deletion. The row has no foreign
key and survives the purge as content-free evidence.

## CommandLog (persisted)

| Field | Type | Rule |
|---|---|---|
| `command_id` | id | primary key |
| `fingerprint` | string | SHA-256 of the canonical request |
| `workflow_id` | id \| null | resulting workflow |
| `base_revision` | integer \| null | expected revision |
| `new_revision` | integer \| null | resulting revision |
| `event_id` | id \| null | resulting event; `NULL` for deletion |
| `approval_id` | id \| null | approval produced by `approval.issue` |

## State transition (this slice)

- `project.create` inserts a workflow at `draft`, revision 1, and event
  `project.created` at sequence 1.
- `project.get` performs no mutation.
- `project.update` applies only its whitelisted `changes`, increments the
  workflow revision and appends `project.updated` atomically.
- `decision.record` appends an owner-confirmed decision, increments the workflow
  revision and appends `decision.recorded` atomically. It requires
  `expected_revision`; its `source_refs` must resolve to a retained event or
  task in the same workflow.
- `project.delete` is owner-only and revision-guarded. It first consumes the
  `approval_id` named by `confirmation_id` with a single conditional update
  (owner, action, workflow, scope fingerprint, `pending`, unexpired); zero rows
  changed means `forbidden` and nothing is burnt. It then purges tasks,
  decisions, events, the workflow and its earlier command-log rows in the same
  transaction, and writes the tombstone plus the deletion command-log row with
  `event_id = NULL`. It writes no `project.deleted` event. The consumed
  approval row survives as content-free evidence of the confirmation. The
  durable local deletion ledger records the intent before the purge, copies it
  to the mandatory off-host mirror, fails closed without either, and is replayed
  when a restored snapshot opens. Encrypted backup, clean-location restore and
  the daily-generation prune are implemented; placing the mirror and backup
  generations on a verified physical medium remains gate 2 evidence.
- `approval.issue` is owner-only and revision-guarded: it loads the workflow,
  compares `expected_revision`, inserts the pending approval and appends
  `approval.issued` in one transaction, without changing workflow state. A
  replay returns the stored approval with its original `event_id` and writes no
  second event.
- `archive.create` reads one snapshot of the owner's workflows and events and
  builds the archive in memory. It changes no row, appends no event and writes
  no command-log row, so its `command_id` carries no idempotency: two calls
  produce two archives, each with its own digest.
- `project.activate`, `project.pause`, `project.resume`, `project.block`,
  `project.unblock`, `project.complete`, `project.cancel` and `project.archive`
  apply only their explicit state transitions and append a matching event in
  the same transaction. `project.complete` requires one evidence entry per
  current criterion and refuses evidence sources that are not retained in the
  workflow.

## Validation rules

- Unknown fields are rejected at every level (`additionalProperties: false`).
- Text lengths and array sizes are bounded as in the schema.
- `expected_revision` must equal the stored revision for any mutation.
- A repeated `command_id` with the same fingerprint returns the stored result;
  with a different fingerprint it is refused as an idempotency conflict.
- A non-owner `origin` must be complete: `actor_id` and `actor_version` are
  required, and an agent origin also requires `proposal_ref`. An omitted origin
  means the owner acts directly.

## Schema migrations (persisted)

Both adapters keep a `schema_meta` table (`version`, `name`, `checksum`,
`applied_at`) and apply ordered, checksummed, forward-only migrations inside a
transaction per entry. An existing database without `schema_meta` replays
`0001_initial` (`CREATE TABLE IF NOT EXISTS`), `0002_event_attribution`
(adds `trace_id` and `proposal_ref` to `workflow_event`), `0003_decision`
(creates the decision table and its workflow index), `0004_deletion_tombstone`
(creates the content-free deletion tombstone), `0005_approval` (creates the
single-use approval table and adds `approval_id` to `command_log`) and
`0006_identity` (creates the singleton `principal` and `session` tables) without
losing rows. A checksum mismatch, a missing version or a schema newer than the
build refuses to open.
