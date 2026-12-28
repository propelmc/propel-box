//! `propel box run` (also `propel run`) and `propel box start`: build (or find) the snapshot,
//! restore a server from it, check its plugins, then run the `--exec` steps and the
//! `-- <COMMAND>`, or follow its log; and always clean up.
//!
//! **The steps:** recipe ([`crate::recipe`]) → find the runtime → upload host inputs
//! ([`crate::inputs`]) → build or find the snapshot (`POST /v1/snapshots`, streamed; its
//! phases' messages under the spinner, keepalives never) → restore (`POST /v1/instances`, named
//! before it is sent, so a cancelled spawn can still be removed) → scan the log for plugin
//! failures ([`crate::logscan`]; a runtime with `snapshots.fail_on_log` already stops the build at
//! one, except under `--allow-plugin-errors` and `--keep-on-fail`) → work → clean up → retention. A spawn answered `not_found` for
//! the snapshot it just built or found (another run removed it in between) uploads and builds
//! again, once; twice is a restore failure (11). A build that finds an input it was sent gone
//! (another run's prune swept it: `blob sha256:… was not uploaded`) uploads and builds again,
//! once; twice is that error (14). A busy store is waited for ([`crate::client`]).
//!
//! **Waiting for room:** `--wait-capacity` bounds the build's wait and then, afresh, the restore's
//! (`wait_capacity_ms`). A runtime with `snapshots.wait_capacity` queues the build itself; an older one
//! refuses it at once (`capacity_exhausted`), so it is sent again after the error's `retry_after_s`
//! until the time is up, the spinner saying what it waits for (off a terminal one line). Running out
//! says how long it really waited, and the summary line keeps what was waited apart from the build's and
//! the restore's time. `0` never waits.
//!
//! **What runs is said** before the server starts ([`Session::show_server`]): the build that a
//! version without one came to, the memory and CPUs, which a plugin can feel, and the snapshot's age.
//!
//! **What takes longer says why:** a snapshot built although one of its name is there (the runtime's
//! `building again: …` progress line; a status line), a restore that first read the memory back from disk
//! (`timings_ms.warm`; in the summary line), and a snapshot built for `--exec` alone, which `start`
//! doesn't share: said when it is built ([`Built::auto_no_join`]) and when the other one is
//! ([`Built::without_join`]).
//!
//! **How a new snapshot got its plugins** is a line too ([`how_built`]): that only the changed ones
//! were loaded, or why the server started with all of them, and for which plugins the next builds can
//! be faster. Not of a snapshot that was there: it still has what the build said that made it. `--json`
//! has the runtime's own `layering` in `snapshot`. `--no-layers` has it start with all
//! ([`crate::client::LAYERS`]; 13 on a runtime without that, but on gVisor, where it is always so). The
//! snapshot goes by the same name then, as it is the same server.
//!
//! **A server that no player could join** before its snapshot is a warning ([`how_built::unjoined`]),
//! also with `-q` and each time that the snapshot is used. `--json` has the runtime's own `warmup_join`
//! in `snapshot`.
//!
//! **Too little memory** ([`Session::more_memory`]): the runtime says to set `memory_mib` in a
//! `propel.toml`, and by the field `lacked_memory` that it says so. Where `--mem` is meant, a line beside that
//! tells it. That a server has hardly any left once it is up is a warning, as it may end when somebody plays.
//!
//! **A plugin failure** shows the log from the first failing line on, without what every server
//! logs ([`logscan::EXPECTED`]); failing lines further down come before it. `--bake` is suggested only
//! when the log looks like the plugin wanted the network ([`logscan::wanted_network`]).
//!
//! **`--replay-random`** restores with `inject_entropy: false`: the runtime renews neither the
//! kernel's nor the JVM's random state, so the JVM's generators go on from the snapshot's (a
//! `reset` keeps that; `replay_random` in `--json`). Only a runtime whose restores renew it can
//! take the flag ([`crate::client::REPLAY_RANDOM`]), checked before anything is built (13
//! otherwise); the snapshot is the same either way.
//!
//! **`--snapshot-clock`** restores with `clock_from: "snapshot"`: the wall clock goes on from the
//! snapshot's time, in step with the monotonic one (a `reset` keeps that; `snapshot_clock` in
//! `--json`). Checked before anything is built too ([`crate::client::SNAPSHOT_CLOCK`]; 13
//! otherwise, gVisor included: its servers have the host's clock). A flag and no recipe field: a
//! recipe says what is in the snapshot, not how it is restored.
//!
//! **A saved server** (`--from NAME`, [`crate::saved`]) is a recipe with a shorter name. It has the
//! plugins that were in the box, so what the command line or the project brings of the same name
//! replaces them. Every start keeps its recipe for a later `propel box snapshot`
//! ([`crate::saved::Store::keep_recipe`]).
//!
//! **Work:** each `--exec` in order (`POST …/exec`; its answer goes to stdout, with `--expect` the
//! line that matched; with a `COMMAND`, whose stdout may be read by a program, only the latter; one
//! that threw ends the run, [`logscan::thrown`]), then
//! the `-- <COMMAND>`, with `PROPEL_SERVER_HOST`/`PORT`/`ADDR`, `PROPEL_PORT_<guest port>`
//! for each extra port, `PROPEL_INSTANCE_ID`, `PROPEL_API_ENDPOINT` and `PROPEL_API_TOKEN_FILE`
//! (unset on a Unix socket) set, whose exit code becomes ours. With neither, the server's log is
//! followed until Ctrl-C, which is then a normal end (0). With a terminal on neither stdin nor stderr
//! nobody would press that, so it is refused before anything starts (14). `start` stops after the
//! plugin check and leaves the server running.
//!
//! **Extra ports** (`[network] ports` in the recipe; no flag) keep the number the runtime gives
//! them on this machine, so that several boxes of one recipe run side by side. Each is shown (`run`,
//! `start`, `ls`), as `ports` in `--json`, and to the command as the number alone.
//!
//! **`run --json` prints one report,** whatever comes: on stdout, or as the last line of stderr when
//! stdout is the command's. An error is in it (`error`), not printed again.
//!
//! **Cleanup always runs** (an error, a failed check, Ctrl-C or SIGTERM, which also stops the
//! command): the server is killed; a `--no-cache` snapshot is removed, and so is one this run built
//! whose plugins failed (it would fail again; a cached one is never removed). `--keep-on-fail`
//! leaves both after a failure, for a look. Then retention ([`cache::retain`]) tidies the box
//! snapshots, keeping the one this run used; not after a stop signal or when the runtime is down
//! ([`Error::runtime_down`]). It never fails the run: what it removed and swept is one status
//! line (`pruned` and `swept_bytes` in `--json`), even when it then stopped; why it stopped a
//! warning, except a stop signal, which ends it at once and silently (a `run` that passed still
//! exits 0, its box gone already; a `start` stopped before it printed the box's name removes the
//! box, 130/143). A `PROPEL_BOX_CACHE_MAX` that isn't a size is refused up front (14), like a
//! bad flag.
//!
//! **Exit codes:** 0; the command's own; 10 an `--expect` that didn't match or an `--exec` that
//! timed out; 11 the server didn't build, boot or restore; 12 a plugin failed; 13 the runtime is
//! unavailable or full; 14 a configuration, argument or EULA problem; 130/143 stopped.

use super::{Out, cache, instance_json, is_box, snapshot};
use crate::api::{self, CreateInstanceRequest, ExecRequest, Instance, Snapshot, strip_ansi};
use crate::cli::{self, RunArgs, ServerArgs, StartArgs, Step};
use crate::client::{Client, RESOLVE, Removal};
use crate::ctx::Env;
use crate::error::{Error, Result, code, exit};
use crate::project::{self, Project};
use crate::recipe::{self, Built, Layers, Spec};
use crate::saved::{Lock, Saved, Store};
use crate::ui::{self, Ui};
use crate::{engine, inputs, logscan, plugins, signals, units};
use clap::ArgMatches;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod how_built;

