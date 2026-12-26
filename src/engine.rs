//! Finding the Propel runtime (the engine) and talking about it in `propel` terms.
//!
//! **Where it answers** ([`locate`]), in order:
//! 1. `PROPEL_HOST` with `PROPEL_API_TOKEN` (CI, a runtime on another machine), or a
//!    `PROPEL_HOST` that is a Unix socket (`unix:PATH`, no token needed): used directly, as
//!    `propel-dev` does.
//! 2. Otherwise the engine's machine CLI is asked: `<engine> connect --json` (`docs/api-v1.md`
//!    "Machine CLI"), which starts a sleeping runtime (on Windows with its WSL distro) and reports
//!    `{api, running, endpoint, token_file, engine, backend, features}`. The engine program is
//!    `PROPEL_ENGINE` (the front door sets it), else `propel-engine` in an absolute `PATH`
//!    entry (`.exe` on Windows). `PROPEL_HOST` passes through to it.
//!
//! `connect` never prints the token, only the file that holds it: the client reads it for each
//! connection, and runs `connect` again after a refused connection or a `401` (a runtime set up
//! again may have a new token). `propel box --doctor` asks `connect --no-start --json`, which never
//! wakes a sleeping runtime.
//!
//! **Users never see the engine** ([`translate`], [`remedy`]): its messages are put in `propel`
//! terms (`propel-engine setup` → `propel update`, `propel-engine vm config` → `propel config`,
//! other mentions → "the Propel runtime"), and the hint under an error comes from its code alone:
//! `propel doctor` when the runtime doesn't answer, `propel update` when it doesn't match, another try
//! when a download failed. With no
//! room (`capacity exhausted: …` reads `Not enough room: …`) it says what makes some, by what is
//! short ([`make_room`]). A busy store's message (it names the
//! store's path and the engine command holding it) is replaced whole. Never `propel-engine`,
//! `propel setup` or `propel vm`.

use crate::ctx::{Cmd, Ctx, Os};
use crate::error::{Error, Result, code};
use crate::http::Endpoint;
use crate::logscan;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The engine API version Propel Box speaks.
pub const API: u32 = 1;

/// `connect --json`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Connect {
    pub api: u32,
    pub running: bool,
    pub endpoint: String,
    #[serde(default)]
    pub token_file: Option<String>,
    #[serde(default)]
    pub engine: Option<EngineVersion>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EngineVersion {
    pub version: String,
    pub build_id: String,
}

/// The token for an `http://` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    None,
    /// Read for each connection (never logged).
    File(PathBuf),
    /// `PROPEL_API_TOKEN` (never logged).
    Value(String),
}

impl Token {
    /// The token itself, read now.
    pub fn read(&self) -> Result<Option<String>> {
        let raw = match self {
            Token::None => return Ok(None),
            Token::Value(v) => v.clone(),
            Token::File(p) => std::fs::read_to_string(p).map_err(|e| {
                Error::unreachable(format!(
                    "Propel's API token can't be read from {}: {}",
                    p.display(),
                    e.kind()
                ))
                .with_hint(DOCTOR)
            })?,
        };
        let t = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if t.is_empty() {
            return Ok(None);
        }
        if t.chars().any(|c| c.is_control()) {
            return Err(Error::unreachable(
                "Propel's API token contains a line break or control character; check its token file or PROPEL_API_TOKEN",
            )
            .with_hint(DOCTOR));
        }
        Ok(Some(t.to_owned()))
    }

    /// The file a `-- <COMMAND>` gets as `PROPEL_API_TOKEN_FILE`.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Token::File(p) => Some(p),
            _ => None,
        }
    }
}

/// Where the runtime answers, and what it can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub endpoint: Endpoint,
    pub token: Token,
    /// `None` when the environment named it directly (`connect` wasn't asked).
    pub connect: Option<Connect>,
    /// Never asked again after a refused connection or a `401`: it came from `PROPEL_HOST` (+
    /// `PROPEL_API_TOKEN`), or it is a `--doctor` look, which must not wake the runtime.
    pub direct: bool,
}

