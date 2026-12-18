#!/usr/bin/env bash
# Tests scripts/module-manifest.sh: the manifest's shape (as propelmc/propel's `parse_module`
# reads it), the Windows entry, the checksums, and what it refuses.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v jq > /dev/null || { echo "test-module-manifest: needs jq" >&2; exit 2; }

d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
fail() { echo "test-module-manifest: $*" >&2; exit 1; }

for t in aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  echo "$t" > "$d/propel-box-1.2.3-$t.tar.gz"
done
scripts/module-manifest.sh "$d" 1.2.3 2> /dev/null && fail "a missing archive passed"
echo win > "$d/propel-box-1.2.3-x86_64-pc-windows-msvc.zip"
scripts/module-manifest.sh "$d" v1.2.3 2> /dev/null && fail "a v-prefixed version passed"
scripts/module-manifest.sh "$d" 1.2.3

m=$d/module.json
[ "$(jq -r .name "$m")" = box ] || fail "name"
[ "$(jq -r .version "$m")" = 1.2.3 ] || fail "version"
[ "$(jq -r .entry "$m")" = bin/propel-box ] || fail "entry"
[ "$(jq -r .doctor "$m")" = true ] || fail "doctor"
[ "$(jq -c .engine "$m")" = '{"api":1,"min":"0.1.0"}' ] || fail "engine"
[ "$(jq -r '.targets | length' "$m")" = 4 ] || fail "targets"
[ "$(jq -r '.targets["x86_64-pc-windows-msvc"].entry' "$m")" = bin/propel-box.exe ] || fail "windows entry"
[ "$(jq -r '.targets["x86_64-pc-windows-msvc"].file' "$m")" = propel-box-1.2.3-x86_64-pc-windows-msvc.zip ] || fail "windows file"
[ "$(jq -r '.targets["x86_64-unknown-linux-musl"].entry // "none"' "$m")" = none ] || fail "linux entry override"
(cd "$d" && sha256sum -c --quiet SHA256SUMS) || fail "SHA256SUMS"
[ "$(($(wc -l < "$d/SHA256SUMS")))" = 4 ] || fail "SHA256SUMS lines" # BSD wc pads the count

echo stray > "$d/propel-box-1.2.3-riscv64gc-unknown-linux-gnu.tar.gz"
scripts/module-manifest.sh "$d" 1.2.3 2> /dev/null && fail "an archive of another target passed"
echo "test-module-manifest: ok"
