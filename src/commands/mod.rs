//! The commands, and what they share: [`Out`] (where output goes, and in which mode) and
//! [`find_box`] (a box by name or id, refusing an instance Propel Box didn't start).
//!
//! **Output contract.** stdout is what was asked for: a console command's answer (with `--expect`
//! the line that matched), `logs`, `ls`, a `-- <COMMAND>`'s own output, or one JSON object under
//! `--json`. stderr is for people: the header, progress, warnings, errors and log tails. A command
//! that fails under `--json` prints one object too, the error, on stderr (`lib.rs`), with what it
//! had done by then in its `details`; `run` and `--doctor` print their report instead, the error in
//! it.

pub mod cache;
pub mod cp;
pub mod doctor;
pub mod manage;
pub mod run;
pub mod snapshot;

use crate::api::Instance;
use crate::client::Client;
use crate::ctx::Ctx;
use crate::error::{Error, Result, code, exit};
use crate::ui::{self, Mode, Ui};
use serde_json::{Value, json};

/// Where output goes, and how.
pub struct Out<'c> {
    pub ctx: &'c Ctx,
    pub json: bool,
    pub quiet: bool,
    pub verbose: u8,
}

impl<'c> Out<'c> {
    pub fn mode(&self) -> Mode {
        if self.json {
            Mode::Json
        } else if self.quiet {
            Mode::Quiet
        } else {
            Mode::Human
        }
    }

    /// The human view, on stderr.
    pub fn ui(&self) -> Ui {
        Ui::new(
            self.ctx.stderr.clone(),
            self.ctx.style(),
            self.mode(),
            self.ctx.stderr_tty,
        )
    }

    /// [`Out::ui`] of `run` and `start`, which take a while: with `--json` too it says how far they
    /// are.
    pub fn progress(&self) -> Ui {
        let mode = if self.quiet { Mode::Quiet } else { Mode::Human };
        Ui::new(
            self.ctx.stderr.clone(),
            self.ctx.style(),
            mode,
            self.ctx.stderr_tty,
        )
    }

    /// A line on stdout.
    pub fn line(&self, text: &str) {
        ui::write(&self.ctx.stdout, &format!("{text}\n"));
    }

    /// One JSON object on stdout.
    pub fn json_out(&self, v: &Value) {
        self.line(&v.to_string());
    }

    /// Text on stderr, as is.
    pub fn err(&self, text: &str) {
        ui::write(&self.ctx.stderr, text);
    }

    /// Asks before something that can't be made again goes. `yes`: `-y` answered already. An error
    /// without a terminal, and when the answer is no: then nothing was done.
    pub fn confirm(&self, question: &str, yes: bool) -> Result<()> {
        if yes {
            return Ok(());
        }
        let ctx = self.ctx;
        let mut said = None;
        if ctx.stdin_tty && !self.json {
            self.err(&format!("\n  {question} (y/N): "));
            // Apart, as a read doesn't end with Ctrl-C.
            let (tx, rx) = std::sync::mpsc::channel();
            let answer = ctx.answer;
            std::thread::spawn(move || tx.send(answer()));
            said = loop {
                ctx.check_stopped()?;
                match rx.recv_timeout(ctx.poll) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    r => break r.ok().flatten(),
                }
            };
        }
        match said.map(|a| a.trim().to_ascii_lowercase()).as_deref() {
            Some("y" | "yes") => Ok(()),
            Some(_) => Err(Error::declined("Nothing was changed")),
            None => {
                Err(Error::invalid(format!("Can't ask here: {question}"))
                    .with_hint("Run it again with --yes"))
            }
        }
    }

    /// Finds the runtime, showing the engine's progress (a VM starting) under a spinner.
    pub fn connect(&self, ui: &mut Ui) -> Result<Client<'c>> {
        ui.spin_late("Connecting to Propel", |say| Client::open(self.ctx, say))
    }
}

/// What a command that does one thing to several (`stop --all`, `prune`) couldn't do. One that
/// fails doesn't keep the others from their turn.
#[derive(Default)]
pub struct Failures {
    /// `{id, name, error}` each, as `details.failed` shows them.
    list: Vec<Value>,
    /// A line for each, but for those that a stop signal kept.
    said: Vec<String>,
    first: Option<Error>,
}

impl Failures {
    /// `what` couldn't be done to `id` (`Couldn't stop lab`).
    pub fn add(&mut self, what: &str, id: &str, name: Option<&str>, e: Error) {
        self.list
            .push(json!({ "id": id, "name": name, "error": e.to_json()["error"] }));
        let stopped = e.code == code::CANCELLED;
        if !stopped {
            self.said.push(format!("{what}: {}", e.message));
        }
        // A stop is why the command ended, whatever failed before it.
        if self.first.is_none() || stopped {
            self.first = Some(e);
        }
    }

    /// Why it is no use to try the others: a stop signal, no runtime, or a store that stays busy.
    pub fn fatal(&self) -> Option<&Error> {
        self.first
            .as_ref()
            .filter(|e| e.code == code::CANCELLED || e.runtime_down() || e.store_busy())
    }

    /// All of them as one error, with the first one's code: `2 of 4 <what>`, where `done` worked.
    /// `more`: what the command did, for `details`.
    pub fn into_error(self, ui: &mut Ui, done: usize, what: &str, more: Value) -> Option<Error> {
        let mut e = self.first?;
        let (n, of) = (self.list.len(), self.list.len() + done);
        match &self.said[..] {
            [only] if of == 1 => e.message.clone_from(only),
            said => {
                said.iter().for_each(|s| ui.warning(s));
                if e.code != code::CANCELLED {
                    e.message = format!("{n} of {of} {what}");
                }
            }
        }
        Some(e.add_details(more).add_details(json!({ "failed": self.list })))
    }
}

