//! `propel box snapshot BOX [--name NAME] [--stop]`: saves what a running box has become, to start new
//! servers from (`--from NAME`, [`crate::saved`]).
//!
//! **Files, not memory.** What is saved is the server directory without what the runtime or the server
//! makes again (`PACK`), and a recipe that puts it back ([`recipe`]). So it doesn't expire, it starts
//! with another jar of the user's plugin, and any later runtime can build it. A box's memory can do
//! neither: the old plugin runs in it.
//!
//! **The recipe** ([`recipe`]) is the one that the box was started with, which its start kept
//! ([`crate::saved::Store::keep_recipe`]), but for the files, with the box's `server.properties`
//! ([`settings`]) and with the server's build pinned ([`pin`]). Its warmup commands are left out: what
//! they did is saved. Without it (another machine started the box, or an older Propel Box) the server and
//! its memory are asked for, and the rest, such as Java options, isn't in it, which is said.
//!
//! **While it runs** ([`quietly`]): `save-off` and `save-all flush`, so that the worlds are whole and
//! stay so while they are packed in the box, then `save-on`; only then they are fetched. If saving
//! was off before, it stays off. Killed in between (SIGKILL), it leaves saving off and a mark in the
//! box: the next `snapshot` of that box turns it on again, as does `propel box reset`. What a plugin has
//! only in memory isn't in the files. A database that is open is mostly copied well (LuckPerms' H2 and
//! CoreProtect's SQLite were), but it may be halfway through a change, so it is named.
//!
//! **`--stop`** ends the server as its console's `stop` does: each plugin's `onDisable` runs, and all is
//! saved and closed. The runtime ends a box whose JVM exits, and its files are in its memory. So a
//! small agent ([`HOLD`]) is loaded before, with the JDK that every box has, and keeps the JVM in its
//! shutdown until the files are out.
//!
//! **Nothing is stopped or replaced before it is known to work.** With `--stop` all is done once with
//! the running server first ([`How::Trial`]): that finds what doesn't fit, names that this disk can't
//! have, and a recipe that can't be built. Each copy's recipe is built here before it gets its name. If
//! something fails after the stop all the same, the box stays, and the same command works again for
//! [`KEPT`] ([`Down`]); the archive may then wait in `/run`, too, where the server no longer writes.
//!
//! **What isn't in it is said:** what [`crate::tree::unpack`] leaves out, and programs, as the runtime
//! makes no file of a recipe executable. Files that a recipe can't have, or beyond the [`MAX_FILES`] that
//! fit beside the world (whole folders, those with the most files), are saved, but beside the server's
//! ([`saved::LEFT_OUT`]).
//!
//! `--json`: `{name, box, server, path, files, bytes, saved_at, stopped, warnings}`. An error's `details`
//! have `server` (`running`, `stopping`, `stopped`), once stopped `files_kept_s`, and
//! `saving: "off"` when that couldn't be turned on again.

use super::cp::{Guest, STEP, Scratch, Stage, WORK, broke_off, failed, full, on_archive};
use super::{Out, find_box};
use crate::api::{ExecRequest, Snapshot};
use crate::cli::SnapshotArgs;
use crate::error::{Error, Result, code, exit};
use crate::recipe::{self, Layers, MAX_FILES, RECIPE, SERVER_JAR};
use crate::saved::{self, LEFT_OUT, Over, SERVER, Saved, Store};
use crate::tree::{self, Sum};
use crate::ui::Ui;
use crate::units;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use toml::{Table, Value};

/// How long the server may take to save its worlds, or to stop.
const SAVE: Duration = Duration::from_secs(120);
/// The same before it is stopped, which saves them anyway.
const TRIAL_SAVE: Duration = Duration::from_secs(30);

/// How long [`HOLD`] keeps the files of a stopped server.
const KEPT: Duration = Duration::from_secs(15 * 60);

/// The port that the runtime gives every server.
const PORT: &str = "25565";

/// The agent that keeps a stopping JVM.
const HOLD: &str = include_str!("Hold.java");
/// Where it is in the box, and where the mark of [`quietly`] is.
const HELD: &str = "/tmp/propel-box-hold";
const MARK: &str = "/tmp/propel-box-save-off";

/// Loads [`HOLD`], $2, into the server's JVM, by way of the folder $1; once is enough.
const ARM: &str = r#"[ ! -e "$1/armed" ] || exit 0
rm -rf -- "$1"; mkdir -m 700 -- "$1" && cd -- "$1" && printf %s "$2" > Hold.java || exit
PATH=$PATH:/opt/jdk/bin
small='-J-Xmx64m -J-XX:+UseSerialGC -J-XX:TieredStopAtLevel=1'
javac $small Hold.java && echo 'Agent-Class: Hold' > manifest &&
jar $small --create --file hold.jar --manifest manifest Hold.class || exit
for p in /proc/[0-9]*; do
  case $(readlink "$p/exe") in */java) pid=${p#/proc/}; break; esac
done
said=$(jcmd $small "$pid" JVMTI.agent_load "$1/hold.jar" "$1")
case $said in *"return code: 0"*) : > armed ;; *) printf '%s\n' "$said" >&2; exit 1; esac"#;

