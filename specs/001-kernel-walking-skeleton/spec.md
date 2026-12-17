# Feature Specification: Kernel Walking Skeleton (Project Tracking)

**Feature Branch**: `001-kernel-walking-skeleton`

**Created**: 2026-10-14

**Status**: Implemented — all schema-defined operations are available in the local adapters; the physical backup and deletion-ledger medium evidence remains the open pilot gate (see `tasks.md` and `IMPLEMENTATION_STATUS.md`)

**Input**: User description: "A single local vertical slice that proves the kernel architecture: a typed command is validated, authorized, persisted atomically with its event, and read back as authoritative state."

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Create a project through a typed command (Priority: P1)

The owner submits a request to create a project. The system turns it into a typed
command, validates it against the canonical contract, and persists the project's
initial state together with its audit event in one durable step. A duplicate
submission of the same command does not create a second project.

**Why this priority**: It is the smallest end-to-end path that exercises
validation, the write path, the event/Audit pairing and idempotency. Without it
nothing else can be trusted.

**Independent Test**: Submit `project.create` once, read the workflow back, and
confirm exactly one workflow and one event exist; submit the identical command
again and confirm no new state.

**Acceptance Scenarios**:

1. **Given** an empty store, **When** the owner submits a valid `project.create`, **Then** a `draft` workflow at revision 1 and one matching event are persisted together.
2. **Given** the command of scenario 1 was applied, **When** the same `command_id` with identical content is submitted again, **Then** the stored result is returned and no second workflow or event is created.
3. **Given** a `project.create` with an unknown field, **When** it is submitted, **Then** it is refused as a schema violation and nothing is persisted.

---

### User Story 2 - Read authoritative state across sessions (Priority: P1)

After a restart, the owner reads a project back and sees exactly the persisted
authoritative state, rendered deterministically from storage rather than from any
cached or model-derived copy.

**Why this priority**: Reading the truth is what makes the write meaningful; it
proves the state is durable and not held in process memory.

**Independent Test**: Create a workflow in one process, drop it, open a new
process on the same database, and read the workflow with the same content and
revision.

**Acceptance Scenarios**:

1. **Given** a persisted workflow, **When** `project.get` is called in a fresh process, **Then** the objective, criteria, status and revision match what was written.
2. **Given** a request for a workflow that does not exist, **When** `project.get` is called, **Then** a not-found result is returned without leaking whether another owner's data exists.

---

### User Story 3 - Refuse conflicting concurrent writes (Priority: P2)

The owner has two sessions open. Both try to mutate the same workflow from the
same revision. Exactly one wins; the other is told the revision is stale and no
silent overwrite happens.

**Why this priority**: Optimistic concurrency and idempotency are separate
guarantees; this one prevents lost updates and is required before further
mutations are added.

**Independent Test**: Apply one mutation at revision N, then submit a second
mutation also expecting revision N, and confirm a conflict with no change and no
second event.

**Acceptance Scenarios**:

1. **Given** a workflow at revision N, **When** two mutations both expect revision N, **Then** one succeeds at N+1 and the other returns a revision conflict, leaving state and events consistent.

### Edge Cases

