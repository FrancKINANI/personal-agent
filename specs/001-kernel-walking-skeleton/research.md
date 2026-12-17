# Phase 0 Research: Kernel Walking Skeleton

## Decision: JSON Schema validator for Rust

- **Decision**: Use the `jsonschema` crate, resolving the draft from the schema's
  `$schema` (Draft 2020-12), with format assertions enabled.
- **Rationale**: The specification requires Draft 2020-12 with `date-time`
  enforced, not annotated. `jsonschema` supports 2020-12 and format validation
  and can load the existing `core-contracts.schema.json` unchanged.
- **Alternatives considered**: Hand-written validators (rejected: duplicates the
  contract and drifts); `valico` (weaker 2020-12 coverage).
- **Open risk**: The Rust validator must agree with the Node `ajv` checker used
  today. Mitigation: a test that runs the implementation validator over every
  canonical valid/invalid example and asserts the same accept/reject outcome.

## Decision: Storage engine and transaction shape

- **Decision**: SQLite via `rusqlite` (bundled), `BEGIN IMMEDIATE` for mutations,
  WAL mode with `synchronous = FULL`, foreign keys enabled. The schema evolved
  through ordered, checksummed migrations `0001`-`0006` covering workflow,
  tasks, events, decisions, tombstones, approvals, command log, principal and
  sessions. PostgreSQL is available as an optional adapter behind the same
  contract; the CLI refuses it because it has no session store.
- **Rationale**: The transaction/recovery protocol specifies exactly this shape:
  take the write lock up front, guard updates with `WHERE revision = ?`, and log
  commands for idempotent replay. Bundled SQLite removes a system dependency.
- **Alternatives considered**: A document store (rejected: weaker transaction
  guarantee for the state+event pairing).

## Decision: Command representation

- **Decision**: One `KernelCommand` struct whose `input` is an internally tagged
  enum by `operation`. `workflow_id` and `expected_revision` live only on the
  envelope; the payload carries operation fields only.
- **Rationale**: Matches the fixed contract (single source of truth for target
  and revision) and keeps serde deserialization unambiguous.
- **Alternatives considered**: Generic JSON passthrough (rejected: loses typing
  and re-introduces policy interpretation in the store).

## Decision: Idempotency fingerprint

- **Decision**: SHA-256 over the canonical serialization of
  `{principal_id, origin, operation, workflow_id, expected_revision, input,
  source_refs, extensions}`.
- **Rationale**: Matches the recovery protocol after the review fix that
  includes provenance and the versioned extension space. Provenance or
  extension differences must not silently replay.
- **Alternatives considered**: Hashing only the payload (rejected: drops actor
  and target from the identity of the request).

## Decision: First adapter is a CLI; loopback web adapter added later

- **Decision**: The initial adapter is a small CLI that reads a command JSON,
  validates it, applies it and prints the result JSON. Gate 4 later added the
  loopback owner interface `pad-web` as a second adapter over the same
  `ApplicationService::authenticated` path, with server-rendered HTML, no
  framework or script, session-derived CSRF tokens and `Host`/`Origin` checks.
- **Rationale**: The CLI is scriptable in tests and CI and keeps the command
  proof thin. The web adapter was deferred until the local identity and session
  model existed, then built without duplicating policy or storage.
- **Alternatives considered**: Building the web adapter in the first skeleton
  (rejected: more surface than the initial kernel proof needed).

## Follow-on decisions (implemented after the first slice)

- **Local identity**: one owner bootstrapped with a passphrase of at least 15
  characters read from stdin, stored as an Argon2id PHC hash; opaque 256-bit
  session tokens stored only as SHA-256 hashes with 12-hour expiry; passphrase
  rotation revokes the owner's other sessions; recovery is offline and
  owner-executed.
- **Portable archive**: ZIP container with canonical manifest, workflow and
  event records; bounded verification inspects bytes without trusting the
  manifest; `archive.import` previews or applies into an empty instance and
  rebinds ownership without importing sessions or approvals.
- **Deletion ledger and backups**: append-only JSONL ledger with an exclusive
  lock, mandatory off-host mirror and fail-closed deletion; encrypted
  `PADBAK01` backup of the snapshot and ledger with clean-location restore and
  previewed daily-generation pruning. The physical medium remains gate 2.
- **Loopback owner interface**: `pad-web` uses the standard library HTTP parser
  and server-rendered HTML, binds `127.0.0.1` only, and carries no policy.
