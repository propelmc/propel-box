# `.github/`

- `workflows/ci.yml`: every push and pull request (see its header).
- `workflows/release.yml`: a `v*` tag's draft release (see its header).
- `minisign.pub`: the public half of Propel's release signing key, the same file in every
  repository that publishes releases. `propel` compiles it in to verify each `module.json` and
  `SHA256SUMS` before it reads them, and `release.yml` checks its signatures against it.

## The placeholder key

Until the first coordinated release, `minisign.pub` is a **placeholder**: a key whose secret
half was never kept, so nothing verifies against it and `release.yml`'s preflight refuses to run
while its comment says `PLACEHOLDER`. Then:

1. Store the release key's secret file contents as the `MINISIGN_SECRET_KEY` Actions secret (and
   its password, if any, as `MINISIGN_PASSWORD`).
2. Replace `minisign.pub` with the release key's public file, identical to `propelmc/propel`'s.
3. Push a `vX.Y.Z` tag matching `Cargo.toml`'s version; review the draft release, then publish it.
