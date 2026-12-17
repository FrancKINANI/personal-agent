# Quickstart: Kernel Walking Skeleton

Runnable scenarios that prove the feature end to end. They assume a Linux host
with Rust available (`mise install` provisions it).

## Prerequisites

```bash
cargo build --workspace                       # build the workspace
```

## 1. Contract validation (Gate SC-004)

```bash
mise run contracts:check       # copy still matches the canonical contracts
cargo test -p pad-kernel schema_conformance
```

Expected: the copy is byte-identical to `docs/specs/schemas/` in
`personal-agent-architecture`, and the Rust test asserts the validator accepts
every canonical valid example and rejects every invalid one. The Node reference
checker stays in the documentation repository; run `mise run contract-check`
there.

## 2. Create a project (User Story 1)

First create the single local owner and open a session. The passphrase is read
from stdin, never from `argv`, and only its Argon2id hash is stored.

```bash
db=$(mktemp -u /tmp/padXXXX).db
pass='correct horse battery staple'
printf '%s' "$pass" | cargo run -q -p pad-app -- owner.bootstrap --db "$db"
session=$(printf '%s' "$pass" | cargo run -q -p pad-app -- session.open --db "$db")
OWNER=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["principal_id"])' <<<"$session")
export PAD_SESSION=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' <<<"$session")
```

Expected: `status: bootstrapped` with a new `owner-...` identifier, then
`status: opened` with a `sess_...` token and a 12-hour `expires_at`. A second
bootstrap is refused with `forbidden`. Every command below carries
`PAD_SESSION`; without it, or with an expired or revoked token, the kernel
returns `unauthenticated` before reading the command.

Change the passphrase with the acting session in `PAD_SESSION` (or `--session`);
the old and new secrets are read from stdin, old line first:

```bash
new='a different correct horse battery staple'
printf '%s\n%s\n' "$pass" "$new" | cargo run -q -p pad-app -- owner.rotate --db "$db"
pass=$new
```

Expected: `status: rotated` with the same `principal_id` and the number of
`revoked_sessions`. The acting session stays valid; every other session is
revoked, and the old passphrase is refused from then on. A wrong old passphrase,
a new one under 15 characters, or a missing/expired/revoked session changes
nothing. Without a token the CLI refuses before reading stdin.

There is no in-application reset. If the passphrase is lost and no session is
live, recover offline: stop the CLI, copy the database, run
`DELETE FROM session; DELETE FROM principal;` against the copy with `sqlite3`,
then `owner.bootstrap` again. The new owner gets a new `principal_id`; rows
written before recovery keep the old one. A restored backup is the other route:
the passphrase current at snapshot time still opens a session on the restored
copy, and the sessions the snapshot held are revoked by the restore.

```bash
cat > /tmp/cmd.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-demo-1",
  "request_id": "req-demo-1",
  "principal_id": "$OWNER",
  "operation": "project.create",
  "workflow_id": null,
  "expected_revision": null,
  "input": {
    "title": "Accounting migration",
    "objective": "Migrate before the closing.",
    "completion_criteria": ["Chart of accounts migrated"],
    "maximum_data_class": "D2"
  },
  "source_refs": [],
  "trace_id": "trace-demo-1"
}
JSON
cargo run -p pad-app -- project.create --db "$db" --command /tmp/cmd.json
```

Expected: `status: completed`, `new_revision: 1`, one `event_id`, `replayed: false`.
A command whose `principal_id` is not `$OWNER` is refused with `forbidden`, even
with a valid token: a session proves one principal and no other.

## 3. Idempotent replay (User Story 1)

Re-run the same command against the same `--db`. Expected: `replayed: true` and
the same `workflow_id` and `new_revision`; the database still holds exactly one
workflow and one event.

## 4. Read across a fresh process (User Story 2)

```bash
cat > /tmp/get.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-demo-2",
  "request_id": "req-demo-2",
  "principal_id": "$OWNER",
  "operation": "project.get",
  "workflow_id": "<workflow_id from step 2>",
  "expected_revision": null,
  "input": {},
  "source_refs": [],
  "trace_id": "trace-demo-2"
}
JSON
cargo run -p pad-app -- project.get --db "$db" --command /tmp/get.json
```

Expected: the rendered `state` matches the created project, including `draft`
status and revision 1.

## 5. List projects

Submit `project.list` with `workflow_id: null`, `expected_revision: null`, and
`input: { "limit": 10 }`. The response contains an owner-scoped `workflows`
array ordered by workflow ID and a `next_cursor` when another page is available.

## 6. Update a project (User Story 3)