/// Log lines shown under a failure.
const TAIL: usize = 15;
/// How long the rest of a log entry may take to get here, and how often that is looked at.
const REST_WAIT: Duration = Duration::from_millis(500);
const REST_POLL: Duration = Duration::from_millis(50);

/// What to start, from the command line.
#[derive(Debug, Clone)]
pub struct Plan {
    pub layers: Layers,
    /// The saved server whose recipe those have (`--from`).
    pub from: Option<Saved>,
    /// Held until its files were read: none of them is replaced meanwhile.
    pub reading: Option<Arc<[Lock; 2]>>,
    /// Whose recipe and plugin those have.
    pub project: Option<Project>,
    pub meta: Option<Value>,
    pub name: Option<String>,
    pub wait_capacity: Duration,
    pub keep_on_fail: bool,
    pub allow_plugin_errors: bool,
    pub replay_random: bool,
    pub snapshot_clock: bool,
    /// Every plugin starts with the server.
    pub no_layers: bool,
    /// The box snapshots' disk budget (`PROPEL_BOX_CACHE_MAX`; `0`: none).
    pub cache_max: u64,
}

impl Plan {
    /// `players`: whether something will log in (else no warmup join).
    pub fn from_args(s: &ServerArgs, players: bool, ctx: &crate::ctx::Ctx) -> Result<Plan> {
        let cache_max = ctx
            .env
            .non_empty("PROPEL_BOX_CACHE_MAX")
            .map(|v| {
                units::parse_bytes(v)
                    .map_err(|e| Error::invalid(format!("PROPEL_BOX_CACHE_MAX: {}", e.message)))
            })
            .transpose()?
            .unwrap_or(cache::CACHE_MAX);
        let spec = s.server.as_deref().map(Spec::parse).transpose()?;
        let dir = match &s.project {
            Some(d) => {
                // `.` is where it is already.
                let parts = d.iter().flat_map(|d| d.components());
                let parts = parts.filter(|c| *c != Component::CurDir);
                Some(parts.fold(ctx.dir.clone(), |dir, c| dir.join(c)))
            }
            // Told nothing, it is the project here.
            None if spec.is_none() && s.recipe.is_none() && s.from.is_none() => {
                if !ctx.dir.join(recipe::RECIPE).is_file() {
                    return Err(nothing_named(&ctx.dir, ctx.os));
                }
                Some(ctx.dir.clone())
            }
            None => None,
        };
        let files = s
            .files
            .iter()
            .map(|f| cli::pair(f, "--file").map(|(d, p)| (d, PathBuf::from(p))))
            .collect::<Result<Vec<_>>>()?;
        let props = s
            .props
            .iter()
            .map(|p| cli::pair(p, "--prop"))
            .collect::<Result<Vec<_>>>()?;
        let meta = s
            .meta
            .as_deref()
            .map(|m| {
                serde_json::from_str::<Value>(m).map_err(|e| Error::invalid(format!("--meta: not JSON: {e}")))
            })
            .transpose()?;
        if let Some(n) = &s.name
            && !cli::valid_name(n)
        {
            return Err(Error::invalid(format!(
                "--name {n:?}: lowercase letters, digits, '.', '_' and '-', at most 63, starting with a letter or digit"
            )));
        }
        let bake = match (s.bake, s.no_bake) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        let mut recipe = s.recipe.clone();
        let mut own = Vec::new();
        let mut reading = None;
        let from = match &s.from {
            Some(name) => {
                let store = Store::of(ctx)?;
                let from;
                (from, reading) = store.get(name)?;
                recipe = Some(store.recipe(name));
                // It has the plugins that were in the box: what is brought now is meant instead.
                let jars = s
                    .plugins
                    .iter()
                    .filter_map(|p| recipe::jars(Path::new(p), "", None).ok());
                let software = recipe::software(&Layers {
                    spec: spec.clone(),
                    recipe: recipe.clone(),
                    ..Layers::default()
                })?;
                own.extend(
                    jars.flatten()
                        .filter_map(|(jar, _)| recipe::called(&jar, &software)),
                );
                Some(from)
            }
            None => None,
        };
        let mut layers = Layers {
            spec,
            recipe,
            saved: from.is_some(),
            own,
            own_published: Vec::new(),
            eula: s.eula,
            plugins: s.plugins.clone(),
            files,
            props,
            world: s.world.clone(),
            mem_mib: s.mem.as_deref().map(units::parse_mib).transpose()?,
            bake,
            players,
            no_cache: s.no_cache,
        };
        let project = dir.map(|d| project::find(&d, &mut layers, ctx.os)).transpose()?;
        Ok(Plan {
            layers,
            from,
            reading: reading.map(Arc::new),
            project,
            meta,
            name: s.name.clone(),
            wait_capacity: units::parse_duration(&s.wait_capacity)?,
            keep_on_fail: s.keep_on_fail,
            allow_plugin_errors: s.allow_plugin_errors,
            replay_random: s.replay_random,
            snapshot_clock: s.snapshot_clock,
            no_layers: s.no_layers,
            cache_max,
        })
    }
}

/// Neither a server nor a recipe, and no project in `dir`.
fn nothing_named(dir: &Path, os: crate::ctx::Os) -> Error {
    let e = Error::invalid("Name a server (paper@1.21.4) or a recipe (--recipe propel.toml)");
    match project::above(dir) {
        Some(p) => e.with_hint(format!(
            "Or take the project above: --project {}",
            project::typed(&p, os)
        )),
        None => e.with_hint("In a folder with a propel.toml it is that project's"),
    }
}

/// A server being brought up, and what cleaning it up needs.
struct Session<'c> {
    out: &'c Out<'c>,
    plan: Plan,
    client: Option<Client<'c>>,
    built: Option<Built>,
    snapshot: Option<Snapshot>,
    /// Set before the spawn is sent: what to remove whatever came of it.
    instance_name: Option<String>,
    /// The server that had that name already, if one did.
    taken: Option<Instance>,
    instance: Option<Instance>,
    /// Its plugins failed: the snapshot goes too.
    broken: bool,
    /// What the summary says.
    summary: Value,
}