/// Waits up to $2 tenths of a second for the file `stopped` in the folder $1, where [`HOLD`] writes when
/// the server had stopped. Says how many seconds ago that was, or nothing.
const WAIT: &str = r#"n=0
until [ -e "$1/stopped" ]; do
  [ "$n" -lt "$2" ] || exit 0
  n=$((n + 1)); sleep 0.1
done
now=$(date +%s); at=$(cat "$1/stopped"); echo $((now - ${at:-$now}))"#;

/// Notes in the folder $1 that the server is told to stop; and says `asked` if it was.
const ASK: &str = r#": > "$1/asked""#;
const ASKED: &str = r#"[ ! -e "$1/asked" ] || echo asked"#;

/// Which Fabric loader is there.
const LOADER: &str = "ls libraries/net/fabricmc/fabric-loader 2>/dev/null; :";

/// Makes the file $1; says `there` if it was.
const SET_MARK: &str = r#"if [ -e "$1" ]; then echo there; else : > "$1"; fi"#;
const NO_MARK: &str = r#"rm -f -- "$1""#;

/// Packs the server directory, without what is made again and what the recipe has. $1: the server jar,
/// or empty: not that; $2: `measure` to say only how large the archive is. Exits 1 when files changed
/// meanwhile.
const PACK: &str = on_archive!(
    r#"jar=$1 measure=$2; shift 2
for f in * .[!.]*; do
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then continue; fi
  case $f in
    cache | crash-reports | debug | libraries | logs | lost+found | versions | .console_history) ;;
    .fabric | .mixin.out | .paper-remapped | .propel* | eula.txt | server.properties) ;;
    paper.jar) [ -z "$jar" ] || set -- "$@" "./$f" ;;
    *) set -- "$@" "./$f" ;;
  esac
done
set -- --exclude '*/session.lock' --exclude './plugins/.paper-remapped' --exclude './plugins/spark/tmp' "$@"
if [ "$measure" ]; then tar -c -z -f - "$@" | wc -c; exit; fi
tar -c -z -f "$d/archive" "$@"
s=$?
[ "$s" -le 1 ] || exit "$s"
wc -c < "$d/archive"
exit "$s""#
);

/// `propel box snapshot`.
pub fn snapshot(out: &Out<'_>, a: &SnapshotArgs) -> Result<u8> {
    let started = Instant::now();
    let store = Store::of(out.ctx)?;
    if let Some(n) = &a.name {
        saved::name(n)?;
    }
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &a.target)?;
    let name = saved::name(a.name.as_deref().unwrap_or(inst.handle()))?;
    let snap = client.snapshots()?.into_iter().find(|s| s.id == inst.snapshot);
    let snap = snap.unwrap_or_default();
    let kept = inst.snapshot_name.as_deref().and_then(|n| store.kept_recipe(n));
    if snap.guest.server.kind == "velocity" {
        return Err(Error::invalid(format!(
            "{} is a Velocity proxy: it has no world to save",
            inst.handle()
        ))
        .with_hint(format!(
            "'propel box cp {}:plugins ./plugins' takes its plugins",
            inst.handle()
        )));
    }
    if kept.is_none() && snap.guest.server.kind.is_empty() {
        return Err(Error::not_found(format!(
            "The runtime doesn't say what server {} is",
            inst.handle()
        )));
    }
    let old = store.find(name);
    let over = if a.yes {
        Over::Any
    } else {
        Over::Only(store.mark(name))
    };
    if let Some(old) = old {
        out.confirm(
            &format!("{name} is there already ({}). Replace it?", about(&old)),
            a.yes,
        )?;
    }

    let what = if a.stop { "Stopping and saving" } else { "Saving" };
    let guest = Guest {
        ctx: out.ctx,
        client: &client,
        id: &inst.id,
        name: inst.handle(),
        job: "Saving",
        spinner: ui.spin(&format!("{what} {}", inst.handle())),
    };
    let mut state = State::default();
    let of = Of {
        store: &store,
        name,
        snap: &snap,
        kept: kept.as_ref(),
    };
    let took = take(&guest, &of, &over, a.stop, &mut state);
    guest.spinner.finish();
    let mut took = match took {
        Ok(took) => took,
        Err(e) => return Err(state.explain(out, &mut ui, inst.handle(), a.stop, e)),
    };
    if state.saving_off {
        let (what, help) = saving_off(inst.handle());
        took.warnings.push(format!("{what}: {help}"));
    }
    if a.stop {
        let what = if took.lost {
            Some("some of its files aren't here".to_owned())
        } else {
            super::manage::end(&client, &inst).err().map(|e| e.message)
        };
        took.warnings
            .extend(what.map(|why| format!("Didn't remove {}: {why}", inst.handle())));
    }

    let s = &took.saved;
    let dir = store.dir(name);
    if out.json {
        out.json_out(&json!({
            "name": s.name, "box": s.from, "server": s.server, "path": dir, "files": s.files,
            "bytes": s.bytes, "saved_at": s.saved_at, "stopped": a.stop, "warnings": took.warnings,
        }));
        return Ok(exit::PASS);
    }
    for w in &took.warnings {
        ui.warning(w);
    }
    let ended = if a.stop { ", and stopped it" } else { "" };
    ui.success(
        &format!(
            "Saved {} as {name} ({} files, {}){ended}",
            s.from,
            s.files,
            units::human_bytes(s.bytes)
        ),
        Some(started.elapsed()),
    );
    if !a.stop {
        ui.detail("Plugin data is as the plugins last wrote it; with --stop they write all they have first");
    }
    ui.detail(&format!(
        "'propel box start --from {name}' starts a server from it"
    ));
    ui.end_view();
    Ok(exit::PASS)
}

