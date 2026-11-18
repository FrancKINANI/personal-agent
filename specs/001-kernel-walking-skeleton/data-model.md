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

## DeletionTombstone (persisted, no foreign key)

| Field | Type | Rule |
|---|---|---|
| `workflow_id` | id | primary key; the opaque identifier of the destroyed workflow |
| `command_id` | id | unique; the deletion command that produced it |
| `deleted_at` | timestamp | RFC 3339 UTC |
| `final_revision` | integer | the revision destroyed by the command |

The tombstone outlives the workflow and keeps no business text, task, decision
or event. It is the durable trace of a deletion, not a business event.

## CommandLog (persisted)

| Field | Type | Rule |
|---|---|---|
| `command_id` | id | primary key |
| `fingerprint` | string | SHA-256 of the canonical request |
| `workflow_id` | id \| null | resulting workflow |
| `base_revision` | integer \| null | expected revision |
| `new_revision` | integer \| null | resulting revision |
| `event_id` | id \| null | resulting event |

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
- `project.delete` is owner-only and revision-guarded. It purges tasks,
  decisions, events, the workflow and its earlier command-log rows in one
  transaction, then writes the tombstone and the deletion command-log row with
  `event_id = NULL`. It writes no `project.deleted` event. `confirmation_id`
  must equal the target `workflow_id` in this slice, pending an approval-issued
  token. The independent off-host deletion ledger and the backup purge are not
  part of this local profile.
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
(creates the decision table and its workflow index) and `0004_deletion_tombstone`
(creates the content-free deletion tombstone) without losing rows. A
checksum mismatch, a missing version or a schema newer than the build refuses
to open.
