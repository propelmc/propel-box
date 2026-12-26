//! Propel Box: disposable Minecraft servers for tests and quick checks, as a `propel` module
//! (`propel box …`, `propel run …`) over the Propel runtime's HTTP `/v1` API.
//!
//! [`run`] is the whole program, with the machine injected ([`ctx::Ctx`]) so tests run it
//! in-process against a fake runtime (`testkit.rs`). `main.rs` installs the signal handlers and
//! exits with what [`run`] returns.
//!
//! Exit codes (`error.rs`): 0 success, or Ctrl-C while following a log; a `-- <COMMAND>`'s own;
//! 1 internal; 10 an `--expect` didn't match; 11 the server didn't build, boot or restore; 12 a
//! plugin failed; 13 the runtime is unavailable or full; 14 a configuration, argument or EULA
//! problem; 130/143 stopped by SIGINT/SIGTERM.

pub mod api;
pub mod cli;
pub mod client;
pub mod commands;
pub mod ctx;
pub mod engine;
pub mod error;
pub mod http;
pub mod inputs;
pub mod logscan;
pub mod plugins;
pub mod project;
pub mod recipe;
pub mod saved;
pub mod signals;
#[cfg(any(test, feature = "testkit"))]
pub mod testkit;
pub mod tree;
pub mod ui;
pub mod units;
pub mod world;

use clap::{CommandFactory, FromArgMatches};
use cli::{Cli, Command};
use commands::Out;
use ctx::Ctx;
use error::{Error, exit};

/// Runs `propel-box <args>` (the program name first) on `ctx`; the exit code.
pub fn run(args: Vec<String>, ctx: &Ctx) -> u8 {
    let style = ctx.style();
    // Help and the version go to stdout: colored only when it is a terminal.
    let stdout_color = ctx.stdout_color();
    // `run --version` prints what `--version` does, not `propel-box-run …`.
    let mut cmd = Cli::command()
        .styles(ui::clap_styles())
        .mut_subcommands(|c| c.display_name("propel-box"));
    if ctx.env.non_empty("PROPEL_BIN").is_some() {
        cmd = cmd.bin_name("propel box");
    }
    let json = ctx.env.flag("PROPEL_JSON")
        || args
            .iter()
            .skip(1)
            .take_while(|a| *a != "--")
            .any(|a| a == "--json");
    let m = match cmd.clone().try_get_matches_from(args) {
        Ok(m) => m,
        Err(e) => {
            use clap::error::ErrorKind;
            let render = |color: bool| {
                if color {
                    e.render().ansi().to_string()
                } else {
                    e.render().to_string()
                }
            };
            return match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    ui::write(&ctx.stdout, &render(stdout_color));
                    exit::PASS
                }
                _ if json || renamed(&e).is_some() => {
                    let err = renamed(&e).unwrap_or_else(|| {
                        // clap's first line.
                        let text = render(false);
                        let first = text.lines().next().unwrap_or("").trim();
                        Error::invalid(first.strip_prefix("error: ").unwrap_or(first))
                            .with_hint("Run 'propel box --help' for the options")
                    });
                    ui::print_error(&ctx.stderr, style, json, &err);
                    err.exit_code()
                }
                _ => {
                    ui::write(&ctx.stderr, &render(style.color));
                    exit::CONFIG
                }
            };
        }
    };
    let cli = match Cli::from_arg_matches(&m) {
        Ok(c) => c,
        Err(e) => {
            ui::write(&ctx.stderr, &e.to_string());
            return exit::CONFIG;
        }
    };
    // `--host` is `PROPEL_HOST`, here and for a `-- <COMMAND>`.
    let hosted = cli.host.as_ref().map(|h| {
        let mut ctx = ctx.clone();
        ctx.env.set("PROPEL_HOST", h);
        ctx
    });
    let ctx = hosted.as_ref().unwrap_or(ctx);
    let verbose = ctx
        .env
        .non_empty("PROPEL_VERBOSE")
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(0)
        .max(cli.verbose);
    let out = Out {
        ctx,
        json: cli.json || ctx.env.flag("PROPEL_JSON"),
        quiet: cli.quiet || ctx.env.flag("PROPEL_QUIET"),
        verbose,
    };
    let result = if cli.doctor {
        commands::doctor::run(&out)
    } else {
        match &cli.command {
            // It has no JSON, so it says that rather than print text.
            None if out.json => {
                Err(Error::invalid("--json needs a command")
                    .with_hint("'propel box --help' lists the commands"))
            }
            None => {
                let help = cmd.render_help();
                ui::write(
                    &ctx.stdout,
                    &if stdout_color {
                        help.ansi().to_string()
                    } else {
                        help.to_string()
                    },
                );
                Ok(exit::PASS)
            }
            Some(Command::Run(a)) => commands::run::run(&out, a, m.subcommand_matches("run").expect("run")),
            Some(Command::Start(a)) => commands::run::start(&out, a),
            Some(Command::Exec(a)) => commands::manage::exec(&out, a),
            Some(Command::Reset(a)) => commands::manage::reset(&out, a),
            Some(Command::Logs(a)) => commands::manage::logs(&out, a),
            Some(Command::Stop(a)) => commands::manage::stop(&out, a),
            Some(Command::Cp(a)) => commands::cp::cp(&out, a),
            Some(Command::Snapshot(a)) => commands::snapshot::snapshot(&out, a),
            Some(Command::Ls) => commands::cache::ls(&out),
            Some(Command::Prune(a)) => commands::cache::prune(&out, a),
        }
    };
    match result {
        Ok(code) => code,
        Err(e) => report(&out, &e),
    }
}