pub const DOCTOR: &str = "Run 'propel doctor' to see what is wrong";
pub const UPDATE: &str = "Run 'propel update'";
const STOP_OTHERS: &str = "'propel box ls' shows what is running. Stop some of it";

/// `PROPEL_HOST` as the engine reads it (the front door's `--host`).
fn host(ctx: &Ctx) -> Option<&str> {
    ctx.env.non_empty("PROPEL_HOST")
}

/// `PROPEL_HOST` (+ `PROPEL_API_TOKEN`), when it names the runtime without asking it.
pub fn direct(ctx: &Ctx) -> Result<Option<Located>> {
    let Some(h) = host(ctx) else { return Ok(None) };
    let endpoint = Endpoint::parse(h).ok_or_else(|| {
        Error::invalid(format!("The host {h:?} is not unix:PATH or http://HOST:PORT"))
            .with_hint("It comes from --host, or else from PROPEL_HOST")
    })?;
    let token = ctx.env.non_empty("PROPEL_API_TOKEN");
    if !endpoint.is_unix() && token.is_none() {
        return Ok(None);
    }
    Ok(Some(Located {
        endpoint,
        token: token.map_or(Token::None, |t| Token::Value(t.to_owned())),
        connect: None,
        direct: true,
    }))
}

/// The engine program: `PROPEL_ENGINE`, else `propel-engine` on `PATH`.
pub fn program(ctx: &Ctx) -> Option<PathBuf> {
    if let Some(p) = ctx.env.non_empty("PROPEL_ENGINE") {
        return Some(PathBuf::from(p));
    }
    let name = if ctx.os == Os::Windows {
        "propel-engine.exe"
    } else {
        "propel-engine"
    };
    let path = ctx.env.non_empty("PATH")?;
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// No engine to ask: for the runtime here, or for the token of the one at `http://…`.
fn missing(ctx: &Ctx) -> Error {
    if let Some(h) = host(ctx) {
        return Error::new(code::UNAUTHORIZED, format!("The runtime at {h} needs a token"))
            .with_hint("Set PROPEL_API_TOKEN to it");
    }
    Error::unreachable("The Propel runtime isn't installed")
        .with_hint("Install it with 'propel install box'")
        .with_details(serde_json::json!({ "engine": null }))
}

/// A runtime that speaks API `v`, not ours.
pub fn api_mismatch(v: impl std::fmt::Display) -> Error {
    Error::new(
        code::VERSION_MISMATCH,
        format!("The Propel runtime speaks API {v}, and Propel Box API {API}"),
    )
    .with_hint(UPDATE)
}

/// Runs `<engine> connect --json [--no-start]`.
pub fn connect(ctx: &Ctx, no_start: bool, progress: &mut dyn FnMut(&str)) -> Result<Connect> {
    let engine = program(ctx).ok_or_else(|| missing(ctx))?;
    let mut args = vec!["connect", "--json"];
    if no_start {
        args.push("--no-start");
    }
    let mut cmd = Cmd::new(&engine).args(args).env("PROPEL_HOST", host(ctx));
    if no_start {
        // `propel doctor` gives a module's checks 10 s in all (see `commands::doctor`).
        cmd = cmd.timeout(Duration::from_secs(7));
    }
    let out = ctx.runner.run(&cmd, &mut |line| {
        if !line.trim_start().starts_with("{\"error\"") {
            progress(&translate(line));
        }
    });
    let out = out.map_err(|e| {
        Error::unreachable(format!("The Propel runtime can't be run: {e}"))
            .with_hint(DOCTOR)
            .with_details(serde_json::json!({ "engine": engine.display().to_string() }))
    })?;
    if out.timed_out {
        return Err(
            Error::unreachable("The Propel runtime didn't say where it is in time").with_hint(DOCTOR),
        );
    }
    if !out.success() {
        let e = relayed_cli_error(&out.stderr, out.code);
        // An engine without `connect` refuses it as an unknown subcommand.
        if e.code == code::INVALID_ARGUMENT {
            return Err(Error::new(
                code::VERSION_MISMATCH,
                "This Propel runtime is too old for Propel Box",
            )
            .with_hint(UPDATE));
        }
        return Err(e);
    }
    let c: Connect = serde_json::from_slice(&out.stdout).map_err(|e| {
        Error::unreachable(format!("The Propel runtime's answer isn't understood: {e}")).with_hint(UPDATE)
    })?;
    if c.api != API {
        return Err(api_mismatch(c.api));
    }
    Ok(c)
}

/// The engine CLI's error body on stderr (`{"error": {...}}`), else a generic failure.
fn relayed_cli_error(stderr: &[u8], status: Option<i32>) -> Error {
    let text = String::from_utf8_lossy(stderr);
    let body = text
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<crate::api::ErrorBody>(l.trim()).ok());
    match body {
        Some(b) => from_engine(b.error),
        None => Error::unreachable(match status {
            Some(c) => format!("The Propel runtime didn't answer (exit {c})"),
            None => "The Propel runtime didn't answer".to_owned(),
        })
        .with_hint(DOCTOR),
    }
}