impl<'c> Session<'c> {
    fn new(out: &'c Out<'c>, plan: Plan) -> Session<'c> {
        let summary = json!({
            "replay_random": plan.replay_random,
            "snapshot_clock": plan.snapshot_clock,
        });
        Session {
            out,
            plan,
            client: None,
            built: None,
            snapshot: None,
            instance_name: None,
            taken: None,
            instance: None,
            broken: false,
            summary,
        }
    }

    fn client(&self) -> &Client<'c> {
        self.client.as_ref().expect("connected")
    }

    /// Recipe → runtime → uploads → snapshot → server → plugin check.
    fn up(&mut self, ui: &mut Ui) -> Result<()> {
        let ctx = self.out.ctx;
        if let Some(s) = &self.plan.from {
            ui.info("From", &format!("{} ({})", s.name, snapshot::about(s)));
            self.summary["from"] = json!(s);
        }
        if let Some(p) = &self.plan.project {
            p.show(ui);
            self.summary["project"] = p.json();
        }
        let sp = ui.spin_only("Preparing the recipe");
        let built = recipe::build(&self.plan.layers, &ctx.temp);
        sp.finish();
        let built = built?;
        for d in &built.replaced {
            ui.status(&format!("--file replaces the recipe's {d}"));
        }
        self.summary["server"] = json!({ "label": built.label, "type": built.software });
        self.client = Some(self.out.connect(ui)?);
        let mut built = self.without_published(built, ui)?;
        // On gVisor it is always so, and an older runtime doesn't know the key.
        if self.plan.no_layers && self.client().takes(crate::client::LAYERS)? {
            built.toml = recipe::as_a_whole(&built.toml)?;
        }
        let place = self.plan.from.as_ref().map_or("the recipe", |s| &s.name);
        let own = self.plan.project.as_ref().and_then(Project::plugin);
        for (p, name) in &built.left_out {
            ui.status(&if own == Some(name) {
                format!("{p} in {place} is left out: this project's own build of it takes its place")
            } else {
                format!("{p} in {place} is left out: --plugin has another {name}")
            });
        }
        if self.out.verbose > 0 {
            for l in built.toml.lines() {
                ui.detail(l);
            }
        }
        let client = self.client();
        for (wanted, need) in [
            (!built.inputs.is_empty(), crate::client::LOCAL_INPUTS),
            (self.plan.meta.is_some(), crate::client::META),
            (self.plan.replay_random, crate::client::REPLAY_RANDOM),
            (self.plan.snapshot_clock, crate::client::SNAPSHOT_CLOCK),
        ] {
            if wanted {
                client.require(need)?;
            }
        }
        self.built = Some(built);
        self.upload(ui)?;
        self.plan.reading = None;
        let built = self.built.as_ref().expect("built");
        if let Some(why) = built
            .baked_for
            .as_ref()
            .filter(|_| !self.has_snapshot(&built.name))
        {
            ui.status(&format!(
                "The server starts twice for its snapshot, the first time with a network: {why}"
            ));
        }
        if self.only_lacks_join() {
            ui.status("Building again, now with a player joining, so that your first join is quick");
        }
        let mut build = self.build_uploaded(ui)?;
        if let (Ok(store), Some(b)) = (Store::of(ctx), &self.built) {
            store.keep_recipe(&b.name, &b.kept);
        }
        let mut inst = self.spawn(ui);
        if inst.as_ref().is_err_and(snapshot_gone) {
            // Another run removed it between our build and our spawn: once more, uploads too (a
            // prune's sweep takes those as well).
            ui.status(
                "The snapshot it just built or found was removed (another run's cleanup); building it again",
            );
            self.snapshot = None;
            if let Some(o) = self.summary.as_object_mut() {
                o.remove("snapshot");
            }
            self.upload(ui)?;
            build = build.and(self.build_uploaded(ui)?);
            inst = self.spawn(ui).map_err(removed_again);
        }
        let (inst, restore) = inst?;
        self.summary["instance"] = instance_json(&inst);
        let built = self.built.as_ref().expect("built");
        let cache = if self.snapshot.as_ref().is_some_and(|s| s.cached) {
            "cache hit".to_owned()
        } else {
            format!("built in {}", units::human_duration(build.work))
        };
        let waited = build.waited + restore.waited;
        let waited = if waited < NOTABLE {
            String::new()
        } else {
            format!("waited {} for room · ", units::human_duration(waited))
        };
        let replay = if self.plan.replay_random {
            " · random replayed"
        } else {
            ""
        };
        let clock = if self.plan.snapshot_clock {
            " · the snapshot's clock"
        } else {
            ""
        };
        let read_back = if restore.read_back < READ_BACK {
            ""
        } else {
            " (its memory was read back from disk)"
        };
        ui.success(
            &format!(
                "Ready · {waited}{cache} · {} restore{read_back}{replay}{clock}",
                ui::duration(restore.work)
            ),
            None,
        );
        if built.auto_no_join && self.snapshot.as_ref().is_some_and(|s| !s.cached) {
            ui.status(
                "Built without a player joining, as only --exec uses it; 'propel box start' builds its own",
            );
        }
        self.instance = Some(inst);
        self.check_plugins(ui).map_err(gone)
    }

    /// `built`, without the project's own plugin where the recipe names a published version of it.
    /// What those plugins are called only their jars say, and only the runtime can fetch them. Not
    /// asked when it has a snapshot with all of them, as this was looked at then. One without the own
    /// plugin says nothing: it may be from before the recipe had the plugin that it lacks. If the
    /// runtime can't say, the build does.
    fn without_published(&mut self, built: Built, ui: &mut Ui) -> Result<Built> {
        let own = &self.plan.layers.own;
        if built.published.is_empty() || !self.client().has(RESOLVE)? || self.has_snapshot(&built.name) {
            return Ok(built);
        }
        let sp = ui.spin_only("Looking at the recipe's plugins");
        let jars = self.client().published(&api::ResolvePluginsRequest {
            server_type: &built.software,
            plugins: &built.published,
            lock: built.lock.as_deref(),
        });
        sp.finish();
        let name = |jar: Vec<u8>| {
            plugins::describe_in(std::io::Cursor::new(jar))
                .ok()
                .flatten()
                .map(|d| d.name)
        };
        let of = built.published.iter().zip(jars.unwrap_or_default());
        let of = of.filter_map(|(p, jar)| Some((p.clone(), name(jar)?)));
        let found: Vec<(Value, String)> = of.filter(|(_, n)| own.contains(n)).collect();
        if found.is_empty() {
            return Ok(built);
        }
        self.plan.layers.own_published = found;
        recipe::build(&self.plan.layers, &self.out.ctx.temp)
    }

    /// Whether the runtime has a snapshot called `name`. When it can't say, its next answer does.
    fn has_snapshot(&self, name: &str) -> bool {
        let snaps = self.client().snapshots().unwrap_or_default();
        snaps
            .iter()
            .any(|s| s.usable() && s.name.as_deref() == Some(name))
    }

    /// Whether all there is of this server is the snapshot that `run --exec` made, without a player
    /// joining. For a note only.
    fn only_lacks_join(&self) -> bool {
        let built = self.built.as_ref().expect("built");
        let Some(other) = &built.without_join else {
            return false;
        };
        self.has_snapshot(other) && !self.has_snapshot(&built.name)
    }

    /// `Server  paper@1.21.4#232 · 2.0 GiB, 4 CPUs · snapshot from 3h12m ago`.
    fn show_server(&self, ui: &mut Ui, snap: &Snapshot) {
        let mut line = self.built.as_ref().expect("built").label.clone();
        // The build that a version without one came to. A jar of one's own has none.
        if snap.guest.server.build.is_some() {
            line = snap.server();
        }
        let f = &snap.fingerprint;
        if f.memory_mib > 0 {
            line.push_str(&format!(
                " · {}, {} CPU{}",
                units::human_bytes(f.memory_mib << 20),
                f.vcpus,
                if f.vcpus == 1 { "" } else { "s" }
            ));
        }
        if snap.cached {
            line.push_str(&format!(" · snapshot from {} ago", cache::age_here(snap)));
        }
        ui.info("Server", &line);
    }

    /// How the plugins got into the new snapshot ([`how_built`]).
    fn show_how_built(&self, ui: &mut Ui, layering: &Value) {
        let verbose = self.out.verbose > 0;
        // Whoever wants a bake asked for a start, and else it was said before the build.
        let built = self.built.as_ref().expect("built");
        let bakes = built.baked_for.is_some() || in_snapshot(&built.toml, "bake") == Some(true.into());
        let expected = bakes.then_some("needs_bake");
        let line = how_built::line(layering, expected).unwrap_or_default();
        if !line.is_empty() {
            ui.status(&line);
            if layering["lacked_memory"] == true {
                self.more_memory().iter().for_each(|l| ui.status(l));
            }
        }
        if let Some(next) = how_built::next(layering) {
            ui.status(&next);
        }
        for d in how_built::differs(layering, verbose) {
            ui.status(&format!(
                "Noticed while loading, and maybe not so in a server built as a whole (--no-layers): {d}"
            ));
        }
        if let Some(wait) = how_built::unwaited(layering) {
            ui.status(&wait);
        }
        let detail = layering["detail"].as_str().unwrap_or_default();
        if verbose {
            let more = detail.lines().filter(|l| !line.ends_with(l));
            more.for_each(|l| ui.detail(l));
        }
    }

    /// Uploads the host inputs of `self.built` the runtime doesn't have.
    fn upload(&self, ui: &mut Ui) -> Result<()> {
        let inputs = &self.built.as_ref().expect("built").inputs;
        if inputs.is_empty() {
            return Ok(());
        }
        let sp = ui.spin_only("Uploading local files");
        let sent = inputs::upload(self.client(), inputs, &mut |i| sp.substatus(&i.name));
        sp.finish();
        let sent = sent?;
        if sent > 0 {
            ui.status(&format!("Uploaded {}", units::human_bytes(sent)));
        }
        Ok(())
    }

    /// [`Session::build`] once its inputs are uploaded. One a prune swept before the build used
    /// it (the build's `invalid_argument`: `blob sha256:… was not uploaded`) is uploaded again,
    /// and the build sent once more.
    fn build_uploaded(&mut self, ui: &mut Ui) -> Result<Took> {
        match self.build(ui) {
            Err(e) if upload_swept(&e) => {
                ui.status(
                    "An upload was swept before the build used it (another run's prune); uploading again",
                );
                self.upload(ui)?;
                self.build(ui)
            }
            r => r,
        }
    }

    /// Builds (or finds) the snapshot of `self.built`: how long it took.
    fn build(&mut self, ui: &mut Ui) -> Result<Took> {
        let built = self.built.as_ref().expect("prepared");
        let started = Instant::now();
        let sp = ui.spin(&format!("Building {}", built.label));
        let req = api::CreateSnapshotRequest {
            recipe: built.toml.clone(),
            name: Some(built.name.clone()),
            store: if self.plan.layers.no_cache {
                "memory"
            } else {
                "disk"
            },
            force: self.plan.layers.no_cache,
            // A day, unless the recipe says how long itself.
            max_age_s: in_snapshot(&built.toml, "max_age").is_none().then_some(86_400),
            lock: built.lock.clone(),
            origin: built.origin.clone(),
            inputs: (!built.inputs.is_empty()).then(|| inputs::uploaded(&built.inputs)),
            wait_capacity_ms: None,
            fail_on_log: self.fail_on_log()?,
        };
        let mut told = Told::default();
        let wait = self.plan.wait_capacity;
        let r = build_snapshot(self.out.ctx, self.client(), req, wait, &sp, &mut told);
        sp.finish();
        if let Some(why) = told.again {
            ui.status(&why);
        }
        if let Some(what) = told.short {
            ui.warning(&what);
            self.more_memory().iter().for_each(|l| ui.detail(l));
        }
        // Else the snapshot says it.
        if let Some(why) = told.whole.filter(|_| r.is_err() && self.out.verbose > 0) {
            ui.detail(&why);
        }
        let (snap, waited) = r.map_err(|e| self.build_failure(e))?;
        self.summary["snapshot"] = json!({
            "id": snap.id, "name": snap.name, "cached": snap.cached, "created_at": snap.created_at,
        });
        if let Some(l) = &snap.layering {
            self.summary["snapshot"]["layering"] = l.clone();
        }
        if let Some(j) = &snap.warmup_join {
            self.summary["snapshot"]["warmup_join"] = j.clone();
        }
        let g = &snap.guest.server;
        if !g.kind.is_empty() {
            self.summary["server"]["type"] = json!(g.kind);
            self.summary["server"]["version"] = json!(g.version);
            self.summary["server"]["build"] = json!(g.build);
        }
        if snap.fingerprint.memory_mib > 0 {
            self.summary["server"]["memory_mib"] = json!(snap.fingerprint.memory_mib);
            self.summary["server"]["vcpus"] = json!(snap.fingerprint.vcpus);
        }
        self.show_server(ui, &snap);
        if let Some(l) = snap.layering.as_ref().filter(|_| !snap.cached) {
            self.show_how_built(ui, l);
        }
        if let Some((what, todo)) = snap.warmup_join.as_ref().and_then(how_built::unjoined) {
            ui.warning(&what);
            ui.detail(&todo);
        }
        self.snapshot = Some(snap);
        Ok(Took {
            waited,
            read_back: Duration::ZERO,
            work: started.elapsed().saturating_sub(waited),
        })
    }

    /// What the runtime stops the build at: a plugin failure, unless a run goes on with one, or
    /// leaves the server up for a look at it (`--keep-on-fail`).
    fn fail_on_log(&self) -> Result<Vec<String>> {
        let stop = !self.plan.allow_plugin_errors && !self.plan.keep_on_fail;
        Ok(if stop && self.client().has(crate::client::FAIL_ON_LOG)? {
            logscan::fail_on_log()
        } else {
            Vec::new()
        })
    }

    /// Restores a server from the snapshot, named before the request goes: it and how long that
    /// took.
    fn spawn(&mut self, ui: &mut Ui) -> Result<(Instance, Took)> {
        let name = self
            .plan
            .name
            .clone()
            .unwrap_or_else(|| format!("{}{}", recipe::PREFIX, crate::tree::unique()));
        let owner = self.client().has(crate::client::OWNER)?.then_some(super::OWNER);
        // A cut-short start of a name that is taken mustn't take that server for its own.
        if self.plan.name.is_some() {
            self.taken = match self.client().instance(&name) {
                Ok(i) => Some(i),
                Err(e) if e.code == code::NOT_FOUND => None,
                Err(e) => return Err(e),
            };
        }
        self.instance_name = Some(name.clone());
        let started = Instant::now();
        let sp = ui.spin_only("Starting the server");
        let snapshot = self.snapshot.as_ref().expect("built");
        let req = CreateInstanceRequest {
            snapshot: snapshot.id.clone(),
            name: name.clone(),
            wait_capacity_ms: units::millis(self.plan.wait_capacity),
            metadata: self.plan.meta.clone(),
            inject_entropy: self.plan.replay_random.then_some(false),
            clock_from: self.plan.snapshot_clock.then_some("snapshot"),
            owner,
        };
        let mut asked = started;
        let inst = self.client().spawn(&req, &mut asked);
        let answered = asked.elapsed();
        let took = started.elapsed();
        sp.finish();
        // Not `Error::runtime_down`: this asks whether an answer came at all. A refused spawn
        // (a 401 or another API included) leaves nothing behind, and the name may be someone
        // else's live instance; one cut short, lost or not understood may have started.
        if let Err(e) = &inst
            && !matches!(
                e.code.as_str(),
                code::CANCELLED | code::DAEMON_UNREACHABLE | code::INTERNAL
            )
        {
            self.instance_name = None;
        }
        let wait = self.plan.wait_capacity;
        let inst = inst.map_err(|e| {
            let e = super::not_up(e);
            if e.code == code::NAME_CONFLICT {
                e.with_hint(if self.taken.as_ref().is_some_and(is_box) {
                    format!("'propel box stop {name}' first, or choose another --name")
                } else {
                    "Choose another --name".to_owned()
                })
            } else {
                // All the runtime does before it refuses a start for room is wait for it.
                let waited = if wait.is_zero() { wait } else { answered };
                out_of_room(e, waited, "start the server")
            }
        })?;
        let ms = |ms: f64| Duration::from_secs_f64(ms.max(0.0) / 1000.0);
        let took = inst.timings_ms.api_to_ready.map_or(took, ms);
        let waited = inst.timings_ms.queued.map_or(Duration::ZERO, ms);
        let read_back = inst.timings_ms.warm.map_or(Duration::ZERO, ms);
        let took = Took {
            waited,
            read_back,
            work: took.saturating_sub(waited),
        };
        Ok((inst, took))
    }

    /// Retention ([`cache::retain`]), once this run is cleaned up, unless a stop signal ended it
    /// (it exits at once; the next run catches up) or the runtime is down (nothing to tidy).
    /// Its requests are brisk: a stop cuts them short, and a hung runtime can't hold the exit.
    /// Never fails the run: what it removed, then a warning why it stopped (none for a stop).
    fn retain(&mut self, ui: &mut Ui, result: &Result<u8>) {
        let Some(client) = &self.client else { return };
        let ctx = self.out.ctx;
        if ctx.stopped().is_some() || result.as_ref().is_err_and(Error::runtime_down) {
            return;
        }
        client.brisk();
        let used = self.snapshot.as_ref().map(|s| s.id.as_str());
        let (tally, error) = cache::retain(client, ctx, self.plan.cache_max, used);
        if !tally.removed.is_empty() {
            ui.status(&tally.line());
            self.summary["pruned"] = json!(tally.removed);
            self.summary["swept_bytes"] = json!(tally.swept_bytes);
        }
        for w in &tally.warnings {
            ui.warning(w);
        }
        if let Some(e) = error.filter(|e| e.code != code::CANCELLED) {
            ui.warning(&format!("Couldn't tidy the box snapshots: {}", e.message));
        }
    }

    /// Whether the bake boot was left out automatically (no `--no-bake`).
    fn auto_no_bake(&self) -> bool {
        self.built.as_ref().is_some_and(|b| b.auto_no_bake)
    }

    /// What to do when the runtime tells to set a larger `memory_mib` in a `propel.toml`, but the memory is
    /// from `--mem`, or there is no such file of the user's.
    fn more_memory(&self) -> Option<String> {
        let layers = &self.plan.layers;
        let theirs = layers.recipe.is_some() && !layers.saved;
        match layers.mem_mib {
            Some(mib) => Some(format!("Give the server more than {mib} MiB with --mem")),
            None => (!theirs).then(|| "Give the server more memory with --mem".to_owned()),
        }
    }

    /// A build error: a plugin failure when its log tail says so. A warmup that didn't get its line,
    /// or a step that took too long, is no `--expect` of the user's: there is no server.
    fn build_failure(&mut self, mut e: Error) -> Error {
        if matches!(e.code.as_str(), code::EXPECT_NOT_MATCHED | code::TIMEOUT) {
            e.code = code::BOOT_FAILED.to_owned();
            e.message = format!(
                "The server couldn't be made ready for its snapshot: {}",
                e.message
            );
        }
        let log = engine::server_log(&e.details).join("\n");
        let found = logscan::failures(&log);
        if found.is_empty() || self.plan.allow_plugin_errors {
            if e.hint.is_none() && e.details["lacked_memory"] == true {
                e.hint = self.more_memory();
            }
            return e;
        }
        plugin_failure(
            "A plugin failed while the snapshot was built",
            found,
            &log,
            self.auto_no_bake(),
        )
    }

    /// Fails fast when a plugin didn't load or enable (from the first boot's log).
    fn check_plugins(&mut self, ui: &mut Ui) -> Result<()> {
        let inst = self.instance.as_ref().expect("spawned");
        let (text, _) = self.client().log_text(&inst.id, Some(0)).map_err(super::not_up)?;
        let found = logscan::failures(&text);
        if found.is_empty() {
            return Ok(());
        }
        if self.plan.allow_plugin_errors {
            ui.warning(&format!(
                "{} plugin problem(s) in the log (--allow-plugin-errors)",
                found.len()
            ));
            for l in &found {
                ui.detail(l);
            }
            return Ok(());
        }
        self.broken = true;
        Err(plugin_failure(
            "A plugin failed to load or enable",
            found,
            &text,
            self.auto_no_bake(),
        ))
    }

    /// Kills the server and removes what must go. `failed`: the run failed (a stop signal is not
    /// a failure: it always cleans up).
    fn cleanup(&mut self, ui: &mut Ui, failed: bool) {
        let Some(client) = &self.client else { return };
        client.calm();
        if failed && self.plan.keep_on_fail && self.instance.is_some() {
            if let Some(n) = &self.instance_name {
                ui.warning(&format!("Left {n} running for a look (--keep-on-fail)"));
                ui.detail(&format!("'propel box logs {n}', then 'propel box stop {n}'"));
            }
            return;
        }
        let target = match (&self.instance, &self.instance_name, &self.snapshot) {
            (Some(i), ..) => Some(i.id.clone()),
            // A spawn whose answer never came: ours only if it restores our snapshot, and wasn't
            // there before.
            (None, Some(n), Some(s)) => match client.instance(n) {
                Ok(i) if i.snapshot == s.id && self.taken.as_ref().is_none_or(|t| t.id != i.id) => Some(i.id),
                _ => None,
            },
            _ => None,
        };
        if let Some(t) = target
            && let Err(e) = client.kill(&t)
        {
            ui.warning(&format!("Couldn't stop {t}: {}", e.message));
        }
        // A broken snapshot goes only when this run built it: a cached one may be another run's.
        let remove = |s: &Snapshot| self.plan.layers.no_cache || (self.broken && !s.cached);
        if let Some(s) = self.snapshot.as_ref().filter(|s| remove(s)) {
            match client.remove_snapshot(&s.id, self.plan.layers.no_cache) {
                Ok(Removal::Removed | Removal::Gone) => {}
                Ok(Removal::InUse(e) | Removal::StoreBusy(e)) | Err(e) => {
                    ui.warning(&format!("Couldn't remove snapshot {}: {}", s.id, e.message));
                }
            }
        }
    }
}

