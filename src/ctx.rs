//! What Propel Box takes from the machine, injected so tests run in-process against a fake
//! engine: the environment ([`Env`]), the output sinks and whether they are terminals, the
//! platform, a process [`Runner`] for the engine's machine CLI (`connect --json`), the signal
//! flag (`signals.rs`), how a `-- <COMMAND>`'s stdio is wired, and how long waits last (the
//! signal poll, a busy store).
//!
//! The environment the front door hands a module (`HANDOFF_VARS` in `propelmc/propel`'s
//! `dispatch.rs`) is read from [`Env`]: `PROPEL_BIN`, `PROPEL_ENGINE`, `PROPEL_HOME`,
//! `PROPEL_HOST`, `PROPEL_JSON`, `PROPEL_QUIET` and `PROPEL_VERBOSE`. Propel Box also reads
//! `PROPEL_API_TOKEN` (with `PROPEL_HOST`: a runtime reached directly, as in CI), `PATH`, and
//! `NO_COLOR`.

use crate::client::{CalmWait, StoreWait};
use crate::ui::{Sink, Style};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The process environment, as a map (tests build their own). On Windows names are
/// case-insensitive (`Path` is `PATH`), as the system treats them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Env(BTreeMap<String, String>);

/// A variable's name as [`Env`] keys it.
fn key(k: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        k.to_ascii_uppercase().into()
    } else {
        k.into()
    }
}

impl Env {
    /// This process's environment (variables that aren't UTF-8 are skipped).
    pub fn from_process() -> Env {
        Env::from_pairs(
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        )
    }

    pub fn from_pairs<K: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (K, V)>) -> Env {
        Env(pairs
            .into_iter()
            .map(|(k, v)| (key(&k.into()).into_owned(), v.into()))
            .collect())
    }

    pub fn str(&self, k: &str) -> Option<&str> {
        self.0.get(key(k).as_ref()).map(String::as_str)
    }

    /// The value, unless it is empty.
    pub fn non_empty(&self, key: &str) -> Option<&str> {
        self.str(key).filter(|v| !v.is_empty())
    }

    /// A flag the front door sets as `"1"`: set, non-empty and not `"0"`.
    pub fn flag(&self, key: &str) -> bool {
        self.non_empty(key).is_some_and(|v| v != "0")
    }

    /// The names set that start with `prefix`.
    pub fn names(&self, prefix: &str) -> impl Iterator<Item = &str> {
        self.0
            .keys()
            .map(String::as_str)
            .filter(move |k| k.starts_with(prefix))
    }

    pub fn set(&mut self, k: &str, value: &str) {
        self.0.insert(key(k).into_owned(), value.to_owned());
    }

    pub fn remove(&mut self, k: &str) {
        self.0.remove(key(k).as_ref());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl Os {
    pub fn current() -> Os {
        match std::env::consts::OS {
            "linux" => Os::Linux,
            "macos" => Os::MacOs,
            "windows" => Os::Windows,
            _ => Os::Other,
        }
    }
}

/// A program to run, with variables set (`Some`) or removed (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, Option<String>)>,
    /// Killed after this long.
    pub timeout: Option<Duration>,
}

impl Cmd {
    pub fn new(program: impl Into<PathBuf>) -> Cmd {
        Cmd {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            timeout: None,
        }
    }

    pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> Cmd {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: &str, value: Option<&str>) -> Cmd {
        self.env.push((key.to_owned(), value.map(str::to_owned)));
        self
    }

    pub fn timeout(mut self, t: Duration) -> Cmd {
        self.timeout = Some(t);
        self
    }
}

/// What a finished program left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs a program to completion: stdout collected, each stderr line passed to `progress` as it
/// comes (and collected).
pub trait Runner: Send + Sync {
    fn run(&self, cmd: &Cmd, progress: &mut dyn FnMut(&str)) -> std::io::Result<Output>;
}

/// The real [`Runner`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessRunner;