/// Where the runtime answers: [`direct`], else [`connect`].
pub fn locate(ctx: &Ctx, progress: &mut dyn FnMut(&str)) -> Result<Located> {
    if let Some(d) = direct(ctx)? {
        return Ok(d);
    }
    let c = connect(ctx, false, progress)?;
    if !c.running {
        return Err(Error::unreachable("The Propel runtime isn't running").with_hint(DOCTOR));
    }
    located(ctx, c)
}

/// Where a running runtime's `connect` answer says it is, and the token it needs: its
/// `token_file`, else `PROPEL_API_TOKEN` (`connect` names no file when that supplies it).
pub fn located(ctx: &Ctx, c: Connect) -> Result<Located> {
    let endpoint = Endpoint::parse(&c.endpoint).ok_or_else(|| {
        Error::unreachable(format!(
            "The Propel runtime answers at {:?}, which Propel Box can't reach",
            c.endpoint
        ))
        .with_hint(UPDATE)
    })?;
    let token = match (&endpoint, &c.token_file, ctx.env.non_empty("PROPEL_API_TOKEN")) {
        (Endpoint::Unix(_), ..) => Token::None,
        (_, Some(f), _) => Token::File(PathBuf::from(f)),
        (_, None, Some(t)) => Token::Value(t.to_owned()),
        (_, None, None) => Token::None,
    };
    Ok(Located {
        endpoint,
        token,
        connect: Some(c),
        direct: false,
    })
}

/// An engine error object as an [`Error`]: its code (and so its exit code), its message in
/// `propel` terms, and the hint its code calls for.
pub fn from_engine(o: crate::api::ErrorObject) -> Error {
    let mut e = Error::new(
        if o.code.is_empty() {
            code::INTERNAL
        } else {
            &o.code
        },
        translate(&o.message),
    );
    if e.code == code::CAPACITY_EXHAUSTED
        && let Some(why) = e.message.strip_prefix("capacity exhausted: ")
    {
        e.message = format!("Not enough room: {why}");
    }
    e.retryable = o.retryable;
    if !o.details.is_null() {
        e.details = Box::new(translate_value(o.details));
    }
    if e.store_busy() {
        // The engine names its store's path and its own commands as the holder.
        e.message = STORE_BUSY.to_owned();
    }
    e
}

/// The lines of a log in an error's `details`.
fn lines(details: &serde_json::Value, key: &str) -> Vec<String> {
    let all = details[key].as_array().into_iter().flatten();
    all.filter_map(|l| Some(l.as_str()?.to_owned())).collect()
}