/// `saved 2h05m ago from lab, 14.2 MiB`.
pub fn about(s: &Saved) -> String {
    if s.damaged {
        return "what it is can't be read".to_owned();
    }
    format!(
        "saved {} ago from {}, {}",
        age(s),
        s.from,
        units::human_bytes(s.bytes)
    )
}

/// How long ago it was saved, for people.
pub fn age(s: &Saved) -> String {
    let now = units::rfc3339(SystemTime::now());
    super::cache::ago(Some(&s.saved_at), super::cache::nanos(&now).unwrap_or_default())
}

struct Took {
    saved: Saved,
    warnings: Vec<String>,
    /// Whether a file isn't in it that is in the box.
    lost: bool,
}

/// What is saved: the box's snapshot and kept recipe, and as what.
struct Of<'a> {
    store: &'a Store,
    name: &'a str,
    snap: &'a Snapshot,
    kept: Option<&'a Table>,
}

/// What the box is like now, for when something fails.
#[derive(Default)]
struct State {
    /// Set once `stop` is sent.
    down: Option<Down>,
    /// Its saving couldn't be turned on again.
    saving_off: bool,
}

/// A server that was told to stop.
enum Down {
    Stopping,
    /// It had stopped `ago` before `seen`.
    Stopped {
        ago: Duration,
        seen: Instant,
    },
}

impl State {
    /// `e` with what it means for the box, which people read first.
    fn explain(&self, out: &Out<'_>, ui: &mut Ui, name: &str, stop: bool, mut e: Error) -> Error {
        if self.saving_off {
            let (what, help) = saving_off(name);
            ui.warning(&what);
            ui.detail(&help);
            e = e.add_details(json!({"saving": "off"}));
            if out.json {
                e.hint = Some(format!("{what}: {help}"));
            }
        }
        let again = "run the same command again";
        let (what, help, details) = match &self.down {
            None if !stop => return e,
            None => {
                let what = format!("{name} goes on running: nothing was stopped or changed");
                return e.with_detail(what).add_details(json!({"server": "running"}));
            }
            Some(Down::Stopping) => (
                format!("The server of {name} is stopping, and nothing is saved yet"),
                format!(
                    "Its files stay for {} once it has stopped: {again}",
                    units::human_duration(KEPT)
                ),
                json!({"server": "stopping"}),
            ),
            Some(Down::Stopped { ago, seen }) => {
                let left = KEPT.saturating_sub(*ago + seen.elapsed()).as_secs();
                (
                    format!("The server of {name} has stopped, and nothing is saved yet"),
                    format!(
                        "Its files stay for another {}: {again}",
                        units::human_age(Duration::from_secs(left))
                    ),
                    json!({"server": "stopped", "files_kept_s": left}),
                )
            }
        };
        ui.warning(&what);
        ui.detail(&help);
        if out.json {
            e.hint = Some(format!("{what}. {help}"));
        }
        e.add_details(details)
    }
}

/// That automatic saving is off, and how to turn it on.
fn saving_off(name: &str) -> (String, String) {
    (
        format!("Automatic saving of {name} is still off"),
        format!("'propel box exec {name} save-on' turns it on"),
    )
}

/// How a box is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// It goes on.
    Running,
    /// Only to see that it works, before the server is stopped.
    Trial,
    /// Its server has stopped.
    Stopped,
}

/// Saves the box.
fn take(guest: &Guest<'_>, of: &Of<'_>, over: &Over, stop: bool, state: &mut State) -> Result<Took> {
    of.store.tidy();
    // Before the box is touched: whether there is a place for it.
    let new = of.store.begin(guest.id, guest.name)?;
    let how = if stop { How::Stopped } else { How::Running };
    if stop {
        // An earlier one of these may have stopped it already, or it is just stopping.
        let asked = guest.done("look at its server", ASKED, [HELD.to_owned()], STEP)?;
        if asked.trim().is_empty() || !goes_down(guest, state, SAVE)? {
            state.down = None;
            guest.spinner.substatus("trying it first");
            let flushed = console(guest, "save-all flush", Some(SAVED), TRIAL_SAVE);
            if let Err(e) = flushed
                && !unsaid(&e)
            {
                return Err(e);
            }
            let trial = new.dir.join("trial");
            let took = copy(guest, of, &trial, How::Trial, state)?;
            if took.lost {
                let mut e = Error::invalid("This disk can't have some of its files");
                e.detail = took.warnings;
                return Err(
                    e.with_hint("Give them other names, or save it without --stop: then the box stays")
                );
            }
            std::fs::remove_dir_all(&trial).map_err(|e| Error::io(trial.display(), &e))?;
            stop_server(guest, state)?;
        }
    }
    let took = copy(guest, of, &new.dir, how, state)?;
    of.store.put(&new, &took.saved, over)?;
    Ok(took)
}