impl Runner for ProcessRunner {
    fn run(&self, cmd: &Cmd, progress: &mut dyn FnMut(&str)) -> std::io::Result<Output> {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &cmd.env {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        let mut child = c.spawn()?;
        let mut out = child.stdout.take().expect("piped");
        let err = child.stderr.take().expect("piped");
        let (otx, orx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out.read_to_end(&mut b);
            let _ = otx.send(b);
        });
        let (tx, rx) = mpsc::channel::<String>();
        let stderr = std::thread::spawn(move || {
            for line in BufReader::new(err).split(b'\n') {
                let Ok(line) = line else { break };
                if tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() {
                    break;
                }
            }
        });
        let deadline = cmd.timeout.map(|t| Instant::now() + t);
        let mut collected = Vec::new();
        let mut timed_out = false;
        let status = loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(line) => {
                    progress(line.trim_end_matches('\r'));
                    collected.extend_from_slice(line.as_bytes());
                    collected.push(b'\n');
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
            }
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                let _ = child.kill();
                break child.wait()?;
            }
        };
        // A killed program's children may hold its pipes open: don't wait for them.
        let grace = if timed_out {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(u64::from(u32::MAX))
        };
        if !timed_out {
            let _ = stderr.join();
        }
        for line in rx.try_iter() {
            progress(line.trim_end_matches('\r'));
            collected.extend_from_slice(line.as_bytes());
            collected.push(b'\n');
        }
        Ok(Output {
            code: status.code(),
            stdout: orx.recv_timeout(grace).unwrap_or_default(),
            stderr: collected,
            timed_out,
        })
    }
}

/// The machine, as `run` sees it.
#[derive(Clone)]
pub struct Ctx {
    pub env: Env,
    /// Where a project is looked for: empty, the current folder.
    pub dir: PathBuf,
    /// Where scripts read: matched `--expect` lines, `--json` objects, logs.
    pub stdout: Sink,
    /// Where people read: progress, headers, errors.
    pub stderr: Sink,
    pub stdin_tty: bool,
    /// Waits for a line on stdin: the answer to a question. `None`: there is none.
    pub answer: fn() -> Option<String>,
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    pub os: Os,
    pub runner: Arc<dyn Runner>,
    /// The signal that asked us to stop (0: none), set by `signals.rs`'s handler; with
    /// [`crate::signals::AGAIN`] once a second one came.
    pub signal: &'static AtomicI32,
    /// A `-- <COMMAND>` inherits this process's stdio; otherwise (tests) its output is copied
    /// into [`Ctx::stdout`] and [`Ctx::stderr`].
    pub inherit_stdio: bool,
    /// How often a blocking wait (an HTTP read, a child) looks at [`Ctx::signal`].
    pub poll: Duration,
    /// How long requests wait for the runtime's busy store ([`StoreWait::REAL`]; tests: less).
    pub store_wait: StoreWait,
    /// How long cleanup waits for an answer ([`CalmWait::REAL`]; tests: less).
    pub calm_wait: CalmWait,
    /// Where scratch files go (a packed world).
    pub temp: PathBuf,
    pub version: String,
}

