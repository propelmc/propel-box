//! The commands, and what they share: [`Out`] (where output goes, and in which mode) and
//! [`find_box`] (a box by name or id, refusing an instance Propel Box didn't start).
//!
//! **Output contract.** stdout is for scripts: the matched `--expect` lines, one JSON object
//! under `--json`, a `-- <COMMAND>`'s own output, or what a command is asked for (`logs`, `ls`).
//! stderr is for people: the header, progress, warnings, errors and log tails. Errors under
//! `--json` are the JSON error body on stderr (`lib.rs`).

pub mod cache;
pub mod cp;
pub mod doctor;
pub mod manage;
pub mod run;

use crate::api::Instance;
use crate::client::Client;
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::ui::{self, Mode, Ui};
use serde_json::Value;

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

    /// Finds the runtime, showing the engine's progress (a VM starting) under a spinner.
    pub fn connect(&self, ui: &mut Ui) -> Result<Client<'c>> {
        let sp = ui.spin("Connecting to Propel");
        let c = Client::open(self.ctx, &mut |l| sp.substatus(l));
        sp.finish();
        c
    }
}

/// The `owner` of the servers Propel Box starts.
pub const OWNER: &str = "box";

/// Whether an instance is one Propel Box started: its owner says so, whatever snapshot it is on (a
/// checkpoint puts it on one of another name). One without an owner (an older runtime's, or from
/// before that was sent) is told by its snapshot's name.
pub fn is_box(i: &Instance) -> bool {
    match &i.owner {
        Some(o) => o == OWNER,
        None => i.snapshot_name.as_deref().is_some_and(crate::recipe::is_box_name),
    }
}

/// Whether an instance has the name that a `propel dev` session gives its server: `dev-` and 12 hex
/// digits, then `-next` for one that takes another's place (`ServerHost` in propelmc/propel-dev).
/// It has no owner.
fn is_dev_server(i: &Instance) -> bool {
    let id = i.name.as_deref().and_then(|n| n.strip_prefix("dev-"));
    i.owner.is_none()
        && id
            .map(|id| id.strip_suffix("-next").unwrap_or(id))
            .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The box named `target` (a name or id).
pub fn find_box(client: &Client<'_>, target: &str) -> Result<Instance> {
    let i = client.instance(target).map_err(|e| {
        if e.code == crate::error::code::NOT_FOUND {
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
    serde_json::json!({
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