/// Copies the box into the folder `dir`, as a saved server but for its `saved.json`.
fn copy(guest: &Guest<'_>, of: &Of<'_>, dir: &Path, how: How, state: &mut State) -> Result<Took> {
    let mut warnings = Vec::new();
    let props = guest.done("read its server.properties", "cat server.properties", [], STEP)?;
    let props = properties(&props);
    let loader = match of.snap.guest.server.kind.as_str() {
        "fabric" => guest.done("look at its Fabric", LOADER, [], STEP)?,
        _ => String::new(),
    };
    if of.kept.is_none() {
        warnings.push(format!(
            "The recipe that {} was started with isn't here: its server, memory and server.properties \
             are saved, but no Java options or other settings",
            guest.name
        ));
    }
    let mut base = of.kept.cloned().unwrap_or_else(|| unknown(of.snap));
    let jar = base.get("server").and_then(|s| s.get("jar")?.as_str());
    let jar = jar.map(PathBuf::from);

    let (scratch, f) = Scratch::new(guest.ctx)?;
    {
        let packed = if how == How::Running {
            quietly(guest, state, || pack(guest, jar.is_some(), how))?
        } else {
            pack(guest, jar.is_some(), how)?
        };
        warnings.extend(packed.note);
        guest.receive(&packed.stage, f, packed.len)?;
    }
    let server = dir.join(SERVER);
    let unpacked = tree::unpack(&scratch.0, &server, &|| guest.ctx.check_stopped()).map_err(|mut e| {
        // It may be more than one folder that has them.
        e.hint = (e.hint).map(|_| format!("'propel box cp {}:FOLDER .' copies one folder", guest.name));
        e
    })?;
    if let Some(jar) = &jar {
        own_jar(guest, &server, jar, &base)?;
    }
    let level = level(&props);
    let mut left = unpacked.skipped;
    let files = beside(dir, level, &mut left)?;
    if how == How::Running {
        warnings.extend(databases(&server, &files));
    }
    let has_level = server.join(level).is_dir();
    if !has_level {
        warnings.push(format!("There is no world {level:?} in {}", guest.name));
    }
    warnings.extend(left.iter().map(|l| format!("Left out {l}")));
    if dir.join(LEFT_OUT).is_dir() {
        let kept = of.store.dir(of.name).join(LEFT_OUT);
        warnings.push(format!("Those files are in {}, for yourself", kept.display()));
    }
    let programs = unpacked.programs.iter().map(|p| tree::slashed(p));
    let programs: Vec<String> = programs.filter(|p| files.others.contains(p)).collect();
    if !programs.is_empty() {
        warnings.push(format!(
            "Not executable on a new server, which a plugin that runs them has to change: {}",
            some(&programs)
        ));
    }
    let warmup = base
        .get("snapshot")
        .and_then(|s| s.get("warmup")?.as_array())
        .is_some_and(|w| !w.is_empty());
    if warmup {
        warnings.push(format!(
            "Left out the recipe's warmup commands: what they did is saved. If one has to run each \
             time, add it in {}",
            of.store.recipe(of.name).display()
        ));
    }
    let loader = loader.trim();
    if let Some(s) = base.get_mut("server").and_then(Value::as_table_mut) {
        if !pin(s, of.snap, loader) {
            warnings.push("Which Fabric loader it has isn't known: a new server gets the newest".into());
        }
        s.insert("properties".into(), settings(&props, &mut warnings).into());
    }
    let mut sum = size(&server)?;
    if dir.join(LEFT_OUT).is_dir() {
        let more = size(&dir.join(LEFT_OUT))?;
        sum.files += more.files;
        sum.bytes += more.bytes;
    }
    let own = |k: &str| base.get("server").is_some_and(|s| s.get(k).is_some());
    let type_ = base.get("server").and_then(|s| s.get("type")?.as_str());
    let label = type_.filter(|_| !own("jar") && !own("url"));
    let label = label.map_or_else(|| of.snap.server(), str::to_owned);
    let t = recipe(base, of.name, has_level.then_some(level), &files);
    let text = toml::to_string(&t).map_err(|e| Error::internal(format!("write the recipe: {e}")))?;
    let file = dir.join(RECIPE);
    let text = format!(
        "# {}, saved from the box {} by 'propel box snapshot'\n{text}",
        of.name, guest.name
    );
    std::fs::write(&file, text).map_err(|e| Error::io(file.display(), &e))?;
    guest.spinner.substatus("looking whether a server starts from it");
    let layers = Layers {
        recipe: Some(file),
        ..Layers::default()
    };
    recipe::build(&layers, &guest.ctx.temp).map_err(|mut e| {
        e.message = format!("No server would start from this copy: {}", e.message);
        e
    })?;
    guest.ctx.check_stopped()?;
    let saved = Saved {
        name: of.name.to_owned(),
        from: guest.name.to_owned(),
        server: label,
        saved_at: units::rfc3339(SystemTime::now()),
        files: sum.files,
        bytes: sum.bytes,
        damaged: false,
    };
    Ok(Took {
        saved,
        warnings,
        lost: unpacked.lost,
    })
}

