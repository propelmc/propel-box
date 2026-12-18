#!/usr/bin/env bash
# Writes a release's module manifest and checksums next to its archives (release.yml):
#
#   scripts/module-manifest.sh DIR VERSION
#
# DIR holds propel-box-VERSION-<target>.tar.gz (.zip on Windows) for the four release targets,
# each with bin/propel-box (bin/propel-box.exe) at its root; this adds
#   DIR/module.json  what `propel install box` and `propel update box` read (`parse_module` in
#                    propelmc/propel's src/manifest.rs): the entry, `--doctor` support, the engine
#                    API it speaks, and each target's archive with its sha256
#   DIR/SHA256SUMS   `sha256sum` lines for the archives
# A missing archive, one of another target (add the target here as well as to release.yml's
# matrix), or a version that isn't plain semver (no leading `v`), fails.
set -euo pipefail

dir=${1:?usage: $0 DIR VERSION}
version=${2:?usage: $0 DIR VERSION}
if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "module-manifest: $version is not a release version (MAJOR.MINOR.PATCH[-PRE], no v)" >&2
  exit 2
fi
targets=(aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-pc-windows-msvc x86_64-unknown-linux-musl)
# The engine API Propel Box speaks (src/engine.rs `API`), and the oldest engine with every route
# and feature it needs (`blobs`, `connect --json`).
engine_api=1
engine_min=0.2.0

sha256_of() {
  if command -v sha256sum > /dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

sums=
entries=
for t in "${targets[@]}"; do
  file=propel-box-$version-$t.tar.gz
  entry=
  if [[ $t == *windows* ]]; then
    file=propel-box-$version-$t.zip
    entry=', "entry": "bin/propel-box.exe"'
  fi
  if [ ! -f "$dir/$file" ]; then
    echo "module-manifest: $dir/$file is missing" >&2
    exit 1
  fi
  h=$(sha256_of "$dir/$file")
  sums+="$h  $file"$'\n'
  entries+="${entries:+,}"$'\n'"    \"$t\": { \"file\": \"$file\", \"sha256\": \"$h\"$entry }"
done
shopt -s nullglob
for archive in "$dir"/propel-box-*.tar.gz "$dir"/propel-box-*.zip; do
  if ! grep -qF "  ${archive##*/}" <<< "$sums"; then
    echo "module-manifest: ${archive##*/} is of no target that module.json lists" >&2
    exit 1
  fi
done
printf '%s' "$sums" > "$dir/SHA256SUMS"
cat > "$dir/module.json" <<JSON
{
  "schema_version": 1,
  "name": "box",
  "version": "$version",
  "summary": "Disposable Minecraft servers for tests and quick checks",
  "entry": "bin/propel-box",
  "doctor": true,
  "engine": { "api": $engine_api, "min": "$engine_min" },
  "targets": {$entries
  }
}
JSON
