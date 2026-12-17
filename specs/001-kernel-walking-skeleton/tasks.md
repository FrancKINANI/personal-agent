---
description: "Task list for the kernel walking skeleton"
---

# Tasks: Kernel Walking Skeleton (Project Tracking)

**Input**: Design documents from `specs/001-kernel-walking-skeleton/`

**Prerequisites**: plan.md, spec.md, research.md, data-model.md, contracts/

> **Repository note.** This feature was implemented inside the
> `personal-agent-architecture` repository, which now holds only the design.
> The workspace, these artifacts and a vendored copy of the contracts live in
> the `personal-agent` repository. Where a task below names
> `tools/contract-check`, `docs/specs/schemas/` or a `.mise.toml` task, read it
> as the documentation repository: the Node checker and the canonical schema
> stayed there, and the workspace validates against `contracts/`.

> **Current status.** The authoritative snapshot, proof and next gates are in
> `personal-agent-architecture/docs/architecture/IMPLEMENTATION_STATUS.md`. The
> verification blocks at the end of this file are a historical log; when they
> disagree with that document, the document is newer and this log is corrected.

**Tests**: Included — SC-004 requires validator agreement with the canonical
examples, and SC-002/SC-003 require reproducible assertions, so tests are
explicitly requested.

**Organization**: Tasks are grouped by user story, with the tests for a story
listed before its implementation tasks. The delivered order was foundation →
implementation → tests, so the checkboxes record what exists, not a red-green
sequence.

**Status**: All schema-defined operations are implemented in the SQLite
adapter: project create/read/list/update and the full transition matrix
(including evidence-guarded `project.complete`), tasks, `decision.record`,
`project.export`, `approval.issue`, `project.delete`, `archive.create`,
`archive.import`, plus the local identity/session commands, the deletion ledger
with its mandatory off-host mirror, encrypted backup/restore/prune and the
loopback `pad-web` interface. The PostgreSQL adapter implements the same
command operations except `project.delete`, which it refuses because it has no
deletion ledger; the CLI refuses PostgreSQL because it has no session store.
The physical backup and ledger medium remains gate 2 evidence.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Setup (Shared Infrastructure)

- [x] T001 Create the Rust workspace and four crates (`Cargo.toml`, `crates/domain`, `crates/kernel`, `crates/store`, `crates/app`)
- [x] T002 [P] Pin workspace dependencies (serde, serde_json, thiserror, time, uuid, sha2, jsonschema, rusqlite)
- [x] T003 [P] Add `.mise.toml` tasks (`contract-check`, `build`, `test`, `ci`) and a CI job running `cargo test`

---

## Phase 2: Foundational (Blocking Prerequisites)

- [x] T004 Define domain types in `crates/domain/src/lib.rs` (ids, DataClass, ProjectStatus + allowed transitions, KernelCommand envelope, event, error taxonomy)
- [x] T005 Define the `Store` trait and normalized `KernelError` codes in `crates/kernel/src/lib.rs`
- [x] T006 Load and compile the canonical schema in `crates/kernel/src/validation.rs`
- [x] T007 Open SQLite in `crates/store/src/sqlite.rs` (WAL, `synchronous = FULL`, foreign keys, schema DDL)
- [x] T008 Create the CLI skeleton in `crates/app/src/main.rs` (parse `--db`, read command JSON, print JSON)

**Checkpoint**: Workspace compiles and the CLI parses a command.

---

## Phase 3: User Story 1 - Create a project (Priority: P1) 🎯 MVP

**Goal**: A valid `project.create` persists a `draft` workflow at revision 1 with
its event atomically; an identical replay changes nothing.

**Independent Test**: Run `project.create`, assert one workflow and one event;
run it again, assert `replayed: true` and no new rows.

### Tests for User Story 1

- [x] T009 [P] [US1] Validator-agreement test in `crates/kernel/tests/schema_conformance.rs` over every canonical valid/invalid example
- [x] T010 [P] [US1] Atomic-create integration test in `crates/store/tests/create.rs` (state + event in one commit; no partial state on error)
- [x] T011 [P] [US1] Idempotent-replay test in `crates/store/tests/idempotency.rs` (same `command_id`, identical content)

### Implementation for User Story 1

- [x] T012 [US1] Implement `project.create` payload type and fingerprint canonicalization in `crates/domain/src/lib.rs`
- [x] T013 [US1] Implement command validation in `crates/kernel/src/validation.rs`
- [x] T014 [US1] Implement `create_project` in `crates/kernel/src/service.rs` (validate → authorize → store → result)
- [x] T015 [US1] Implement the transactional create in `crates/store/src/sqlite.rs` (`BEGIN IMMEDIATE`, guarded insert, event, command log)
- [x] T016 [US1] Wire `project.create` through `crates/app/src/main.rs`