/// An archive that waits in the box.
struct Packed<'g, 'a> {
    stage: Stage<'g, 'a>,
    len: u64,
    /// What to say about it.
    note: Option<String>,
}

/// Packs the server directory in the box, with the server's jar if `jar`.
fn pack<'g, 'a>(guest: &'g Guest<'a>, jar: bool, how: How) -> Result<Packed<'g, 'a>> {
    let what = format!("pack the files of {}", guest.name);
    let jar = if jar { SERVER_JAR } else { "" };
    let args = |stage: &Stage<'_, '_>, measure: &str| [stage.dir.clone(), jar.to_owned(), measure.to_owned()];
    let hint = "Copy its folders one at a time with 'propel box cp', or remove what is large and can be made \
                again. A new box can have more room: tmp_mib under [vm] in its recipe (default 256)";
    if how == How::Trial {
        let stage = Stage::new(guest, None);
        let free = stage.open()?.tmp;
        let need = guest.done(&what, PACK, args(&stage, "measure"), WORK)?;
        let need: u64 = need.trim().parse().map_err(|_| broke_off())?;
        // It may write a little more until it has stopped.
        if let Some(free) = free
            && need + need / 8 > free
        {
            return Err(Error::invalid(format!(
                "Packed, its files take {}, and {} has {} for that in its /tmp",
                units::human_bytes(need),
                guest.name,
                units::human_bytes(free)
            ))
            .with_hint(hint));
        }
    }
    // The server that has stopped writes nothing to /run any more.
    let places: &[&str] = if how == How::Stopped {
        &["/tmp", "/run"]
    } else {
        &["/tmp"]
    };
    let mut tried = places.iter();
    loop {
        let stage = Stage::at(guest, tried.next().copied().unwrap_or("/tmp"));
        stage.open()?;
        let r = guest.run(&what, PACK, args(&stage, ""), WORK)?;
        if full(&r) {
            if tried.len() > 0 {
                continue;
            }
            return Err(failed(&what, &r).with_hint(hint));
        }
        let len = match (r.status, r.stdout.trim().parse::<u64>()) {
            (0 | 1, Ok(len)) => len,
            (0, Err(_)) => return Err(broke_off()),
            _ => return Err(failed(&what, &r)),
        };
        let note = (r.status == 1).then(|| changed(&r.stderr));
        return Ok(Packed { stage, len, note });
    }
}

/// Whether the server's files wait for us, for up to `most`.
fn stopped(guest: &Guest<'_>, most: Duration) -> Result<Option<Down>> {
    let tenths = (most.as_millis() / 100).to_string();
    let said = guest.done("look at its server", WAIT, [HELD.to_owned(), tenths], STEP)?;
    if said.trim().is_empty() {
        return Ok(None);
    }
    let ago = said.trim().parse().map_err(|_| broke_off())?;
    Ok(Some(Down::Stopped {
        ago: Duration::from_secs(ago),
        seen: Instant::now(),
    }))
}

/// Whether the server that was told to stop has done so `within` that time.
fn goes_down(guest: &Guest<'_>, state: &mut State, within: Duration) -> Result<bool> {
    guest.spinner.substatus("the server is stopping");
    state.down = Some(Down::Stopping);
    let end = Instant::now() + within;
    loop {
        if let Some(down) = stopped(guest, Duration::from_secs(3))? {
            state.down = Some(down);
            return Ok(true);
        }
        guest.ctx.check_stopped()?;
        if Instant::now() > end {
            return Ok(false);
        }
    }
}

/// Ends the server in the ordinary way, but keeps the box.
fn stop_server(guest: &Guest<'_>, state: &mut State) -> Result<()> {
    let what = "get ready to keep the files of a stopped server";
    guest.spinner.substatus("getting ready");
    guest.done(what, ARM, [HELD.to_owned(), HOLD.to_owned()], STEP)?;
    guest.done(what, ASK, [HELD.to_owned()], STEP)?;
    guest.ctx.check_stopped()?;
    state.down = Some(Down::Stopping);
    let asked = console(guest, "stop", None, SAVE);
    // Without an answer it may be stopping all the same.
    let within = if asked.is_ok() { SAVE } else { Duration::ZERO };
    if goes_down(guest, state, within)? {
        return Ok(());
    }
    asked?;
    Err(Error::new(
        code::TIMEOUT,
        format!(
            "The server of {} didn't stop within {}",
            guest.name,
            units::human_duration(SAVE)
        ),
    )
    .with_hint(format!("'propel box logs {}' shows what it is doing", guest.name)))
}

/// What the server says once its worlds are saved.
const SAVED: &str = "Saved the game";

