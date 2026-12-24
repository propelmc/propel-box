# Propel Box

Disposable Minecraft servers for tests and quick checks, restored from a snapshot in a blink.
A `propel` module: `propel box …`, and `propel run …` for short.

```bash
propel install box

# A throwaway server: run console commands, check their output, clean up.
propel run paper@1.21.4 --eula --plugin build/libs/MyPlugin.jar \
  --exec "myplugin status" --expect "ready"

# Your test suite against a fresh server (its exit code is ours).
propel run purpur@1.21.4 --eula --plugin build/libs/MyPlugin.jar -- npm test

# One to poke at: join it, then stop it.
propel box start paper@1.21.4 --eula --label dev
propel box exec dev "list" --expect "players online"
propel box stop dev
```

The first run builds a snapshot of the server, and every later run with the same inputs restores
it. Plugins load and run `onEnable()` once, while the snapshot is built, not on each restore.

- **Randomness:** each restore gets fresh random numbers by default (the runtime renews the
  kernel's and the JVM's random state), but anything drawn before the snapshot (in `onEnable()`,
  at startup, or from a seeded generator) is the same in every restore.
  `--replay-random` keeps the JVM's random state from the snapshot instead (also after
  `propel box reset`), so every restore draws the same numbers: `Random`, `Math.random()`,
  `ThreadLocalRandom`, `SecureRandom`'s DRBG, entity UUIDs and each world's generator go on from
  where the snapshot left them. The server's ticks draw too, so what a command gets depends on how
  many ran since the restore: for commands to line up, freeze the game in the snapshot (in a
  recipe's `[snapshot]`: `warmup = [{ line = "tick freeze", expect = "frozen" }]`). A
  `new Random()` made after the restore (it mixes in the clock), and the kernel's generator
  (`/dev/urandom`, `UUID.randomUUID()`, Java's default `SecureRandom`), which the VM normally
  reseeds by itself, stay fresh.
- **The clock:** a restore sets the server's clock to now, so for a plugin that counts in wall time
  (`System.currentTimeMillis()`, `Instant.now()`) everything since the snapshot passes at once: a
  30 s countdown started in `onEnable()` is over. Ticks, schedulers and `System.nanoTime()` just go
  on. `--snapshot-clock` lets the clock go on from the snapshot's time too (also after
  `propel box reset`). The server is then behind by the snapshot's age, and what needs the right
  time goes wrong: dates in logs and data, tokens, HTTPS to a site whose certificate is newer than
  the snapshot, and so possibly online-mode logins. Use it for checks of time in the game, not for
  ones that talk to other services. It needs Propel's Firecracker backend (gVisor servers have the
  host's clock), and it is no recipe setting: it changes the restore, not the snapshot.
- **`propel dev` or `propel box`:** iterating on a plugin, with live reload, is `propel dev`;
  repeatable runs, CI and repros are `propel box`. For a box on the world of a session, end the
  session and pass `--world .propel/dev-world/world` (the last part is the world's name; with
  `--mode native` it is in `.propel/native/dev-world/`).
- **Room:** a build takes about twice the server's memory, or about once and more time when no
  more is free. A running server takes about twice its memory too (its snapshot in memory, plus
  all the server itself may come to write; servers on one snapshot share the first half). So
  6 GiB of free memory run one 2 GiB server at a time, and two 1 GiB ones side by side. What
  doesn't fit waits (`--wait-capacity`); a smaller `--mem` fits more at once. On Windows the memory
  is WSL's (`memory=` in `%UserProfile%\.wslconfig`). A Mac never refuses for memory, it swaps:
  there a build waits only for a free place among the servers, or for disk space, about the
  server's memory.
- **Old snapshots go by themselves:** after each `run` and `start`, box snapshots that can never
  be restored here again are removed, then the least recently used (last restored from, else
  built) while they take more than 10 GiB of disk (`PROPEL_BOX_CACHE_MAX=5GiB`; a bare number
  is MiB; `0`: no limit). Never one in use, the one the run used, or another tool's; the budget
  never takes one created or used in the last 10 minutes. The budget counts box snapshots' own
  disk; once something went, the runtime also sweeps the server images and uploads nothing uses
  any more, except what changed in the last 10 minutes (an older runtime, without that grace,
  leaves them to `propel box prune`).

## `propel box run [SERVER] [OPTIONS] [-- COMMAND …]`

| | |
|---|---|
| `SERVER` | `paper@1.21.4`, `purpur@1.21.4#2400`, `folia@…`, `velocity@…`, `fabric@…` |
| `--recipe PATH` | start from a `propel.toml` (a `SERVER` replaces its `[server]`) |
| `--eula` | accept the [Minecraft EULA](https://aka.ms/MinecraftEULA) (never implied) |
| `--plugin PATH` | a jar, a directory of jars, or `modrinth:<project>@<version>` (repeatable) |
| `--file DEST=PATH` | a file in the server directory, or a folder: each file in it goes to the same place under `DEST` (repeatable) |
| `--prop KEY=VALUE` | a `server.properties` entry (repeatable) |
| `--world PATH` | a world directory, or a `.zip`, `.tar`, `.tar.gz` of one |
| `--mem SIZE` | the server's memory (`2G`, `3072M`) |
| `--meta JSON` | metadata the server's plugins can read |
| `--exec CMD [--expect RE] [--timeout DUR]` | console commands in order; `--expect` and `--timeout` belong to the `--exec` before them |
| `-- COMMAND …` | run once the server is up, with `PROPEL_SERVER_HOST`, `PROPEL_SERVER_PORT`, `PROPEL_SERVER_ADDR`, `PROPEL_INSTANCE_ID` and `PROPEL_API_ENDPOINT` set, and `PROPEL_PORT_<port>` for each [extra port](#extra-ports). The endpoint is Propel's API: `unix:PATH`, a socket that needs no token, on macOS and Linux, or `http://HOST:PORT` (Windows, or a runtime elsewhere), and only then `PROPEL_API_TOKEN_FILE` is set |
| `--bake` / `--no-bake` | force or skip the bake boot (default: skipped when every plugin is a local jar that downloads nothing) |
| `--no-cache` | build a fresh snapshot, and remove it afterwards |
| `--keep-on-fail` | leave a failed server (and its snapshot) for a look |
| `--label NAME` | the server's name |
| `--wait-capacity DUR` | how long to wait for room to build the snapshot, and again to start the server (default `60s`; `0` fails at once) |
| `--allow-plugin-errors` | go on when a plugin fails to load or enable |
| `--replay-random` | keep the snapshot's random state, so every restore draws the same numbers (see **Randomness**) |
| `--snapshot-clock` | let the server's clock go on from when the snapshot was built, not from now (see **The clock**) |
| `--json` | one JSON object on stdout (on stderr when a `COMMAND` owns stdout) |

With neither `--exec` nor a `COMMAND`, the server's log is followed until Ctrl-C. The server is
always removed at the end, also after an error or Ctrl-C.

**Exit codes:** `0` passed; a `COMMAND`'s own; `10` an `--expect` didn't match; `11` the server
didn't build, boot or restore; `12` a plugin failed to load or enable; `13` Propel's runtime is
unavailable or full; `14` a configuration, argument or EULA problem; `130`/`143` interrupted.

## Extra ports

A web map, a debugger, an HTTP API: list the ports a server opens besides the game's in the
recipe's `[network]`, up to 19 of them (TCP), and pass it with `--recipe`.

```toml
[network]
ports = [8110]
```

On this machine each gets a port Propel picks, so several boxes of one recipe can run at once.
Where it is:

- **To read:** `run` (following the log) and `start` print it under the address to join
  (`Port 8110  127.0.0.1:25601`), and `propel box ls` lists it (`8110=127.0.0.1:25601`).
- **With `--json`** (`run`, `start`, `ls`, `reset`): `"ports": {"8110": "127.0.0.1:25601"}` next to
  the box's `address`; `{}` without extra ports.
- **In a `-- COMMAND`:** `PROPEL_PORT_8110=25601`, on the host `PROPEL_SERVER_HOST` names.

The plugin must listen on every address of the server (`0.0.0.0`), not on `127.0.0.1`.

## Copying files

`propel box cp SRC DEST` copies a file or a folder into a running box, or out of it. One side is
`BOX:PATH`, the box's name and a path in its server directory.

```bash
# Try another configuration without a new box: put it in, reload the plugin, read back what it wrote.
propel box cp lines.yml lab:plugins/MyPlugin/lines.yml
propel box exec lab "myplugin reload" --expect "reloaded"
propel box cp lab:plugins/MyPlugin/state.yml .

# Keep a world that was built in a box.
propel box exec lab "save-all flush" --expect "Saved the game"
propel box cp lab:world ./world

# What a plugin wrote, as the start of another box.
propel box cp lab:plugins/MyPlugin ./seed
propel box start paper@1.21.4 --eula --label next --world ./world --file plugins/MyPlugin=./seed
```

- **Where it goes** is `docker cp`'s: into `DEST` under its own name when `DEST` is a folder or ends
  in `/`, else `DEST` is the new name; `SRC/.` copies what is in a folder. Missing folders are made,
  files that are there are replaced, and other files stay. A path here with a `:` in it is written
  `./a:b`.
- **The server goes on running.** A file appears whole, never half written, but nothing tells the
  plugin: reload it. Of files the server is writing, a copy may get an older state; when some of
  a folder's changed meanwhile, it warns.
- **On the way out it is all or nothing:** files here are only replaced once all of the copy has
  arrived. On the way in, every file appears whole, but a folder's are replaced one after another, so
  stopping it then leaves some of them replaced.
- **Only files and folders:** a symlink inside a folder is refused on the way in, and left out with a
  warning on the way out. So is a name that this computer can't have, one with a `:` on Windows; two
  names that are one to it, as `A` and `a` usually are on a Mac, refuse the copy. A symlink to a
  folder that the box has already stays, and files go where it leads.
- **Room:** a copy waits, packed, in the server's `/tmp`, and what goes in takes the server's own
  room for writes: 256 and 768 MiB, unless the recipe's `[vm]` says otherwise (`tmp_mib`, `run_mib`).
  What doesn't fit is refused. On gVisor (a machine without KVM) only `/tmp` has a limit: what is
  unpacked takes the machine's memory.
- **`--json`** prints `{box, from, to, files, bytes, warnings}`, `to` being where it is now.
- **Exit codes:** 14 for a wrong argument, a `SRC` that isn't there, or something in the box that
  refused the files; 13 for a step that took too long.
- It needs `debug_exec`, which is on unless the recipe's `[snapshot]` turns it off.

## Other commands

- `propel box start …`: the same options as `run`; leaves the server running and prints its name
  and address.
- `propel box exec BOX CMD [--expect RE] [--timeout DUR]`, `reset BOX`, `stop BOX | --all`.
- `propel box cp SRC DEST`: see [Copying files](#copying-files).
- `propel box logs BOX [-f] [--tail N] [--boot] [--json]`: the log since the restore (`--boot`:
  since the server's first boot); `--json` prints `{box, lines, next}` once.
- `propel box ls`: boxes (exited ones too) and cached snapshots, with the disk each takes and
  whether it is `ready`, `in use`, `not here` (built for the other backend or by a newer Propel,
  or the host's fingerprint isn't known yet; it may come back) or `unusable` (it can't be
  restored any more).
- `propel box prune [--keep N] [--max-age DUR] [--all]` removes cached box snapshots (by default
  only those that can't be restored any more; never one in use; `--keep N` keeps the N newest of
  each server), then sweeps server images and uploads nothing uses, however recent (not while
  the runtime's store stays busy, nor when the sweep would take another tool's snapshot; a box
  starting meanwhile uploads again what it lost); `propel box prune NAME…` just those, without
  the sweep.
- `propel box --doctor [--json]`: the checks `propel doctor` shows for Propel Box.

## Development

See [AGENTS.md](AGENTS.md).

Licensed under the Apache License, Version 2.0 (see [LICENSE](LICENSE)).