- Duplicate delivery of one command must be harmless (idempotent replay).
- The same `command_id` with different content must be refused as an idempotency conflict.
- A command whose payload exceeds the declared limits must be refused without partial writes.
- An interrupted write must leave neither a revision without its event nor the reverse.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST accept a typed kernel command and validate it against the canonical JSON Schema before any storage access.
- **FR-002**: The system MUST enforce that the command target and expected revision come from the command envelope, not from the operation payload.
- **FR-003**: The system MUST persist a mutation's new state, its revision increment and its audit event in a single atomic transaction.
- **FR-004**: The system MUST return the stored result for a repeated `command_id` with identical content, without reapplying the mutation.
- **FR-005**: The system MUST refuse the same `command_id` with different content as an idempotency conflict.
- **FR-006**: The system MUST refuse a mutation whose expected revision does not match the stored revision, without overwriting.
- **FR-007**: The system MUST render read results from authoritative storage only.
- **FR-008**: The system MUST refuse a command that fails schema validation, with a normalized error code, and persist nothing.
- **FR-009**: The system MUST record, for every mutation, the actor and the operation so the audit trail is attributable.
- **FR-010**: The system MUST refuse any operation outside the implemented slice rather than approximate it.
- **FR-011**: The kernel MUST depend on a kernel-defined persistence contract, not on SQLite APIs. The application MUST compose the initial SQLite adapter outside the kernel; this slice MUST NOT claim runtime plugin loading or grant plugins direct database access.
- **FR-012**: The kernel MUST apply only explicitly supported project transitions allowed by the canonical state matrix; each successful transition MUST update status, revision, event and idempotency record atomically.
- **FR-013**: `project.list` MUST return only workflows owned by the principal, in deterministic `workflow_id` order, with schema-bounded filters and exclusive keyset pagination.
- **FR-014**: `project.export` MUST render one authorized workflow, including its state, tasks, decisions, versions, classes and events, as `markdown` or `json`; it MUST NOT mutate state, write an event, or read another owner's workflow, and it MUST refuse an agent-originated command.
- **FR-015**: `project.delete` MUST be an owner-only, revision-guarded purge of one workflow and its tasks, decisions, events and earlier command-log rows, leaving a tombstone without a foreign key and a minimal receipt; it MUST write no business deletion event and MUST retain no business text in the tombstone. Before purging it MUST append a minimal intent to a durable deletion ledger and copy it to a mandatory off-host mirror, failing closed when either is unavailable, and every store open MUST replay the ledger so a restored snapshot cannot resurrect the workflow.
- **FR-016**: `approval.issue` MUST let only the owner obtain a single-use, expiring confirmation bound to the action, the target workflow and the reviewed revision; issuing MUST append its own audit event, MUST NOT mutate the workflow, and MUST replay idempotently. A destructive command MUST consume that approval exactly once, atomically with its effect, and MUST refuse an unknown, foreign, stale or expired approval without destroying anything.
- **FR-017**: `archive.create` MUST render one owner's whole instance as the versioned ZIP of ADR 0005: a manifest conforming to `ArchiveManifest`, canonical `WorkflowState` and `WorkflowEvent` record files, and a SHA-256 and size for every file. It MUST read one consistent snapshot, MUST refuse a non-owner origin and any target on the envelope, MUST include no approval record, tombstone, command journal or other owner's data; the workflow history is included verbatim, so an `approval.issued` event stays visible as history and MUST NOT become a consumable confirmation, and MUST write no state or event.
- **FR-018**: A portable archive MUST be verifiable before any restore trusts it, without believing its own manifest: the container MUST hold exactly the entries the manifest covers, once each; every declared size and SHA-256 MUST match; every record MUST satisfy its canonical document; the declared counts MUST equal the records held; every event MUST belong to an archived workflow with a contiguous sequence; and the declared data class MUST NOT be lower than the records it contains. Verification MUST report the digest of the container itself, and MUST NOT claim to establish authorship.
- **FR-019**: `archive.import` MUST preview or apply one verified container only when the command's `sha256` matches its bytes; it MUST be owner-only, write only into an empty instance in one transaction, rebind restored workflows to the importing principal, refuse identifier collisions, and import no session, grant, approval row or executable confirmation.
- **FR-020**: The local owner identity MUST be created once by a passphrase of at least 15 characters read from stdin, stored only as an Argon2id hash; sessions MUST be opaque 256-bit tokens stored only as SHA-256 hashes with a 12-hour expiry; every production command MUST resolve a live session proving the claimed principal before reading the command payload; and `owner.rotate` MUST re-verify the old passphrase and revoke every other live session in the same transaction.
- **FR-021**: `backup.create` MUST seal a consistent snapshot and the deletion ledger in one passphrase-encrypted container; `backup.restore` MUST refuse a non-clean target, apply the newest supplied ledger before serving, and invalidate snapshot sessions and pending approvals; `backup.prune` MUST preview by default, keep the newest daily generation and touch only regular `YYYY-MM-DD.padbak` files.
- **FR-022**: `pad-web` MUST bind `127.0.0.1` only, render server HTML with no script or frontend framework, use the same owner session model through an `HttpOnly; SameSite=Strict` cookie, require a session-derived CSRF token on every authenticated POST, refuse a foreign `Host` or `Origin`, escape dynamic text, and contain no policy beyond building `KernelCommand` envelopes for the kernel.
- **FR-023**: The optional PostgreSQL adapter MUST preserve the same workflow, task, decision, event, revision and idempotency contract, refuse non-loopback hosts without TLS, and refuse `project.delete` because it has no deletion ledger; because it has no session store, the CLI MUST refuse to run commands against it.

### Key Entities *(include if feature involves data)*

