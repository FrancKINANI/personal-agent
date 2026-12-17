# Repository tree

This tree describes the tracked files of the personal-agent implementation. The
design documents live in the sibling `personal-agent-architecture` repository.
Locally generated `target/` and untracked tooling directories (`.devcontainer/`,
`.specify/`, `.pi/`) are not represented.

```text
personal-agent/
├── .github/workflows/rust.yml     (fmt, clippy, tests, PostgreSQL and contract drift)
├── .gitignore
├── .mise.toml                     (tools and tasks)
├── Cargo.toml                     (workspace root)
├── Cargo.lock
├── README.md
├── TREE.md
├── crates/
│   ├── domain/                    (pure domain model and state machines, no I/O)
│   ├── kernel/                    (command validation and application service)
│   │   ├── src/{archive,export,lib,service,validation}.rs
│   │   └── tests/schema_conformance.rs
│   ├── store/                     (SQLite and PostgreSQL persistence adapters)
│   │   ├── src/{backup,identity,ledger,lib,postgres,sqlite}.rs
│   │   └── tests/{approvals,archive,archive_import,archive_inspect,archive_limits,attribution,backup,backup_prune,common,conflicts,create,decisions,deletion,deletion_ledger,export,identity,idempotency,list,migrations,tasks,transitions,update}.rs
│   ├── app/                       (CLI adapter and composition root: pad-app)
│   │   ├── src/main.rs
│   │   └── tests/entry_point.rs
│   └── web/                       (loopback owner interface: pad-web)
│       ├── src/{forms,html,http,lib,main,pages}.rs
│       └── tests/interface.rs
├── contracts/                     (vendored copy of the canonical contracts)
│   ├── core-contracts.schema.json
│   ├── state-transitions.json
│   └── examples/
│       ├── README.md
│       ├── cases.json
│       ├── transitions.json
│       ├── valid/                 (canonical accepted instances)
│       └── invalid/               (rejected instances with declared reasons)
├── scripts/
│   ├── backup-rehearsal.py        (synthetic storage-scale backup/restore rehearsal)
│   ├── docs-repo.sh               (locates the sibling documentation repository)
│   └── repos-status.sh            (summarizes both repositories)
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
contract behind SQLite or PostgreSQL, composed statically by the two local
adapters, `crates/app` and `crates/web`.

The scope of this slice is fixed by
[`specs/001-kernel-walking-skeleton/spec.md`](specs/001-kernel-walking-skeleton/spec.md),
with its plan, tasks and commands contract. Both adapters authenticate one
local owner with an Argon2id-hashed passphrase and opaque sessions; `pad-web`
binds `127.0.0.1` only and adds CSRF and `Host`/`Origin` checks without holding
policy. The system is not ready for real project data until gate 2's physical
backup and deletion-ledger medium and production-size restore evidence are
recorded.