/// A build's refusal of an input blob the runtime no longer has (a prune swept it after it was
/// uploaded or checked): `invalid_argument`, `… blob sha256:… was not uploaded …`.
fn upload_swept(e: &Error) -> bool {
    e.code == code::INVALID_ARGUMENT && e.message.contains("was not uploaded")
}

/// A spawn's `not_found` for its snapshot (not for the request's own route).
fn snapshot_gone(e: &Error) -> bool {
    e.code == code::NOT_FOUND && e.kind() == Some("snapshot")
}

/// The rebuilt snapshot's spawn failed: removed again is a restore failure (11).
fn removed_again(e: Error) -> Error {
    if !snapshot_gone(&e) {
        return e;
    }
    Error::new(
        code::RESTORE_FAILED,
        "The snapshot was removed again before the server could start from it",
    )
    .with_hint("Other runs keep removing it: raise PROPEL_BOX_CACHE_MAX, or run fewer boxes at once")
    .with_details(*e.details)
}

/// Builds (or finds) the snapshot, waiting up to `wait` for room (see the module doc): it, and how
/// long it waited. `again`: why it builds one that is there already.
fn build_snapshot(
    ctx: &crate::ctx::Ctx,
    client: &Client<'_>,
    mut req: api::CreateSnapshotRequest,
    wait: Duration,
    sp: &ui::Spinner,
    told: &mut Told,
) -> Result<(Snapshot, Duration)> {
    let native = !wait.is_zero() && client.has(crate::client::SNAPSHOT_WAIT)?;
    req.wait_capacity_ms = native.then(|| units::millis(wait));
    let mut waits = Waits::default();
    // One line off a terminal; on one, the latest numbers.
    let waiting = std::cell::Cell::new(false);
    let say_wait = |numbers: &str| {
        if !waiting.replace(true) || sp.animated() {
            sp.line(numbers);
        }
    };
    // From the first refusal on, as the wait itself is counted.
    let mut deadline = None;
    loop {
        let r = client.build(&req, &mut |phase, msg| {
            waits.heard(msg);
            if let Some(why) = msg.strip_prefix(AGAIN) {
                told.again = Some(format!("Building again: {why}"));
            }
            if let Some(what) = msg.strip_prefix(SHORT) {
                told.short = Some(format!("The server is short of memory: {what}"));
            }
            if msg.starts_with(how_built::WHOLE) {
                told.whole = Some(msg.to_owned());
            }
            if msg.starts_with(WAITING) {
                say_wait(msg);
            } else if !how_built::is_told_later(msg) && (sp.animated() || !msg.starts_with(AGAIN)) {
                sp.substatus(&format!("{phase}: {msg}"));
            }
        });
        let e = match r {
            Err(e) if !native && e.code == code::CAPACITY_EXHAUSTED => e,
            Err(e) => return Err(out_of_room(e, waits.total(), "build")),
            Ok(s) => return Ok((s, waits.total())),
        };
        waits.begin();
        let left = deadline
            .get_or_insert_with(|| Instant::now().checked_add(wait))
            .map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return Err(out_of_room(e, waits.total(), "build"));
        }
        say_wait(&waiting_for(&e));
        ctx.pause(retry_after(&e).max(ctx.poll).min(left))?;
    }
}

