# Propel Box

Disposable Minecraft servers for tests and quick checks, restored from a snapshot in a blink.
A `propel` module: `propel box …`, and `propel run …` for short.

```bash
propel install box

# In your plugin's project: a throwaway server with the plugin you built. Run console commands,
# check their output, clean up.
propel run --exec "myplugin status" --expect "ready"

# Your test suite against a fresh server (its exit code is ours).
propel run -- npm test

# Anywhere else, or with another server: say what it is.
propel run purpur@1.21.4 --eula --plugin build/libs/MyPlugin.jar --exec "myplugin status"

# One to poke at: join it, then stop it.
propel box start paper@1.21.4 --eula --name lab
propel box exec lab "list"
propel box stop lab
```

The first run builds a snapshot of the server, and every later run with the same inputs restores
it. Plugins load and run `onEnable()` once, while the snapshot is built, not on each restore.
Each run prints which server it is, its memory and CPUs, and how old the snapshot is. A version
without a build number (`paper@1.21.4`) is its newest build at each run, so a new build of the server
makes a new snapshot; `paper@1.21.4#232` stays on that one.

**Building after a change** of a plugin is faster from the second time on: only the changed plugins
are loaded, with those that need them or changed shortly before, into a snapshot of the rest. The
runtime makes that one in the background, once no build has run for some seconds and if there is room
for it. A line says for which plugins it does, or why one couldn't be loaded so, for example as it has
a `paper-plugin.yml` or the server too little memory. The first two builds always start the server
with all plugins. So does every one of Folia, Fabric and Velocity, or on gVisor, any with a `help.yml` or
`permissions.yml` that somebody has written into, and any with `--no-layers`: use that to see whether a
plugin minds being loaded late.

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
  ones that talk to other services. It isn't possible on gVisor (a machine without KVM), whose servers
  have the host's clock, and it is no recipe setting: it changes the restore, not the snapshot.
- **`propel dev` or `propel box`:** iterating on a plugin, with live reload, is `propel dev`;
  repeatable runs, CI and repros are `propel box`. For a box on the world of a session, end the
  session, then name the same server version and the world:
  `propel box start paper@1.21.4 --eula --world .propel/dev-world/world` (the last part is the world's
  name; with `--mode native` it is in `.propel/native/dev-world/`). The plugins' data isn't in it.
