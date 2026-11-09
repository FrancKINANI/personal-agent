#!/usr/bin/env bash
# Summarize the state of this repository and the documentation repository, and
# whether the vendored contracts still match their source.
set -u

here=$(cd "$(dirname "$0")/.." && pwd)
docs="$here/../personal-agent-architecture"
[ -d "$docs" ] && docs=$(cd "$docs" && pwd)

describe() {
  local path=$1 label=$2 branch dirty ahead last
  printf '%s — %s\n' "$label" "$path"

  if [ ! -d "$path" ]; then
    printf '  missing\n\n'
    return
  fi
  if ! git -C "$path" rev-parse --git-dir >/dev/null 2>&1; then
    printf '  not a git repository yet\n\n'
    return
  fi

  branch=$(git -C "$path" rev-parse --abbrev-ref HEAD)
  dirty=$(git -C "$path" status --porcelain | wc -l | tr -d ' ')
  ahead=$(git -C "$path" rev-list --count '@{u}..HEAD' 2>/dev/null)
  last=$(git -C "$path" log -1 --format='%h %s')

  printf '  branch %s · %s uncommitted · %s ahead of upstream\n' \
    "$branch" "$dirty" "${ahead:-no upstream}"
  printf '  last commit: %s\n\n' "$last"
}

describe "$here" "implementation"
describe "$docs" "documentation"

source="$docs/docs/specs/schemas"
if [ ! -d "$source" ]; then
  printf 'contracts: cannot compare, %s not found\n' "$source"
  exit 0
fi

if diff -rq "$source" "$here/contracts" >/dev/null 2>&1; then
  printf 'contracts: in sync with %s\n' "$source"
else
  printf 'contracts: DRIFT against %s\n' "$source"
  diff -rq "$source" "$here/contracts" | sed 's/^/  /'
fi