/// What a build's progress said that is worth a line of its own.
#[derive(Default)]
struct Told {
    /// Why it builds a snapshot that is there.
    again: Option<String>,
    /// Why all plugins start with the server, in the runtime's words.
    whole: Option<String>,
    /// That the server has hardly any memory left.
    short: Option<String>,
}

/// How long something took, what it waited for room apart.
#[derive(Debug, Clone, Copy)]
struct Took {
    waited: Duration,
    /// Of `work`: a restore's memory read back from disk.
    read_back: Duration,
    work: Duration,
}

impl Took {
    /// Both, one after the other.
    fn and(self, next: Took) -> Took {
        Took {
            waited: self.waited + next.waited,
            read_back: self.read_back + next.read_back,
            work: self.work + next.work,
        }
    }
}

/// The least time reading memory back that is worth a word.
const READ_BACK: Duration = Duration::from_millis(250);

/// How the runtime starts the progress line that says why it builds a snapshot that is there.
const AGAIN: &str = "building again: ";

/// How it starts the one that says that a server has hardly any memory left before anybody plays, and to give
/// it more.
const SHORT: &str = "short of memory: ";

/// The least wait worth a word.
const NOTABLE: Duration = Duration::from_secs(1);

/// How long a build waited for room, all its waits together (each of its VMs may wait): each from
/// a `waiting for room` (the runtime's progress line, or its refusal of a build it can't queue) to
/// the next thing the runtime says.
#[derive(Debug, Default)]
struct Waits {
    since: Option<Instant>,
    before: Duration,
}