/// What the server logged before the error with these `details`. Where they don't say which lines are the
/// server's, or it logged nothing, all that there is.
pub fn server_log(details: &serde_json::Value) -> Vec<String> {
    let servers = lines(details, "server_log");
    if servers.is_empty() {
        lines(details, "log_tail")
    } else {
        servers
    }
}

/// At most this many lines of a [`log_under`] an error.
const LINES: usize = 15;

/// The log to show under the error with these `details`: with `verbose` all of it, with the VM's lines. Else
/// what a user may understand, the server's last words without the code that they came from, and the VM's only
/// where the server said nothing.
pub fn log_under(details: &serde_json::Value, verbose: bool) -> Vec<String> {
    let mut log = logscan::without_expected(&lines(details, "server_log").join("\n"));
    log.retain(|l| !logscan::is_code(l));
    if verbose || log.is_empty() {
        return lines(details, "log_tail");
    }
    log.split_off(log.len().saturating_sub(LINES))
}

/// A busy store's message ([`Error::store_busy`]).
const STORE_BUSY: &str = "The Propel runtime's snapshot store is busy (another build or cleanup)";

/// A busy store's refusal that came without a body (a `HEAD`'s `409`), as a body would say it.
pub fn store_busy() -> Error {
    Error::new(code::IN_USE, STORE_BUSY).with_details(serde_json::json!({"kind": "store"}))
}

/// The hint an error's code calls for, on `os`.
pub fn remedy(e: Error, os: Os) -> Error {
    if e.hint.is_some() {
        return e;
    }
    let hint = match e.code.as_str() {
        "daemon_unreachable" | "unauthorized" | "env_unsupported" | "infra_kvm_entry_failed" => {
            DOCTOR.to_owned()
        }
        "version_mismatch" | "not_implemented" | "unsupported_snapshot" => UPDATE.to_owned(),
        "capacity_exhausted" => make_room(&e.details, os),
        // Not for a file that isn't there (404).
        "download_failed" if e.retryable => "Try again. Is the network up?".to_owned(),
        "in_use" if e.store_busy() => "Try again in a moment".to_owned(),
        "in_use" => "Propel is busy with it; try again once it is done".to_owned(),
        _ => return e,
    };
    e.with_hint(hint)
}

/// What a refusal's `resource` begins with when the disk is short, not RAM (the engine's
/// `docs/api-v1.md`, `capacity_exhausted`).
const DISK: &str = "space for a memory dump in ";

/// What makes room on `os` for what a `capacity_exhausted` with `details` is short of: servers (`unit` is
/// `slots` or `instances`), disk space, or else memory. On a Mac only a runtime before 0.4 runs out of memory:
/// that and its disk are those of a VM that nothing sizes any more, and later ones have none.
fn make_room(details: &serde_json::Value, os: Os) -> String {
    let is = |k: &str| details.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    if matches!(is("unit"), "slots" | "instances") {
        return STOP_OTHERS.to_owned();
    }
    let prune = "'propel box prune --all' removes every box snapshot not in use";
    if let Some(dir) = is("resource").strip_prefix(DISK) {
        return if os == Os::MacOs && dir.starts_with("/var/lib/propel") {
            format!(
                "Free disk space in Propel's VM ({prune}), or run 'propel update', which does without that VM"
            )
        } else {
            format!("Free disk space on this machine ({prune})")
        };
    }
    match os {
        Os::MacOs => format!("{STOP_OTHERS}, or run 'propel update': memory is then the whole Mac's"),
        Os::Windows => format!("{STOP_OTHERS}, or give WSL more memory in %UserProfile%\\.wslconfig"),
        _ => format!("{STOP_OTHERS}, or free memory on this machine"),
    }
}

