//! The look of every line Propel Box prints, the same as `propel`'s `ui.rs` (taken
//! from `propel-dev`'s `Ansi.kt`/`TerminalUI.kt`/`BlockState.kt`) so the front door and its
//! modules read as one CLI:
//!
//! - Colors only on a terminal with `NO_COLOR` unset or empty ([`Style`]); the SGR palette is
//!   propel-dev's (cyan brand, green success, red error, yellow warning, bright white labels,
//!   dim details).
//! - A 2-space margin and a 2-space gap after each glyph: `  ✓  message`.
//! - [`Ui::header`] prints a blank line and `  ✈  Propel Box vX.Y.Z`; each block of lines is
//!   preceded by one blank line ([`Ui::end_block`] starts a new block); [`Ui::end_view`] prints
//!   the one trailing blank line before the shell prompt.
//! - [`Spinner`]: braille frames every 80 ms in cyan with the message dim, on a terminal only.
//!   Elsewhere its message is a plain line, without cursor control, and of its details only those
//!   that a log needs too ([`Spinner::line`], such as what it waits for): a log says what is done and
//!   how long it took. With `-v` it has all of them, each once.
//!   [`Ui::spin_only`] prints nothing there, when a line after it says as much.
//! - `--quiet` drops the header, spinners and info lines and keeps warnings and errors;
//!   `--json` prints nothing here (the command prints its one JSON object), except in `run` and
//!   `start`, which take a while ([`crate::commands::Out::progress`]).
//! - [`Ui::cancelled`] is propel-dev's `  ⚠  Cancelled`.
//!
//! Propel Box draws on stderr: its stdout is for scripts (matched `--expect` lines, one JSON
//! object, or the command's own output). Output goes to a [`Sink`] (stderr in production, a
//! buffer in tests).

use crate::error::Error;
use clap::builder::styling::{AnsiColor, Color, Style as ClapStyle, Styles};
use std::io::Write;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Where output goes: shared, so a spinner thread can draw on it.
pub type Sink = Arc<Mutex<dyn Write + Send>>;

/// The brand glyph, shared with propel-dev's header.
pub const BRAND: &str = "✈";
pub const OK: &str = "✓";
pub const FAIL: &str = "✗";
pub const WARN: &str = "⚠";
pub const ARROW: &str = "➜";
pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub const SPINNER_INTERVAL: Duration = Duration::from_millis(80);

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const BRIGHT_WHITE: &str = "\x1b[97m";
const CLEAR_LINE: &str = "\r\x1b[2K";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// Writes `text` to `sink` (a poisoned lock still writes: output matters more than the panic).
pub fn write(sink: &Sink, text: &str) {
    let mut w = sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = w.write_all(text.as_bytes());
    let _ = w.flush();
}

/// Colors, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn paint(self, code: &str, text: &str) -> String {
        if self.color {
            format!("{code}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }
    pub fn bold(self, t: &str) -> String {
        self.paint(BOLD, t)
    }
    pub fn dim(self, t: &str) -> String {
        self.paint(DIM, t)
    }
    pub fn red(self, t: &str) -> String {
        self.paint(RED, t)
    }
    pub fn green(self, t: &str) -> String {
        self.paint(GREEN, t)
    }
    pub fn yellow(self, t: &str) -> String {
        self.paint(YELLOW, t)
    }
    pub fn cyan(self, t: &str) -> String {
        self.paint(CYAN, t)
    }
    pub fn bright_white(self, t: &str) -> String {
        self.paint(BRIGHT_WHITE, t)
    }
    /// Headers and section titles: `bold(cyan(t))`, as propel-dev nests them.
    pub fn title(self, t: &str) -> String {
        self.bold(&self.cyan(t))
    }
    /// Labels and subtitles: `bold(brightWhite(t))`.
    pub fn label(self, t: &str) -> String {
        self.bold(&self.bright_white(t))
    }

    pub fn header(self, version: &str) -> String {
        format!(
            "  {}  {} {}",
            self.cyan(BRAND),
            self.title("Propel Box"),
            self.dim(&format!("v{version}"))
        )
    }
    pub fn success(self, msg: &str, took: Option<Duration>) -> String {
        match took {
            Some(d) => format!("  {}  {msg} {}", self.green(OK), self.dim(&duration(d))),
            None => format!("  {}  {msg}", self.green(OK)),
        }
    }
    pub fn error(self, msg: &str) -> String {
        format!("  {}  {msg}", self.red(FAIL))
    }
    pub fn warning(self, msg: &str) -> String {
        format!("  {}  {msg}", self.yellow(WARN))
    }
    pub fn info(self, label: &str, value: &str) -> String {
        format!("  {}  {}  {value}", self.dim(ARROW), self.label(label))
    }
    pub fn status(self, msg: &str) -> String {
        format!("  {}", self.dim(msg))
    }
    pub fn cancelled(self) -> String {
        format!("  {}  {}", self.yellow(WARN), self.dim("Cancelled"))
    }
}

/// `d` as propel-dev's `formatDurationMs` writes it: `350ms`, `2.1s`, `184.0s`.
pub fn duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Human,
    Quiet,
    Json,
}

