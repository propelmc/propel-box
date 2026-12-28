//! The command line (clap): `propel box <command>`, run by the front door as the `box` module
//! (`bin/propel-box`), or directly as `propel-box`.
//!
//! **`--exec` pairs with what follows it.** `--expect` and `--timeout` belong to the nearest
//! `--exec` before them, so `--exec "list" --expect "players online" --exec "save-all"` is two
//! steps, the first checked. One before any `--exec`, or a second for the same `--exec`, is a
//! usage error. clap keeps each repeated option's values apart, so [`steps`] pairs them by their
//! positions on the command line ([`clap::ArgMatches::indices_of`]).
//!
//! The options every Propel tool takes, before and after the command: `--json` (also
//! `PROPEL_JSON=1`), `-q` (`PROPEL_QUIET=1`), `-v` (`PROPEL_VERBOSE=<n>`), `--host` (`PROPEL_HOST`),
//! `--help` and `--version`. Only `-q`, `-v`, `-h` and `-f` (`logs --follow`) have a short form.
//! `propel box --doctor [--json]` is for `propel doctor`'s module checks.

use crate::error::{Error, Result};
use crate::units;
use clap::{ArgAction, ArgMatches, Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

// A paragraph of these is one line: clap wraps it to the terminal's width, and a line break inside it would
// stay where it is.

/// `run --help` and `start --help`'s notes.
pub const RUN_NOTES: &str = "\
Plugins load and run onEnable() once, when the snapshot is built, not on every restore. From the \
second change of a plugin on, only that one is loaded, with those that need it or changed shortly \
before, into a snapshot of the rest that was made in the background after an earlier build. \
--no-layers starts the server with all plugins again, for example to see whether one minds being \
loaded late (README: Building after a change).

Each restore gets fresh random numbers (the runtime renews the kernel's and the JVM's random state), \
but whatever was drawn before the snapshot (in onEnable, at startup, or from a seeded generator) is \
the same in every restore.

--replay-random keeps the JVM's random state from the snapshot instead (also after 'propel box \
reset'), so every restore draws the same numbers. The server's ticks draw too: for commands to line \
up, freeze the game in the snapshot (a recipe's warmup \"tick freeze\"). A new Random() made after \
the restore, and the kernel's generator, stay fresh (README: Randomness).

A restore sets the server's clock to now, so a countdown that a plugin keeps in wall time sees the \
snapshot's age pass at once. --snapshot-clock lets the clock go on from the snapshot's time instead \
(also after 'propel box reset'). The server's dates are then wrong, and HTTPS and logins may fail \
(README: The clock).

Iterating on a plugin with live reload: 'propel dev'. Repeatable runs, CI and repros: 'propel box'.

A build takes about twice the server's memory (about once, and more time, when no more is free), and \
so does a running server (servers on one snapshot share half of it): 6 GiB of free memory run one 2 \
GiB server at a time, and two 1 GiB ones side by side. 1 GiB is enough for a plain Paper server with \
one player; with plugins, start with 1280 MiB. What doesn't fit waits (--wait-capacity); a smaller \
--mem fits more at once. On Windows the memory is WSL's (memory= in %UserProfile%\\.wslconfig). A \
Mac never refuses for memory, it swaps: there a build waits only for a free place among the servers, \
or for disk space, about the server's memory.

Afterwards, box snapshots that can't be restored any more go, then the least recently used (last \
restored from, else built) while they take more than PROPEL_BOX_CACHE_MAX of disk (default 10GiB; 0: \
no limit). Never one in use or the one the run used; the budget never takes one created or used in \
the last 10 minutes. The budget counts box snapshots' own disk; once something went, the runtime \
also sweeps the server images and uploads nothing uses any more, except what changed in the last 10 \
minutes (an older runtime, without that grace, leaves them to 'propel box prune').";

/// `exec --help`'s note.
pub const EXEC_NOTE: &str = "\
A command that throws an exception fails with exit 12. Otherwise the server doesn't say whether one \
worked, so one it doesn't know passes too. --expect makes it a check: exit 10 when no line of the \
answer matches.";

/// `cp --help`'s notes.
pub const CP_NOTES: &str = "\
Examples:
  propel box cp lines.yml lab:plugins/MyPlugin/lines.yml
  propel box cp lab:plugins/MyPlugin ./out
  propel box cp build/config/. lab:plugins/MyPlugin

One side is BOX:PATH: a box's name (--name) or id, and a path in its server directory. A DEST that \
is a folder, or ends in '/', gets SRC under its own name; else DEST is the new name. 'SRC/.' copies \
what is in a folder. Missing folders are made, and files that are there are replaced.

A path here with a ':' in it needs a '/' before that: './a:b'.

The server goes on running: before copying a world out, save it ('propel box exec BOX \"save-all \
flush\" --expect \"Saved the game\"').

It needs the recipe's debug_exec, which is on unless its [snapshot] says otherwise.";

/// `snapshot --help`'s notes.
pub const SNAPSHOT_NOTES: &str = "\
Examples:
  propel box snapshot lab --name network
  propel box start --from network
  propel run --from network --project -- npm test

It is a folder in Propel's home with a propel.toml, the worlds, the plugins' jars and their data. It \
stays until 'propel box prune NAME', and the first start from it builds an ordinary snapshot.

The box goes on running. Its worlds are saved first, but nothing makes a plugin write what it has \
only in memory: --stop does. It ends the server in the ordinary way, and with it the box.

Not in it: players who are online, what a plugin keeps outside the server (a database elsewhere), \
and the logs. What else is left out, it says.

It can hold secrets, such as a database's password in a plugin's configuration, and it has the data \
of everybody who played there. Look through it before you give it to anybody.

It isn't a backup: it is on the same disk.";

/// `prune --help`'s note.
pub const PRUNE_NOTE: &str = "\
Sizes are each snapshot's own disk, as 'propel box ls' shows it. After removing them (but not after \
NAME…), the runtime sweeps server images and uploads nothing uses, however recent; not while its \
snapshot store stays busy, nor when the sweep would take another tool's snapshot. A box starting \
meanwhile uploads again what it lost.";

#[derive(Debug, Parser)]
#[command(
    name = "propel-box",
    version,
    propagate_version = true,
    disable_version_flag = true,
    about = "Disposable Minecraft servers for tests and quick checks, restored in a blink",
    arg_required_else_help = false
)]
pub struct Cli {
    /// Check that Propel Box can work here (for 'propel doctor')
    #[arg(long, global = false)]
    pub doctor: bool,
    /// Print one JSON object (stdout) instead of the human view
    #[arg(long, global = true, display_order = 900)]
    pub json: bool,
    /// Print only results, warnings and errors
    #[arg(short, long, global = true, display_order = 901)]
    pub quiet: bool,
    /// Say more (repeat for more)
    #[arg(short, long, global = true, display_order = 902, action = ArgAction::Count)]
    pub verbose: u8,
    /// The Propel runtime to use [default: $PROPEL_HOST]
    #[arg(long, global = true, display_order = 903, value_name = "URL")]
    pub host: Option<String>,
    /// Print the version
    #[arg(long, global = true, display_order = 904, action = ArgAction::Version)]
    version: Option<bool>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a throwaway server, run commands or checks against it, then remove it
    #[command(after_help = RUN_NOTES)]
    Run(RunArgs),
    /// Start a server and leave it running (stop it with 'propel box stop')
    #[command(after_help = RUN_NOTES)]
    Start(StartArgs),
    /// Send a console command to a running box and print its answer
    #[command(after_help = EXEC_NOTE)]
    Exec(ExecArgs),
    /// Put a running box back to its snapshot (a fresh server in a blink)
    Reset(TargetArgs),
    /// Print a box's server log
    Logs(LogsArgs),
    /// Stop a box and remove it
    Stop(StopArgs),
    /// Copy a file or folder into a running box, or out of it
    #[command(after_help = CP_NOTES)]
    Cp(CpArgs),
    /// Save a running box's worlds, plugins and their data, to start new servers from (--from)
    #[command(after_help = SNAPSHOT_NOTES)]
    Snapshot(SnapshotArgs),
    /// List running boxes, saved servers and cached box snapshots
    Ls,
    /// Remove cached box snapshots, or a saved server
    #[command(after_help = PRUNE_NOTE)]
    Prune(PruneArgs),
}