**Checkpoint**: User Story 1 is fully functional and independently testable.

---

## Phase 4: User Story 2 - Read authoritative state (Priority: P1)

**Goal**: `project.get` renders persisted state in a fresh process.

**Independent Test**: Create in one process, read in another against the same db.

### Tests for User Story 2

- [x] T017 [P] [US2] Read test (round-trips objective, criteria, status, revision; not-found is safe). **Placed in `crates/store/tests/create.rs`** rather than a separate `get.rs`: the read-back assertions belong with the write that produces the state, and a second file would duplicate the same harness. Cross-process reading is covered by T026.

### Implementation for User Story 2

- [x] T018 [US2] Implement read path in `crates/store/src/sqlite.rs`
- [x] T019 [US2] Implement `get_project` and state rendering in `crates/kernel/src/service.rs`
- [x] T020 [US2] Wire `project.get` through `crates/app/src/main.rs`

**Checkpoint**: User Stories 1 and 2 both work independently.

---

## Phase 5: User Story 3 - Refuse conflicting writes (Priority: P2)

**Goal**: Idempotency conflict and revision conflict are distinct, observable
errors that change nothing.

**Independent Test**: Same `command_id` with different content → idempotency
conflict; mutation on a stale revision → revision conflict.

### Tests for User Story 3

- [x] T021 [P] [US3] Conflict tests in `crates/store/tests/conflicts.rs` and `crates/store/tests/update.rs`, including stale-revision refusal with no state/event change.

### Implementation for User Story 3

- [x] T022 [US3] Implement idempotency and guarded revision checks in `crates/store/src/sqlite.rs` for `project.create` and `project.update`.
- [x] T023 [US3] Map store outcomes to normalized error codes in `crates/kernel/src/service.rs`

**Checkpoint**: All user stories independently functional.

## Phase 6: Polish & Cross-Cutting Concerns

- [x] T024 [P] Update `TREE.md`, `README.md` and `.gitignore` for the new workspace. `.gitignore` gained `/target/`; `.pi/` and `.specify/` are committed, not ignored, because they carry the Spec Kit prompts and constitution.
- [x] T025 [P] Add a CI job that runs `cargo test --workspace` alongside `contract-check` (`.github/workflows/rust.yml`)
- [x] T026 Run the `quickstart.md` scenarios end to end and record the result

## Phase 7: Revision-guarded project update

- [x] T027 Define `ProjectUpdateInput` and whitelisted field changes in `crates/domain/src/lib.rs`; dispatch `project.update` through the kernel and CLI.
- [x] T028 Apply changed fields, aggregate revision, audit event and idempotency record atomically in the trusted SQLite adapter.
- [x] T029 Test partial updates, stale-revision conflicts, idempotent replay and same-command/different-content conflicts.

## Phase 8: Explicit project transitions

- [x] T030 Implement revision-guarded activate, pause, resume, block, unblock, cancel and archive commands using the canonical project-state matrix.
- [x] T031 Persist transition state, audit event and idempotency receipt atomically; test invalid transitions, required reasons and replay.
- [x] T032 Implement `project.complete` with exact criterion coverage and same-workflow retained-source resolution in both storage adapters.

## Phase 9: Owner-scoped project listing

- [x] T033 Implement `project.list` with status/text filters, deterministic keyset pagination and owner scoping.
- [x] T034 Test filtering, pagination and cross-owner isolation.

## Phase 10: Proposed task creation

- [x] T035 Add a task in `proposed` state with revision-guarded workflow updates, same-workflow dependencies, retained event references, and atomic event/idempotency persistence.
- [x] T036 Test owner scoping, dependency/source validation, aggregate revision conflicts and idempotent replay.

## Phase 11: Task updates and transitions

- [x] T037 Define dedicated task transition commands and reject empty task updates in the canonical schema.
- [x] T038 Implement task update, task state transitions, dependency guards/cycle checks, atomic revisions, events and idempotent replay.
- [x] T039 Test allowed/forbidden transitions, blocked dependencies, cycle prevention, owner scope and replay.

## Phase 12: Attribution, migrations and policy alignment

