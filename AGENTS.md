# AGENTS.md

## What This Is

Propel Box (`propel-box`, run as `propel box …` and `propel run …` by the `propel` front door)
starts disposable Minecraft servers for tests and quick checks: one small static Rust binary
that talks to the Propel runtime (`propel-engine`, from `propelmc/engine`) over its HTTP `/v1`
API only. It has no hypervisor, daemon or JVM code, and adds no engine routes.

- `docs/module-contract.md` in `propelmc/propel` says how every module behaves: exit codes, options,
  words, output, errors. CI runs its `scripts/check-module.sh`.
- The engine's `docs/api-v1.md` (routes, errors, `connect --json`, features) and `docs/recipe.md`
  (`propel.toml`) are the contract.
- **Each module's `//!` doc is its reference.** Read it before changing the module, and keep it
  current in the same change.

## Build & Test

```bash
scripts/install-hooks.sh                  # once per clone: pre-commit, commit-msg and pre-push hooks
scripts/pre-push.sh [--fast|--strict]     # every push gate this host can run: privacy, fmt, clippy, tests, cross clippy, coverage, shellcheck
cargo test                                # unit tests against the fake runtime, the built binary end to end
cargo test commands::run                  # one module
scripts/coverage-gate.sh                  # cargo llvm-cov, then every src/ file ≥ 90% of its lines
```

- The pre-push hook runs `pre-push.sh`; don't iterate through GitHub Actions instead.
- Tests never touch a real runtime: `src/testkit.rs` (feature `testkit`) has a fake runtime
  serving the `/v1` routes Propel Box uses (as strict as the engine: unknown request fields are
  refused, `Propel-Api: 1`, a bearer token), a scripted `connect --json`, and `TestEnv`, which
  runs `propel-box` in-process. `tests/binary.rs` runs the built binary against it, real signals
  included.

## Architecture

`src/lib.rs::run` is the whole program; `src/ctx.rs::Ctx` injects the machine (environment,
stdout/stderr, platform, the engine CLI runner, the signal flag).

- `cli.rs` (clap tree, `--exec`/`--expect` pairing), `engine.rs` (finding the runtime,
  `connect --json`, its errors in `propel` terms), `client.rs` + `http.rs` (`/v1` over a Unix
  socket or TCP), `api.rs` (request and response shapes), `recipe.rs` (spec + `--recipe` +
  flags → `propel.toml`), `inputs.rs` (hash and upload host files), `tree.rs` (a folder as a
  deterministic tar, and out of an untrusted one), `world.rs` (`--world`), `plugins.rs` (jar
  descriptors, for the automatic `bake = false`, and which plugin it is), `project.rs` (`--project`:
  a project's recipe and built plugin), `saved.rs` (saved servers in Propel's home), `logscan.rs` (plugin failures in a log),
  `commands/` (`run`/`start`, `exec`/`reset`/`logs`/`stop`, `cp`, `snapshot`, `ls`/`prune`, `--doctor`),
  `ui.rs`, `signals.rs`, `units.rs`, `error.rs`.

## Invariants

Each is a rule whose violation is a bug; the named module's docs and tests hold the detail.

- **Only the engine's `/v1` API** (`client.rs`): no other route, no engine internals; every
  request object carries only fields the engine has (it refuses unknown ones; so does the fake).
- **The token is never printed** (`engine.rs`, `http.rs`): `connect` gives its file, which is read
  per connection and only ever written into `Authorization`; a `-- <COMMAND>` gets the file's
  path (`PROPEL_API_TOKEN_FILE`; none for a Unix socket), never the token.
- **The engine stays behind the front door** (`engine.rs::translate`, `remedy`): no user-facing
  text tells anyone to run `propel-engine`, `propel setup` or `propel vm`; hints are
  `propel doctor`, `propel update`, and what makes room (`engine.rs::make_room`).
- **`--doctor` never wakes a sleeping runtime** (`commands/doctor.rs`: `connect --no-start`).
- **Host inputs stay confined** (`recipe.rs`): a recipe's own paths resolve inside its directory;
  command-line host paths never enter the recipe (virtual `box-cli/…` paths, blobs by digest).
