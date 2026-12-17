# Personal Agent

The Rust implementation of the personal-agent kernel: a deterministic core that
validates commands against versioned contracts and persists project state through
a transactional store.

The design lives elsewhere. Decisions, contracts and specifications are in the
sibling documentation repository `personal-agent-architecture`, which is their
source of truth; this repository holds the code. When code and documents
disagree, the documents win and the code is brought back to them.

## Layout

- `crates/domain` — command and state types, state machines, no I/O
- `crates/kernel` — schema validation and the application service
- `crates/store` — SQLite and PostgreSQL persistence adapters, identity, deletion ledger and encrypted backup
- `crates/app` — the `pad-app` CLI adapter, which requires a proven owner session
- `crates/web` — the `pad-web` loopback owner interface, server-rendered HTML with no script or framework
- `contracts/` — vendored copy of the canonical contracts from
  `personal-agent-architecture`; never edit it, change the source instead
- `specs/` — Spec Kit feature artifacts (specification, plan, tasks, quickstart)

## Running it

```bash
mise install          # pinned tools
mise run build        # cargo build --workspace
mise run test         # cargo test --workspace
```

End-to-end command-line and local web scenarios are in
[`specs/001-kernel-walking-skeleton/quickstart.md`](specs/001-kernel-walking-skeleton/quickstart.md);
section 16 starts the loopback owner interface (`pad-web`).

Current implementation status, the evidence behind each slice and the ordered
next gates are recorded in the documentation repository's
[`IMPLEMENTATION_STATUS.md`](../personal-agent-architecture/docs/architecture/IMPLEMENTATION_STATUS.md).
The proposed first small-scale use — one project, conversation capture into
tasks and decisions, then delayed resumption — is in the
[`pilot trial protocol`](../personal-agent-architecture/docs/architecture/PILOT_TRIAL_PROTOCOL.md);
it runs only after gate 2 closes and is not yet evidence of usefulness.

## Keeping the contracts in step

`contracts/` is a copy, not a second source. Change a contract in
`personal-agent-architecture`, then:

```bash
mise run contracts:sync    # refresh the copy
mise run contracts:check   # fail if the copy has drifted
mise run repos:status      # both repositories: branch, uncommitted paths, last
                           # commit, and whether the copy is still in sync
```

`mise run ci` runs the drift check and the tests, so it needs the documentation
repository checked out next to this one. The CI workflow checks out that
repository into `.docs` and runs the same comparison when the
`ARCH_REPO_TOKEN` secret is set; without it the drift check is skipped and the
build and tests still run against the vendored copy.

The copy is verbatim, documentation READMEs included, so relative links inside
`contracts/` resolve in the documentation repository, not here.

### The `ARCH_REPO_TOKEN` secret

The drift check reads a private repository, which the workflow's own token
cannot do, so it runs only when a token is configured. To enable it:

1. Create a read-only token for `FrancKINANI/personal-agent-architecture`: a
   fine-grained token with **Contents: read-only** and that repository as its
   only resource, or a classic token with the `repo` scope.
2. Add it to this repository as the `ARCH_REPO_TOKEN` secret, under
   Settings → Secrets and variables → Actions → New repository secret.

Keep the token read-only: the workflow only fetches the documents. Without the
secret the check is skipped, and nothing else in the workflow is affected.

## Status

The deterministic kernel foundation is implemented, but it is not pilot-ready:
all schema-defined operations run through the kernel with one local owner
(Argon2id passphrase and opaque sessions), archive creation, verification and
import, a fail-closed deletion ledger with its mandatory off-host mirror,
encrypted backups and clean-location restore, and the loopback-only owner
interface `pad-web`. The `pad-app` CLI remains the scriptable engineering
adapter. There is no remote deployment; `pad-web` binds `127.0.0.1` only. It
must not hold real project data until gate 2's physical backup and ledger medium
and production-size restore evidence are recorded. The agent runtime, modules,
models and external effects are not implemented. Implemented operations,
refusals and their limits are recorded in the feature specification,
`tasks.md`, and the documentation repository's `IMPLEMENTATION_STATUS.md`.
