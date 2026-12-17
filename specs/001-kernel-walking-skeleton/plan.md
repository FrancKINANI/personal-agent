# Implementation Plan: Kernel Walking Skeleton (Project Tracking)

**Branch**: `001-kernel-walking-skeleton` | **Date**: 2026-10-14 | **Spec**: [spec.md](./spec.md)

**Input**: Feature specification from `specs/001-kernel-walking-skeleton/spec.md`

## Summary

Build the end-to-end typed command path through the kernel: every
schema-defined project, task, decision, approval, export, archive and deletion
operation is validated against the canonical JSON Schema and persisted with
state, revision and audit event in one atomic step. Reads render authoritative
storage only. Idempotency by `command_id` and optimistic concurrency by
`expected_revision` are proven by tests. The kernel is composed behind two
local adapters: `pad-app` (CLI) and `pad-web` (loopback owner interface).

Both adapters use `ApplicationService::authenticated`: one local owner is
created by a one-time passphrase bootstrap (Argon2id hash), and every command
carries a live opaque session token that proves the claimed principal. Archive
creation, verification and import, the fail-closed deletion ledger with its
mandatory off-host mirror, and encrypted backup/restore/prune are implemented.
`pad-web` uses the same session model with an `HttpOnly; SameSite=Strict`
cookie, CSRF tokens and `Host`/`Origin` checks, and holds no policy. No modules,
model calls, external effects or remote traffic are involved. The physical
backup and deletion-ledger medium evidence remains gate 2.

## Technical Context

**Language/Version**: Rust 1.98.0 (pinned in `.mise.toml` and CI), edition 2024

**Primary Dependencies**: `serde`/`serde_json` (contracts), `jsonschema` (Draft 2020-12 validation), `zip` (portable archive), `rusqlite` with bundled SQLite and `postgres` (store adapters), `argon2` and `chacha20poly1305` (identity and backup encryption), `getrandom`, `rpassword`, `sha2`, `time` (RFC 3339 timestamps), `uuid` (opaque ids), `thiserror` (error taxonomy); `pad-web` uses the standard library HTTP/form/HTML helpers plus `serde_json`

**Storage**: SQLite, single file, WAL, `synchronous = FULL`, foreign keys on, ordered checksummed migrations `0001`-`0006`; one writer, many readers. PostgreSQL is an optional adapter preserving the same transaction contract; it has no session store or deletion ledger, so the CLI refuses it.

**Testing**: `cargo test` for unit and integration tests, including loopback HTTP integration tests against a real SQLite file; the `tools/contract-check` checker (Node) in the `personal-agent-architecture` repository remains the reference validator and the Rust validator must agree with it on the canonical examples, which it reads from the vendored `contracts/`

**Target Platform**: Linux laptop, localhost-only

**Project Type**: single Rust workspace (five crates and two local binaries, `pad-app` and `pad-web`)

**Performance Goals**: not a goal of this slice; correctness, atomicity and idempotency are

**Constraints**: no network access during tests; no external effect; bounded input sizes; fail closed on unknown/invalid input

**Scale/Scope**: one host; all schema-defined operations, local identity and sessions, portable archive create/verify/import, deletion ledger with mandatory off-host mirror, encrypted backup/restore/prune, and the loopback owner web interface. Model assistance, agent runtime, modules and external effects are out of scope.

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

| Principle | How this plan satisfies it |
|---|---|
| I. Kernel owns truth and policy | Validation, authorization and the write path live in the kernel crate; the store holds no policy. |
| II. Contracts outlive implementations | Command shapes are validated against the repository's existing Draft 2020-12 schema, not a private type. |
| III. Fail closed | Unknown fields, invalid schema and mismatched revisions are refused with normalized error codes. |
| IV. Human control | Only owner-principal commands are accepted; the actor is recorded on every mutation. |
| V. Data must survive change | State + revision + event are written in one SQLite transaction; recovery reads authoritative state. |
| VI. Test-first at the contract boundary | A validator-agreement test over the canonical examples is written before the store code. |
| VII. Least privilege | Both local adapters require an owner session proving the claimed principal; `pad-web` binds `127.0.0.1` only and adds CSRF and `Host`/`Origin` checks; no capability plugins or external effects are exposed. |
| VIII. Simplicity | Five small crates, a bounded schema-defined command set, server-rendered HTML with no framework or script, no speculative abstraction. |

No violations; Complexity Tracking is not required.

## Project Structure

### Documentation (this feature)

```text
specs/001-kernel-walking-skeleton/
├── plan.md              # This file
├── spec.md              # Feature specification
├── research.md          # Phase 0 output
├── data-model.md        # Phase 1 output
├── quickstart.md        # Phase 1 output
├── contracts/           # Phase 1 output
├── checklists/
│   └── requirements.md
└── tasks.md             # Phase 2 output
```

### Source Code (repository root)

```text
Cargo.toml                     # workspace
crates/
├── domain/                    # pad-domain: ids, data class, states, command + event types
│   └── src/lib.rs
├── kernel/                    # pad-kernel: policy, schema validation + Store contract
│   ├── src/{archive,export,lib,service,validation}.rs
│   └── tests/schema_conformance.rs
├── store/                     # pad-store: SQLite/PostgreSQL, identity, ledger, backup
│   ├── src/{backup,identity,ledger,lib,postgres,sqlite}.rs
│   └── tests/
├── app/                       # pad-app: composition root and CLI adapter
│   ├── src/main.rs
│   └── tests/entry_point.rs
└── web/                       # pad-web: loopback owner interface
    ├── src/{forms,html,http,lib,main,pages}.rs
    └── tests/interface.rs
```

**Structure Decision**: Single Rust workspace with five crates that mirror the
local trust and dependency boundaries: `domain` (pure types, no I/O), `kernel`
(policy, application services and persistence contract), `store` (trusted
persistence, identity, ledger and backup implementation of that contract),
`app` (CLI composition root) and `web` (loopback HTTP adapter). SQLite is
statically selected by each composition root; this slice does not implement
storage-plugin loading or capability-plugin execution. Both adapters exercise
the same `ApplicationService::authenticated` command path, and `pad-web` adds
no policy of its own. Model assistance, agent runtime and executable modules
remain deferred to later features.

## Complexity Tracking

Not applicable — no constitution violations.