/// Whether the server just didn't say what was expected.
fn unsaid(e: &Error) -> bool {
    matches!(e.code.as_str(), code::EXPECT_NOT_MATCHED | code::TIMEOUT)
}

/// A console line, and what the server said to it.
fn console(guest: &Guest<'_>, line: &str, expect: Option<&str>, within: Duration) -> Result<Vec<String>> {
    let req = ExecRequest {
        line: line.to_owned(),
        expect: expect.map(str::to_owned),
        timeout_ms: units::millis(within),
    };
    guest.client.exec(guest.id, &req).map(|r| r.lines)
}

/// Does `work` while the worlds' files stay as they are, saved just before. Saving goes on afterwards as
/// it was, whatever happened; `state` says if it doesn't.
fn quietly<T>(guest: &Guest<'_>, state: &mut State, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let marked = guest.done("take a note", SET_MARK, [MARK.to_owned()], STEP)?;
    let said = console(guest, "save-off", None, SAVE);
    // Off by someone else, unless one of these was killed. Without an answer it may be off now.
    let off = |said: &Vec<String>| said.iter().any(|l| l.contains("Saving is already turned off"));
    let was_on = marked.trim() == "there" || !said.as_ref().is_ok_and(off);
    let done = said
        .and_then(|_| console(guest, "save-all flush", Some(SAVED), SAVE))
        .map_err(|mut e| {
            if unsaid(&e) {
                e = Error::new(
                    "flush_failed",
                    format!("The server of {} didn't save its worlds", guest.name),
                )
                .with_hint("--stop saves them by stopping the server");
            }
            e
        })
        .and_then(|_| work());
    // After a stop signal, too.
    guest.client.calmly(|| {
        if was_on && console(guest, "save-on", None, SAVE).is_err() {
            // The mark stays, for the next one to turn it on.
            state.saving_off = true;
        } else {
            let _ = guest.done("remove a note", NO_MARK, [MARK.to_owned()], STEP);
        }
    });
    done
}

/// The first few of `names`, for people.
fn some(names: &[String]) -> String {
    const MOST: usize = 5;
    let first = names.iter().take(MOST);
    let first: Vec<String> = first
        .map(|n| n.chars().filter(|c| !c.is_control()).collect())
        .collect();
    let mut some = first.join(", ");
    if names.len() > MOST {
        some.push_str(&format!(" and {} more", names.len() - MOST));
    }
    some
}

/// What `tar` says of files that changed while it read them, by name.
fn changed(stderr: &str) -> String {
    let names: Vec<String> = stderr
        .lines()
        .filter_map(|l| Some(l.split_once("./")?.1.split_once(": ")?.0.to_owned()))
        .collect();
    let some = if names.is_empty() {
        "some files".to_owned()
    } else {
        some(&names)
    };
    format!("Changed while it was copied, so maybe not whole: {some}")
}

/// What Java skips before a key and around its `=`.
const BLANK: [char; 3] = [' ', '\t', '\x0c'];

/// The entries of a `server.properties`, as Java reads one: `=`, `:` or a blank ends a key, `\` at a line's
/// end goes on in the next, and before a character it takes away its meaning or gives it another.
fn properties(text: &str) -> BTreeMap<String, String> {
    let text = text.replace("\r\n", "\n");
    let mut out = BTreeMap::new();
    let mut lines = text.split(['\n', '\r']).map(|l| l.trim_start_matches(BLANK));
    while let Some(line) = lines.next() {
        if line.starts_with(['#', '!']) || line.is_empty() {
            continue;
        }
        let mut line = line.to_owned();
        while (line.len() - line.trim_end_matches('\\').len()) % 2 == 1 {
            line.pop();
            let Some(next) = lines.next() else { break };
            line.push_str(next);
        }
        let mut escaped = false;
        let ends = |c: char| {
            let ends = !escaped && (matches!(c, '=' | ':') || BLANK.contains(&c));
            escaped = c == '\\' && !escaped;
            ends
        };
        let (key, value) = line.split_at(line.find(ends).unwrap_or(line.len()));
        let value = value.trim_start_matches(BLANK);
        let value = value.strip_prefix(['=', ':']).unwrap_or(value);
        out.insert(unescaped(key), unescaped(value.trim_start_matches(BLANK)));
    }
    out
}

/// `s` of a `.properties` file without its `\`.
fn unescaped(s: &str) -> String {
    // UTF-16, as `\u` gives one half of an emoji.
    let mut out: Vec<u16> = Vec::new();
    let mut rest = s.chars();
    while let Some(mut c) = rest.next() {
        if c == '\\' {
            c = match rest.next() {
                Some('t') => '\t',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('f') => '\x0c',
                Some('u') => {
                    let hex = rest
                        .as_str()
                        .get(..4)
                        .and_then(|h| u16::from_str_radix(h, 16).ok());
                    if let Some(unit) = hex {
                        out.push(unit);
                        rest.nth(3);
                    }
                    continue;
                }
                Some(c) => c,
                None => break,
            };
        }
        out.extend(c.encode_utf16(&mut [0; 2]).iter());
    }
    String::from_utf16_lossy(&out)
}