Create `/tmp/update.json` using the `workflow_id` from step 2:

```json
{
  "command_version": "1.0",
  "command_id": "cmd-demo-3",
  "request_id": "req-demo-3",
  "principal_id": "$OWNER",
  "operation": "project.update",
  "workflow_id": "<workflow_id from step 2>",
  "expected_revision": 1,
  "input": { "changes": { "title": "Accounting migration v2" } },
  "source_refs": [],
  "trace_id": "trace-demo-3"
}
```

```bash
cargo run -p pad-app -- project.update --db "$db" --command /tmp/update.json
```

Expected: `new_revision: 2`; a subsequent `project.get` shows the new title.
Replaying the identical command returns the same event and revision without
adding another event.

## 7. Revision and idempotency conflicts (User Story 3)

Change the title in `/tmp/update.json` but keep `command_id: cmd-demo-3`.
Expected: `idempotency_conflict`, with no state change. To test a stale revision,
use a new command ID and set `expected_revision` back to `1`; expected:
`revision_conflict`, with no state or event change.

## 8. Activate, cancel and archive a project

For a draft project, `project.activate` moves it to `active` at revision 2.
Then `project.pause` moves it to `waiting`, and `project.resume` returns it to
`active`; both use the latest expected revision and an empty input. To cancel,
use `project.cancel` with a reason. `project.archive` can then archive the
cancelled project. Each transition adds exactly one audit event. An invalid
transition (for example, pausing a draft project) is refused without changing
state.

## 9. Create and move tasks

Submit `task.add` with the current workflow revision, a title, priority,
`dependency_ids` and optional description/due date. Provenance references go in
the envelope's `source_refs` and must be retained **event** identifiers in the
same workflow; a task identifier there is refused as `dependency_unavailable`.
The command returns the created task in `proposed` state; `project.get` includes
persisted tasks in the workflow state. Dependencies must also belong to the same
workflow. `decision.record` accepts retained event or task identifiers in
`source_refs`; either way `source_refs` names identifiers inside the workflow,
not external conversation messages or URLs.

Use `task.ready` to move a proposed task to ready, `task.start` to begin it,
`task.wait` to pause it, then `task.ready` or `task.start` to resume. Use
`task.complete` from `in_progress` or `task.cancel` from any non-terminal
state. Each command uses the latest workflow `expected_revision`. Dependencies
must be completed before a task can become ready/start or complete.

`task.update` changes only title, description, priority, due date or
dependencies; dependency changes are allowed only while the task is
`proposed` and reject unknown tasks or cycles. Every successful change
increments both task and workflow revisions.

## 10. Select PostgreSQL instead of SQLite

The kernel has two storage adapters and each owns an independent database.
Selecting another backend does not copy, migrate or synchronize existing
records. The PostgreSQL adapter creates the same tables, except the identity
tables, on first connection; extensions are not installed automatically.

The CLI refuses `--backend postgres` with `forbidden`: it has no session store,
so it cannot authenticate a caller, and running commands unproven would reopen
the hole the identity gate closes. Identity stays local until a remote profile
is designed. The contract-level adapter test runs the store directly and
requires a disposable database:

```bash
export DATABASE_URL='postgresql://pad_user:password@localhost/pad'
PAD_TEST_POSTGRES_URL="$DATABASE_URL" \
  cargo test -p pad-store postgres::tests::adapter_runs_the_workflow_and_task_lifecycle -- --ignored
```

Because the adapter speaks no TLS, it refuses any non-loopback host before
opening a connection.

## 11. Create, verify and restore a portable archive

`archive.create` renders the whole owner's instance as a ZIP container; `--out`
names the file, and the response repeats its path, size and `sha256`.

```bash
cat > /tmp/archive.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-archive",
  "request_id": "req-archive",
  "principal_id": "$OWNER",
  "operation": "archive.create",
  "workflow_id": null,
  "expected_revision": null,
  "input": {},
  "source_refs": [],
  "trace_id": "trace-archive"
}
JSON
sha=$(cargo run -q -p pad-app -- archive.create --db "$db" \
  --command /tmp/archive.json --out /tmp/instance.zip \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["archive"]["sha256"])')
cargo run -q -p pad-app -- archive.inspect --archive /tmp/instance.zip
```

Expected: `status: verified`, the same digest as `sha256sum /tmp/instance.zip`,
and the record counts. Inspection needs neither `--db` nor a session.

Bootstrap a second, empty database (`targetdb`), open a session and export its
new `principal_id` as `$TARGET`. Write a command whose `input.sha256` is `$sha`
and whose `mode` is `preview`, then `apply`:

```bash
cat > /tmp/preview.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-preview",
  "request_id": "req-preview",
  "principal_id": "$TARGET",
  "operation": "archive.import",
  "workflow_id": null,
  "expected_revision": null,
  "input": { "mode": "preview", "sha256": "$sha" },
  "source_refs": [],
  "trace_id": "trace-preview"
}
JSON
cargo run -q -p pad-app -- archive.import --db "$targetdb" \
  --command /tmp/preview.json --archive /tmp/instance.zip
```

Expected: `applied: false` and the preflight counts; the target database still
holds no workflow. Change `mode` to `apply` and use a fresh `command_id`: the
same counts come back with `applied: true`, and `project.get` as `$TARGET`
returns the restored workflow. The restored workflows belong to `$TARGET`, not
to the source owner. Replaying the same `apply` command returns
`replayed: true` without writing twice; a second `apply` with a new command ID
is refused with `archive_rejected` and names the colliding workflow. A
container whose bytes do not match the command's `sha256`, or one whose records
were altered after creation, is refused before anything is written.

## 12. Delete with a durable ledger

`project.delete` refuses to run unless it can record the intent in an
independent ledger first. The default is `<db>.deletion-ledger`; `--ledger`
names another path. It also refuses without an off-host mirror of that ledger,
given with `--ledger-mirror` or `PAD_LEDGER_MIRROR`; the mirror must live on the
protected backup medium. Using the database from section 2, recover the workflow
id from a replay of its create command, then issue the confirmation and delete:

```bash
WF=$(cargo run -q -p pad-app -- project.create --db "$db" \
  --command /tmp/cmd.json \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["workflow_id"])')

cat > /tmp/approve.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-approve",
  "request_id": "req-approve",
  "principal_id": "$OWNER",
  "operation": "approval.issue",
  "workflow_id": "$WF",
  "expected_revision": 1,
  "input": {},
  "source_refs": [],
  "trace_id": "trace-approve"
}
JSON
approval=$(cargo run -q -p pad-app -- approval.issue --db "$db" \
  --command /tmp/approve.json \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["approval"]["approval_id"])')

cat > /tmp/delete.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-delete",
  "request_id": "req-delete",
  "principal_id": "$OWNER",
  "operation": "project.delete",
  "workflow_id": "$WF",
  "expected_revision": 1,
  "input": { "confirmation_id": "$approval" },
  "source_refs": [],
  "trace_id": "trace-delete"
}
JSON
cargo run -q -p pad-app -- project.delete --db "$db" \
  --command /tmp/delete.json --ledger /tmp/deletion-ledger.jsonl \
  --ledger-mirror /media/backup/ledger/deletion-ledger.jsonl
cat /tmp/deletion-ledger.jsonl
```

Expected: `status: completed` with a deletion receipt, and two ledger lines —
an `intent` with the workflow, command, fingerprint and expected revision, then
a `completion` with the final revision and timestamp. The mirror holds an
identical copy. No business text is written. To prove recovery, copy the
database before the deletion
(`sqlite3 "$db" "VACUUM INTO '/tmp/restored.db'"`), delete, then run
`project.list --db /tmp/restored.db --ledger /tmp/deletion-ledger.jsonl`: the
store reapplies the ledger at open and the list is empty, while
`deletion_tombstone` and the deletion journal row are present. Omitting
`--ledger-mirror` fails the deletion with `dependency_unavailable` and leaves
the workflow intact. Pointing `--ledger` at a path that cannot be written (for
example a directory) fails the same way.

## 13. Encrypted backup and clean-location restore

A backup is one client-side encrypted file holding a consistent database
snapshot and its deletion ledger. Create a fresh workflow, approve its
deletion, then back up before deleting:

```bash
ledger="$db.deletion-ledger"
backupdir=$(mktemp -d)
cat > /tmp/backup-create.json <<JSON
{
  "command_version": "1.0",
  "command_id": "cmd-backup-create",
  "request_id": "req-backup-create",
  "principal_id": "$OWNER",
  "operation": "project.create",
  "workflow_id": null,
  "expected_revision": null,
  "input": {
    "title": "Backup demo",
    "objective": "Prove the encrypted backup.",
    "completion_criteria": ["done"],
    "maximum_data_class": "D1"
  },
  "source_refs": [],
  "trace_id": "trace-backup-create"
}
JSON
WF2=$(cargo run -q -p pad-app -- project.create --db "$db" \
  --command /tmp/backup-create.json \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["workflow_id"])')
printf '%s' "$pass" | cargo run -q -p pad-app -- backup.create \
  --db "$db" --ledger "$ledger" --out "$backupdir/instance.padbak"
```