impl Waits {
    /// The runtime's progress line `msg`.
    fn heard(&mut self, msg: &str) {
        if msg.starts_with(WAITING) {
            self.begin();
        } else {
            self.before = self.total();
            self.since = None;
        }
    }

    fn begin(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    /// The wait under way included.
    fn total(&self) -> Duration {
        self.before + self.since.map_or(Duration::ZERO, |t| t.elapsed())
    }
}

/// How the runtime, and Propel Box for one that can't queue, say that a build waits.
const WAITING: &str = "waiting for room";

/// A `capacity_exhausted` that ended a wait of `waited` to `what` (`build`, `start`) says so.
fn out_of_room(e: Error, waited: Duration, what: &str) -> Error {
    if e.code != code::CAPACITY_EXHAUSTED || waited < NOTABLE {
        return e;
    }
    e.with_detail(format!(
        "Waited {} for room to {what}",
        units::human_duration(waited)
    ))
}

/// What a `capacity_exhausted` build waits for: `waiting for room: needs 4624 MiB, 1280 MiB
/// available`.
fn waiting_for(e: &Error) -> String {
    let d = &e.details;
    // A page is 2 MiB, which says more.
    let (unit, each) = match d["unit"].as_str() {
        Some("pages") => (" MiB".to_owned(), 2),
        Some(u) => (format!(" {u}"), 1),
        None => (String::new(), 1),
    };
    let of = |k: &str| d[k].as_u64().map(|n| n.saturating_mul(each));
    match (of("need"), of("available")) {
        (Some(need), Some(avail)) => {
            format!("{WAITING}: needs {need}{unit}, {avail}{unit} available")
        }
        _ => WAITING.to_owned(),
    }
}

/// How long the runtime asks to wait before asking again (`details.retry_after_s`, which a 503's
/// `Retry-After` fills in; 1 s when neither says).
fn retry_after(e: &Error) -> Duration {
    Duration::from_secs(e.details["retry_after_s"].as_u64().unwrap_or(1))
}

/// What a recipe has as `snapshot.<key>`.
fn in_snapshot(toml: &str, key: &str) -> Option<toml::Value> {
    let t = toml.parse::<toml::Table>().ok()?;
    t.get("snapshot")?.get(key).cloned()
}

/// Our own server answering `not_found` mid-run: it exited (the runtime forgets an exited
/// instance's log), which is a crash, not a configuration problem.
fn gone(e: Error) -> Error {
    if e.code != code::NOT_FOUND {
        return e;
    }
    let mut g = Error::new(
        code::GUEST_CRASHED,
        "The server is gone (it exited or was stopped)",
    );
    g.details = e.details;
    g
}

/// A plugin failure: the log from the first of the failing lines `found` on (its cause follows it),
/// after those further down; `details.lines` the failing lines, and `details.failures` each of them
/// with the exception behind it ([`logscan::why`]). `auto_no_bake`: the snapshot was
/// built without the bake boot (offline) on our own say, so a plugin that downloads what it needs
/// at its first start may only need `--bake`.
fn plugin_failure(message: &str, found: Vec<String>, log: &str, auto_no_bake: bool) -> Error {
    let mut log = logscan::without_expected(log);
    let at = log.iter().position(|l| Some(l) == found.first());
    log.drain(..at.unwrap_or(0));
    // A failing line may be part of another one's exception.
    let first = found.iter().enumerate();
    let first = first.filter(|(i, l)| *i == 0 || !logscan::is_trace(l));
    let failures: Vec<Value> = first
        .map(|(_, l)| json!({ "line": l, "exception": logscan::why(&log, l) }))
        .collect();
    let twice = found.iter().any(|l| l.contains(logscan::AMBIGUOUS));
    let hint = if twice {
        "Leave out one of the two jars, or pass --allow-plugin-errors to go on with either"
    } else if auto_no_bake && logscan::wanted_network(&log) {
        "Fix the plugin, pass --bake if it downloads what it needs at its first start (this \
         snapshot was built offline), or pass --allow-plugin-errors to go on without it"
    } else {
        "Fix the plugin, or pass --allow-plugin-errors to go on without it"
    };
    let mut e = Error::new(code::PLUGIN_FAILED, message)
        .with_hint(hint)
        .with_details(json!({ "lines": found, "failures": failures }));
    log.truncate(TAIL);
    e.detail = found.into_iter().filter(|l| !log.contains(l)).collect();
    if !e.detail.is_empty() {
        e.detail.push("── from the log ──".into());
    }
    e.detail.extend(log);
    e
}

/// Whether a result counts as a failure for `--keep-on-fail`; a signal makes it a stop.
fn outcome(ctx: &crate::ctx::Ctx, result: Result<u8>) -> (Result<u8>, bool) {
    let result = match (ctx.stopped(), result) {
        (Some(sig), Err(_) | Ok(1..)) => Err(Error::cancelled(sig)),
        (_, r) => r,
    };
    let failed = match &result {
        Ok(c) => *c != 0,
        Err(e) => e.code != code::CANCELLED,
    };
    (result, failed)
}

/// `propel box run`.
pub fn run(out: &Out<'_>, args: &RunArgs, m: &ArgMatches) -> Result<u8> {
    let mut report = json!({ "execs": [] });
    let result = run_and_clean_up(out, args, m, &mut report);
    if !out.json {
        return result;
    }
    let exit = match result {
        Ok(c) => c,
        Err(e) => {
            let e = engine::remedy(e, out.ctx.os);
            report["error"] = e.to_json()["error"].clone();
            e.exit_code()
        }
    };
    report["ok"] = json!(exit == exit::PASS);
    report["exit"] = json!(exit);
    if args.command.is_empty() {
        out.json_out(&report);
    } else {
        // stdout belongs to the command, whose last line on stderr may lack its line break.
        out.err(&format!("\n{report}\n"));
    }
    Ok(exit)
}

/// The whole run, from the command line to the clean-up; what `--json` says of it goes in `report`.
fn run_and_clean_up(out: &Out<'_>, args: &RunArgs, m: &ArgMatches, report: &mut Value) -> Result<u8> {
    let steps = cli::steps(m, args)?;
    let follows = steps.is_empty() && args.command.is_empty();
    let players = steps.is_empty() || !args.command.is_empty();
    let plan = Plan::from_args(&args.server, players, out.ctx)?;
    if follows && !out.ctx.stdin_tty && !out.ctx.stderr_tty {
        return Err(
            Error::invalid("Nothing to check, and no terminal to follow the server's log on")
                .with_hint("Say what to check (--exec, or -- COMMAND), or use 'propel box start'"),
        );
    }
    let mut ui = out.progress();
    ui.header(&out.ctx.version);
    let mut s = Session::new(out, plan);
    s.summary["execs"] = json!([]);
    let result = s
        .up(&mut ui)
        .and_then(|()| work(&mut s, &mut ui, &steps, &args.command).map_err(gone));
    let (result, failed) = outcome(out.ctx, result);
    s.cleanup(&mut ui, failed);
    s.retain(&mut ui, &result);
    ui.end_view();
    *report = s.summary.take();
    result
}

/// The `--exec` steps, then the command (or the log, followed).
fn work(s: &mut Session<'_>, ui: &mut Ui, steps: &[Step], command: &[String]) -> Result<u8> {
    let out = s.out;
    let inst = s.instance.clone().expect("spawned");
    if steps.is_empty() && command.is_empty() {
        return super::followed(follow(out, s.client(), &inst, ui));
    }
    show_ports(ui, &inst);
    for step in steps {
        let r = exec_step(out, s.client(), &inst.id, step, ui, !command.is_empty());
        let entry = match &r {
            Ok(v) => v.clone(),
            Err(e) => json!({ "line": step.line, "expect": step.expect, "error": e.to_json()["error"] }),
        };
        if let Some(a) = s.summary["execs"].as_array_mut() {
            a.push(entry);
        }
        r?;
    }
    if !command.is_empty() {
        let env = command_env(&out.ctx.env, s.client(), &inst);
        let code = run_command(out, command, &env)?;
        s.summary["command"] = json!({ "argv": command, "exit": code });
        return Ok(code);
    }
    Ok(exit::PASS)
}

/// Runs one console line; its answer goes to stdout, with an `expect` the line that matched. The step
/// as `--json` shows it. `shared`: a `-- <COMMAND>` writes to stdout too, so an answer that nobody
/// checks goes to stderr.
///
/// A line that threw is an error, `command_failed`. Its answer is printed all the same, as nothing else
/// says how far it got; with an `expect`, only the exception and where it was. An `expect` that matched
/// before the exception was logged counts; one that matched in what is logged of it, or after it, doesn't.
pub fn exec_step(
    out: &Out<'_>,
    client: &Client<'_>,
    id: &str,
    step: &Step,
    ui: &mut Ui,
    shared: bool,
) -> Result<Value> {
    let req = ExecRequest {
        line: step.line.clone(),
        expect: step.expect.clone(),
        timeout_ms: units::millis(step.timeout),
    };
    let sp = ui.spin_only(&format!("> {}", step.line));
    let r = client.exec(id, &req);
    sp.finish();
    let r = r.map_err(|e| {
        if e.code != code::EXPECT_NOT_MATCHED {
            return e;
        }
        let lines: Vec<String> = e.details["lines"]
            .as_array()
            .map(|a| a.iter().filter_map(|l| l.as_str()).map(strip_ansi).collect())
            .unwrap_or_default();
        if let Some(thrown) = logscan::thrown(&lines, &step.line) {
            return command_failed(step, &thrown, &lines, false);
        }
        let mut x = Error::new(
            code::EXPECT_NOT_MATCHED,
            format!(
                "{:?} printed nothing matching {:?}",
                step.line,
                step.expect.as_deref().unwrap_or("")
            ),
        );
        x.details = e.details;
        x.detail = lines[lines.len().saturating_sub(TAIL)..].to_vec();
        x
    })?;
    let lines: Vec<String> = r.lines.iter().map(|l| strip_ansi(l)).collect();
    // The engine stops at the first matching line: the last one.
    let matched = (r.matched && step.expect.is_some())
        .then(|| lines.last().cloned())
        .flatten();
    let more = match r.offset_to {
        Some(from) if matched.is_some() && logscan::may_go_on(&lines) => rest_of_entry(client, id, from),
        _ => Vec::new(),
    };
    let logged = [&lines[..], &more].concat();
    let thrown = logscan::thrown(&logged, &step.line);
    if let (Some(_), Some(thrown)) = (&matched, &thrown) {
        return Err(command_failed(step, thrown, &logged, false));
    }
    match (&step.expect, &matched) {
        (Some(re), Some(_)) => ui.success(&format!("{} ✓ {re}", step.line), None),
        _ => ui.status(&format!("> {}", step.line)),
    }
    if !out.json {
        for l in matched.as_ref().map_or(&lines[..], std::slice::from_ref) {
            if shared && matched.is_none() {
                out.err(&format!("{l}\n"));
            } else {
                out.line(l);
            }
        }
    }
    if let (None, Some(thrown)) = (&matched, &thrown) {
        return Err(command_failed(step, thrown, &lines, true));
    }
    Ok(json!({ "line": step.line, "expect": step.expect, "matched": matched, "lines": lines }))
}

/// What the log has from its offset `from` on that belongs to the entry before it. The server logs it at
/// once, but it may take a moment to get here.
fn rest_of_entry(client: &Client<'_>, id: &str, from: u64) -> Vec<String> {
    let end = Instant::now() + REST_WAIT;
    let mut before = 0;
    loop {
        // A server that is gone by now has said what was asked for.
        let Ok((text, _)) = client.log_text(id, Some(from)) else {
            return Vec::new();
        };
        let mut rest: Vec<String> = text.lines().map(strip_ansi).collect();
        if let Some(next) = rest.iter().position(|l| logscan::is_stamped(l)) {
            rest.truncate(next);
            return rest;
        }
        if (!rest.is_empty() && rest.len() == before) || Instant::now() >= end {
            return rest;
        }
        before = rest.len();
        std::thread::sleep(REST_POLL);
    }
}

/// What a console line that threw is, with all of its answer for `--json`. Unless that is `printed`, the
/// exception and where in the plugin it was is shown too.
fn command_failed(step: &Step, thrown: &logscan::Thrown, lines: &[String], printed: bool) -> Error {
    let exception = &thrown.exception;
    let mut e = Error::new(code::COMMAND_FAILED, format!("{:?} threw {exception}", step.line)).with_details(
        json!({ "line": step.line, "expect": step.expect, "exception": exception, "lines": lines }),
    );
    if !printed {
        e.detail = logscan::why(&lines[thrown.at..], &lines[thrown.at]);
    }
    e
}

/// What the port variables of a `-- <COMMAND>` start with; the guest port follows.
const PORT_VAR: &str = "PROPEL_PORT_";

/// What a `-- <COMMAND>` gets: the server's address, each extra port's number here
/// (`PROPEL_PORT_<guest port>`), the instance, and the API. Every other `PROPEL_*` it could
/// inherit wrongly is removed: an outer run's server and ports, the front door's
/// `--json`/`--quiet`/`-v` (meant for us, not for a `propel` the command runs).
fn command_env(env: &Env, client: &Client<'_>, inst: &Instance) -> Vec<(String, Option<String>)> {
    let set = |k: &str, v: Option<String>| (k.to_owned(), v);
    let (host, port, addr) = match inst.address() {
        Some(addr) => {
            let (host, port) = addr.rsplit_once(':').unwrap_or((addr, "25565"));
            (
                Some(host.trim_matches(['[', ']']).to_owned()),
                Some(port.to_owned()),
                Some(addr.to_owned()),
            )
        }
        None => (None, None, None),
    };
    let l = client.located();
    let mut vars = vec![
        set("PROPEL_SERVER_HOST", host),
        set("PROPEL_SERVER_PORT", port),
        set("PROPEL_SERVER_ADDR", addr),
        set("PROPEL_INSTANCE_ID", Some(inst.id.clone())),
        set("PROPEL_API_ENDPOINT", Some(l.endpoint.to_string())),
        // `locate` gives a Unix socket no token: no file either.
        set(
            "PROPEL_API_TOKEN_FILE",
            l.token.file().map(|p| p.display().to_string()),
        ),
        // `--host` counts for a `propel` that the command runs, too.
        set("PROPEL_HOST", env.non_empty("PROPEL_HOST").map(str::to_owned)),
        set("PROPEL_JSON", None),
        set("PROPEL_QUIET", None),
        set("PROPEL_VERBOSE", None),
    ];
    // In order: this run's own ports are set after the outer run's went.
    vars.extend(env.names(PORT_VAR).map(|k| set(k, None)));
    vars.extend(inst.extra_ports().into_iter().filter_map(|(guest, addr)| {
        let (_, port) = addr.rsplit_once(':')?;
        Some(set(&format!("{PORT_VAR}{guest}"), Some(port.to_owned())))
    }));
    vars
}

/// The addresses people use, after the name or alone: the game's, then each extra port's.
fn show_addresses(ui: &mut Ui, inst: &Instance) {
    if let Some(a) = inst.address() {
        ui.info("Join", a);
    }
    show_ports(ui, inst);
}

/// Where each extra port is here. Plain addresses: what listens there may be a web map, a debugger
/// or RCON.
fn show_ports(ui: &mut Ui, inst: &Instance) {
    for (guest, addr) in inst.extra_ports() {
        ui.info(&format!("Port {guest}"), addr);
    }
}

/// The command's program. On Windows `Command` finds only `.exe` files on `PATH`, and `npm`,
/// `npx` or `gradlew` are `.cmd`/`.bat`: a bare name is looked up with `PATHEXT`, as a shell would.
fn program(ctx: &crate::ctx::Ctx, name: &str) -> PathBuf {
    let p = std::path::Path::new(name);
    if ctx.os != crate::ctx::Os::Windows || p.extension().is_some() || p.components().count() != 1 {
        return p.into();
    }
    let exts = ctx.env.non_empty("PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD");
    let Some(path) = ctx.env.non_empty("PATH") else {
        return p.into();
    };
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .flat_map(|d| {
            exts.split(';')
                .filter(|e| !e.is_empty())
                .map(move |e| d.join(format!("{name}{}", e.to_ascii_lowercase())))
        })
        .find(|c| c.is_file())
        .unwrap_or_else(|| p.into())
}

/// Runs the command; a stop signal stops it too. Its exit code (128 + a signal that ended it).
fn run_command(out: &Out<'_>, argv: &[String], env: &[(String, Option<String>)]) -> Result<u8> {
    use std::process::{Command, Stdio};
    let ctx = out.ctx;
    let mut c = Command::new(program(ctx, &argv[0]));
    c.args(&argv[1..]);
    for (k, v) in env {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    if !ctx.inherit_stdio {
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    let mut child = c.spawn().map_err(|e| Error::not_run(&argv[0], &e))?;
    let copy = |r: Option<Box<dyn Read + Send>>, sink: ui::Sink| {
        r.map(|mut r| {
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    ui::write(&sink, &String::from_utf8_lossy(&buf[..n]));
                }
            })
        })
    };
    let t1 = copy(
        child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
        ctx.stdout.clone(),
    );
    let t2 = copy(
        child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
        ctx.stderr.clone(),
    );
    let status = loop {
        if let Some(st) = child
            .try_wait()
            .map_err(|e| Error::io("wait for the command", &e))?
        {
            break st;
        }
        if let Some(sig) = ctx.stopped() {
            signals::terminate(child.id());
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(ctx.poll);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::cancelled(sig));
        }
        std::thread::sleep(ctx.poll);
    };
    for t in [t1, t2].into_iter().flatten() {
        let _ = t.join();
    }
    Ok(exit_of(status))
}

