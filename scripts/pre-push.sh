#!/usr/bin/env bash
# The checks CI runs on every push, run locally before pushing (any host with a Rust toolchain).
#
#   scripts/pre-push.sh                # everything this host can run; missing tools are skipped
#   scripts/pre-push.sh --fast         # no cross-target clippy and no coverage run
#   scripts/pre-push.sh --strict       # a skipped check fails the run (all tools required)
#   scripts/pre-push.sh --shell-only   # the shell checks alone
#
# The git hook (.githooks/pre-push, installed by scripts/install-hooks.sh) runs it with --hook:
# it reads the refs being pushed from stdin and runs the Rust checks only when a pushed file can
# change what cargo builds or tests, so a docs push takes seconds. PROPEL_PRE_PUSH_FAST=1 makes
# the hook --fast; `git push --no-verify` skips it. It checks the working tree, not the commits.
#
# What it runs, mirroring .github/workflows/ci.yml:
#   privacy      scripts/privacy-check.sh on tracked files and on every commit in HEAD
#   fmt          cargo fmt --check
#   clippy       cargo clippy --all-targets -D warnings, on this host
#   test         cargo test (unit and binary tests)
#   cross        clippy for the release targets but this host's (aarch64/x86_64-unknown-linux-musl,
#                x86_64-pc-windows-gnu standing in for msvc) through cargo-zigbuild
#   coverage     cargo llvm-cov, then scripts/coverage-gate.sh (every file ≥ 90% of its lines)
#   shell        bash -n and shellcheck on scripts/ and .githooks/
#
# Not covered: tests on real macOS and Windows hosts (ci.yml's matrix), the static musl release
# builds (ci.yml's musl job), the PR title (ci.yml's pr-title job: the same
# scripts/check-commit-msg.sh), and the release itself (release.yml).
set -uo pipefail

fast=0
strict=0
hook=0
shell_only=0
for a in "$@"; do
  case $a in
    --fast) fast=1 ;;
    --strict) strict=1 ;;
    --hook) hook=1 ;;
    --shell-only) shell_only=1 ;;
    -h | --help)
      sed -n '2,/^set -uo/p' "$0" | sed '$d; s/^# \{0,1\}//'
      exit 0
      ;;
    --*)
      echo "pre-push: unknown option $a (see --help)" >&2
      exit 2
      ;;
    *) ;; # a git hook's remote name and URL
  esac
done

cd "$(git rev-parse --show-toplevel)" || exit 2
# A hook inherits variables tying git to this repository: a test running git elsewhere must not
# reach it through them.
# shellcheck disable=SC2046 # one variable name per word
unset $(git rev-parse --local-env-vars)
cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
case ":$PATH:" in *":$cargo_bin:"*) ;; *) [ -d "$cargo_bin" ] && PATH="$cargo_bin:$PATH" ;; esac

results=()
failed=0
skipped=0

# `pushed_files`: every path the refs on stdin change against what the remote has; `*` when
# that can't be told.
pushed_files() {
  local _lref lsha _rref rsha base
  while read -r _lref lsha _rref rsha; do
    case $lsha in *[!0]*) ;; *) continue ;; esac # a deletion pushes nothing
    case $rsha in
      *[!0]*) base=$rsha ;;
      *) base= ;;
    esac
    if [ -z "$base" ] || ! git cat-file -e "$base^{commit}" 2> /dev/null; then
      base=$(git merge-base "$lsha" origin/HEAD 2> /dev/null || git merge-base "$lsha" origin/main 2> /dev/null) || {
        echo '*'
        return
      }
    fi
    git diff --name-only --no-renames "$base" "$lsha" || echo '*'
  done
}