- **Nothing from a box is trusted** (`tree.rs::unpack`, `commands/cp.rs`): what it sends arrives
  whole, and is unpacked into a folder of its own, before anything at DEST changes; no absolute or
  `..` name, no symlink made, none written through below DEST (DEST itself may be the user's own);
  limits on the bytes, the entries and what describes one. Its names reach the terminal escaped. A
  path never becomes part of a script the box runs, only an argument.
- **The EULA is never implied** (`recipe.rs`): `--eula` or the recipe's own `eula = true`.
- **A plugin's doubt keeps the bake** (`plugins.rs`): `bake = false` only when every plugin is a
  local jar declaring no `libraries:` or `loader:`, and no file goes into their folders but those of a
  saved server of the same version, which they had before.
- **Cleanup always runs** (`commands/run.rs`): an error, a failed check, SIGINT, SIGTERM or SIGHUP
  kill the box (named before its spawn is sent) unless `--keep-on-fail`; a `--no-cache` or broken
  snapshot goes too. Propel Box only touches `box-` snapshots and its own instances: those whose
  `owner` is `box` or, where the runtime doesn't record owners, made from a `box-` snapshot
  (`commands::is_box`).
- **Retention sweeps only with a grace** (`commands/cache.rs::retain`): after a run it deletes
  box snapshots one by one, never forced, never the one that run used, one in use or (for the
  budget) one created or used in the last 10 minutes; then, only if it removed one and the
  runtime has `snapshots.prune_grace`, it calls `POST /v1/snapshots/prune` with `grace_s` of
  those same 10 minutes. Never without the grace: that sweep drops blobs another run uploaded
  for a build not yet started.
- **Exit codes come from error codes** (`error.rs`): 10 expect, 11 boot, 12 plugin (also a command that
  threw, `logscan::thrown`), 13 runtime, 14 configuration, the command's own, 130/143 stopped before
  the end. Ctrl-C is the normal end of what follows a log, so 0 (`commands::followed`).
- **stdout is what was asked for** (`commands/mod.rs`), an answer, a log, a list; all else is on
  stderr. With `--json` a command prints exactly one object, on one line: on success on stdout, a
  failure as `{"error": …}` on the last line of stderr (after the progress of `run` and `start`).
  `run` and `--doctor` print their report either way, with the error in it, and nothing after it; the
  report of `run -- COMMAND` is the last line of stderr.
- **The common options mean the same everywhere** (`cli.rs`): `--json`, `-q`, `-v`, `--host`,
  `--help` and `--version`, before and after the command. No other option has a short form, but `-f` of
  `logs`.
- **What was found is said, and an old plugin is never taken for a new one** (`project.rs`): the
  recipe and the jar that nobody named are printed with path and age, and a choice that isn't clear
  is an error with the names. Propel Box builds nothing.
- **A saved server goes only by its name** (`saved.rs`, `commands/snapshot.rs`): it can't be made again.
  `prune NAME` asks; no other `prune` and no budget takes one. A new one is written completely, and
  its recipe checked, before it takes the place of the one the user was asked about, and only this user
  can read it. No server is stopped before a trial copy of it worked. A stopped box may be the only
  copy, too: whatever fails then, its files stay, and the last line says where they are and for how
  long. What isn't in it is said. The box goes on as it was: saving is on again after every error and
  stop signal, or that is said, too. The runtime carries out a request whose client has gone, so what
  turns something off is waited for, never abandoned (`Client::calmly`).
- **Others' servers are shown, never touched** (`commands/cache.rs::others`): `ls` says what else
  takes room and how to end it.

## Keeping This File Short

It is loaded into every agent session. Describe a module in its `//!` doc (every non-test source
starts with one; `tests/policy.rs` checks), not here; add an invariant only for a rule whose
violation is a bug. A rule a machine can check belongs in `clippy.toml`, a test or a hook.
`clippy.toml` bans std's print macros and stdout/stderr locks (write through `ui::write` and
`run`'s sinks) and `process::exit`; an exception is an `#[allow]` with a `reason`.

## Public-Repo Privacy Hygiene

This repository and its full history are public. Tracked files and commits must never contain
local home directories, real names or private personal email addresses (configure your public or
GitHub noreply identity via repo-local `git config`), or references to private notes by
path or filename. `scripts/privacy-check.sh` runs in the pre-commit hook and CI's `privacy` job.

## Commit Convention

[Conventional Commits](https://www.conventionalcommits.org/): `<type>[(scope)][!]: <description>`,
types as in `scripts/check-commit-msg.sh`, which the commit-msg hook and CI's `pr-title` job (a
PR title is its squash commit) run.

**The subject says literally what the commit changes**, and so does a PR's title: a verb first (add,
remove, fix, rename, reduce), then the command, setting or part that changed, in at most 72
characters. Someone who doesn't know the reason must still see what was done. The problem behind it,
what users notice and what was measured go into the body.

| Not | But |
|---|---|
| `feat: propel box knows the project it stands in` | `feat: use the current project's recipe and plugin by default` |
| `feat: save a prepared box and start new servers from it` | `feat: add snapshot command and --from option for saved servers` |

## Testing Standards

**Aim for 100% coverage on every new module.** Before claiming completion, walk every public
function, error branch and edge case and verify a test exercises it. CI fails a PR whose source
file covers under 90% of its lines (`scripts/coverage-gate.sh`) unless
`scripts/coverage-exempt.txt` lists it with the reason. Response shapes are tested against the
engine's captured examples (`tests/fixtures/`, from `docs/api-v1.md`).