/// The human view (on stderr): header, blocks of lines, trailing blank line.
pub struct Ui {
    sink: Sink,
    pub style: Style,
    pub mode: Mode,
    /// Its sink (stderr) is a terminal: spinners animate.
    tty: bool,
    /// `-v`: off a terminal, spinners print their details too.
    pub verbose: bool,
    need_sep: bool,
    view_closed: bool,
}

impl Ui {
    pub fn new(sink: Sink, style: Style, mode: Mode, tty: bool) -> Ui {
        Ui {
            sink,
            style,
            mode,
            tty,
            verbose: false,
            need_sep: true,
            view_closed: false,
        }
    }

    pub fn human(&self) -> bool {
        self.mode == Mode::Human
    }

    fn raw(&mut self, line: &str) {
        write(&self.sink, &format!("{line}\n"));
    }

    fn sep(&mut self) {
        if self.need_sep {
            self.need_sep = false;
            self.raw("");
        }
    }

    /// A line of the current block (human mode).
    fn emit(&mut self, line: String) {
        if self.human() {
            self.sep();
            self.raw(&line);
        }
    }

    /// A line kept under `--quiet` (warnings, errors).
    fn emit_loud(&mut self, line: String) {
        if self.mode != Mode::Json {
            self.sep();
            self.raw(&line);
        }
    }

    pub fn header(&mut self, version: &str) {
        if self.human() {
            let h = self.style.header(version);
            self.raw("");
            self.raw(&h);
            self.need_sep = true;
            self.view_closed = false;
        }
    }

    pub fn success(&mut self, msg: &str, took: Option<Duration>) {
        let l = self.style.success(msg, took);
        self.emit(l);
    }

    pub fn error(&mut self, msg: &str) {
        let l = self.style.error(msg);
        self.emit_loud(l);
    }

    pub fn warning(&mut self, msg: &str) {
        let l = self.style.warning(msg);
        self.emit_loud(l);
    }

    /// propel-dev's `  ⚠  Cancelled` (kept under `--quiet`).
    pub fn cancelled(&mut self) {
        let l = self.style.cancelled();
        self.emit_loud(l);
    }

    pub fn info(&mut self, label: &str, value: &str) {
        let l = self.style.info(label, value);
        self.emit(l);
    }

    pub fn status(&mut self, msg: &str) {
        let l = self.style.status(msg);
        self.emit(l);
    }

    /// A dim line kept under `--quiet` (the detail under a warning or an error).
    pub fn detail(&mut self, msg: &str) {
        let l = self.style.status(msg);
        self.emit_loud(l);
    }

    /// Ends the block: the next line is preceded by a blank line.
    pub fn end_block(&mut self) {
        self.need_sep = true;
    }

    /// The trailing blank line, once per view.
    pub fn end_view(&mut self) {
        if self.human() && !self.view_closed {
            self.view_closed = true;
            self.raw("");
        }
    }

    /// [`Ui::spin`] for work whose result says what `message` does: nothing off a terminal.
    pub fn spin_only(&mut self, message: &str) -> Spinner {
        if self.tty {
            self.spin(message)
        } else {
            Spinner::silent()
        }
    }

    /// A spinner with `message` until [`Spinner::finish`]: animated on a terminal, a plain
    /// status line elsewhere, nothing under `--quiet` or `--json`.
    pub fn spin(&mut self, message: &str) -> Spinner {
        match self.mode {
            Mode::Human if self.tty => {
                self.sep();
                Spinner::live(self.sink.clone(), self.style, message)
            }
            Mode::Human => {
                self.status(message);
                Spinner::plain(self.sink.clone(), self.style, self.verbose)
            }
            Mode::Json | Mode::Quiet => Spinner::silent(),
        }
    }
}