/// Engine commands, as a user says them instead, longest first.
const COMMANDS: &[(&str, &str)] = &[
    ("propel-engine vm config", "propel config"),
    ("propel-engine vm upgrade", "propel update runtime"),
    ("propel-engine vm destroy", "propel uninstall --all"),
    ("propel-engine vm ", "propel doctor"),
    ("propel-engine setup", "propel update runtime"),
    ("propel-engine uninstall", "propel uninstall --all"),
    ("propel-engine doctor", "propel doctor"),
    ("propel-engine version", "propel version"),
    ("propel-engine kill", "propel box stop"),
    ("propel-engine snapshots prune", "propel box prune"),
    ("propel-engine snapshots rm", "propel box prune"),
    ("propel-engine ls", "propel box ls"),
    ("propel-engine logs", "propel box logs"),
    ("propel vm config", "propel config"),
    ("propel vm", "propel doctor"),
    ("propel setup", "propel update runtime"),
];

/// The engine's other subcommands: `propel-engine <one of these> …` is a command line nobody
/// should run, said as `propel doctor` (as the front door does).
const SUBCOMMANDS: &[&str] = &[
    "build",
    "connect",
    "debug",
    "exec",
    "hibernate",
    "init",
    "metadata",
    "network",
    "ping",
    "reset",
    "serve",
    "snap",
    "snapshots",
    "spawn",
    "vm",
    "volumes",
    "wake",
];

/// `text` with the engine's own commands in `propel` terms and any other mention of the engine's
/// program as "Propel runtime".
pub fn translate(text: &str) -> String {
    let mut out = text.to_owned();
    for (from, to) in COMMANDS {
        let mut search = 0;
        while let Some(i) = out[search..].find(from).map(|i| i + search) {
            // The whole command: up to a closing quote, backtick or the end of a clause.
            let end = out[i..]
                .find(['`', '\'', '"', ')', ';', ','])
                .map_or(out.len(), |e| i + e);
            let start = if out[..i].ends_with("sudo ") { i - 5 } else { i };
            out.replace_range(start..end, to);
            search = start + to.len();
        }
    }
    let mut search = 0;
    while let Some(i) = out[search..].find("propel-engine ").map(|i| i + search) {
        let rest = &out[i + "propel-engine ".len()..];
        let sub = rest
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .next()
            .unwrap_or("");
        if !SUBCOMMANDS.contains(&sub) {
            search = i + 1;
            continue;
        }
        let end = out[i..]
            .find(['`', '\'', '"', ')', ';', ','])
            .map_or(out.len(), |e| i + e);
        let start = if out[..i].ends_with("sudo ") { i - 5 } else { i };
        out.replace_range(start..end, "propel doctor");
        search = start + "propel doctor".len();
    }
    out.replace("propel-engine", "Propel runtime")
}