/// The value `v` as a recipe has it: the runtime writes it into the file as it is, so what means
/// something else there has its `\`.
fn escaped(v: &str) -> String {
    let mut out = String::new();
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0c' => out.push_str("\\f"),
            ' ' if out.is_empty() => out.push_str("\\ "),
            c => out.push(c),
        }
    }
    out
}

/// The folder of the main world, if `props` name one that can be.
fn level(props: &BTreeMap<String, String>) -> &str {
    let level = props.get("level-name").filter(|l| {
        let one = !l.is_empty() && !l.contains('/');
        one && recipe::server_path(l).as_deref() == Some(l)
    });
    level.map_or("world", String::as_str)
}

/// The `[server.properties]` of a recipe for the box's `props`. What it can't have is said.
fn settings(props: &BTreeMap<String, String>, warnings: &mut Vec<String>) -> Table {
    let mut out = Table::new();
    for (k, v) in props {
        let refused = match k.as_str() {
            "server-port" if v == PORT => continue,
            "server-port" => Some("Propel gives every server its port"),
            "level-name" if level(props) != v => Some("that is no folder's name"),
            // The runtime writes a key as it is, too.
            _ if k.is_empty() || k.contains(['=', ':', '\\', '\n', '\r']) || k.contains(BLANK) => {
                Some("a recipe can't name it")
            }
            _ => None,
        };
        if let Some(why) = refused {
            warnings.push(format!("Left out {k}={v} of server.properties: {why}"));
            continue;
        }
        out.insert(k.clone(), recipe::prop_value(&escaped(v)));
    }
    out
}

/// The recipe of a box whose own isn't known: what the runtime says.
fn unknown(snap: &Snapshot) -> Table {
    let g = &snap.guest.server;
    let mut server = Table::new();
    server.insert("type".into(), snap.server().into());
    server.insert("eula".into(), true.into());
    // A jar of one's own has no build.
    if matches!(g.kind.as_str(), "paper" | "vanilla") && g.build.is_none() {
        server.insert("type".into(), g.kind.clone().into());
        server.insert("jar".into(), SERVER_JAR.into());
    }
    let mut t = Table::new();
    t.insert("server".into(), server.into());
    let f = &snap.fingerprint;
    if f.memory_mib > 0 {
        let mut vm = Table::new();
        vm.insert(
            "memory_mib".into(),
            Value::Integer(f.memory_mib.try_into().unwrap_or(i64::MAX)),
        );
        vm.insert("vcpus".into(), Value::Integer(f.vcpus.into()));
        t.insert("vm".into(), vm.into());
    }
    t
}

/// Makes `server`, a recipe's, name exactly what the box runs. `loaders`: the Fabric ones in it, a line
/// each. Whether that could be told.
fn pin(server: &mut Table, snap: &Snapshot, loaders: &str) -> bool {
    let g = &snap.guest.server;
    if server.contains_key("jar") {
        server.insert("jar".into(), format!("{SERVER}/{SERVER_JAR}").into());
        server.remove("sha256"); // was for [`own_jar`]
        return true;
    }
    if server.contains_key("url") || g.kind.is_empty() {
        return true;
    }
    let mut kind = snap.server();
    let mut known = true;
    if g.kind == "fabric" && g.loader.is_none() {
        let was = server.get("type").and_then(Value::as_str).unwrap_or_default();
        if !loaders.is_empty() && loaders.lines().count() == 1 {
            kind = format!("{kind}+{loaders}");
        } else if was.starts_with(&format!("{kind}+")) {
            kind = was.to_owned();
        } else {
            known = false;
        }
    }
    server.insert("type".into(), kind.into());
    known
}

/// Puts the jar of one's own that the box runs into `server`. Once the runtime has patched a Paper there,
/// the box doesn't have it any more: then it is the one at `jar` here, if it is still the same.
fn own_jar(guest: &Guest<'_>, server: &Path, jar: &Path, base: &Table) -> Result<()> {
    let to = server.join(SERVER_JAR);
    if to.is_file() {
        return Ok(());
    }
    let sha = base.get("server").and_then(|s| s.get("sha256")?.as_str());
    let same = jar.is_absolute()
        && sha.is_some()
        && crate::inputs::sha256_file(jar)
            .ok()
            .map(|(sha, _)| sha)
            .as_deref()
            == sha;
    if !same {
        return Err(Error::not_found(format!(
            "{} runs a server jar of your own, and it isn't in the box any more",
            guest.name
        ))
        .with_hint(if jar.is_absolute() {
            format!("Put it back to {}, as it was at the start", jar.display())
        } else {
            "Save it on the machine that started it".to_owned()
        }));
    }
    std::fs::copy(jar, &to)
        .map(drop)
        .map_err(|e| Error::io(jar.display(), &e))
}

