#!/usr/bin/env bash
# Print the path of the documentation repository.
#
# The design documents and the implementation live in two repositories. They
# can be checked out side by side, with the docs nested inside the
# implementation repository, or fetched into `.docs` by CI; pick the first
# layout that exists so the tooling does not hard-code one of them.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd)

for candidate in \
  "$here/../personal-agent-architecture" \
  "$here/architecture" \
  "$here/.docs"; do
  if [ -d "$candidate/docs/specs/schemas" ]; then
    (cd "$candidate" && pwd)
    exit 0
  fi
done

printf 'documentation repository not found (looked for ../personal-agent-architecture, architecture, .docs)\n' >&2
exit 1