fn translate_value(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::String(s) => Value::String(translate(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(translate_value).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, translate_value(v))).collect()),
        v => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{TestEnv, connect_json};

    #[test]
    fn translates_engine_commands() {
        assert_eq!(
            translate("run `sudo propel-engine setup --ci` first"),
            "run `propel update runtime` first"
        );
        assert_eq!(
            translate("restart it: `propel-engine serve --max-instances 4`, or wait"),
            "restart it: `propel doctor`, or wait"
        );
        assert_eq!(
            translate("sudo propel-engine snapshots ls; propel-engine thing"),
            "propel doctor; Propel runtime thing"
        );
        assert_eq!(
            translate("set it with propel-engine vm config --memory 8"),
            "set it with propel config"
        );
        assert_eq!(translate("(propel-engine kill --all)"), "(propel box stop)");
        assert_eq!(translate("propel vm start, then"), "propel doctor, then");
        assert_eq!(
            translate("propel-engine isn't running"),
            "Propel runtime isn't running"
        );
        assert_eq!(translate("plain"), "plain");
        assert_eq!(
            translate("`propel-engine ls` and `propel-engine logs x`"),
            "`propel box ls` and `propel box logs`"
        );
    }

    #[test]
    fn engine_errors_come_out_in_propel_terms() {
        let o = crate::api::ErrorObject {
            code: "boot_failed".into(),
            message: "boot failed; see propel-engine logs x".into(),
            retryable: false,
            details: serde_json::json!({"log_tail": ["fc: b", "[ERROR] a", 3], "remedy": "propel-engine setup"}),
        };
        let e = from_engine(o);
        assert_eq!(e.code, "boot_failed");
        assert_eq!(e.message, "boot failed; see propel box logs");
        // It doesn't say which lines are the server's.
        assert_eq!(log_under(&e.details, false), ["fc: b", "[ERROR] a"]);
        assert_eq!(server_log(&e.details), ["fc: b", "[ERROR] a"]);
        assert_eq!(e.details["remedy"], "propel update runtime");
        let blank = from_engine(crate::api::ErrorObject::default());
        assert_eq!(blank.code, "internal");
        let busy = remedy(
            from_engine(crate::api::ErrorObject {
                code: "in_use".into(),
                message: "store \"/var/lib/propel\" is in use by a running `propel-engine build`".into(),
                retryable: false,
                details: serde_json::json!({"kind": "store", "id": "/var/lib/propel"}),
            }),
            Os::Linux,
        );
        assert_eq!(busy.message, STORE_BUSY);
        assert_eq!(busy.hint.as_deref(), Some("Try again in a moment"));
        let bodiless = remedy(store_busy(), Os::Linux);
        assert!(bodiless.store_busy());
        assert_eq!((bodiless.message, bodiless.hint), (busy.message, busy.hint));
    }

    #[test]
    fn remedies_by_code() {
        let h = |code: &str, os| remedy(Error::new(code, "x"), os).hint;
        assert_eq!(h("daemon_unreachable", Os::Linux).as_deref(), Some(DOCTOR));
        assert_eq!(h("version_mismatch", Os::Linux).as_deref(), Some(UPDATE));
        let full = from_engine(crate::api::ErrorObject {
            code: "capacity_exhausted".into(),
            message: "capacity exhausted: memory needs 4 MiB, 2 MiB available".into(),
            ..Default::default()
        });
        assert_eq!(
            full.message,
            "Not enough room: memory needs 4 MiB, 2 MiB available"
        );
        assert!(h("in_use", Os::Linux).unwrap().contains("busy"));
        assert_eq!(
            h("download_failed", Os::Linux).as_deref(),
            Some("Try again. Is the network up?")
        );
        let mut gone = Error::new("download_failed", "404");
        gone.retryable = false;
        assert_eq!(remedy(gone, Os::Linux).hint, None);
        assert_eq!(h("boot_failed", Os::Linux), None);
        assert_eq!(
            remedy(Error::new("daemon_unreachable", "x").with_hint("mine"), Os::Linux)
                .hint
                .as_deref(),
            Some("mine")
        );
    }

    #[test]
    fn what_makes_room_depends_on_what_is_short() {
        let short = |unit: &str, resource: &str, os| {
            let details = serde_json::json!({"unit": unit, "resource": resource, "need": 2, "available": 1});
            let e = Error::new("capacity_exhausted", "x").with_details(details);
            remedy(e, os).hint.unwrap()
        };
        let disk = "space for a memory dump in /var/lib/propel/staging";
        for os in [Os::Linux, Os::MacOs, Os::Windows] {
            for servers in ["slots", "instances"] {
                assert_eq!(short(servers, "network slots", os), STOP_OTHERS);
            }
            let hint = short("MiB", disk, os);
            let vm = os == Os::MacOs;
            assert!(
                hint.starts_with("Free disk space") && hint.contains("prune --all"),
                "{hint}"
            );
            assert_eq!(
                (hint.contains("in Propel's VM"), hint.contains("propel update")),
                (vm, vm),
                "{hint}"
            );
            let own = short(
                "MiB",
                "space for a memory dump in /Volumes/x/propel/snapshots",
                os,
            );
            assert!(own.starts_with("Free disk space on this machine"), "{own}");
            // RAM is short, and the disk only as well.
            let both = format!("build RAM (nor can the memory be staged on disk: {disk})");
            for (unit, resource) in [
                ("pages", "memory"),
                ("MiB", "build RAM"),
                ("MiB", &both),
                ("", ""),
            ] {
                let hint = short(unit, resource, os);
                assert!(hint.starts_with(STOP_OTHERS), "{hint}");
                let more = match os {
                    Os::Linux => ", or free memory on this machine",
                    Os::Windows => ", or give WSL more memory in %UserProfile%\\.wslconfig",
                    _ => ", or run 'propel update': memory is then the whole Mac's",
                };
                assert_eq!(&hint[STOP_OTHERS.len()..], more);
            }
        }
        // One that says nothing about it.
        let bare = remedy(Error::new("capacity_exhausted", "x"), Os::MacOs);
        assert!(bare.hint.unwrap().starts_with(STOP_OTHERS));
    }

    #[test]
    fn tokens_are_read_and_checked() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("api-token");
        std::fs::write(&f, "\u{feff}abc\n").unwrap();
        assert_eq!(Token::File(f.clone()).read().unwrap().as_deref(), Some("abc"));
        assert_eq!(Token::File(f.clone()).file(), Some(f.as_path()));
        std::fs::write(&f, "a\u{7}b").unwrap();
        assert!(Token::File(f.clone()).read().is_err());
        let gone = Token::File(d.path().join("missing")).read().unwrap_err();
        assert_eq!(gone.code, "daemon_unreachable");
        assert!(!gone.message.contains("abc"));
        assert_eq!(Token::Value("  ".into()).read().unwrap(), None);
        assert_eq!(Token::None.read().unwrap(), None);
        assert_eq!(Token::Value("t".into()).file(), None);
    }

    #[test]
    fn the_environment_can_name_the_runtime() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_HOST", "unix:/run/propel/propel.sock");
        let l = direct(&ctx).unwrap().unwrap();
        assert!(l.direct && l.endpoint.is_unix() && l.token == Token::None);
        ctx.env.set("PROPEL_HOST", "http://127.0.0.1:7171");
        assert_eq!(direct(&ctx).unwrap(), None, "a TCP host needs a token");
        ctx.env.set("PROPEL_API_TOKEN", "secret");
        let l = direct(&ctx).unwrap().unwrap();
        assert_eq!(l.token, Token::Value("secret".into()));
        assert_eq!(locate(&ctx, &mut |_| {}).unwrap(), l);
        ctx.env.set("PROPEL_HOST", "ftp://x");
        assert_eq!(direct(&ctx).unwrap_err().code, "invalid_argument");
    }

    #[test]
    fn finds_the_engine_program() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.remove("PROPEL_ENGINE");
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join(if ctx.os == Os::Windows {
            "propel-engine.exe"
        } else {
            "propel-engine"
        });
        std::fs::write(&bin, "").unwrap();
        let path = std::env::join_paths([Path::new("relative"), d.path()]).unwrap();
        ctx.env.set("PATH", path.to_str().unwrap());
        assert_eq!(program(&ctx), Some(bin));
        ctx.env.set("PATH", "relative");
        assert_eq!(program(&ctx), None);
        let e = connect(&ctx, false, &mut |_| {}).unwrap_err();
        assert_eq!(e.code, "daemon_unreachable");
        assert!(e.hint.unwrap().contains("propel install box"));
        // One elsewhere needs no program here, but its token.
        ctx.env.set("PROPEL_HOST", "http://ci:7171");
        let e = connect(&ctx, false, &mut |_| {}).unwrap_err();
        assert_eq!((e.code.as_str(), e.exit_code()), ("unauthorized", 13));
        assert!(e.hint.unwrap().contains("PROPEL_API_TOKEN"));
        ctx.env.remove("PROPEL_HOST");
        ctx.env.set("PROPEL_ENGINE", "/opt/e");
        assert_eq!(program(&ctx), Some(PathBuf::from("/opt/e")));
    }

    #[test]
    fn connect_reports_and_relays() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        t.engine_cli(
            0,
            &connect_json("http://127.0.0.1:1", Some("/tok"), true),
            "starting the VM\n",
        );
        let mut lines = Vec::new();
        let l = locate(&ctx, &mut |l| lines.push(l.to_owned())).unwrap();
        assert_eq!(lines, ["starting the VM"]);
        assert_eq!(l.token, Token::File("/tok".into()));
        assert!(!l.direct);
        let calls = t.runner.calls();
        assert_eq!(calls[0].args, ["connect", "--json"]);

        // Unix socket: no token even if one is named.
        t.engine_cli(0, &connect_json("unix:/s", Some("/tok"), true), "");
        assert_eq!(locate(&ctx, &mut |_| {}).unwrap().token, Token::None);
        // No token file: PROPEL_API_TOKEN, else none.
        t.engine_cli(0, &connect_json("http://h:1", None, true), "");
        assert_eq!(locate(&ctx, &mut |_| {}).unwrap().token, Token::None);
        let mut c2 = t.ctx();
        c2.env.set("PROPEL_API_TOKEN", "v");
        assert_eq!(locate(&c2, &mut |_| {}).unwrap().token, Token::Value("v".into()));

        // Not running, a bad endpoint, another API, garbage, an error body, a silent failure.
        t.engine_cli(0, &connect_json("http://h:1", None, false), "");
        assert!(
            locate(&ctx, &mut |_| {})
                .unwrap_err()
                .message
                .contains("isn't running")
        );
        t.engine_cli(0, &connect_json("tcp://h", None, true), "");
        assert_eq!(locate(&ctx, &mut |_| {}).unwrap_err().code, "daemon_unreachable");
        t.engine_cli(
            0,
            &connect_json("http://h:1", None, true).replace("\"api\":1", "\"api\":2"),
            "",
        );
        assert_eq!(locate(&ctx, &mut |_| {}).unwrap_err().code, "version_mismatch");
        t.engine_cli(0, "not json", "");
        assert_eq!(
            locate(&ctx, &mut |_| {}).unwrap_err().hint.as_deref(),
            Some(UPDATE)
        );
        t.engine_cli(
            3,
            "",
            "progress\n{\"error\":{\"code\":\"daemon_unreachable\",\"message\":\"nothing set up (`propel-engine setup` first)\",\"retryable\":true}}\n",
        );
        let e = locate(&ctx, &mut |_| {}).unwrap_err();
        assert_eq!(e.message, "nothing set up (`propel update runtime` first)");
        assert_eq!(e.exit_code(), 13);
        // An engine older than `connect`: clap's usage error.
        t.engine_cli(
            2,
            "",
            "{\"error\":{\"code\":\"invalid_argument\",\"message\":\"unrecognized subcommand 'connect'\"}}\n",
        );
        let e = locate(&ctx, &mut |_| {}).unwrap_err();
        assert_eq!((e.code.as_str(), e.exit_code()), ("version_mismatch", 13));
        assert_eq!(e.hint.as_deref(), Some(UPDATE));
        t.engine_cli(1, "", "boom\n");
        assert!(locate(&ctx, &mut |_| {}).unwrap_err().message.contains("exit 1"));
        assert!(relayed_cli_error(b"", None).message.ends_with("didn't answer"));
        t.engine_cli_timeout();
        assert!(
            connect(&ctx, true, &mut |_| {})
                .unwrap_err()
                .message
                .contains("in time")
        );
        assert_eq!(
            t.runner.calls().last().unwrap().args,
            ["connect", "--json", "--no-start"]
        );
        t.engine_cli_fails();
        assert!(
            connect(&ctx, false, &mut |_| {})
                .unwrap_err()
                .message
                .contains("can't be run")
        );
    }
}