/// What a server is made of (shared by `run` and `start`).
#[derive(Debug, Clone, Args)]
pub struct ServerArgs {
    /// The server: paper@1.21.4, purpur@1.21.4#2400, folia@…, velocity@…, fabric@…
    #[arg(value_name = "SERVER")]
    pub server: Option<String>,
    /// A propel.toml (or its directory) to start from; a SERVER replaces its [server]
    #[arg(long, value_name = "PATH")]
    pub recipe: Option<PathBuf>,
    /// A server saved with 'propel box snapshot' to start from. A --plugin jar that it has too replaces that one (not one from Modrinth)
    #[arg(long, value_name = "NAME", conflicts_with = "recipe")]
    pub from: Option<String>,
    /// The project in DIR (default: here): the server of its propel.toml with the plugin it built. Meant anyway in a folder with a propel.toml when SERVER, --recipe and --from are all left out
    #[arg(long, value_name = "DIR", num_args = 0..=1)]
    pub project: Option<Option<PathBuf>>,
    /// Accept the Minecraft EULA (https://aka.ms/MinecraftEULA)
    #[arg(long)]
    pub eula: bool,
    /// A plugin jar, a directory of jars, or modrinth:<project>@<version> (repeatable)
    #[arg(long = "plugin", value_name = "PATH")]
    pub plugins: Vec<String>,
    /// A file to put in the server directory, as DEST=PATH, or a folder: its files go below DEST (repeatable)
    #[arg(long = "file", value_name = "DEST=PATH")]
    pub files: Vec<String>,
    /// A server.properties entry, as KEY=VALUE (repeatable)
    #[arg(long = "prop", value_name = "KEY=VALUE")]
    pub props: Vec<String>,
    /// A world: a directory, or a .zip, .tar or .tar.gz of one
    #[arg(long, value_name = "PATH")]
    pub world: Option<PathBuf>,
    /// The server's memory (2G, 3072M; MiB without a unit)
    #[arg(long, value_name = "SIZE")]
    pub mem: Option<String>,
    /// Metadata the server's plugins can read, as JSON
    #[arg(long, value_name = "JSON")]
    pub meta: Option<String>,
    /// Always start the server once before snapshotting it
    #[arg(long, overrides_with = "no_bake")]
    pub bake: bool,
    /// Never: build the snapshot from the first start (plugins get no network then)
    #[arg(long, overrides_with = "bake")]
    pub no_bake: bool,
    /// Build the server as a whole, also when only a plugin changed (see below)
    #[arg(long)]
    pub no_layers: bool,
    /// Build a fresh snapshot, and remove it afterwards
    #[arg(long)]
    pub no_cache: bool,
    /// On a failure, leave the server (and its snapshot) for a look
    #[arg(long)]
    pub keep_on_fail: bool,
    /// The box's name (default: box-<random>)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// How long to wait for room to build the snapshot, and again to start the server (0: fail at once)
    #[arg(long, value_name = "DURATION", default_value = "60s")]
    pub wait_capacity: String,
    /// Go on when a plugin fails to load or enable
    #[arg(long)]
    pub allow_plugin_errors: bool,
    /// Keep the snapshot's random state, so every restore draws the same numbers (see below)
    #[arg(long)]
    pub replay_random: bool,
    /// Let the server's clock go on from when the snapshot was built, not from now (see below)
    #[arg(long)]
    pub snapshot_clock: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub server: ServerArgs,
    /// A console command to run, in order; one that throws ends the run, and an --expect checks more (repeatable)
    #[arg(long = "exec", value_name = "COMMAND")]
    pub exec: Vec<String>,
    /// A regex the output of the --exec before it must match
    #[arg(long = "expect", value_name = "REGEX")]
    pub expect: Vec<String>,
    /// How long the --exec before it may take (default 30s)
    #[arg(long = "timeout", value_name = "DURATION")]
    pub timeout: Vec<String>,
    /// A program to run once the server is up (its exit code is ours)
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct StartArgs {
    #[command(flatten)]
    pub server: ServerArgs,
}

#[derive(Debug, Clone, Args)]
pub struct TargetArgs {
    /// The box: its name (--name) or id
    #[arg(value_name = "BOX")]
    pub target: String,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    /// The box: its name (--name) or id
    #[arg(value_name = "BOX")]
    pub target: String,
    /// The console command
    #[arg(value_name = "COMMAND")]
    pub line: String,
    /// A regex the output must match
    #[arg(long, value_name = "REGEX")]
    pub expect: Option<String>,
    /// How long it may take (default 30s)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct LogsArgs {
    /// The box: its name (--name) or id
    #[arg(value_name = "BOX")]
    pub target: String,
    /// Keep printing new lines until Ctrl-C
    #[arg(short, long)]
    pub follow: bool,
    /// Only the last N lines
    #[arg(long, value_name = "N")]
    pub tail: Option<usize>,
    /// From the server's first boot (when the snapshot was built), not from the restore
    #[arg(long)]
    pub boot: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StopArgs {
    /// The box: its name (--name) or id
    #[arg(value_name = "BOX", required_unless_present = "all")]
    pub target: Option<String>,
    /// Every box
    #[arg(long, conflicts_with = "target")]
    pub all: bool,
}

#[derive(Debug, Clone, Args)]
pub struct CpArgs {
    /// What to copy: a path here, or BOX:PATH
    #[arg(value_name = "SRC")]
    pub src: String,
    /// Where to: BOX:PATH, or a path here
    #[arg(value_name = "DEST")]
    pub dest: String,
}

#[derive(Debug, Clone, Args)]
pub struct SnapshotArgs {
    /// The box: its name (--name) or id
    #[arg(value_name = "BOX")]
    pub target: String,
    /// What to call it (default: the box's name)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Stop the server first, so that every plugin saves all it has. The box is gone afterwards
    #[arg(long)]
    pub stop: bool,
    /// Replace one of the same name without asking
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Clone, Args)]
pub struct PruneArgs {
    /// Remove just these: box snapshots (names or ids) and saved servers, as 'propel box ls' shows them
    #[arg(value_name = "NAME", conflicts_with_all = ["keep", "max_age", "all"])]
    pub names: Vec<String>,
    /// Keep the N newest usable box snapshots of each server
    #[arg(long, value_name = "N")]
    pub keep: Option<usize>,
    /// Also remove box snapshots older than this (default: only those that can't be restored any more)
    #[arg(long, value_name = "DURATION")]
    pub max_age: Option<String>,
    /// Remove every box snapshot not in use (no saved server: those go by their names)
    #[arg(long, conflicts_with_all = ["keep", "max_age"])]
    pub all: bool,
    /// Remove a saved server without asking
    #[arg(short, long)]
    pub yes: bool,
}

/// How long an `--exec` may take when no `--timeout` says.
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(30);

/// One `--exec` and its checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub line: String,
    pub expect: Option<String>,
    pub timeout: Duration,
}