/// A server that didn't come up from its snapshot in time is no `--expect` that failed.
pub fn not_up(mut e: Error) -> Error {
    if e.code == code::TIMEOUT {
        e.code = code::RESTORE_FAILED.to_owned();
        e.message = format!("The server didn't come up in time: {}", e.message);
    }
    e
}

/// Ctrl-C is how following a log ends, so it is no failure. (SIGTERM still is.)
pub fn followed(r: Result<u8>) -> Result<u8> {
    match r {
        Err(e) if e.code == code::CANCELLED && e.exit_code() == exit::SIGINT => Ok(exit::PASS),
        r => r,
    }
}

/// The `owner` of the servers Propel Box starts.
pub const OWNER: &str = "box";

/// The `owner` of a `propel dev` session's server.
const DEV_OWNER: &str = "dev";

/// Whether an instance is one Propel Box started: its owner says so, whatever snapshot it is on (a
/// checkpoint puts it on one of another name). One without an owner (an older runtime's, or from
/// before that was sent) is told by its snapshot's name.
pub fn is_box(i: &Instance) -> bool {
    match &i.owner {
        Some(o) => o == OWNER,
        None => i.snapshot_name.as_deref().is_some_and(crate::recipe::is_box_name),
    }
}

/// Whether an instance is the server of a `propel dev` session: its owner says so. One without an
/// owner is told by the name that a session gives it: `dev-` and 12 hex digits, then `-next` for one
/// that takes another's place (`ServerHost` in propelmc/propel-dev).
fn is_dev_server(i: &Instance) -> bool {
    if let Some(o) = &i.owner {
        return o == DEV_OWNER;
    }
    i.name
        .as_deref()
        .and_then(|n| n.strip_prefix("dev-"))
        .map(|id| id.strip_suffix("-next").unwrap_or(id))
        .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The box named `target` (a name or id).
pub fn find_box(client: &Client<'_>, target: &str) -> Result<Instance> {
    let i = client.instance(target).map_err(|e| {
        if e.code == code::NOT_FOUND {
            Error::not_found(format!("No box is called {target:?}")).with_hint("'propel box ls' lists them")
        } else {
            e
        }
    })?;
    if !is_box(&i) {
        let hint = if is_dev_server(&i) {
            "It is the server of a 'propel dev' session, which looks after it; \
             'propel dev exec' in its project runs a console command on it"
        } else {
            "Propel Box only touches the servers it started ('propel box ls')"
        };
        return Err(Error::invalid(format!("{target:?} isn't a Propel Box server")).with_hint(hint));
    }
    Ok(i)
}

/// An instance as `--json` shows it.
pub fn instance_json(i: &Instance) -> Value {
    json!({
        "id": i.id,
        "name": i.name,
        "state": i.state,
        "address": i.address(),
        // Guest port → address here (a JSON object's keys are strings).
        "ports": i.extra_ports(),
        "snapshot": i.snapshot,
        "snapshot_name": i.snapshot_name,
        "created_at": i.created_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestEnv;

    #[test]
    fn finds_only_boxes() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        t.engine.add_snapshot("snp_1", "box-paper-1");
        t.engine.add_snapshot("snp_2", "mine");
        t.engine.add_instance("i-1", "b1", "snp_1");
        t.engine.add_instance("i-2", "other", "snp_2");
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        assert_eq!(find_box(&c, "b1").unwrap().id, "i-1");
        let e = find_box(&c, "other").unwrap_err();
        assert!(e.message.contains("isn't a Propel Box server"));
        assert!(e.hint.unwrap().contains("propel box ls"));
        t.engine.add_instance("i-3", "dev-0123456789ab", "snp_2");
        let e = find_box(&c, "dev-0123456789ab").unwrap_err();
        assert!(e.hint.unwrap().contains("'propel dev exec'"));
        let named = |name: &str, owner: Option<&str>| {
            is_dev_server(&Instance {
                name: Some(name.into()),
                owner: owner.map(Into::into),
                ..c.instance("other").unwrap()
            })
        };
        assert!(named("dev-0123456789ab-next", None));
        assert!(!named("dev-0123456789ab", Some("ci")));
        assert!(named("my-plugin", Some("dev")));
        for name in ["dev-db", "dev-0123456789abc", "dev-0123456789ag", "0123456789ab"] {
            assert!(!named(name, None), "{name}");
        }
        let theirs = Instance {
            owner: Some("ci".into()),
            ..c.instance("b1").unwrap()
        };
        assert!(!is_box(&theirs), "on a box snapshot, but someone else's");
        let e = find_box(&c, "nope").unwrap_err();
        assert_eq!(e.code, "not_found");
        assert!(e.hint.unwrap().contains("propel box ls"));
        assert_eq!(
            instance_json(&c.instance("b1").unwrap())["address"],
            "127.0.0.1:30001"
        );
        assert_eq!(
            instance_json(&c.instance("b1").unwrap())["ports"],
            serde_json::json!({})
        );
        t.engine.open_port("i-1", 8110, "127.0.0.1:25601");
        assert_eq!(
            instance_json(&c.instance("b1").unwrap())["ports"],
            serde_json::json!({"8110": "127.0.0.1:25601"})
        );
    }

    #[test]
    fn modes() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let o = |json, quiet| {
            Out {
                ctx: &ctx,
                json,
                quiet,
                verbose: 0,
            }
            .mode()
        };
        assert_eq!(o(true, true), Mode::Json);
        assert_eq!(o(false, true), Mode::Quiet);
        assert_eq!(o(false, false), Mode::Human);
    }
}