- [x] T040 Enforce origin completeness in the kernel: an omitted origin or an owner origin is valid; a non-owner origin requires `actor_id` + `actor_version`, and an agent origin also requires `proposal_ref`.
- [x] T041 Persist `trace_id` and `origin.proposal_ref` on `workflow_event` through ordered, checksummed, forward-only migrations (`schema_meta`) in both adapters.
- [x] T042 Refuse `maximum_data_class` `D3` and `unknown` in the workflow contract so `project.create` cannot persist them; move the project transition matrix and task dependency guards into `pad-domain` so both adapters share them.
- [x] T043 Test attribution persistence, incomplete-origin refusal, legacy-database migration, tampered-checksum refusal, the D3/unknown policy and `extensions` in the fingerprint.
- [x] T044 Align the implementation docs and tooling pins (edition 2024, Rust 1.98.0, Node 26.7.0, Node checker counts).

## Phase 13: Owner-confirmed decisions

- [x] T045 Add the append-only `decision` table through migration `0003_decision` and load decisions in both read paths.
- [x] T046 Implement `decision.record`: owner-only policy, revision-guarded write, `decision.recorded` event with attribution, idempotent replay and source retention.
- [x] T047 Test persistence and read-back, replay/conflict/stale revision, agent refusal, unresolved sources, unknown payload fields and event trace.

## Phase 14: Read-only workflow export

- [x] T048 Add `project.export` with `markdown`/`json` rendering of state, tasks, decisions, versions, classes and events.
- [x] T049 Expose workflow events through a new owner-scoped store read and return the rendered document in `CommandResult.export`.
- [x] T050 Test markdown and JSON content, read-only behavior, owner isolation, agent refusal, unsupported formats and unknown fields.

## Phase 15: Owner-only deletion

- [x] T051 Add the `deletion_tombstone` table through migration `0004_deletion_tombstone`, with no foreign key to the purged workflow.
- [x] T052 Implement `project.delete`: owner-only, revision-guarded, confirmation token, one-transaction purge of children/events/workflow/earlier journal rows, tombstone and minimal receipt with `event_id = NULL`.
- [x] T053 Test the purge and tombstone content, receipt replay/conflict, stale revision, foreign owner, agent refusal, wrong confirmation, invalid input and the absence of a business event.

## Phase 16: Owner-issued deletion approval

- [x] T054 Add the `Approval` domain object (`approval_id`, scope fingerprint, target, consequences, deadline, status) and derive the deletion summary from the stored workflow.
- [x] T055 Add the `approval` table and `command_log.approval_id` through migration `0005_approval`, without a foreign key to the workflow.
- [x] T056 Implement `approval.issue`: owner-only, revision-guarded, pending approval plus `approval.issued` event, idempotent replay through the command log.
- [x] T057 Consume the approval inside the `project.delete` transaction with one conditional update; keep the consumed row after the purge.
- [x] T058 Test issuance, replay, single consumption, foreign workflow, stale revision, expiry, non-owner refusal and the old `confirmation_id` shortcut now being refused.

## Phase 17: Portable whole-instance archive

- [x] T059 Define `ArchiveManifest` and `ArchiveFile` in the canonical contract, add `archive.create` with its empty payload and its no-target envelope branch, and cover it with valid and invalid examples.
- [x] T060 Add `Store::snapshot`, returning one owner's workflows and events from a single read transaction, and reuse the existing row mappings in both adapters.
- [x] T061 Implement `archive.create`: owner-only, consistent snapshot, ZIP container with `manifest.json`, `workflows.json` and `events.json`, per-file SHA-256, manifest validated against its own contract before writing.
- [x] T062 Expose the bytes through the CLI (`--out`, default file name) without putting them in stdout, and test manifest counts, digests, owner isolation, empty instance, agent refusal and envelope refusals.

## Phase 18: Archive verification

- [x] T063 Add `KernelError::ArchiveRejected` with the `archive_rejected` wire code, non-retryable, distinct from a malformed command.
- [x] T064 Implement `pad_kernel::archive::inspect`, a pure function over the container bytes deriving every fact instead of trusting the manifest: contract and version, exact entry set once each, per-file size and SHA-256, canonical records, declared counts, event attachment and contiguous sequences, and a declared class never below the records. Report the container digest and size.
- [x] T065 Expose `archive.inspect --archive <file>` in the CLI without `--db` or `--command`, exit 0 on verified and 1 on rejected, and test each invariant by mutation plus a real tampered, smuggled, lying and non-ZIP container.
- [x] T066 Bound the archive reader and writer: refuse a container above 32 MiB, more than 8 entries, a manifest above 4 MiB and any record file above 8 MiB; check the entry count before reading names and read each file through a hard limit. Apply the same ceilings in `build`. Check the file size in the CLI before reading it.
- [x] T067 Refuse a PostgreSQL target the adapter cannot protect: because it speaks no TLS, `PostgresStore::connect` rejects every non-loopback TCP host before opening a connection, and still accepts loopback and Unix-socket targets.

