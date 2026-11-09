# Personal Agent Architecture Constitution

## Core Principles

### I. The kernel owns truth and policy (NON-NEGOTIABLE)

The kernel is the single authority for identity, permissions, workflow state,
data routing, approvals, orchestration and audit. Models and modules propose;
they never write authoritative state, grant permissions or cause effects
directly. A feature that would let an unprivileged component decide policy is
rejected.

### II. Contracts outlive implementations

Domain types, protocols and state transitions are versioned and provider
independent. A library, provider or transport does not define the domain model.
Behavior required by a feature belongs in a contract, a schema and a validated
example before it belongs in code.

### III. Fail closed

Unknown data, absent authorization, unclassified and uncertain states are
refused, never guessed. An error never widens a permission, and no provider or
route fallback happens silently.

### IV. Human control stays real

New capabilities and consequential effects are visible, attributable and
approved at the right scope. Approval binds to an exact target and parameters;
any material change requires a new decision.

### V. Data must survive change

State, events, export, migration and recovery are core product properties.
State and its matching event are written atomically; every mutation is
idempotent under replay; a stale revision conflicts loudly instead of
overwriting.

### VI. Test-first at the contract boundary

Every contract change ships with machine-checkable examples, and the tests that
exercise the change are written to fail before the behavior is implemented.
Conformance to the canonical schema is verified by a command, not by inspection.

### VII. Least privilege and bounded execution

Permissions are per-invocation, expiring and revocable. No component receives a
general "do anything" capability. Timers, budgets and limits are enforced by the
runtime, not only requested of a model.

### VIII. Simplicity over speculation

The trusted core stays small. Complexity is added only for a real, measured
need, with a contract and an evaluation. A first slice does the least that
proves the architecture end to end.

## Additional Constraints

- The kernel and backend are written in Rust stable; `unsafe` is exceptional,
  isolated and justified.
- Canonical contracts are UTF-8 JSON validated by JSON Schema Draft 2020-12, with
  `format` assertions enforced, not annotated.
- No paid infrastructure or model usage is assumed; a costed proposal precedes
  any spend.
- The first slice executes no third-party module, performs no external effect and
  accepts no remote traffic.

## Development Workflow

- The documentation gate and the applicable acceptance gates close before the
  corresponding code starts.
- Every roadmap change that alters a durable principle or an accepted decision
  updates its ADR or specification and this constitution together.
- Security and recovery failures block promotion regardless of quality averages.

## Governance

This constitution supersedes other practices where they conflict. Amendments
require a documented rationale, a version bump and a migration note for affected
contracts. All changes are reviewed against these principles; deviations must be
justified in writing and recorded.

**Version**: 1.0.0 | **Ratified**: 2026-10-14 | **Last Amended**: 2026-10-14
