# Implementation Plan: Kernel Walking Skeleton (Project Tracking)

**Branch**: `001-kernel-walking-skeleton` | **Date**: 2026-10-14 | **Spec**: [spec.md](./spec.md)

**Input**: Feature specification from `specs/001-kernel-walking-skeleton/spec.md`

## Summary

Build the thinnest end-to-end path through the kernel: typed commands for
`project.create`, `project.get`, owner-scoped `project.list`, revision-guarded
`project.update` and supported explicit project transitions are validated
against the canonical JSON Schema and persisted with state, revision and audit
event in one atomic step. Reads render authoritative storage only. Idempotency
by `command_id` and optimistic concurrency by `expected_revision` are proven by
tests. The current CLI scopes data by the submitted principal ID but does not
authenticate that principal. No modules, models, external effects or remote
traffic are involved.

## Technical Context

**Language/Version**: Rust 1.98.0 (pinned in `.mise.toml` and CI), edition 2024

**Primary Dependencies**: `serde`/`serde_json` (contracts), `jsonschema` (Draft 2020-12 validation), `rusqlite` with bundled SQLite (store), `time` (RFC 3339 timestamps), `uuid` (opaque ids), `thiserror` (error taxonomy)

**Storage**: SQLite, single file, WAL, `synchronous = FULL`, foreign keys on; one writer, many readers

**Testing**: `cargo test` for unit and integration tests; the existing the `tools/contract-check` checker (Node) in the `personal-agent-architecture` repository remains the reference validator and the Rust validator must agree with it on the canonical examples, which it reads from the vendored `contracts/`

**Target Platform**: Linux laptop, localhost-only

**Project Type**: single Rust workspace (library crates + one binary)

**Performance Goals**: not a goal of this slice; correctness, atomicity and idempotency are

**Constraints**: no network access during tests; no external effect; bounded input sizes; fail closed on unknown/invalid input

**Scale/Scope**: one host; create/get/list/update and explicit project
transitions except `project.complete` (pending retained-source evidence checks)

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
| VII. Least privilege | The CLI exposes no capability plugins or external effects; owner authentication is not implemented. |
| VIII. Simplicity | Four small crates, a deliberately partial command set, no speculative abstraction. |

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
│   ├── src/lib.rs
│   ├── src/validation.rs
│   └── src/service.rs
├── store/                     # pad-store: trusted SQLite persistence adapter
│   ├── src/lib.rs
│   └── src/sqlite.rs
└── app/                       # pad-app: composition root and CLI adapter
    └── src/main.rs
```

**Structure Decision**: Single Rust workspace with four crates that mirror the
initial trust and dependency boundaries: `domain` (pure types, no I/O),
`kernel` (policy, application services and persistence contract), `store`
(trusted persistence implementation of that contract), and `app` (composition
root). SQLite is statically selected by the composition root; this slice does
not implement storage-plugin loading or capability-plugin execution. The local
web adapter from the first implementation profile is deferred; the CLI is the
initial adapter that exercises the same typed command path.

## Complexity Tracking

Not applicable — no constitution violations.
