#!/usr/bin/env bash
# Tests scripts/check-commit-msg.sh: what passes and fails as a commit message and a PR title.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
check=scripts/check-commit-msg.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0

# `expect RESULT KIND TEXT`: RESULT pass|fail, KIND title|file.
expect() {
  local want=$1 kind=$2 text=$3 got=pass
  if [ "$kind" = title ]; then
    "$check" --title "$text" 2> /dev/null || got=fail
  else
    printf '%s\n' "$text" > "$tmp/msg"
    "$check" "$tmp/msg" 2> /dev/null || got=fail
  fi
  if [ "$got" != "$want" ]; then
    echo "check-commit-msg: expected $want for $kind \"$text\", got $got" >&2
    fail=1
  fi
}

for t in title file; do
  expect pass "$t" "feat: a front door"
  expect pass "$t" "fix(install)!: refuse a slip"
  expect pass "$t" "ci(release,docs): sign SHA256SUMS"
  expect fail "$t" "Add a front door"
  expect fail "$t" "feat:no space"
  expect fail "$t" "feature: unknown type"
  expect fail "$t" "feat(): empty scope"
done
expect pass file "# a comment
chore: after comments"
expect pass file "Merge branch 'main'"
expect pass file "fixup! feat: x"
expect fail title "Merge branch 'main'"
"$check" > /dev/null 2>&1 && { echo "check-commit-msg: no argument must be a usage error" >&2; fail=1; }
"$check" "$tmp/missing" > /dev/null 2>&1 && { echo "check-commit-msg: an unreadable file must fail" >&2; fail=1; }

[ "$fail" = 0 ] && echo "check-commit-msg: all cases pass"
exit "$fail"