impl Step {
    /// A checked step: one console line, a regex the engine takes, [`EXEC_TIMEOUT`] by default.
    pub fn new(line: &str, expect: Option<&str>, timeout: Option<Duration>) -> Result<Step> {
        // The engine refuses any control character: the console splits lines on more than `\n`.
        if line.trim().is_empty() || line.chars().any(char::is_control) {
            return Err(Error::invalid(format!(
                "--exec {line:?}: one console line, not blank, without control characters"
            )));
        }
        if let Some(re) = expect {
            regex::Regex::new(re).map_err(|e| Error::invalid(format!("--expect {re:?}: {e}")))?;
        }
        Ok(Step {
            line: line.to_owned(),
            expect: expect.map(str::to_owned),
            timeout: timeout.unwrap_or(EXEC_TIMEOUT),
        })
    }
}

/// Pairs `run`'s `--exec`, `--expect` and `--timeout` by position (see the module doc).
pub fn steps(m: &ArgMatches, args: &RunArgs) -> Result<Vec<Step>> {
    let idx = |id: &str| -> Vec<usize> { m.indices_of(id).map(|i| i.collect()).unwrap_or_default() };
    let execs = idx("exec");
    let mut expects: Vec<Option<&str>> = vec![None; args.exec.len()];
    let mut timeouts: Vec<Option<Duration>> = vec![None; args.exec.len()];
    let owner = |at: usize, flag: &str| -> Result<usize> {
        execs
            .iter()
            .rposition(|e| *e < at)
            .ok_or_else(|| Error::invalid(format!("{flag} must follow the --exec it checks")))
    };
    for (k, at) in idx("expect").into_iter().enumerate() {
        let i = owner(at, "--expect")?;
        if expects[i].is_some() {
            return Err(Error::invalid(format!(
                "--exec {:?} has two --expect",
                args.exec[i]
            )));
        }
        expects[i] = Some(&args.expect[k]);
    }
    for (k, at) in idx("timeout").into_iter().enumerate() {
        let i = owner(at, "--timeout")?;
        if timeouts[i].is_some() {
            return Err(Error::invalid(format!(
                "--exec {:?} has two --timeout",
                args.exec[i]
            )));
        }
        timeouts[i] = Some(units::parse_duration(&args.timeout[k])?);
    }
    args.exec
        .iter()
        .zip(expects.into_iter().zip(timeouts))
        .map(|(l, (e, t))| Step::new(l, e, t))
        .collect()
}