/// What a wrong option of the command line is called now, if it was one until 0.3.1.
fn renamed(e: &clap::Error) -> Option<Error> {
    use clap::error::{ContextKind, ContextValue};
    let Some(ContextValue::String(old)) = e.get(ContextKind::InvalidArg) else {
        return None;
    };
    match old.as_str() {
        "--label" => Some(Error::invalid("--label is now --name")),
        "-V" => Some(Error::invalid("-V is now --version")),
        _ => None,
    }
}

/// Prints `e` on stderr (its JSON body under `--json`); its exit code.
fn report(out: &Out<'_>, e: &Error) -> u8 {
    let e = engine::remedy(e.clone(), out.ctx.os);
    if e.code == error::code::CANCELLED && !out.json {
        let mut ui = out.ui();
        ui.cancelled();
        // What it means for a box, if that is known.
        e.detail.iter().chain(&e.hint).for_each(|l| ui.detail(l));
    } else {
        let mut said = e.clone();
        let log = engine::log_under(&e.details, out.verbose > 0);
        said.detail.splice(..0, log);
        ui::print_error(&out.ctx.stderr, out.ctx.style(), out.json, &said);
    }
    e.exit_code()
}

#[cfg(test)]
mod tests {
    use crate::testkit::TestEnv;

    #[test]
    fn help_version_and_usage() {
        let t = TestEnv::new();
        let (code, out, _) = t.run(&[]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: propel-box"));
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_BIN", "/usr/local/bin/propel");
        let (code, out, _) = t.run_with(&ctx, &["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: propel box"), "{out}");
        let (code, out, _) = t.run(&["--version"]);
        assert_eq!(code, 0);
        assert!(out.starts_with("propel-box "));
        let (code, _, err) = t.run(&["frobnicate"]);
        assert_eq!(code, 14);
        assert!(err.contains("frobnicate"));
    }

    #[test]
    fn common_options_go_before_and_after_the_command() {
        let t = TestEnv::new();
        let version = format!("propel-box {}\n", env!("CARGO_PKG_VERSION"));
        let hello = |args: &[&str]| {
            let (code, out, _) = t.run(args);
            assert_eq!(code, 0, "{args:?}");
            out
        };
        assert_eq!(hello(&["--version"]), version);
        assert_eq!(hello(&["run", "--version"]), version);
        assert!(hello(&["help"]).contains("Usage: propel-box"));
        assert_eq!(hello(&["help", "run"]), hello(&["run", "--help"]));
        // What has another name now.
        for (args, now) in [
            (&["-V"][..], "-V is now --version"),
            (&["run", "-V"], "-V is now --version"),
            (&["start", "paper@1", "--label", "lab"], "--label is now --name"),
            (&["run", "paper@1", "--label=lab"], "--label is now --name"),
        ] {
            let (code, _, err) = t.run(args);
            assert_eq!((code, err), (14, format!("\n  ✗  {now}\n\n")), "{args:?}");
            let (code, _, err) = t.run(&[args, &["--json"]].concat());
            let v: serde_json::Value = serde_json::from_str(&err).unwrap();
            assert_eq!((code, v["error"]["message"].as_str()), (14, Some(now)));
        }
        assert_eq!(hello(&["--json", "ls"]), hello(&["ls", "--json"]));
        assert_eq!(t.run(&["-q", "ls"]).2, "");
        assert_eq!(t.run(&["ls", "-q", "-v"]).2, "");

        // --host is PROPEL_HOST, and counts more than it.
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_API_TOKEN", crate::testkit::TOKEN);
        ctx.env.set("PROPEL_HOST", "http://127.0.0.1:1");
        let url = t.engine.url();
        for args in [["--host", &url, "ls"], ["ls", "--host", &url]] {
            let (code, _, err) = t.run_with(&ctx, &args);
            assert_eq!(code, 0, "{err}");
        }
        assert_eq!(
            t.run_with(&ctx, &["ls"]).0,
            13,
            "nothing answers at the variable's"
        );
        let (code, _, err) = t.run(&["--host", "gopher://x", "ls"]);
        assert_eq!(code, 14);
        assert!(err.contains("gopher://x") && err.contains("--host"), "{err}");
    }

    #[test]
    fn json_without_a_command_is_refused() {
        let t = TestEnv::new();
        let (code, out, err) = t.run(&["--json"]);
        assert_eq!((code, out.as_str()), (14, ""), "never text instead");
        let v: serde_json::Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["code"], "invalid_argument");
    }