/// How long a wait may go unmentioned.
const LATE: Duration = Duration::from_secs(1);

impl Ui {
    /// [`Ui::spin`] around `work`, which passes on what to add, but only once it takes longer than
    /// [`LATE`]: what is over at once needs no word.
    pub fn spin_late<T>(&mut self, message: &str, work: impl FnOnce(&mut dyn FnMut(&str)) -> T) -> T {
        let (say, said) = mpsc::channel::<String>();
        std::thread::scope(|s| {
            s.spawn(move || {
                let begun = std::time::Instant::now();
                let mut held = Vec::new();
                loop {
                    match said.recv_timeout(LATE.saturating_sub(begun.elapsed())) {
                        Ok(l) => held.push(l),
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                let sp = self.spin(message);
                held.into_iter().chain(said).for_each(|l| sp.line(&l));
                sp.finish();
            });
            let r = work(&mut |l| {
                let _ = say.send(l.to_owned());
            });
            drop(say);
            r
        })
    }
}

/// Prints `e` on stderr: the JSON body with `--json`, else `✗ message` with its detail and
/// hint dim beneath (propel-dev's `fail`).
pub fn print_error(sink: &Sink, style: Style, json: bool, e: &Error) {
    if json {
        write(sink, &format!("{}\n", e.to_json()));
        return;
    }
    let mut text = format!("\n{}\n", style.error(&e.message));
    for d in &e.detail {
        text.push_str(&format!("{}\n", style.status(d)));
    }
    if let Some(h) = &e.hint {
        text.push_str(&format!("{}\n", style.status(h)));
    }
    text.push('\n');
    write(sink, &text);
}

enum SpinKind {
    Silent,
    /// Lines; whether its details are some too; those printed, so a repeat is dropped.
    Plain(Sink, Style, bool, Mutex<std::collections::HashSet<String>>),
    Live {
        stop: mpsc::Sender<()>,
        thread: JoinHandle<()>,
        sub: Arc<Mutex<Option<String>>>,
    },
}

pub struct Spinner {
    kind: SpinKind,
}

/// The longest substatus drawn on the spinner's line (it must not wrap).
const SUBSTATUS_MAX: usize = 60;

impl Spinner {
    pub fn silent() -> Spinner {
        Spinner {
            kind: SpinKind::Silent,
        }
    }

    fn plain(sink: Sink, style: Style, verbose: bool) -> Spinner {
        Spinner {
            kind: SpinKind::Plain(sink, style, verbose, Mutex::default()),
        }
    }

    /// An animated spinner drawing on `sink` every [`SPINNER_INTERVAL`].
    pub fn live(sink: Sink, style: Style, message: &str) -> Spinner {
        let (stop, rx) = mpsc::channel::<()>();
        let sub: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let shared = sub.clone();
        let message = message.to_owned();
        let thread = std::thread::spawn(move || {
            write(&sink, HIDE_CURSOR);
            let mut frame = 0;
            loop {
                let detail = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .map(|s| format!("  {}", style.dim(&s)))
                    .unwrap_or_default();
                let line = format!(
                    "{CLEAR_LINE}  {}  {}{detail}",
                    style.cyan(SPINNER_FRAMES[frame]),
                    style.dim(&message)
                );
                write(&sink, &line);
                frame = (frame + 1) % SPINNER_FRAMES.len();
                match rx.recv_timeout(SPINNER_INTERVAL) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
            write(&sink, &format!("{CLEAR_LINE}{SHOW_CURSOR}"));
        });
        Spinner {
            kind: SpinKind::Live { stop, thread, sub },
        }
    }

    /// Whether it redraws one line (a terminal), rather than printing one after the other.
    pub fn animated(&self) -> bool {
        matches!(self.kind, SpinKind::Live { .. })
    }

    /// Detail after the message (the engine's latest progress line); off a terminal only with `-v`.
    pub fn substatus(&self, text: &str) {
        if !matches!(self.kind, SpinKind::Plain(_, _, false, _)) {
            self.line(text);
        }
    }

    /// [`Spinner::substatus`] that a log needs too: off a terminal, a line unless this spinner
    /// already printed it.
    pub fn line(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match &self.kind {
            SpinKind::Silent => {}
            SpinKind::Plain(sink, style, _, printed) => {
                let mut printed = printed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if printed.insert(text.to_owned()) {
                    write(sink, &format!("{}\n", style.status(text)));
                }
            }
            SpinKind::Live { sub, .. } => {
                let short: String = if text.chars().count() > SUBSTATUS_MAX {
                    text.chars()
                        .take(SUBSTATUS_MAX - 1)
                        .chain(std::iter::once('…'))
                        .collect()
                } else {
                    text.to_owned()
                };
                *sub.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(short);
            }
        }
    }

    /// Stops and erases the spinner.
    pub fn finish(self) {
        if let SpinKind::Live { stop, thread, .. } = self.kind {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }
}

/// clap's help colors, as propel-dev's `MordantHelpFormatter`: usage and section titles bold
/// cyan, option and subcommand names bright white, value placeholders cyan.
pub fn clap_styles() -> Styles {
    let title = ClapStyle::new()
        .bold()
        .fg_color(Some(Color::Ansi(AnsiColor::Cyan)));
    Styles::styled()
        .header(title)
        .usage(title)
        .literal(ClapStyle::new().fg_color(Some(Color::Ansi(AnsiColor::BrightWhite))))
        .placeholder(ClapStyle::new().fg_color(Some(Color::Ansi(AnsiColor::Cyan))))
        .error(
            ClapStyle::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Red))),
        )
        .valid(ClapStyle::new().fg_color(Some(Color::Ansi(AnsiColor::Green))))
        .invalid(ClapStyle::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf() -> (Arc<Mutex<Vec<u8>>>, Sink) {
        let b = Arc::new(Mutex::new(Vec::new()));
        let s: Sink = b.clone();
        (b, s)
    }

    fn text(b: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(b.lock().unwrap().clone()).unwrap()
    }

    const C: Style = Style { color: true };
    const P: Style = Style { color: false };

    #[test]
    fn a_short_wait_is_not_mentioned() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, P, Mode::Human, false);
        assert_eq!(
            ui.spin_late("Connecting", |say| {
                say("starting the VM");
                std::thread::sleep(Duration::from_millis(50));
                7
            }),
            7
        );
        assert_eq!(text(&b), "");
        ui.spin_late("Connecting", |say| {
            say("starting the VM");
            std::thread::sleep(LATE + Duration::from_millis(300));
            say("the VM is up");
        });
        ui.status("next");
        assert_eq!(
            text(&b),
            "\n  Connecting\n  starting the VM\n  the VM is up\n  next\n"
        );
    }