## Phase 19: Local owner identity

- [x] T068 Add `KernelError::Unauthenticated` with the `unauthenticated` wire code, non-retryable and distinct from `forbidden`.
- [x] T069 Add migration `0006_identity`: a `principal` table whose `singleton` column guarantees at most one owner, and a `session` table holding only a token digest, the principal, creation, expiry and revocation. Never edit `0001`-`0005`.
- [x] T070 Implement `SqliteStore::bootstrap_owner` (Argon2id PHC hash, minimum 12 characters, one owner), `open_session` (constant-time verification, 256-bit opaque token, 12-hour lifetime), `close_session` (idempotent) and `SessionAuthority::authenticate`. Expose `owner.bootstrap`, `session.open` and `session.close` in the CLI, reading the passphrase from stdin and never from `argv`.
- [x] T071 Gate the kernel: `ApplicationService::authenticated` refuses any command whose principal the presented token does not prove, before reading the version, schema or payload. A missing, unknown, expired or revoked token is `unauthenticated`; a valid token for another principal is `forbidden`. The CLI refuses the PostgreSQL backend because it has no session store, and fails closed when no owner is bootstrapped.

## Phase 20: Archive import

- [x] T072 Add `ArchiveImportInput` (`mode` = `preview` | `apply`, `sha256`) to the canonical contract, branch `archive.import` on its payload, and sync the copy with `mise run contracts:sync`.
- [x] T073 Refactor `pad_kernel::archive::inspect` into `verify`, returning the inspection plus the records it proved, and add two invariants: unique identifiers inside the container, and every task dependency resolving within its own workflow without a cycle.
- [x] T074 Add `ApplicationService::import_archive`, which runs the same gate and validation as `execute`, accepts only `archive.import`, requires an owner and a container digest equal to the command's `sha256`, reports a preview without writing, and hands the verified records to the store in apply mode.
- [x] T075 Implement `Store::import_archive` in both adapters: one transaction, refusal of a non-empty instance with the colliding workflow named, owner rebinding, no approval/session/grant row, and command-journal idempotency without a business event.
- [x] T076 Expose `archive.import --archive <file>` in the CLI, reusing the bounded reader from `archive.inspect`, and print the preflight report.
- [x] T077 Cover the round trip, preview, digest mismatch, tampered container, collision, replay, forced partial-write failure, non-executable archived approval and owner rebinding; prove each guard by mutation and the whole path through the CLI.

## Phase 21: Independent deletion ledger

- [x] T078 Add `DeletionLedger`: an append-only JSONL file of minimal intents and completions, each flushed and `fsync`ed before returning, with a persisted monotonic sequence and fail-closed parsing.
- [x] T079 Make `SqliteStore` hold the ledger beside the connection, default it to `<db>.deletion-ledger`, expose `open_with_ledger` / `open_in_memory_with_ledger`, and refuse `project.delete` with `dependency_unavailable` when no ledger is configured.
- [x] T080 Append the durable intent before the purge and fail closed if it cannot be written; hide the workflow from reads as soon as the intent exists; append the completion after commit.
- [x] T081 Reapply every ledger entry when a store opens: purge a still-present workflow, write its tombstone and command-log row, consume a pending approval, and complete a still-pending intent.
- [x] T082 Make the PostgreSQL `delete_workflow` refuse with `dependency_unavailable`, add `--ledger <path>` to the CLI, and cover intent+completion, fail-closed write, restore replay, pending recovery, fingerprint conflict, missing ledger and sequence monotonicity; prove each guard by mutation and the whole path through the CLI.

## Phase 22: Encrypted backup and restore rehearsal

- [x] T083 Add `crates/store/src/backup.rs`: a versioned container with a magic header, random salt and nonce, Argon2id key derivation and ChaCha20-Poly1305 encryption, plus a manifest carrying both blob digests and the ledger high-water sequence.
- [x] T084 Implement `backup.create`: a `VACUUM INTO` snapshot, the validated ledger, the manifest and both blobs sealed into one file written `0600`; refuse an existing target and write nothing on failure.
- [x] T085 Implement `backup.restore`: decrypt, verify digests and sequence, refuse a non-clean target, use the embedded ledger or a `--newest-ledger` that is at least as new and contains every embedded intent, apply it by opening the store, and remove partial files on failure.
- [x] T086 Revoke every session and expire every pending approval after a restore, so a token or confirmation from the snapshot cannot authorize anything.
- [x] T087 Expose `backup.create` and `backup.restore` in the CLI with passphrases on stdin, `--out`, `--backup` and `--newest-ledger`.
- [x] T088 Cover the round trip, no plaintext, embedded and newer ledgers, an older ledger refusal, wrong passphrase, tampering, existing target, corrupt ledger and authority invalidation; prove the guards by mutation and rehearse a clean-location restore with timing evidence.