    #[test]
    fn errors_print_as_json_under_propel_json() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_JSON", "1");
        let (code, _, err) = t.run_with(&ctx, &["exec", "nope", "list"]);
        assert_eq!(code, 14);
        let v: serde_json::Value = serde_json::from_str(err.trim()).unwrap();
        assert_eq!(v["error"]["code"], "not_found");
        let (code, _, err) = t.run(&["exec", "nope", "list"]);
        assert_eq!(code, 14);
        assert!(err.contains("No box is called"));

        // Usage errors too, under --json or PROPEL_JSON.
        for (c, a) in [
            (&ctx, vec!["run", "--bogus"]),
            (&t.ctx(), vec!["--json", "run", "--bogus"]),
        ] {
            let (code, out, err) = t.run_with(c, &a);
            assert_eq!(code, 14, "{a:?}");
            assert_eq!(out, "");
            let v: serde_json::Value = serde_json::from_str(err.trim()).unwrap();
            assert_eq!(v["error"]["code"], "invalid_argument");
            assert!(v["error"]["message"].as_str().unwrap().contains("--bogus"), "{v}");
        }
        // A --json after `--` is the command's.
        let (code, _, err) = t.run(&["run", "--bogus", "--", "x", "--json"]);
        assert_eq!(code, 14);
        assert!(serde_json::from_str::<serde_json::Value>(err.trim()).is_err());
    }

    #[test]
    fn help_is_colored_only_on_a_terminal_stdout() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.stderr_tty = true;
        let (_, out, _) = t.run_with(&ctx, &["--help"]);
        assert!(!out.contains('\x1b'), "stdout isn't a terminal");
        ctx.stdout_tty = true;
        let (_, out, _) = t.run_with(&ctx, &["--help"]);
        assert!(out.contains('\x1b'));
        ctx.env.set("NO_COLOR", "1");
        let (_, out, _) = t.run_with(&ctx, &[]);
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn quiet_and_verbose_come_from_the_front_door() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_QUIET", "1");
        ctx.env.set("PROPEL_VERBOSE", "2");
        let (code, _, err) = t.run_with(&ctx, &["ls"]);
        assert_eq!(code, 0);
        assert_eq!(err, "");
        // Empty and 0 are off.
        for off in ["", "0"] {
            for v in ["PROPEL_QUIET", "PROPEL_VERBOSE", "PROPEL_JSON"] {
                ctx.env.set(v, off);
            }
            assert!(t.run_with(&ctx, &["ls"]).2.contains("No boxes are running"));
        }
    }
}