fn exit_of(st: std::process::ExitStatus) -> u8 {
    if let Some(c) = st.code() {
        return exit_code(c);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(s) = st.signal() {
            return u8::try_from(128 + s).unwrap_or(exit::INTERNAL);
        }
    }
    exit::INTERNAL
}

/// A command's exit code as ours: never 0 for a failure (Windows codes are 32-bit, so 256 or an
/// NTSTATUS would wrap to 0); a Windows Ctrl-C exit (`STATUS_CONTROL_C_EXIT`) is 130.
fn exit_code(c: i32) -> u8 {
    const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013Au32 as i32;
    match c {
        STATUS_CONTROL_C_EXIT => exit::SIGINT,
        0 => exit::PASS,
        c => match (c & 0xff) as u8 {
            0 => exit::INTERNAL,
            b => b,
        },
    }
}

/// Interactive: the address, then the log until Ctrl-C.
fn follow(out: &Out<'_>, client: &Client<'_>, inst: &Instance, ui: &mut Ui) -> Result<u8> {
    let ctx = out.ctx;
    show_addresses(ui, inst);
    ui.status("Following the server log; Ctrl-C stops the server and removes it");
    ui.end_block();
    let color = ctx.style().color;
    let mut from = inst.log_offset;
    loop {
        client.logs(&inst.id, from, true, &mut |ev| {
            let text = ev.text.trim_end_matches(['\n', '\r']);
            out.err(&if color {
                format!("{text}\n")
            } else {
                format!("{}\n", strip_ansi(text))
            });
            from = Some(ev.next);
            Ok(true)
        })?;
        if let Some(sig) = ctx.stopped() {
            return Err(Error::cancelled(sig));
        }
        let now = client.instance(&inst.id)?;
        if !now.is_live() {
            return Err(Error::new(
                code::GUEST_CRASHED,
                format!("The server stopped ({})", now.state),
            ));
        }
        std::thread::sleep(ctx.poll);
    }
}