- **Room:** a build takes about twice the server's memory, or about once and more time when no
  more is free. A running server takes about twice its memory too (its snapshot in memory, plus
  all the server itself may come to write; servers on one snapshot share the first half). So
  6 GiB of free memory run one 2 GiB server at a time, and two 1 GiB ones side by side. 1 GiB is
  enough for a plain Paper server with one player; with plugins, start with 1280 MiB. What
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
| `--from NAME` | start from a [saved server](#saving-a-server) |
| `--project [DIR]` | the [project](#in-a-project) in `DIR`, or here: its `propel.toml` and the plugin it built. Meant anyway when no `SERVER`, `--recipe` or `--from` is given and there is a `propel.toml` here |
| `--eula` | accept the [Minecraft EULA](https://aka.ms/MinecraftEULA) (never implied) |
| `--plugin PATH` | a jar, a directory of jars, or `modrinth:<project>@<version>` (repeatable) |
| `--file DEST=PATH` | a file in the server directory, or a folder: each file in it goes to the same place under `DEST` (repeatable). It takes the place of one that the recipe puts there |
| `--prop KEY=VALUE` | a `server.properties` entry (repeatable) |
| `--world PATH` | a world directory, or a `.zip`, `.tar`, `.tar.gz` of one |
| `--mem SIZE` | the server's memory (`2G`, `3072M`) |
| `--meta JSON` | metadata the server's plugins can read |
| `--exec CMD [--expect RE] [--timeout DUR]` | console commands in order; `--expect` and `--timeout` belong to the `--exec` before them. The answers go to stdout, or with `--expect` the line that matched; with a `COMMAND`, which owns stdout, only the latter. A command that [throws an exception](#a-command-that-throws) ends the run. Beyond that only an `--expect` makes it a check: the server doesn't say whether a command worked |
| `-- COMMAND …` | run once the server is up, with `PROPEL_SERVER_HOST`, `PROPEL_SERVER_PORT`, `PROPEL_SERVER_ADDR`, `PROPEL_INSTANCE_ID` and `PROPEL_API_ENDPOINT` set, and `PROPEL_PORT_<port>` for each [extra port](#extra-ports). The endpoint is Propel's API: `unix:PATH`, a socket that needs no token, on macOS and Linux, or `http://HOST:PORT` (Windows, or a runtime elsewhere), and only then `PROPEL_API_TOKEN_FILE` is set |
| `--bake` / `--no-bake` | start the server twice for its snapshot, the first time with a network, so that a plugin can download what it needs; or once, without one. By default it is once when no plugin says that it downloads something (`libraries:`, `loader:` or `bootstrapper:` in its descriptor), comes from Modrinth or a URL, or gets a file in its folder. Else it says why it is twice |
| `--no-layers` | build the server as a whole, also when only a plugin changed. A snapshot of it that was built so is used, another one is built again |
| `--no-cache` | build a fresh snapshot, and remove it afterwards |
| `--keep-on-fail` | leave a failed server (and its snapshot) for a look |
| `--name NAME` | the box's name (default: `box-` and something random) |
| `--wait-capacity DUR` | how long to wait for room to build the snapshot, and again to start the server (default `60s`; `0` fails at once) |
| `--allow-plugin-errors` | go on when a plugin fails to load or enable |
| `--replay-random` | keep the snapshot's random state, so every restore draws the same numbers (see **Randomness**) |
| `--snapshot-clock` | let the server's clock go on from when the snapshot was built, not from now (see **The clock**) |
| `--json` | one report on stdout, also when the run fails: the error is in it. With a `COMMAND`, which owns stdout, it is the last line of stderr. How far it is goes to stderr (not with `-q`). `snapshot.layering` is what the runtime says of [how the plugins got in](https://github.com/propelmc/engine/blob/main/docs/recipe.md#layered-builds), and `snapshot.warmup_join` why no player could join it before (`reason` and `detail`). If a plugin fails, the error's `details.failures` have a `line` for each, as the server logged it, and the lines of the `exception` behind it: its message, its causes and where in the plugin it was. An option that doesn't exist has no report, only the error |

With neither `--exec` nor a `COMMAND`, the server's log is followed until Ctrl-C. That needs a
terminal (`2>&1 | tee run.log` is fine); without one (in CI, say), `run` wants something to check.
The server is always removed at the end, also after an error, Ctrl-C or a closed terminal.

**Exit codes:** `0` passed, or you ended the log with Ctrl-C; a `COMMAND`'s own; `10` an `--expect`
didn't match; `11` the server didn't build, boot or restore; `12` a plugin failed to load or enable, or a
command threw; `13` Propel's runtime is unavailable or full; `14` a configuration, argument or EULA problem;
`130`/`143` interrupted before the end.

### A command that throws

If a command throws an exception, `run --exec` and `propel box exec` print its answer, name the exception
behind it, and end with 12:

```
  ✗ "shop load" threw java.lang.IllegalStateException: no such shop
```

With `--expect`, a line that matches before the exception is logged still passes, and one in what is logged
of it or later doesn't. Then only the exception is printed, and where in the plugin it was. With `--json`,
the error is `command_failed`, with `exception` and `lines` in its `details`.

This goes by the stack trace that the server logs for the command. Fabric logs none, only that "an unexpected
error occurred", so there it takes an `--expect`. An exception that a plugin catches and logs itself doesn't
count, nor does one in a task that the command starts.

## In a project

In a folder with a `propel.toml` (`propel dev init` writes one), `propel run` and `propel box start`
take its server and the plugin that the project built, and say which:

```
  ➜  Recipe  propel.toml (this project's, changed 2d3h ago)
  ➜  Plugin  build/libs/MyPlugin.jar (this project's, built 4m10s ago)
```

Propel Box doesn't build the plugin: do that before, in CI in the step before
(`./gradlew build && propel run --exec "myplugin status" --expect "ready"`). If a build file, or a file
under a `src` in any project of the build, is newer than the jar, it says so and goes on. It can't see
that a file was deleted.

- **Which jar:** the one that `propel dev`'s last build named, else the one plugin jar in `build/libs`
  (Maven: `target`). One with everything in it (`-all`, `-shaded`) goes before the plain one. If
  there is none, if a newer one is broken, or if it isn't clear which, that is an error; no older one
  is taken instead.
- **Another server:** `propel run purpur@1.21.4 --project` runs the plugin on that one, with the rest of
  the recipe. Without `--project`, a `SERVER` is a clean server. `--recipe PATH --project` takes that
  recipe and the project's plugin.
- **More plugins:** `--plugin` adds to the project's. If it is the same plugin (by its name), it takes
  the place of the project's, and so does the project's for one in the recipe (a jar, or a published
  version).
- **Several projects in one build:** name the one with the plugin,
  `propel run --recipe propel.toml --project paper`, or `--project paper` if it has its own `propel.toml`.
- **The `[dev]` table** of a `propel.toml` is for `propel dev`: Propel Box leaves it out, here as with
  `--recipe` and `--from`, so a change in it makes no new snapshot. It uses all the rest.
- **Only the folder itself counts.** Below it, a command names the project above but doesn't take it.
- Fabric mods and Velocity plugins: name the jar, `--recipe propel.toml --plugin JAR`.

## Options of every command

They go before or after the command: `propel box --json ls` is `propel box ls --json`.

| | |
|---|---|
| `--json` | one JSON object on one line. A failed command prints `{"error": {"code", "message", "hint", …}}` on the last line of stderr instead (`run` its report). When `stop --all` or `prune` can't do all of it, the error's `details` have what was done and what `failed` |
| `-q`, `-v` | print only results, warnings and errors; say more. Without a terminal, as in CI, a line says what is done and how long it took, and with `-v` there is one for each step of the runtime. If a server doesn't start, its last lines are shown, and with `-v` all of them, stack traces and the virtual machine's included |
| `--host URL` | the Propel runtime to use: `unix:PATH` or `http://HOST:PORT` (with its token in `PROPEL_API_TOKEN`), instead of `PROPEL_HOST` or this machine's |
| `-h`, `--version` | the help; the version |

## Extra ports

A web map, a debugger, an HTTP API: list the ports a server opens besides the game's in the
recipe's `[network]`, up to 19 of them (TCP), and pass it with `--recipe`.

```toml
[network]
ports = [8110]
```

On this machine each gets a port Propel picks, so several boxes of one recipe can run at once.
Where it is:

- **To read:** `run` and `start` print it (`Port 8110  127.0.0.1:25601`), and `propel box ls` lists it (`8110=127.0.0.1:25601`).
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
propel box start paper@1.21.4 --eula --name next --world ./world --file plugins/MyPlugin=./seed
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
- **Room:** a copy waits, packed, in the server's `/tmp`. If that is full, one
  on the way out waits in `/run`, where the server's own writes go, as long as the server's memory has
  room for it. What goes in takes the room for those writes: 256 and 768 MiB, unless the recipe's `[vm]`
  says otherwise (`tmp_mib`, `run_mib`). What doesn't fit is refused. On gVisor (a machine without KVM)
  only `/tmp` has a limit: what is unpacked takes the machine's memory.
- **`--json`** prints `{box, from, to, files, bytes, warnings}`, `to` being where it is now.
- **Exit codes:** 14 for a wrong argument, a `SRC` that isn't there, or something in the box that
  refused the files; 10 for a step that took too long.
- It needs `debug_exec`, which is on unless the recipe's `[snapshot]` turns it off.

## Saving a server

Some things take a while to set up: a network's plugins and their settings, an arena, players with
items. Do it once in a box, save that, and start every test from it:

```bash
propel box start paper@1.21.4 --eula --name lab --plugin build/libs/MyPlugin.jar
propel box exec lab "myplugin arena create spawn"
propel box snapshot lab --name network

# As often as you like, now with the plugin that you just built.
propel run --from network --project -- npm test
propel box start --from network
```

- **What is in it:** the worlds, the plugins' (or mods') jars and their data, the configuration,
  `server.properties` as it is in the box (without the port, which Propel sets), and how the server was
  started (version and build, memory, Java options). It is a folder in Propel's home,
  `box-saved/network`, with a `propel.toml` that you can read and change.
- **What isn't:** what a plugin has only in memory. The worlds are saved first, and the box goes on
  running, but nothing makes a plugin write its data. With `--stop` it does: that ends the server in the
  ordinary way, so that everything is saved and every database closed, and with it the box. Nor is there
  anything from outside the server (a database elsewhere), the password that the server made for its
  management API (`management-server-secret`: each new one makes its own, unless you had set it), the
  logs, empty folders, or the recipe's warmup commands. A `help.yml` or `permissions.yml` that is as the
  server made it is in the folder, but not in the recipe: a new server makes its own. If you change it
  there, add it to the recipe, whose last lines say how. If something else is left out, or a file changed
  while it was copied, it says so.
- **`--stop` tries it first:** all is copied once while the server still runs. If it doesn't fit, or its
  recipe can't be used, nothing is stopped. If something fails after the stop all the same, the box's
  files stay for 15 minutes after it: the same command goes on from there, with or without `--stop`, and
  `propel box cp` takes them out folder by folder. The error says for how long. Ctrl-C before the server
  is told to stop leaves it running. Later it doesn't take that back: the server stops, and its files stay
  for those 15 minutes.
- **Programs** that a plugin keeps in its folder are saved, but aren't executable on the new server. They
  are named.
- **A new jar:** a plugin that you bring (`--plugin`, `--project`) takes the place of the saved one of the
  same name (of a Fabric mod: the same id), and finds its data. One from Modrinth doesn't: its name is
  only known later.
- **The first start** from it, and the first one with a new jar, builds a snapshot, as with every other
  server; those after it are as quick as ever. For that the server starts only once: its plugins have the
  files that they made and downloaded when they first ran. It starts twice, and says why, if a plugin has
  `libraries:` (the server's downloads aren't saved), or if you give it another version than the saved
  one (`propel box start purpur@1.21.4 --from network`) or a file for a plugin's folder. A server saved
  with an older Propel Box may have the server's own `help.yml` in its recipe, and is built as a whole
  after every change of a plugin: start a box from it and save that.
- **It stays** until you remove it with `propel box prune network`, which asks (`-y`: don't).
  Nothing else removes it, not even `propel box prune --all`. A second `snapshot` of the same name asks,
  too, and puts the new one in place of the old once it is complete and its recipe was checked.
- **Look through it before you give it to anybody.** A plugin's configuration can hold a database's
  password, and the worlds have the data of everybody who played there. Only you can read the folder.
  You accepted the EULA for the box, and its recipe says so.
- **It isn't a backup:** it is on the same disk.
- **Stopped in between** (Ctrl-C, a closed terminal), it first turns automatic saving on again, which takes
  a moment. If you press Ctrl-C a second time, or the runtime doesn't answer, it may not know whether that
  worked: then it says so, with the command that turns saving on. Killed, it can't say it. The next
  `propel box snapshot` of that box turns saving on, too, and so does `propel box reset`. If you had
  turned saving off yourself, look at it after such a stop: it may be on now.
- **`--json`** prints `{name, box, server, path, files, bytes, saved_at, stopped, warnings}`.
  The `details` of an error say what the `server` does (`running`, `stopping`, `stopped` with
  `files_kept_s`, or `gone` with all that was in the box), and `saving: "off"` if automatic
  saving may still be off.
- **Room:** as with [`cp`](#copying-files), it waits, packed, in the server's `/tmp` (`tmp_mib` under
  `[vm]` in the recipe, by default 256), and once the server has stopped in `/run`, too. Beside the main world a
  new server gets up to 4,000 files. If there are more, the folders with the most are only kept for
  you, in `left-out/` beside the saved server's files.
- It needs `debug_exec`, as `cp` does. Velocity has no world: copy its plugins with `cp`.

## Other commands

- `propel box start …`: the server options of `run` (no `--exec`, no `COMMAND`); leaves the server
  running and prints its name and address. While it builds the snapshot, a player joins once, so that
  your first join is quick. A `run` with only `--exec` leaves that out when the server has a plugin, a
  file or a world of its own, so the first `start` after it builds again. If the player can't join, as with
  a plugin that lets in members only, the server is built without that, and a warning says why each time:
  the first player then waits some seconds longer. `warmup_join = false` under `[snapshot]` in a
  [recipe](https://github.com/propelmc/engine/blob/main/docs/recipe.md#the-warmup-join) says that this is fine.
- `propel box exec BOX CMD [--expect RE] [--timeout DUR]`: a console command. Prints its answer, or with
  `--expect` the line that matched (exit 10 if none does; 12 if the command [threw](#a-command-that-throws)).
- `propel box reset BOX`: back to its snapshot. Its players stay connected where they can be moved (Minecraft 1.20.5
  or newer, and no proxy). Else a line says how many were cut off, and why (`cut_off` in `--json`).
- `propel box stop BOX | --all`.
- `propel box cp SRC DEST`: see [Copying files](#copying-files).
- `propel box logs BOX [-f] [--tail N] [--boot] [--json]`: the log since the restore (`--boot`:
  since the server's first boot); `--json` prints `{box, lines, next}` once.
- `propel box snapshot BOX [--name NAME] [--stop]`: see [Saving a server](#saving-a-server).
- `propel box ls`: boxes (exited ones too), saved servers, what else runs in the runtime and takes room (a session of
  `propel dev`, say), and cached snapshots, with the disk each takes and
  whether it is `ready`, `in use`, `not here` (built for the other backend or by a newer Propel,
  or the host's fingerprint isn't known yet; it may come back) or `unusable` (it can't be
  restored any more).
- `propel box prune [--keep N] [--max-age DUR] [--all]` removes cached box snapshots (by default
  only those that can't be restored any more; never one in use; `--keep N` keeps the N newest of
  each server), then sweeps server images and uploads nothing uses, however recent (not while
  the runtime's store stays busy, nor when the sweep would take another tool's snapshot; a box
  starting meanwhile uploads again what it lost); `propel box prune NAME…` just those, without
  the sweep. Only that removes a saved server, and it asks first (`-y`: don't).
- `propel box --doctor [--json]`: the checks `propel doctor` shows for Propel Box.

## Development

See [AGENTS.md](AGENTS.md).

Licensed under the Apache License, Version 2.0 (see [LICENSE](LICENSE)).
