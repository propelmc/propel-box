#!/usr/bin/env bash
# Fails when a source file's line coverage is under the floor (AGENTS.md "Testing Standards").
#
#   scripts/coverage-gate.sh [--floor PERCENT] [REPORT.json]
#
# REPORT.json is `cargo llvm-cov --json --summary-only` output (default: run it now, which builds
# and runs every test). Every file under src/ is held to the floor (90), but main.rs, which only
# hands run's exit code to the OS and is run by the binary tests; a file listed in
# scripts/coverage-exempt.txt (`path  # reason`) is reported but doesn't fail the gate.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

floor=90
report=
while [ "$#" -gt 0 ]; do
  case $1 in
    --floor) floor=${2:?--floor needs a percentage}; shift 2 ;;
    -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) report=$1; shift ;;
  esac
done
command -v jq > /dev/null || { echo "coverage-gate: needs jq" >&2; exit 2; }
if [ -z "$report" ]; then
  report=$(mktemp)
  trap 'rm -f "$report"' EXIT
  cargo llvm-cov --json --summary-only --output-path "$report"
fi

root=$(pwd)
exempt=$(sed -n 's/^\([^#[:space:]][^[:space:]]*\).*/\1/p' scripts/coverage-exempt.txt 2> /dev/null || true)
fail=0
while IFS=$'\t' read -r file covered count; do
  rel=${file#"$root"/}
  case $rel in src/*) ;; *) continue ;; esac
  [ "$rel" != src/main.rs ] || continue
  pct=$(awk -v c="$covered" -v n="$count" 'BEGIN { printf "%.2f", n ? 100 * c / n : 100 }')
  if awk -v p="$pct" -v f="$floor" 'BEGIN { exit !(p + 0 < f + 0) }'; then
    if grep -qxF "$rel" <<< "$exempt"; then
      printf '  exempt  %6s%%  %s\n' "$pct" "$rel"
    else
      printf '  FAIL    %6s%%  %s (floor %s%%)\n' "$pct" "$rel" "$floor"
      fail=1
    fi
  else
    printf '  ok      %6s%%  %s\n' "$pct" "$rel"
  fi
done < <(jq -r '.data[0].files[] | [.filename, .summary.lines.covered, .summary.lines.count] | @tsv' "$report" | sort)

if [ "$fail" -ne 0 ]; then
  echo "coverage-gate: a file is under ${floor}% of its lines covered: test it, or list it with the reason in scripts/coverage-exempt.txt" >&2
  exit 1
fi
echo "coverage-gate: every file covers at least ${floor}% of its lines"