Expected: `status: created`, a `pad-backup/1` manifest with both SHA-256
digests, `ledger_sequence: 0`, and a `0600` file. `strings
"$backupdir/instance.padbak"` does not contain the project title. Issue an
approval for `$WF2` as in section 12, delete it with the same `$ledger` and a
mirror, then restore the backup into an empty directory and supply the newer
ledger:

```bash
printf '%s' "$pass" | cargo run -q -p pad-app -- backup.restore \
  --backup "$backupdir/instance.padbak" \
  --db "$backupdir/restored.db" \
  --ledger "$backupdir/restored-ledger.jsonl" \
  --newest-ledger "$ledger"
```

Expected: `status: restored`, `workflows: 0`, and a restored database with one
`deletion_tombstone` and the deletion journal row: the backup predates the
deletion, but the newer ledger is applied before serving. A wrong passphrase, a
tampered file, an existing target, or a ledger older than the backup's
high-water mark is refused with `dependency_unavailable`. Restoring with only
the ledger embedded in the backup is refused unless you pass
`--accept-embedded-ledger`, because that ledger predates any deletion made after
the backup and could resurrect a deleted workflow. The command file is read only
after the backend and session token are checked, and a command larger than
1 MiB is refused. Sessions and pending approvals found in the backup are revoked
or expired; open a new session on the restored database to read it.

## 14. Expire daily backup generations

Daily generations are named `YYYY-MM-DD.padbak` in the backup directory.
Pruning is a preview until `--apply` is present:

```bash
cargo run -q -p pad-app -- backup.prune \
  --backup "$backupdir" --keep-days 30
cargo run -q -p pad-app -- backup.prune \
  --backup "$backupdir" --keep-days 30 --apply
```

Expected: the preview prints `status: preview` with the `kept` and `expired`
lists and removes nothing; the second run prints `status: pruned`. Only regular
files named exactly `YYYY-MM-DD.padbak` older than the inclusive window are
removed. Symlinks, directories, the `ledger/` mirror, other names such as
pre-upgrade copies, and the newest generation always survive. A zero window or
a path that is not a directory is refused with `dependency_unavailable`.

## 15. Measure a storage-scale restore

`scripts/backup-rehearsal.py` builds a synthetic database, then uses the real
binary to back it up and restore it into a clean location, reporting wall time
and peak RSS as JSON:

```bash
cargo build --release -p pad-app
python3 scripts/backup-rehearsal.py \
  --workflows 5000 --tasks 10 --events 50 \
  --report /tmp/pad-rehearsal.json
```

Expected: `"passed": true`, identical row counts in source and restore,
`integrity_check: ok`, `no_plaintext_title: true`, and `rto_seconds` from the
restore. The rows are inserted directly, so this measures storage, memory and
RTO, not command semantics. The script chooses `target/release/pad-app` when it
exists (`--app` or `PAD_APP` overrides). Its passphrase lives only in memory and
the rehearsal backup is throwaway. CI runs a 20-workflow smoke version.

## 16. Use the local owner interface

`pad-web` serves the same kernel and session model over loopback HTTP. It binds
`127.0.0.1` only and never takes a host argument. Pass the deletion mirror as
well so the deletion page can work; without it, deletion fails closed with 503
and leaves the project intact.

```bash
cargo run -q -p pad-web -- --db "$db" --port 8787 \
  --ledger /tmp/deletion-ledger.jsonl \
  --ledger-mirror /media/backup/ledger/deletion-ledger.jsonl
```

Open `http://127.0.0.1:8787/` in a normal browser tab, not an embedded or
sandboxed preview: such a preview sends `Origin: null` and is refused by design
with 403, and its opaque origin would not carry the `SameSite=Strict` session
cookie. With no owner, the interface redirects to
`/setup`; after the one-time setup it redirects to `/login`. The session cookie
is `pad_session`, `HttpOnly; SameSite=Strict`; the forms carry a derived CSRF
token and hidden command id. The pages cover projects (create, read, update,
status transitions including completion evidence), tasks (add, update, ready,
start, wait, complete, cancel), decisions, Markdown/JSON export, and deletion
through a kernel-issued confirmation. Every action becomes a `KernelCommand`
and is refused by the kernel when validation, revision, transition or approval
rules do not allow it. A wrong passphrase is 401, a missing or stale form token
or a foreign `Origin` is 403, a stale edit is 409, a schema refusal is 422, and
storage or a missing mirror is 503. A foreign `Host` is 400.