## Phase 23: Post-audit hardening of deletion and backup

- [x] T089 Serialize ledger appends across processes: an exclusive `<ledger>.lock` advisory lock, a reload under the lock, and a concurrent-writer test that proves distinct sequences.
- [x] T090 Keep the plaintext `VACUUM INTO` snapshot in a private `0700` directory as a `0600` file, remove it on every path, and write the sealed container and restored files through a private temporary file renamed into place.
- [x] T091 Refuse a restore that would use the backup's embedded ledger unless the operator passes `--accept-embedded-ledger`, so a backup older than a deletion cannot silently resurrect it.
- [x] T092 Check the backend and session token before reading the command file, cap the command read at 1 MiB, and run the PostgreSQL adapter test in CI against a disposable loopback database.
- [x] T093 Ignore and repair an uncommitted trailing ledger fragment so a failed append cannot stop the store from opening.

## Phase 24: Second-audit hardening of authority and backup

- [x] T094 Rename `ApplicationService::new` to `ApplicationService::unauthenticated`, so a deployed entry point has no neutral default constructor and the only production path is `authenticated`.
- [x] T095 Publish the sealed backup and restored files with an atomic hard link, which refuses an existing target without a race; a filesystem without hard links falls back to a checked rename under the single-owner assumption. A concurrent-publish unit test proves exactly one winner.
- [x] T096 Read the deletion ledger after the database snapshot, so a concurrent deletion cannot leave a backup with no workflow and no evidence; a stress test races the two operations and asserts the invariant.
- [x] T097 Cap the snapshot and the backup file at 1 GiB and refuse an oversize backup before reading it, because the local profile seals the whole payload in memory.
- [x] T098 Raise the owner and backup passphrase floors to 15 characters (NIST SP 800-63B-4 single-factor floor) and document the residual offline-attack and custody assumptions.
- [x] T099 Document the local tamper model: the ledger is logically append-only but not cryptographically tamper-evident against a local write adversary.
- [x] T100 Pin the deployed entry point with integration tests that run the real binary: a command without a session is refused before its file is read, and a foreign backend is refused because it has no session store.
- [x] T101 Record the selected backup medium profile: a dedicated USB 3.2 Gen 2 SSD (500 GB–1 TB) encrypted with LUKS2, mounted on demand, with a 30-day generation layout; purchase, device verification and physical placement of the ledger mirror remain open. The mirror itself is implemented in T102.
- [x] T102 Make the off-host ledger mirror mandatory for `project.delete`: `--ledger-mirror` or `PAD_LEDGER_MIRROR`, an atomic `fsync`ed mirror replace before any purge, a refusal when the mirror is missing, unwritable or records a foreign deletion, a store that will not open on a pending intent absent from the mirror, and a restore path that treats its supplied ledger as the protected evidence. Integration tests, mutation proofs and a CLI run cover each refusal.
- [x] T103 Expire daily backup generations with `backup.prune --backup <dir> --keep-days <n>`: a preview unless `--apply`, only exact `YYYY-MM-DD.padbak` regular files, an inclusive window, no symlink or directory following, a refusal for a zero window or a non-directory, and the newest generation always kept. Five integration tests, mutation proofs and a CLI run cover the behaviour; the physical 30-day listing remains Gate 2 evidence.
- [x] T104 Add `scripts/backup-rehearsal.py`: seed a synthetic storage-scale database, run the real binary for `backup.create` and `backup.restore`, measure wall time and peak RSS, verify counts and integrity, check the sealed file for plaintext, and emit a JSON report. A release-binary run at 5,000 workflows / 305,000 rows recorded 1.22 s create and 1.08 s restore; a 20-workflow version runs in CI. The physical-medium and largest-dataset run remains Gate 2.

## Phase 25: Passphrase rotation and offline recovery

- [x] T105 Implement `SqliteStore::rotate_passphrase`: one immediate transaction that re-authenticates the acting session, re-verifies the old passphrase, installs a new Argon2id hash under the 15-character floor, and revokes every other live session of the owner. A wrong old passphrase, a weak new one, or an unknown, expired or revoked acting session changes nothing. Five store tests cover each refusal and the successful path.
- [x] T106 Expose `owner.rotate --db <path>` in the CLI, resolving the acting session from `--session` or `PAD_SESSION` and proving it before either secret is read, then reading the old and new passphrases from stdin. Two entry-point tests run the real binary: the pre-check refusal leaves stdin unread, and the full path re-hashes, revokes the other session, refuses the old passphrase afterwards, and keeps the acting session usable.
- [x] T107 Document and pin the recovery policy: no in-application reset, since a command that rewrites the owner without a passphrase is an unauthenticated root key; the documented procedure is offline — copy the database, delete every `session` and the single `principal` row, bootstrap again under a new `principal_id`; a restored backup keeps its snapshot passphrase and revokes the sessions it held; rotation does not reach old generations. A store test executes the documented steps, and eight mutations across verification, re-hash, floor, revocation, the CLI pre-check and recovery each turn a test red.