- **Workflow**: an owner's project; carries title, objective, completion criteria, status, maximum data class, revision and timestamps.
- **Workflow event**: an append-only, attributed record of a mutation, holding a sequence, type, actor and a minimal payload.
- **Approval**: a kernel-issued, single-use confirmation for one destructive action, holding the target, the scope fingerprint, the consequences, a deadline and a status; the consumed row outlives the workflow as content-free evidence.
- **Archive**: one versioned ZIP holding the owner's whole instance — a manifest with per-file SHA-256 sums and canonical workflow/event record files — produced from a consistent snapshot and never persisted by the kernel.
- **Command log entry**: the idempotency and recovery record keyed by `command_id`, holding a request fingerprint, the resulting revision/event and the approval produced by `approval.issue`.
- **Session**: an opaque bearer token returned once; the store keeps only its SHA-256 hash, the principal, creation, 12-hour expiry and optional revocation time.
- **Deletion ledger**: an append-only JSONL record of minimal deletion intents and completions, containing opaque identifiers, command fingerprints, revisions and timestamps but no project text, mirrored to the mandatory protected target.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: An owner can create and read back a project within a single run, and the read matches the write exactly.
- **SC-002**: 100% of duplicate submissions of a command produce no additional state or events.
- **SC-003**: 100% of concurrent mutations on one revision produce exactly one winner and one explicit conflict.
- **SC-004**: 100% of the canonical schema's valid examples are accepted and invalid examples rejected by the implementation's validator.
- **SC-005**: Everything above is reproducible with a single command in CI, with no network and no paid service.

## Assumptions

- The first slice is local, single-owner and single-host; no remote access, OIDC, modules, models or external effects are in scope. The owner is created by a one-time bootstrap and authenticates through opaque sessions; the loopback `pad-web` interface and the `pad-app` CLI are the two local adapters over the same kernel and store.
- The canonical contract schema and its examples already exist in the repository and are the source of truth.
- SQLite is the initial local store; PostgreSQL is also available as a replaceable trusted adapter behind the same kernel-owned store contract.
- Storage adapters are selected at application composition time. Capability-plugin discovery, installation, activation and execution are outside this slice.
- This slice supports `project.activate`, `project.pause`, `project.resume`, `project.block`, `project.unblock`, `project.complete`, `project.cancel` and `project.archive`. `project.complete` requires evidence for every current criterion and resolves each reference to a retained event or task in the same workflow.
- `project.list` defaults to 50 rows (maximum 100), optionally filters by status and literal substring in title/objective, and returns `workflows` plus an exclusive `next_cursor`. Both adapters provide ASCII case-insensitive substring matching.
- `decision.record` records an owner-confirmed decision on an existing workflow. The kernel refuses a non-owner origin for this operation because an agent proposal alone is not a decision, and it requires every source reference to resolve to a retained event or task in the same workflow.
- `project.export` produces a readable, read-only document of one owner's workflow in `markdown` or `json`. It renders state, tasks, decisions, versions, classes and events without secrets; it is not the portable versioned archive, which remains a separate management operation.
- `approval.issue` returns a pending approval that describes the action, its target and its scope, with a deadline of ten minutes. The kernel, not the caller, derives what is approved: the payload is empty and the target comes from the envelope and the stored workflow.
- `project.delete` performs the local purge atomically and keeps a content-free tombstone, the consumed approval and an idempotent receipt. Its `confirmation_id` is the `approval_id` returned by `approval.issue`; an approval is bound to one owner, one workflow and one revision, is refused once the workflow changed or the deadline passed, and authorizes exactly one deletion. A durable local deletion ledger records the intent before the purge, copies it to the mandatory off-host mirror, fails closed without either, and is reapplied when a restored snapshot opens. Encrypted backups, clean-location restore and the daily-generation prune are implemented; placing the mirror and backup generations on a verified separate physical medium and rehearsing at production size remain gate 2 evidence before real data.
- `archive.create` writes the portable archive of ADR 0005 for the whole owner's instance: a ZIP container with `manifest.json` (`ArchiveManifest`), `workflows.json` (`WorkflowState` documents) and `events.json` (`WorkflowEvent` documents), each declared in the manifest with its SHA-256 and size. It is a read of one consistent snapshot: no event, no command-log row, so a repeated command id yields a fresh archive. It refuses an agent origin and any `workflow_id`/`expected_revision`, and it includes no secret, session, grant, approval record, tombstone or command journal. `events.json` is the history verbatim, so an approval pending at creation stays visible there as an `approval.issued` event; nothing recreates it as a pending approval. `archive.import` previews or applies that container into an empty instance in one transaction, matching the command's `sha256` to the exact bytes; restored workflows belong to the importing owner and no session, grant or approval row is recreated. The archive is plaintext and is not the encrypted backup.