# `affects_rust PATH`: whether a change to PATH can change what cargo builds or tests.
affects_rust() {
  case $1 in
    *.md | LICENSE* | NOTICE* | .gitignore | .github/*) return 1 ;;
    *) return 0 ;;
  esac
}

rust=1
if [ "$hook" = 1 ]; then
  [ "${PROPEL_PRE_PUSH_FAST:-0}" = 1 ] && fast=1
  rust=0
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    affects_rust "$f" && rust=1
  done < <(pushed_files)
fi

# `step NAME COMMAND…`: runs COMMAND, recording pass or fail with its time.
step() {
  local name=$1 t0 rc
  shift
  printf '\n\033[1m== %s\033[0m: %s\n' "$name" "$*"
  t0=$(date +%s)
  "$@"
  rc=$?
  if [ "$rc" = 0 ]; then
    results+=("ok    $name ($(($(date +%s) - t0)) s)")
  else
    results+=("FAIL  $name (exit $rc)")
    failed=$((failed + 1))
  fi
}

# `skip NAME WHY`: records a check this host can't run.
skip() {
  printf '\n\033[1m== %s\033[0m: skipped: %s\n' "$1" "$2"
  results+=("skip  $1: $2")
  skipped=$((skipped + 1))
}

have() { command -v "$1" > /dev/null 2>&1; }

rust_checks() {
  step fmt cargo fmt --check
  step clippy cargo clippy --all-targets -- -D warnings
  step test cargo test
  if [ "$fast" = 1 ]; then
    skip cross "--fast"
    skip coverage "--fast"
    return
  fi
  if ! have cargo-zigbuild || ! have zig; then
    skip cross "needs cargo-zigbuild and zig on PATH (cargo install cargo-zigbuild; zig from ziglang.org)"
  else
    local installed t targets=()
    installed=$(rustup target list --installed 2> /dev/null || true)
    for t in aarch64-unknown-linux-musl x86_64-unknown-linux-musl x86_64-pc-windows-gnu; do
      if grep -qx "$t" <<< "$installed"; then
        targets+=(--target "$t")
      else
        skip "cross $t" "rustup target add $t"
      fi
    done
    if [ "${#targets[@]}" -gt 0 ]; then
      step cross cargo-zigbuild clippy --all-targets "${targets[@]}" -- -D warnings
    fi
  fi
  if have cargo-llvm-cov && have jq; then
    step coverage scripts/coverage-gate.sh
  else
    skip coverage "needs cargo-llvm-cov (cargo install cargo-llvm-cov) and jq"
  fi
}

shell_checks() {
  local scripts=(scripts/*.sh .githooks/*)
  # shellcheck disable=SC2016 # expanded by the inner bash
  step "shell syntax" bash -c 'for f in "$@"; do bash -n "$f" || exit 1; done' _ "${scripts[@]}"
  step "commit-msg tests" scripts/test-check-commit-msg.sh
  if have jq; then
    step "module-manifest tests" scripts/test-module-manifest.sh
  else
    skip "module-manifest tests" "install jq"
  fi
  if have shellcheck; then
      step shellcheck shellcheck -x "${scripts[@]}"
  else
    skip shellcheck "install shellcheck"
  fi
}

if [ "$shell_only" = 0 ]; then
  step "privacy (files)" scripts/privacy-check.sh
  step "privacy (commits)" scripts/privacy-check.sh --commits HEAD
  if [ "$rust" = 1 ]; then
    rust_checks
  else
    skip rust "the push changes nothing cargo builds or tests"
  fi
fi
shell_checks

printf '\n\033[1m== summary\033[0m\n'
printf '  %s\n' "${results[@]}"
if [ "$failed" -gt 0 ]; then
  echo "pre-push: $failed check(s) failed"
  exit 1
fi
if [ "$strict" = 1 ] && [ "$skipped" -gt 0 ]; then
  echo "pre-push: $skipped check(s) skipped (--strict)"
  exit 1
fi
if [ "$skipped" -gt 0 ]; then
  echo "pre-push: all run checks passed ($skipped skipped)"
else
  echo "pre-push: all checks passed"
fi
