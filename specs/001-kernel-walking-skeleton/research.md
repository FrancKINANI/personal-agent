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
  WAL mode with `synchronous = FULL`, foreign keys enabled. Tables: `workflow`,
  `workflow_event`, `command_log`.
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

## Decision: First adapter is a CLI

- **Decision**: The initial adapter is a small CLI that reads a command JSON,
  validates it, applies it and prints the result JSON. The loopback web adapter
  is deferred to the next feature.
- **Rationale**: It exercises the identical typed-command path, is trivially
  scriptable in tests and CI, and keeps the walking skeleton thin. The
  constitution does not require a specific adapter.
- **Alternatives considered**: Building the web adapter now (rejected: more
  surface than the skeleton needs, and orthogonal to the kernel proof).