    #[test]
    fn palette_is_propel_devs() {
        assert_eq!(C.cyan("x"), "\x1b[36mx\x1b[0m");
        assert_eq!(C.green("x"), "\x1b[32mx\x1b[0m");
        assert_eq!(C.red("x"), "\x1b[31mx\x1b[0m");
        assert_eq!(C.yellow("x"), "\x1b[33mx\x1b[0m");
        assert_eq!(C.bright_white("x"), "\x1b[97mx\x1b[0m");
        assert_eq!(C.dim("x"), "\x1b[2mx\x1b[0m");
        assert_eq!(C.title("x"), "\x1b[1m\x1b[36mx\x1b[0m\x1b[0m");
        assert_eq!(C.label("x"), "\x1b[1m\x1b[97mx\x1b[0m\x1b[0m");
        assert_eq!(P.title("x"), "x");
    }

    #[test]
    fn line_primitives() {
        assert_eq!(P.header("0.1.0"), "  ✈  Propel Box v0.1.0");
        assert_eq!(
            C.header("0.1.0"),
            "  \x1b[36m✈\x1b[0m  \x1b[1m\x1b[36mPropel Box\x1b[0m\x1b[0m \x1b[2mv0.1.0\x1b[0m"
        );
        assert_eq!(P.success("Done", None), "  ✓  Done");
        assert_eq!(
            P.success("Done", Some(Duration::from_millis(1500))),
            "  ✓  Done 1.5s"
        );
        assert_eq!(P.error("Bad"), "  ✗  Bad");
        assert_eq!(P.warning("Hm"), "  ⚠  Hm");
        assert_eq!(P.info("dev", "Live"), "  ➜  dev  Live");
        assert_eq!(P.status("later"), "  later");
        assert_eq!(P.cancelled(), "  ⚠  Cancelled");
        assert_eq!(C.cancelled(), "  \x1b[33m⚠\x1b[0m  \x1b[2mCancelled\x1b[0m");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(Duration::from_millis(350)), "350ms");
        assert_eq!(duration(Duration::from_millis(2100)), "2.1s");
        assert_eq!(duration(Duration::from_secs(184)), "184.0s");
    }

    #[test]
    fn views_have_blocks_and_one_trailing_blank() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, P, Mode::Human, false);
        assert!(ui.human());
        ui.header("0.1.0");
        ui.success("one", None);
        ui.info("k", "v");
        ui.end_block();
        ui.status("hint");
        ui.end_block();
        ui.warning("careful");
        ui.detail("why");
        ui.error("broke");
        ui.cancelled();
        ui.end_view();
        ui.end_view();
        assert_eq!(
            text(&b),
            "\n  ✈  Propel Box v0.1.0\n\n  ✓  one\n  ➜  k  v\n\n  hint\n\n  ⚠  careful\n  why\n  ✗  broke\n  ⚠  Cancelled\n\n"
        );
    }

    #[test]
    fn quiet_keeps_warnings_and_errors() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, P, Mode::Quiet, false);
        ui.header("0.1.0");
        ui.success("one", None);
        ui.info("k", "v");
        ui.status("s");
        ui.warning("w");
        ui.error("e");
        ui.spin("working").finish();
        ui.end_view();
        assert_eq!(text(&b), "\n  ⚠  w\n  ✗  e\n");
    }

    #[test]
    fn json_prints_nothing() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, P, Mode::Json, true);
        ui.header("0.1.0");
        ui.warning("w");
        ui.error("e");
        let sp = ui.spin("x");
        sp.substatus("y");
        sp.finish();
        ui.end_view();
        assert_eq!(text(&b), "");
    }

    #[test]
    fn off_a_terminal_a_spinners_details_are_for_v() {
        for (verbose, want) in [
            (false, "\n  Installing\n  waiting\n"),
            (true, "\n  Installing\n  step one\n  waiting\n  step two\n"),
        ] {
            let (b, s) = buf();
            let mut ui = Ui::new(s, P, Mode::Human, false);
            ui.verbose = verbose;
            let sp = ui.spin("Installing");
            sp.substatus("step one");
            sp.line("waiting");
            sp.substatus("step two");
            sp.line("waiting");
            sp.finish();
            assert_eq!(text(&b), want);
        }
    }

    #[test]
    fn plain_spinner_degrades_to_lines() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, P, Mode::Human, false);
        ui.verbose = true;
        let sp = ui.spin("Installing");
        sp.substatus("step one");
        sp.substatus("  ");
        sp.substatus("step one ");
        sp.substatus("step two");
        sp.substatus("step one");
        sp.finish();
        let t = text(&b);
        assert_eq!(
            t, "\n  Installing\n  step one\n  step two\n",
            "a line it already printed is dropped"
        );
        assert!(!ui.spin("x").animated() && !Spinner::silent().animated());
        assert!(!t.contains('\r'));
    }

    #[test]
    fn live_spinner_animates_and_clears() {
        let (b, s) = buf();
        let mut ui = Ui::new(s, C, Mode::Human, true);
        let sp = ui.spin("Downloading");
        assert!(sp.animated());
        sp.substatus(&"x".repeat(100));
        std::thread::sleep(Duration::from_millis(250));
        sp.finish();
        let t = text(&b);
        assert!(
            t.starts_with("\n\x1b[?25l\r\x1b[2K  \x1b[36m⠋\x1b[0m  \x1b[2mDownloading\x1b[0m"),
            "{t:?}"
        );
        assert!(t.contains("⠙"), "{t:?}");
        assert!(t.contains(&format!("{}…", "x".repeat(59))));
        assert!(t.ends_with("\r\x1b[2K\x1b[?25h"));
    }

    #[test]
    fn errors_print_with_detail_and_hint() {
        let (b, s) = buf();
        let e = Error::invalid("nope")
            .with_detail("because")
            .with_hint("run this");
        print_error(&s, P, false, &e);
        assert_eq!(text(&b), "\n  ✗  nope\n  because\n  run this\n\n");
        let (b, s) = buf();
        print_error(&s, P, true, &e);
        let v: serde_json::Value = serde_json::from_str(text(&b).trim()).unwrap();
        assert_eq!(v["error"]["code"], "invalid_argument");
    }

    #[test]
    fn help_styles() {
        let s = clap_styles();
        assert_eq!(s.get_header().render().to_string(), "\x1b[1m\x1b[36m");
        assert_eq!(s.get_literal().render().to_string(), "\x1b[97m");
        assert_eq!(s.get_placeholder().render().to_string(), "\x1b[36m");
    }
}
