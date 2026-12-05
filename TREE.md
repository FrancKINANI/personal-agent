# Repository tree

This tree describes the files of the personal-agent implementation. The design
documents live in the sibling `personal-agent-architecture` repository. Locally
generated directories ignored by Git (`target/`) are not represented.

```text
personal-agent/
├── .devcontainer/devcontainer.json
├── .github/workflows/rust.yml     (fmt, build and tests)
├── .gitignore
├── .mise.toml                     (tools and tasks)
├── .pi/prompts/speckit.*          (Spec Kit command prompts)
├── .specify/                      (Spec Kit constitution, templates and scripts)
├── Cargo.toml                     (workspace root)
├── Cargo.lock
├── README.md
├── TREE.md
├── crates/
│   ├── domain/                    (pure domain model and state machines, no I/O)
│   ├── kernel/                    (command validation, application service)
│   │   ├── src/{archive,export,lib,service,validation}.rs
│   │   └── tests/schema_conformance.rs
│   ├── store/                     (SQLite and PostgreSQL persistence adapters)
│   │   ├── src/{backup,identity,ledger,lib,sqlite,postgres}.rs
│   │   └── tests/{approvals,archive,archive_import,archive_inspect,archive_limits,attribution,backup,common,conflicts,create,decisions,deletion,deletion_ledger,export,identity,idempotency,list,migrations,tasks,transitions,update}
│   └── app/                       (CLI adapter: pad-app)
├── contracts/                     (vendored copy of the canonical contracts)
│   ├── core-contracts.schema.json
│   ├── state-transitions.json
│   └── examples/
│       ├── README.md
│       ├── cases.json
│       ├── transitions.json
│       ├── valid/                 (canonical accepted instances)
│       └── invalid/               (rejected instances with declared reasons)
├── scripts/repos-status.sh        (summarizes both repositories)
└── specs/
    └── 001-kernel-walking-skeleton/
        ├── spec.md
        ├── plan.md
        ├── research.md
        ├── data-model.md
        ├── quickstart.md
        ├── tasks.md
        ├── checklists/requirements.md
        └── contracts/commands.md
```

## How it fits together

`contracts/` is a copy of `docs/specs/schemas/` from the documentation
repository, which remains the source of truth; `mise run contracts:sync`
refreshes it and `mise run contracts:check` fails when the two have diverged.
`crates/kernel` validates every command against that schema before the
application service runs, and `crates/store` implements the persistence
contract behind SQLite or PostgreSQL, composed statically by `crates/app`.

The scope of this slice is fixed by
[`specs/001-kernel-walking-skeleton/spec.md`](specs/001-kernel-walking-skeleton/spec.md),
with its plan, tasks and commands contract. The CLI authenticates one local
owner with an Argon2id passphrase and opaque sessions, but it is not ready for
real project data.