/// `propel box start`.
pub fn start(out: &Out<'_>, args: &StartArgs) -> Result<u8> {
    let plan = Plan::from_args(&args.server, true, out.ctx)?;
    let mut ui = out.progress();
    ui.header(&out.ctx.version);
    let mut s = Session::new(out, plan);
    let (result, failed) = outcome(out.ctx, s.up(&mut ui).map(|()| exit::PASS));
    if result.is_err() {
        s.cleanup(&mut ui, failed);
        s.retain(&mut ui, &result);
        ui.end_view();
        return result;
    }
    s.retain(&mut ui, &result);
    // Stopped before it said where the box is: the box goes, as after any stopped start.
    if let Some(sig) = out.ctx.stopped() {
        s.cleanup(&mut ui, false);
        ui.end_view();
        return Err(Error::cancelled(sig));
    }
    let inst = s.instance.clone().expect("spawned");
    let name = inst.handle().to_owned();
    let addr = inst.address().unwrap_or("").to_owned();
    if out.json {
        s.summary["ok"] = json!(true);
        out.json_out(&s.summary);
    } else {
        ui.info("Name", &name);
        show_addresses(&mut ui, &inst);
        ui.end_block();
        ui.status(&format!("propel box exec {name} \"list\""));
        ui.status(&format!("propel box stop {name}"));
        ui.end_view();
        out.line(&format!("{name} {addr}"));
    }
    Ok(exit::PASS)
}

#[cfg(test)]
mod tests;