/// `KEY=VALUE` (`what` names the flag).
pub fn pair(s: &str, what: &str) -> Result<(String, String)> {
    match s.split_once('=') {
        Some((k, v)) if !k.trim().is_empty() => Ok((k.trim().to_owned(), v.to_owned())),
        _ => Err(Error::invalid(format!(
            "{what} {s:?}: expected {}",
            if what == "--file" {
                "DEST=PATH"
            } else {
                "KEY=VALUE"
            }
        ))),
    }
}

/// An instance or snapshot name the engine takes: `[a-z0-9][a-z0-9._-]{0,62}`.
pub fn valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
        && !s.starts_with("snp_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    fn parse(args: &[&str]) -> std::result::Result<(Cli, ArgMatches), clap::Error> {
        let m = Cli::command().try_get_matches_from(args)?;
        Ok((Cli::from_arg_matches(&m)?, m))
    }

    fn run_steps(args: &[&str]) -> Result<Vec<Step>> {
        let (cli, m) = parse(args).unwrap();
        let Some(Command::Run(r)) = cli.command else {
            panic!()
        };
        steps(m.subcommand_matches("run").unwrap(), &r)
    }

    #[test]
    fn the_command_tree_is_sound() {
        Cli::command().debug_assert();
    }

    #[test]
    fn pairs_exec_expect_and_timeout_by_position() {
        let s = run_steps(&[
            "propel-box",
            "run",
            "paper@1.21.4",
            "--eula",
            "--exec",
            "list",
            "--expect",
            "players online",
            "--timeout",
            "5s",
            "--exec",
            "save-all",
            "--exec",
            "tps",
            "--expect",
            "TPS",
        ])
        .unwrap();
        assert_eq!(
            s,
            [
                Step {
                    line: "list".into(),
                    expect: Some("players online".into()),
                    timeout: Duration::from_secs(5)
                },
                Step {
                    line: "save-all".into(),
                    expect: None,
                    timeout: EXEC_TIMEOUT
                },
                Step {
                    line: "tps".into(),
                    expect: Some("TPS".into()),
                    timeout: EXEC_TIMEOUT
                },
            ]
        );
        // Flags of one step in any order.
        let s = run_steps(&[
            "propel-box",
            "run",
            "paper@1",
            "--exec",
            "a",
            "--timeout",
            "1s",
            "--expect",
            "x",
        ])
        .unwrap();
        assert_eq!(s[0].expect.as_deref(), Some("x"));
        assert!(
            run_steps(&["propel-box", "run", "--expect", "x", "--exec", "a"])
                .unwrap_err()
                .message
                .contains("must follow")
        );
        assert!(run_steps(&["propel-box", "run", "--timeout", "1s", "--exec", "a"]).is_err());
        assert!(
            run_steps(&[
                "propel-box",
                "run",
                "--exec",
                "a",
                "--expect",
                "x",
                "--expect",
                "y"
            ])
            .unwrap_err()
            .message
            .contains("two --expect")
        );
        assert!(
            run_steps(&[
                "propel-box",
                "run",
                "--exec",
                "a",
                "--timeout",
                "1s",
                "--timeout",
                "2s"
            ])
            .unwrap_err()
            .message
            .contains("two --timeout")
        );
        assert!(
            run_steps(&["propel-box", "run", "--exec", "a", "--expect", "("])
                .unwrap_err()
                .message
                .contains("--expect")
        );
        assert!(run_steps(&["propel-box", "run", "--exec", "a", "--timeout", "soon"]).is_err());
        assert!(run_steps(&["propel-box", "run", "--exec", " "]).is_err());
        assert!(run_steps(&["propel-box", "run", "--exec", "say a\nop b"]).is_err());
        assert!(run_steps(&["propel-box", "run", "--exec", "say \x1b[31m"]).is_err());
        assert!(Step::new("tell\tx", None, None).is_err());
        assert!(Step::new("list", Some("("), None).is_err());
        assert!(run_steps(&["propel-box", "run"]).unwrap().is_empty());
    }

    #[test]
    fn a_command_follows_the_double_dash() {
        let (cli, _) = parse(&[
            "propel-box",
            "run",
            "paper@1.21.4",
            "--eula",
            "--",
            "npm",
            "test",
            "--json",
        ])
        .unwrap();
        let Some(Command::Run(r)) = cli.command else {
            panic!()
        };
        assert_eq!(r.command, ["npm", "test", "--json"]);
        assert!(!cli.json);
        assert_eq!(r.server.wait_capacity, "60s");
    }

    #[test]
    fn bake_flags_override_each_other() {
        let (cli, _) = parse(&["propel-box", "start", "paper@1", "--bake", "--no-bake"]).unwrap();
        let Some(Command::Start(s)) = cli.command else {
            panic!()
        };
        assert!(s.server.no_bake && !s.server.bake);
        assert!(parse(&["propel-box", "stop"]).is_err());
        assert!(parse(&["propel-box", "stop", "--all"]).is_ok());
        assert!(parse(&["propel-box", "prune", "--all", "--keep", "1"]).is_err());
        assert!(parse(&["propel-box", "prune", "box-a", "--all"]).is_err());
        assert!(parse(&["propel-box", "prune", "box-a", "box-b"]).is_ok());
        let (cli, _) = parse(&["propel-box", "--doctor", "--json"]).unwrap();
        assert!(cli.doctor && cli.json && cli.command.is_none());
        let (cli, _) = parse(&["propel-box", "ls", "--json", "-vv"]).unwrap();
        assert!(cli.json && cli.verbose == 2);
    }

    #[test]
    fn the_run_help_says_when_plugins_enable() {
        let help = Cli::command()
            .find_subcommand_mut("run")
            .unwrap()
            .render_long_help()
            .to_string();
        // The README says the same at length.
        let readme = include_str!("../README.md").replace('`', "");
        let readme = readme.split_whitespace().collect::<Vec<_>>().join(" ");
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("onEnable() once"));
        assert!(flat.contains("fresh random numbers") && flat.contains("propel dev"));
        for both in [
            "--replay-random keeps the JVM's random state from the snapshot instead",
            "propel box reset",
            "so every restore draws the same numbers",
            "for commands to line up, freeze the game in the snapshot",
            "tick freeze",
            "A new Random() made after the restore",
            "restore sets the server's clock to now",
            "lets the clock go on from the snapshot's time",
        ] {
            assert!(flat.contains(both) && readme.contains(both), "{both}");
        }
        assert!(flat.contains("smaller --mem") && flat.contains("PROPEL_BOX_CACHE_MAX"));
        for both in [
            "the least recently used (last restored from, else built)",
            "once something went, the runtime also sweeps the server images and uploads nothing uses any more, except what changed in the last 10 minutes",
            "an older runtime, without that grace, leaves them to propel box prune",
        ] {
            assert!(
                flat.replace('\'', "").contains(both) && readme.contains(both),
                "{both}"
            );
        }
        let cache = crate::commands::cache::GRACE.as_secs() / 60;
        assert!(flat.contains(&format!("in the last {cache} minutes")), "{flat}");
        assert!(flat.contains(&format!("default {}GiB", crate::commands::cache::CACHE_MAX >> 30)));
        let prune = Cli::command()
            .find_subcommand_mut("prune")
            .unwrap()
            .render_long_help()
            .to_string();
        let prune = prune.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(prune.contains("can't be restored any more"), "{prune}");
        for both in [
            "sweeps server images and uploads nothing uses, however recent",
            "uploads again what it lost",
        ] {
            assert!(prune.contains(both) && readme.contains(both), "{both}");
        }
    }

    /// Lines that are broken by hand come out in pieces on a narrower terminal.
    #[test]
    fn the_notes_of_a_help_are_wrapped_by_clap() {
        for c in Cli::command().get_subcommands() {
            let Some(notes) = c.get_after_help() else { continue };
            let notes = notes.to_string();
            for (line, next) in notes.lines().zip(notes.lines().skip(1)) {
                let example = next.starts_with("  ");
                assert!(
                    line.is_empty() || next.is_empty() || example,
                    "{}: {line}",
                    c.get_name()
                );
            }
        }
    }

    #[test]
    fn pairs_and_names() {
        assert_eq!(pair("a=b=c", "--prop").unwrap(), ("a".into(), "b=c".into()));
        assert!(pair("=x", "--prop").unwrap_err().message.contains("KEY=VALUE"));
        assert!(pair("x", "--file").unwrap_err().message.contains("DEST=PATH"));
        assert!(valid_name("box-1.a_b"));
        for bad in ["", "Box", "-a", "snp_x", "a b", &"a".repeat(64)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