---

## Historical verification record

Initial verification record from 2026-10-14 after T024/T025 (before the update,
transition and list implementations):

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo build --workspace` | success |
| `cargo test --workspace` | 9 tests passed, 0 failed (11 suites, doc-tests empty) |
| `npm run check` (`tools/contract-check`) | 28 valid accepted, 49 invalid rejected, 41 allowed / 13 forbidden transitions |
| `mise run ci` | passed |
| `mise run spec-kit-check` | Spec Kit CLI ready |

End-to-end `quickstart.md` run, all against a fresh database:

| Step | Observed |
|---|---|
| create | `status: completed`, `new_revision: 1`, `replayed: false`, one `event_id` |
| identical replay | `replayed: true`, same `workflow_id`, same revision, still 1 workflow / 1 event |
| `project.get` in a fresh process | `state.status: draft`, `revision: 1`, title round-tripped |
| same `command_id`, changed content | `idempotency_conflict`, exit 1, still 1 workflow / 1 event |

Refusal paths verified through the CLI: unknown `input` field and invalid
`maximum_data_class` → `schema_violation`; unknown top-level field, malformed
JSON, unreadable file and a CLI/command operation mismatch → `invalid_envelope`;
unknown `workflow_id` → `not_found`. All exit 1 and persist nothing.

Current verification after T032 and T037-T058:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 66 tests passed, 0 failed; PostgreSQL integration test ignored unless `PAD_TEST_POSTGRES_URL` is provided |
| `npm run check` (`tools/contract-check`) | 35 valid accepted, 57 invalid rejected, 41 allowed / 13 forbidden transitions |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `git diff --check` | clean |

Current verification after T059-T067:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 95 tests passed, 0 failed; PostgreSQL integration test ignored unless `PAD_TEST_POSTGRES_URL` is provided |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| contract check | 35 valid accepted, 57 invalid rejected, 41 allowed / 13 forbidden transitions |

Archive verification was proven by mutation, not only by passing tests: seven
deliberate defects (digest comparison, entry-set equality, per-record contract,
counts, event attachment, sequence continuity, class ordering) each turned at
least one test red. Four real containers exercise the CLI end to end: a valid
one reports `verified` with the same digest as `sha256sum`; a tampered one, a
smuggled entry, a lying data class and a non-ZIP file are each refused with the
offending entry or field named, all with exit 1.

The resource bounds are proven the same way: removing the container check, the
entry-count check, the manifest limit, the record limit, the writer's record
check, or the one-byte read headroom each turns at least one test red. End to
end, the CLI refuses a 33 MiB file and a 4 GiB sparse file in about 10 ms with
`archive_rejected`, which shows the size is checked before the file is read.
The PostgreSQL host guard is exercised with loopback, socket, remote and mixed
targets; the remote string never reaches a connection attempt.

Current verification after T068-T071:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 105 tests passed, 0 failed; PostgreSQL integration test ignored unless `PAD_TEST_POSTGRES_URL` is provided |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | clean |

The identity gate is proven by mutation: skipping the gate call, accepting a
mismatched principal, ignoring revocation, ignoring expiry, storing the bearer
token instead of its digest, skipping passphrase verification, accepting a weak
passphrase, and dropping the single-owner constraint each turn at least one
test red. Seven integration tests cover the adapter (one owner, refused second
bootstrap, weak passphrase, argon2id at rest, right vs wrong passphrase, closed
session, service gate), two unit tests cover expiry and the passphrase bound,
and one kernel unit test covers the gate policy directly.

End to end against a real database: bootstrap prints a principal and stores a
`$argon2id$` hash; a second bootstrap is refused with `forbidden`; a wrong
passphrase is `unauthenticated`; a command with no token is `unauthenticated`; a
valid token with a forged `principal_id` is `forbidden`; the honest pair
completes; an unknown token is `unauthenticated`; a closed token is refused with
`unauthenticated: session revoked`; `session.open` on an empty database reports
that no owner is bootstrapped; and `--backend postgres` refuses with `forbidden`
because it has no session store.

Current verification after T072-T077:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 116 tests passed, 0 failed; PostgreSQL integration test ignored unless `PAD_TEST_POSTGRES_URL` is provided |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | clean |
| contract check | canonical examples still accepted and rejected; `archive.import` adds no example file |

Archive import is proven by nine integration tests: a verified container
restores into an empty instance with its tasks, decisions and three events; a
preview writes nothing; a command digest that disagrees with the bytes is
refused; a tampered record file that keeps its length is refused by the
manifest digest; a non-empty instance is refused with the colliding workflow
named; the same command replays without writing twice; a forced duplicate
primary key inside the transaction leaves no workflow, task or event behind; an
archived `approval.issued` event cannot authorize `project.delete`; and the
restored workflow belongs to the importing principal, not the source owner.

Each guard is killed by mutation: skipping the digest comparison, the
empty-instance check, the command-journal insert or the identifier check turns
at least one test red. Two verification tests were added for duplicate
identifiers and a dangling task dependency.

End to end against two real databases: `archive.create` writes a ZIP whose
digest matches `sha256sum`; `archive.inspect` reports `verified`; a preview
returns `applied: false` with the counts and leaves the target empty; apply
returns `applied: true`; `project.get` as the new owner returns the restored
workflow; the source owner's id is refused because it does not match the
session;
replaying the same command returns `replayed: true`; and a second import with a
new command id fails with `archive_rejected` naming the colliding workflow.

Current verification after T078-T082:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 123 tests passed, 0 failed; PostgreSQL integration test ignored unless `PAD_TEST_POSTGRES_URL` is provided |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | clean |
| contract check | no drift; the ledger adds no wire contract |

The ledger is proven by seven integration tests in
`crates/store/tests/deletion_ledger.rs`: a deletion writes one intent and one
completion with the request fingerprint and revision; an unwritable ledger
refuses the deletion and leaves the workflow, pending approval and journal
untouched; opening a pre-deletion snapshot with the ledger purges the workflow
and restores its tombstone and journal row; a pending intent is completed at
open; a reused command id with another fingerprint is `idempotency_conflict`; a
store without a ledger refuses to delete; and sequences never repeat.

Each guard is killed by mutation: disabling the durable write, the completion
record or the recovery pass turns at least one test red. End to end through the
CLI, `project.delete --ledger ledger.jsonl` prints a completed deletion and
writes both records; opening a pre-deletion snapshot with the same ledger
returns an empty list, `not_found` for the workflow, and a restored tombstone;
and a deletion whose ledger path is unreadable fails with
`dependency_unavailable` while `project.get` still returns the workflow.

Current verification after T083-T088:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 141 tests passed, 0 failed; the PostgreSQL integration test runs in CI against a disposable loopback database |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | clean |
| contract check | no drift; backups add no wire contract |

The encrypted backup is proven by thirteen integration tests in
`crates/store/tests/backup.rs`: a round trip restores the workflow into a clean
directory; the file contains no project title; a crash-window intent is
completed from the embedded ledger; a newer external ledger purges a workflow
deleted after the backup while an older ledger is refused; a wrong passphrase
and a tampered byte are refused; an existing target is refused; the manifest and
magic header have the expected shape; a corrupt ledger blocks creation; a short passphrase
is refused; an unacknowledged embedded ledger is refused; a failed write leaves no
target; an oversize backup is refused before it is read; a deletion raced
against a backup never leaves a backup without an evidence record; and a restore
revokes snapshot sessions and expires pending approvals.
Disabling the external-ledger path, emptying the embedded ledger, skipping
authority invalidation, removing the ledger lock, or dropping the passphrase
floor each turns at least one test red.

Clean-location rehearsal: a 115,033-byte backup was created in 0.579 s, the
workflow was deleted, and the restore with the newer ledger completed in
0.688 s with zero workflows, one tombstone and the deletion journal row; the
old session was refused. This is a toy-size RTO observation; the physical
medium and production-size restore remain deployment evidence.

Verification after T105-T107 (historical; superseded by the gate 4 snapshot below):

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 158 tests passed, 0 failed, 1 ignored (the PostgreSQL integration test, which CI runs against a disposable loopback database) |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| contract check | no drift; rotation adds no wire contract |

Rotation and recovery are proven by five store tests and two entry-point tests.
The store tests cover the re-hash plus revocation of the other sessions, a wrong
old passphrase that changes nothing, a weak new passphrase that changes nothing,
an unknown or revoked acting session, and the documented offline recovery; the
entry-point tests run the real binary and prove the session is checked before
stdin is read. Mutation proofs: skipping the old-passphrase verification,
installing the stored hash instead of a new one, dropping the length floor,
revoking no session, revoking the acting session, ignoring a revoked token,
moving the CLI pre-check after the secret read, and deleting only the sessions
during recovery each turn at least one test red.

CLI run on a temporary database: `owner.bootstrap`, then `owner.rotate` with the
old and new passphrases and a live session printed `status: rotated`,
`principal_id` unchanged and `revoked_sessions: 0` (the acting session was the
only one); `session.open` with the old passphrase was refused with
`unauthenticated`, and the new passphrase opened a session.

## Phase 26: Owner-facing local web interface (Gate 4)

- [x] T108 Add the `pad-web` crate (`crates/web`), a standard-library-only loopback adapter: bounded HTTP/1.1 request parsing and response writing, urlencoded form parsing that refuses duplicate fields, HTML escaping, server-rendered pages, and a foreground binary bound to `127.0.0.1` only (`--db`, `--port`, `--ledger`, `--ledger-mirror`; `PAD_LEDGER_MIRROR` fallback). The store exposes `has_owner`, `session_csrf_token`, and `SESSION_LIFETIME_HOURS`. The adapter carries no policy: it builds `KernelCommand` envelopes and calls `ApplicationService::authenticated`.
- [x] T109 Implement the owner flows and security guards: one-time setup, login/logout, project list/create/detail/update, project transitions including completion evidence, task add/update/transitions, decisions, Markdown/JSON export, kernel-issued deletion approval and confirmed deletion. Every authenticated POST checks the CSRF token derived as `sha256("pad-csrf-v1\n" || session_token)`; the session cookie is `HttpOnly; SameSite=Strict`; a foreign `Host` is refused with 400 and a foreign `Origin` on POST with 403; baseline headers include a no-script CSP, `no-store`, `nosniff` and frame denial. Kernel errors map to distinct 401/403/404/409/422/503/500 pages. Hidden `command_id` gives idempotent replay; the hidden revision gives 409 on stale edits. Deletion fails closed with 503 when no mirror is configured.
- [x] T110 Add the mutation proof for the interface: host check, origin check, cookie flags, CSRF check, logout revocation, HTML escaping, baseline headers, duplicate form refusal, conflict status mapping, form command-id preservation, unauthenticated POST status, second-bootstrap refusal, confirmation id forwarding, completion-evidence forwarding, and task-operation forwarding each turn at least one test red (15 mutations).
- [x] T111 Prove the interface against the real binary on an ephemeral loopback port: setup, wrong and correct login, cookie flags, project create with escaped markup, activate, task add and ready, decision, Markdown export, approval issue, confirmed deletion, two mirror lines, foreign Host 400, foreign Origin and missing CSRF 403, logout revocation, and no passphrase in server output.
- [x] T112 Record the interface in the docs: SYSTEM_SPEC "Local web interface", IMPLEMENTATION_STATUS gate 4 closure and security posture, LIMITATIONS readiness rows, DEPLOYMENT run instructions, and quickstart section 16.
- [x] T113 Clarify the `Origin` refusal: name the rejected value and the expected loopback listener, point an opaque `Origin: null` (embedded or sandboxed preview) at a normal browser tab, keep HTML escaping, and cover both cases with unit tests.

Current verification after T108-T113:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo test --workspace` | 189 tests passed, 0 failed, 1 ignored (the PostgreSQL integration test, which CI runs against a disposable loopback database) |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| contract check | no drift; the interface adds no wire contract |

Gate 4 acceptance: identity is the same opaque session model, CSRF is checked
on every authenticated POST, pages are server-rendered HTML with no frontend
framework or script, and the adapter holds no policy. The web crate has 23 unit
tests and 6 integration tests over a real loopback socket (including one with
no mirror proving 503 and no purge); the store additions have 2 tests. The 15
mutations each turn at least one test red.

Runtime proof: the real `pad-web` binary served an ephemeral loopback port;
setup, a refused wrong passphrase, login with `HttpOnly; SameSite=Strict`,
project create (markup escaped in the page), activate, task add and ready,
decision, Markdown export, deletion approval and confirmed deletion all
succeeded, the mirror held the two ledger records, foreign `Host` returned 400,
foreign `Origin` and missing CSRF returned 403, logout revoked the cookie, and
the server output never contained the passphrase.

## Dependencies & Execution Order

- Setup (Phase 1) → Foundational (Phase 2) → User Stories.
- US1 and US2 are both P1; US2 depends only on the foundation and the same store.
- US3 hardens the store built for US1.

## Implementation Strategy

MVP = Setup + Foundational + User Story 1. Deliver incrementally, validating each
checkpoint with `cargo test`.