impl Ctx {
    /// The real machine: this process's environment and stdio.
    pub fn real(signal: &'static AtomicI32) -> Ctx {
        use std::io::IsTerminal;
        let stdout: Sink = Arc::new(std::sync::Mutex::new(std::io::stdout()));
        let stderr: Sink = Arc::new(std::sync::Mutex::new(std::io::stderr()));
        Ctx {
            env: Env::from_process(),
            dir: PathBuf::new(),
            stdout,
            stderr,
            stdin_tty: std::io::stdin().is_terminal(),
            answer: || {
                let mut line = String::new();
                let read = std::io::stdin().read_line(&mut line);
                read.is_ok_and(|n| n > 0).then_some(line)
            },
            stdout_tty: std::io::stdout().is_terminal(),
            stderr_tty: std::io::stderr().is_terminal(),
            os: Os::current(),
            runner: Arc::new(ProcessRunner),
            signal,
            inherit_stdio: true,
            poll: Duration::from_millis(200),
            store_wait: StoreWait::REAL,
            calm_wait: CalmWait::REAL,
            temp: std::env::temp_dir(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    /// The signal that asked us to stop, if one did.
    pub fn stopped(&self) -> Option<i32> {
        match crate::signals::number(self.signal.load(std::sync::atomic::Ordering::SeqCst)) {
            0 => None,
            s => Some(s),
        }
    }

    /// `cancelled` once a stop signal came.
    pub fn check_stopped(&self) -> crate::error::Result<()> {
        self.stopped()
            .map_or(Ok(()), |sig| Err(crate::error::Error::cancelled(sig)))
    }

    /// Sleeps `d` in steps of [`Ctx::poll`]; a stop signal cuts it short (`cancelled`).
    pub fn pause(&self, d: Duration) -> crate::error::Result<()> {
        let until = Instant::now().checked_add(d);
        loop {
            self.check_stopped()?;
            let left = until.map_or(self.poll, |u| u.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(self.poll));
        }
    }

    /// Colors for stderr: a terminal, and `NO_COLOR` unset or empty.
    pub fn style(&self) -> Style {
        Style {
            color: self.stderr_tty && self.env.non_empty("NO_COLOR").is_none(),
        }
    }

    /// Colors for stdout (log lines).
    pub fn stdout_color(&self) -> bool {
        self.stdout_tty && self.env.non_empty("NO_COLOR").is_none()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pause_ends_on_time_or_on_a_signal() {
        let t = crate::testkit::TestEnv::new();
        let ctx = t.ctx();
        let t0 = std::time::Instant::now();
        ctx.pause(std::time::Duration::from_millis(30)).unwrap();
        assert!(t0.elapsed() >= std::time::Duration::from_millis(30));
        ctx.signal.store(15, std::sync::atomic::Ordering::SeqCst);
        let e = ctx.pause(std::time::Duration::MAX).unwrap_err();
        assert_eq!(e.exit_code(), 143);
    }

    #[test]
    fn names_are_case_insensitive_on_windows_only() {
        let mut e = super::Env::from_pairs([("Path", "/bin")]);
        assert_eq!(e.str("PATH").is_some(), cfg!(windows));
        assert_eq!(e.str("Path"), Some("/bin"));
        e.set("propel_json", "1");
        assert_eq!(e.flag("PROPEL_JSON"), cfg!(windows));
        e.remove("PROPEL_JSON");
        assert_eq!(e.str("propel_json").is_some(), !cfg!(windows));
    }

    use super::*;

    #[test]
    fn env_reads_flags() {
        let mut e = Env::from_pairs([("A", "1"), ("B", "0"), ("C", "")]);
        assert!(e.flag("A"));
        assert!(!e.flag("B"));
        assert!(!e.flag("C"));
        assert_eq!(e.non_empty("C"), None);
        assert_eq!(e.str("C"), Some(""));
        e.set("C", "x");
        assert_eq!(e.non_empty("C"), Some("x"));
        e.remove("C");
        assert_eq!(e.str("C"), None);
        e.set("AB", "");
        assert_eq!(e.names("A").collect::<Vec<_>>(), ["A", "AB"]);
        assert!(Env::from_process().str("PATH").is_some());
        assert_ne!(Os::current(), Os::Other);
    }

    #[cfg(unix)]
    #[test]
    fn runs_programs_with_progress() {
        let r = ProcessRunner;
        let cmd = Cmd::new("/bin/sh")
            .args(["-c", "echo out; echo one >&2; echo two >&2; echo \"$X\"; exit 3"])
            .env("X", Some("set"))
            .env("HOME", None);
        let mut lines = Vec::new();
        let o = r.run(&cmd, &mut |l| lines.push(l.to_owned())).unwrap();
        assert_eq!(o.code, Some(3));
        assert!(!o.success());
        assert_eq!(String::from_utf8(o.stdout).unwrap(), "out\nset\n");
        assert_eq!(lines, ["one", "two"]);
        assert_eq!(String::from_utf8(o.stderr).unwrap(), "one\ntwo\n");
        assert!(!o.timed_out);
    }

    #[cfg(unix)]
    #[test]
    fn kills_a_program_past_its_timeout() {
        let cmd = Cmd::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .timeout(Duration::from_millis(100));
        let t0 = Instant::now();
        let o = ProcessRunner.run(&cmd, &mut |_| {}).unwrap();
        assert!(o.timed_out);
        assert!(t0.elapsed() < Duration::from_secs(4));
        assert!(
            ProcessRunner
                .run(&Cmd::new("/nonexistent/x"), &mut |_| {})
                .is_err()
        );
    }

    #[test]
    fn real_ctx_and_styles() {
        static SIG: AtomicI32 = AtomicI32::new(0);
        let mut c = Ctx::real(&SIG);
        assert_eq!(c.stopped(), None);
        SIG.store(15, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(c.stopped(), Some(15));
        SIG.store(15 | crate::signals::AGAIN, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(c.stopped(), Some(15), "the number alone");
        c.stderr_tty = true;
        c.stdout_tty = true;
        c.env.remove("NO_COLOR");
        assert!(c.style().color);
        assert!(c.stdout_color());
        c.env.set("NO_COLOR", "1");
        assert!(!c.style().color);
        assert!(!c.stdout_color());
    }
}