/// `base` as the recipe of the saved server: with its files, and without what was only for the box.
fn recipe(mut base: Table, name: &str, level: Option<&str>, files: &Files) -> Table {
    if let Some(s) = base.get_mut("snapshot").and_then(Value::as_table_mut) {
        s.remove("warmup");
    }
    base.insert("name".into(), name.into());
    for key in &files.jars {
        base.insert(
            (*key).into(),
            Value::Array(vec![format!("{SERVER}/{key}").into()]),
        );
    }
    if let Some(level) = level {
        let mut world = Table::new();
        world.insert("path".into(), format!("{SERVER}/{level}").into());
        base.insert("world".into(), world.into());
    }
    let entry = |dest: &String| {
        let mut f = Table::new();
        f.insert("src".into(), format!("{SERVER}/{dest}").into());
        f.insert("dest".into(), dest.clone().into());
        Value::Table(f)
    };
    if !files.others.is_empty() {
        base.insert(
            "files".into(),
            Value::Array(files.others.iter().map(entry).collect()),
        );
    }
    base
}

/// What a saved server has beside its main world.
#[derive(Debug, Default)]
struct Files {
    /// Which of `plugins` and `mods` have jars right in them.
    jars: Vec<&'static str>,
    /// All others, `/`-separated.
    others: Vec<String>,
}

/// The files in `dir`'s server beside the world `level`. What the recipe can't have goes beside the
/// server ([`aside`]), and is named in `left`.
fn beside(dir: &Path, level: &str, left: &mut Vec<String>) -> Result<Files> {
    let mut out = Files::default();
    let (mut rest, mut litter) = (Vec::new(), Vec::new());
    for rel in tree::all_files(&dir.join(SERVER), &|m| Error::internal(m))? {
        if rel.starts_with(level) {
            continue;
        }
        let dest = tree::slashed(&rel);
        if dest == SERVER_JAR {
            continue; // `server.jar`
        }
        if tree::litter(&rel) {
            litter.push(dest);
            aside(dir, &rel)?;
            continue;
        }
        if rel.to_str().is_none()
            || recipe::server_path(&dest).as_deref() != Some(&dest)
            || recipe::written_by_propel(&dest)
        {
            left.push(format!("{rel:?} (a recipe can't name it)"));
            aside(dir, &rel)?;
            continue;
        }
        let jars = ["plugins", "mods"].into_iter().find(|k| {
            let name = dest.strip_prefix(k).and_then(|r| r.strip_prefix('/'));
            name.is_some_and(|n| !n.contains('/') && recipe::is_jar_name(n))
        });
        match jars {
            Some(k) if out.jars.contains(&k) => {}
            Some(k) => out.jars.push(k),
            None => rest.push(rel),
        }
    }
    if !litter.is_empty() {
        left.push(format!("what macOS makes by itself: {}", some(&litter)));
    }
    // A folder with thousands of files (a web map's tiles) is more likely made again than missed.
    while rest.len() > MAX_FILES {
        let mut of: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for rel in &rest {
            *of.entry(folder(rel)).or_default() += 1;
        }
        let Some((most, n)) = of.into_iter().max_by_key(|(_, n)| *n) else {
            break;
        };
        for rel in rest.extract_if(.., |rel| folder(rel) == most) {
            aside(dir, &rel)?;
        }
        left.push(format!(
            "{} ({n} files, and at most {MAX_FILES} fit beside the world)",
            tree::slashed(&most)
        ));
    }
    out.others = rest.iter().map(|r| tree::slashed(r)).collect();
    Ok(out)
}

/// Moves `rel` from `dir`'s server to what is left out of the recipe.
fn aside(dir: &Path, rel: &Path) -> Result<()> {
    let to = dir.join(LEFT_OUT).join(rel);
    let parent = to.parent().unwrap_or(dir);
    std::fs::create_dir_all(parent)
        .and_then(|()| std::fs::rename(dir.join(SERVER).join(rel), &to))
        .map_err(|e| Error::io(rel.display(), &e))
}

/// All that is in `server`.
fn size(server: &Path) -> Result<Sum> {
    let mut sum = Sum::default();
    for rel in tree::all_files(server, &|m| Error::internal(m))? {
        let m = std::fs::metadata(server.join(&rel)).map_err(|e| Error::io(rel.display(), &e))?;
        sum.files += 1;
        sum.bytes += m.len();
    }
    Ok(sum)
}

/// Which folder `rel` counts for: `plugins/dynmap`, `world_nether/region`; a file at the top, itself.
fn folder(rel: &Path) -> PathBuf {
    let n = rel.components().count();
    rel.components().take(2.min(n.max(2) - 1)).collect()
}

/// Of `files`, the databases: they were open.
fn databases(server: &Path, files: &Files) -> Option<String> {
    let is = |f: &&String| {
        let mut head = [0; 16];
        let read = std::fs::File::open(server.join(f.as_str()))
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head));
        read.is_ok() && (head.starts_with(b"SQLite format 3") || head.starts_with(b"H:2,"))
    };
    let found: Vec<&str> = files.others.iter().filter(is).map(String::as_str).collect();
    (!found.is_empty()).then(|| {
        format!(
            "Copied while the server had it open: {}. That mostly works; --stop closes it first",
            found.join(", ")
        )
    })
}

#[cfg(test)]
mod tests;
