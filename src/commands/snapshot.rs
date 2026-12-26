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
//! was off before, it stays off. A stop signal doesn't cut `save-off` short, only what comes after it, so
//! that `save-on` is always the later one. Where that isn't sure (a second signal, no answer), the last
//! line says that saving may be off. Killed in between (SIGKILL), it leaves saving off and a mark in the
//! box: the next `snapshot` of that box turns it on again, as does `propel box reset`. What a plugin has
//! only in memory isn't in the files. A database that is open is mostly copied well (LuckPerms' H2 and
//! CoreProtect's SQLite were), but it may be halfway through a change, so it is named.
//!
//! **`--stop`** ends the server as its console's `stop` does: each plugin's `onDisable` runs, and all is
//! saved and closed. The runtime ends a box whose JVM exits, and its files are in its memory. So a
//! small agent ([`HOLD`]) is loaded before, with the JDK that every box has, and keeps the JVM in its
//! shutdown until the files are out. It does so only from just before the `stop` on: after a stop signal
//! in between, the box ends with its server like any other.
//!
//! **Nothing is stopped or replaced before it is known to work.** With `--stop` all is done once with
//! the running server first ([`How::Trial`]): that finds what doesn't fit, names that this disk can't
//! have, and a recipe that can't be used. Each copy's recipe is read here before it gets its name. If
//! something fails after the stop all the same, the box stays for [`KEPT`], and the same command goes on
//! from there, with `--stop` or without ([`look`]). The archive may then wait in `/run`, too, where the
//! server no longer writes ([`Guest::packed`]). An error says what is true of the box then: it is asked
//! ([`explain`]).
//!
//! **What isn't in it is said:** what [`crate::tree::unpack`] leaves out, and programs, as the runtime
//! makes no file of a recipe executable. Files that a recipe can't have, or beyond the [`MAX_FILES`] that
//! fit beside the world (whole folders, those with the most files), are saved, but beside the server's
//! ([`saved::LEFT_OUT`]).
//!
//! `--json`: `{name, box, server, path, files, bytes, saved_at, stopped, warnings}`. An error's `details`
//! have `server` (`running`, `stopping`, `stopped` or `gone`; none if the box doesn't answer), once
//! stopped `files_kept_s`, and `saving: "off"` when it may still be off.

use super::cp::{Guest, Packed, RUN, Room, STEP, Scratch, TMP_MEASURED, broke_off, on_archive};
use super::{Out, find_box};
use crate::api::{ExecRequest, Snapshot};
use crate::cli::SnapshotArgs;
use crate::error::{Error, Result, code, exit};
use crate::recipe::{self, Layers, MAX_FILES, RECIPE, SERVER_JAR};
use crate::saved::{self, LEFT_OUT, Over, SERVER, Saved, Store};
use crate::tree::{self, Sum};
use crate::{inputs, units};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use toml::{Table, Value};

/// How long the server may take to save its worlds, or to stop.
const SAVE: Duration = Duration::from_secs(120);
/// The same before it is stopped, which saves them anyway.
const TRIAL_SAVE: Duration = Duration::from_secs(30);
/// How long to listen to what it says to `save-off` and `save-on`: a server that logs all the time is
/// listened to until then.
const SWITCH: Duration = Duration::from_secs(10);
// Its answer comes before a request gives up that a stop signal doesn't cut short.
const _: () = assert!(SWITCH.as_secs() < crate::client::CalmWait::REAL.silent.as_secs());

/// How long [`HOLD`] keeps the files of a stopped server.
const KEPT: Duration = Duration::from_secs(15 * 60);

/// The port that the runtime gives every server.
const PORT: &str = "25565";

/// The agent that keeps a stopping JVM.
const HOLD: &str = include_str!("Hold.java");
/// Where it is in the box, and where the mark of [`quietly`] is.
const HELD: &str = "/tmp/propel-box-hold";
/// Tells [`HOLD`] to wait.
const WAIT: &str = "/tmp/propel-box-hold/hold";
const MARK: &str = "/tmp/propel-box-save-off";

/// Loads [`HOLD`], $2, into the server's JVM, by way of the folder $1; once is enough.
const ARM: &str = r#"[ ! -e "$1/armed" ] || exit 0
rm -rf -- "$1"; mkdir -m 700 -- "$1" && cd -- "$1" && printf %s "$2" > Hold.java &&
echo 0000000000 > time || exit
PATH=$PATH:/opt/jdk/bin
small='-J-Xmx64m -J-XX:+UseSerialGC -J-XX:TieredStopAtLevel=1'
javac $small Hold.java && echo 'Agent-Class: Hold' > manifest &&
jar $small --create --file hold.jar --manifest manifest Hold.class || exit
for p in /proc/[0-9]*; do
  case $(readlink "$p/exe") in */java) pid=${p#/proc/}; break; esac
done
said=$(jcmd $small "$pid" JVMTI.agent_load "$1/hold.jar" "$1")
case $said in *"return code: 0"*) : > armed ;; *) printf '%s\n' "$said" >&2; exit 1; esac"#;

/// Notes in the folder $1 that the server is told to stop.
const ASK: &str = r#": > "$1/asked""#;

/// What the server does ([`Server`]), waiting up to $2 tenths of a second for it to have stopped: that is
/// when [`HOLD`] writes since when into the folder $1. Says how many seconds ago that was; else `asked` if
/// it was told to stop, or `runs`.
const LOOK: &str = r#"n=0
until [ -e "$1/stopped" ]; do
  if [ "$n" -ge "$2" ]; then
    if [ -e "$1/asked" ]; then echo asked; else echo runs; fi
    exit
  fi
  n=$((n + 1)); sleep 0.1
done
now=$(date +%s); read -r at < "$1/stopped"
[ "${at:-0}" -gt 0 ] || at=$now
echo $((now - at))"#;

/// Which Fabric loader is there.
const LOADER: &str = "ls libraries/net/fabricmc/fabric-loader 2>/dev/null; :";

/// Makes the file $1; says `there` if it was.
const SET_MARK: &str = r#"if [ -e "$1" ]; then echo there; else : > "$1"; fi"#;
const NO_MARK: &str = r#"rm -f -- "$1""#;

/// Packs the server directory, without what is made again and what the recipe has. With an $1 it says only
/// how large the archive is. $2: the server jar, or empty: not that. Exits 1 when files changed meanwhile.
const PACK: &str = on_archive!(
    r#"measure=$1 jar=$2; shift 2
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
    let mut left = Left::default();
    let of = Of {
        store: &store,
        name,
        snap: &snap,
        kept: kept.as_ref(),
    };
    let took = take(&guest, &of, &over, a.stop, &mut left).map_err(|e| explain(&guest, a.stop, &left, e));
    guest.spinner.finish();
    let mut took = took?;
    if left.saving_off {
        took.warnings.push(still_off(inst.handle()));
    }
    if a.stop {
        let what = if took.lost {
            Some(format!(
                "it has files that aren't here, for {} after its stop",
                units::human_duration(KEPT)
            ))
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
            "bytes": s.bytes, "saved_at": s.saved_at, "stopped": took.stopped, "warnings": took.warnings,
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
    if took.stopped && !a.stop {
        ui.detail(&format!(
            "Its server had stopped before, so all is as the plugins left it. The box ends by itself, {} after the stop",
            units::human_duration(KEPT)
        ));
    } else if !a.stop {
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
    /// Whether the server had stopped.
    stopped: bool,
}

/// What a failure in between may have left.
#[derive(Default)]
struct Left {
    /// Automatic saving, off.
    saving_off: bool,
    /// The server, told to stop.
    asked: bool,
    /// The runtime, silent when it was last asked for something.
    silent: bool,
}

/// What is saved: the box's snapshot and kept recipe, and as what.
struct Of<'a> {
    store: &'a Store,
    name: &'a str,
    snap: &'a Snapshot,
    kept: Option<&'a Table>,
}

/// What the box's server does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Runs,
    /// It was told to stop, and hasn't yet.
    Stopping,
    /// It stopped that long ago, and [`HOLD`] keeps its files.
    Stopped(Duration),
}

/// Asks the box ([`LOOK`]), for up to `most` until the server has stopped.
fn look(guest: &Guest<'_>, most: Duration) -> Result<Server> {
    let tenths = (most.as_millis() / 100).to_string();
    let said = guest.done("look at its server", LOOK, [HELD.to_owned(), tenths], STEP)?;
    match said.trim() {
        "runs" => Ok(Server::Runs),
        "asked" => Ok(Server::Stopping),
        ago => {
            let ago = ago.parse().map_err(|_| broke_off())?;
            Ok(Server::Stopped(Duration::from_secs(ago)))
        }
    }
}

/// `e` with what is true of the box now: asked, not concluded from what was done to it. Last of all, and in
/// the hint for programs too, where the files of a stopped server are.
fn explain(guest: &Guest<'_>, stop: bool, left: &Left, mut e: Error) -> Error {
    // Whatever failed since, it was stopped.
    if let Some(sig) = guest.ctx.stopped()
        && e.code != code::CANCELLED
    {
        e = Error::cancelled(sig);
    }
    if e.code == code::ENV_UNSUPPORTED {
        return e; // It can't be asked, nor was anything done.
    }
    let name = guest.name;
    // After a stop signal, too.
    let (server, live) = guest.calmly(|| {
        // The note may not have come through.
        let stopping = left.asked.then_some(Server::Stopping);
        if left.silent {
            return (stopping, true); // It would be waited for once more.
        }
        let server = match look(guest, Duration::ZERO) {
            Ok(Server::Runs) => return (stopping.or(Some(Server::Runs)), true),
            Ok(s) => return (Some(s), true),
            Err(e) if is_silent(&e) => return (stopping, true),
            Err(_) => None,
        };
        let gone = match guest.client.instance(guest.id) {
            Ok(i) => !i.is_live(),
            Err(e) => e.code == code::NOT_FOUND,
        };
        (server, !gone)
    });
    let ways = format!(
        "run the same command again, or take them out folder by folder with 'propel box cp {name}:FOLDER .'"
    );
    let (help, details) = match server {
        Some(Server::Runs) => {
            if stop {
                e = e.with_detail(format!("{name} goes on running: nothing was stopped or changed"));
            }
            (None, json!({"server": "running"}))
        }
        Some(Server::Stopping) => (
            Some(format!(
                "The server of {name} was told to stop. Once it has, its files stay in the box for {}: {ways}",
                units::human_duration(KEPT)
            )),
            json!({"server": "stopping"}),
        ),
        Some(Server::Stopped(ago)) => {
            let left = KEPT.saturating_sub(ago);
            (
                Some(format!(
                    "The server of {name} has stopped, and its files stay in the box for another {}: {ways}",
                    units::human_age(left)
                )),
                json!({"server": "stopped", "files_kept_s": left.as_secs()}),
            )
        }
        None if live => {
            e = e.with_detail(format!("{name} doesn't say what its server does now"));
            (None, json!({}))
        }
        None => {
            e = e.with_detail(format!("{name} has ended, and what was in it is gone"));
            (None, json!({"server": "gone"}))
        }
    };
    e = e.add_details(details);
    let off = left.saving_off && live && !matches!(server, Some(Server::Stopping | Server::Stopped(_)));
    if off {
        e = e.add_details(json!({"saving": "off"}));
    }
    let hints = [e.hint.take(), off.then(|| still_off(name)), help];
    let hints: Vec<String> = hints.into_iter().flatten().collect();
    e.hint = Some(hints.join(". ")).filter(|h| !h.is_empty());
    e
}

/// That automatic saving may be off, and how to turn it on.
fn still_off(name: &str) -> String {
    format!("Automatic saving of {name} may still be off: 'propel box exec {name} save-on' turns it on")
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
fn take(guest: &Guest<'_>, of: &Of<'_>, over: &Over, stop: bool, left: &mut Left) -> Result<Took> {
    of.store.tidy();
    // Before the box is touched: whether there is a place for it.
    let new = of.store.begin(guest.id, guest.name)?;
    // An earlier one of these may have stopped it already, or it is just stopping.
    let mut down = match look(guest, Duration::ZERO)? {
        Server::Runs => false,
        Server::Stopping => goes_down(guest, SAVE)?,
        Server::Stopped(_) => true,
    };
    if stop && !down {
        guest.spinner.substatus("trying it first");
        let flushed = console(guest, "save-all flush", Some(SAVED), TRIAL_SAVE);
        if let Err(e) = flushed
            && !unsaid(&e)
        {
            return Err(e);
        }
        let trial = new.dir.join("trial");
        let took = copy(guest, of, &trial, How::Trial, left)?;
        if took.lost {
            let mut e = Error::invalid("This disk can't have some of its files");
            e.detail = took.warnings;
            return Err(e.with_hint("Give them other names, or save it without --stop: then the box stays"));
        }
        std::fs::remove_dir_all(&trial).map_err(|e| Error::io(trial.display(), &e))?;
        stop_server(guest, left)?;
        down = true;
    }
    let how = if down { How::Stopped } else { How::Running };
    let took = copy(guest, of, &new.dir, how, left)?;
    of.store.put(&new, &took.saved, over)?;
    Ok(took)
}

/// Copies the box into the folder `dir`, as a saved server but for its `saved.json`.
fn copy(guest: &Guest<'_>, of: &Of<'_>, dir: &Path, how: How, left: &mut Left) -> Result<Took> {
    let mut warnings = Vec::new();
    let props = guest.done("read its server.properties", "cat server.properties", [], STEP)?;
    let props = properties(&props);
    let loader = match of.snap.guest.server.kind.as_str() {
        "fabric" => guest.done("look at its Fabric", LOADER, [], STEP)?,
        _ => String::new(),
    };
    if of.kept.is_none() {
        warnings.push(format!(
            "The recipe that {} was started with isn't here, or can't be read: its server, memory and server.properties \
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
            quietly(guest, left, || pack(guest, jar.is_some(), how))?
        } else {
            pack(guest, jar.is_some(), how)?
        };
        if packed.said.status == 1 {
            warnings.push(changed(&packed.said.stderr));
        }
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
        let all = settings(&props, s.get("properties"), &mut warnings);
        s.insert("properties".into(), all.into());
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
    let mut text = format!(
        "# {}, saved from the box {} by 'propel box snapshot'\n{text}",
        of.name, guest.name
    );
    // At the end, where it holds without the #, too.
    for f in &files.own {
        text.push_str(&format!(
            "\n# The server writes {f} itself, so {SERVER}/{f} isn't used. If you change it, take away these #:\n\
             # [[files]]\n# dest = \"{f}\"\n# src = \"{SERVER}/{f}\"\n"
        ));
    }
    std::fs::write(&file, text).map_err(|e| Error::io(file.display(), &e))?;
    guest.spinner.substatus("checking its recipe");
    let layers = Layers {
        recipe: Some(file),
        ..Layers::default()
    };
    recipe::build(&layers, &guest.ctx.temp).map_err(|mut e| {
        e.message = format!("The recipe of this copy can't be used: {}", e.message);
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
        stopped: how == How::Stopped,
    })
}

/// Packs the server directory in the box, with the server's jar if `jar`.
fn pack<'g>(guest: &'g Guest<'_>, jar: bool, how: How) -> Result<Packed<'g, 'g>> {
    let what = format!("pack the files of {}", guest.name);
    let jar = if jar { SERVER_JAR } else { "" };
    let rooms: &[Room] = match how {
        // Its server goes on writing to /run.
        How::Running | How::Trial => &[TMP_MEASURED],
        How::Stopped => &[TMP_MEASURED, RUN],
    };
    guest
        .packed(&what, PACK, &[jar.to_owned()], rooms)
        .map_err(|mut e| {
            // Of too little room. Where it has stopped, [`explain`] says what helps.
            e.hint = e.hint.filter(|_| how != How::Stopped).map(|_| {
                "Copy its folders one at a time with 'propel box cp', or remove what is large and can be \
                 made again. A new box can have more room: tmp_mib under [vm] in its recipe (default 256)"
                    .to_owned()
            });
            e
        })
}

/// Whether the server that was told to stop has done so `within` that time.
fn goes_down(guest: &Guest<'_>, within: Duration) -> Result<bool> {
    guest.spinner.substatus("the server is stopping");
    let end = Instant::now() + within;
    loop {
        if matches!(look(guest, Duration::from_secs(3))?, Server::Stopped(_)) {
            return Ok(true);
        }
        guest.ctx.check_stopped()?;
        if Instant::now() > end {
            return Ok(false);
        }
    }
}

/// Ends the server in the ordinary way, but keeps the box.
fn stop_server(guest: &Guest<'_>, left: &mut Left) -> Result<()> {
    let what = "get ready to keep the files of a stopped server";
    guest.spinner.substatus("getting ready");
    guest.done(what, ARM, [HELD.to_owned(), HOLD.to_owned()], STEP)?;
    guest.ctx.check_stopped()?;
    guest.calmly(|| guest.done(what, SET_MARK, [WAIT.to_owned()], STEP))?;
    // The note comes second, and not if the runtime didn't take the `stop`: it would say for good that a
    // server is stopping that isn't. Without one, that is only not known until it has stopped.
    let asked = guest.calmly(|| {
        let asked = console(guest, "stop", None, SWITCH);
        left.asked = asked.as_ref().map_or_else(is_silent, |_| true);
        left.silent = asked.as_ref().is_err_and(Error::runtime_down);
        if !left.asked {
            let _ = guest.done(what, NO_MARK, [WAIT.to_owned()], STEP);
        } else if !left.silent {
            let _ = guest.done(what, ASK, [HELD.to_owned()], STEP);
        }
        asked
    });
    // Without an answer it may be stopping all the same.
    let within = if asked.is_ok() { SAVE } else { Duration::ZERO };
    if goes_down(guest, within)? {
        left.silent = false;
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

/// Whether the runtime didn't answer, or wasn't waited for any longer.
fn is_silent(e: &Error) -> bool {
    e.runtime_down() || e.code == code::CANCELLED
}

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
/// it was, whatever happened; `left` says if that isn't certain.
fn quietly<T>(guest: &Guest<'_>, left: &mut Left, work: impl FnOnce() -> Result<T>) -> Result<T> {
    // Waited for after a stop signal, too: the runtime carries out a request whose client has gone, and
    // `save-on` could overtake it.
    let (marked, said) = guest.calmly(|| -> Result<_> {
        let marked = guest.done("take a note", SET_MARK, [MARK.to_owned()], STEP)?;
        Ok((marked, console(guest, "save-off", None, SWITCH)))
    })?;
    // Off by someone else, unless one of these was killed. Without an answer it may be off now.
    let off = |said: &Vec<String>| said.iter().any(|l| l.contains("Saving is already turned off"));
    let was_on = marked.trim() == "there" || !said.as_ref().is_ok_and(off);
    let answered = said.is_ok();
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
    guest.calmly(|| {
        // Without an answer `save-off` may still come, unless this turned on what it had turned off. With a
        // mark that was there before, that may have been an earlier one's.
        let proof = |l: &String| marked.trim() != "there" && l.contains("saving is now enabled");
        let on = was_on.then(|| console(guest, "save-on", None, SWITCH));
        if on
            .as_ref()
            .is_some_and(|on| !on.as_ref().is_ok_and(|now| answered || now.iter().any(proof)))
        {
            // The mark stays, for the next one to turn it on.
            left.saving_off = true;
            left.silent = on.is_some_and(|on| on.is_err_and(|e| is_silent(&e)));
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
/// something else there has its `\`, and what isn't ASCII too: 1.19.4, say, reads the
/// file as Latin-1.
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
            c if c.is_ascii() => out.push(c),
            c => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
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

/// What a server draws for itself when `server.properties` lacks it, and nobody else should have:
/// the password of its management API (since 1.21.9).
const DRAWN: &str = "management-server-secret";

/// The `[server.properties]` of a recipe for the box's `props`, of which `given` came with its own
/// recipe. What it can't have is said.
fn settings(props: &BTreeMap<String, String>, given: Option<&Value>, warnings: &mut Vec<String>) -> Table {
    let mut out = Table::new();
    for (k, v) in props {
        // Every server started from it would share it, and so would whoever is given the recipe.
        if k == DRAWN && given.is_none_or(|g| g.get(k).is_none()) {
            continue;
        }
        let refused = match k.as_str() {
            "server-port" if v == PORT => continue,
            "server-port" => Some("Propel gives every server its port"),
            "level-name" if level(props) != v => Some("that is no folder's name"),
            // The runtime writes a key as it is, too.
            _ if k.is_empty()
                || !k.is_ascii()
                || k.contains(['=', ':', '\\', '\n', '\r'])
                || k.contains(BLANK) =>
            {
                Some("a recipe can't name it")
            }
            _ => None,
        };
        if let Some(why) = refused {
            warnings.push(format!("Left out {k}={v} of server.properties: {why}"));
            continue;
        }
        let mut value = escaped(v);
        if k == "level-name" && value != *v {
            // The runtime puts the world into the folder of just that name.
            value.clone_from(v);
            warnings.push(format!(
                "An older Minecraft (1.19.4, say) reads level-name={v} as another name, and starts with a new world"
            ));
        }
        out.insert(k.clone(), recipe::prop_value(&value));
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
    let here = jar.is_absolute() && jar.exists();
    let same = here && Some(crate::inputs::sha256_file(jar)?.0.as_str()) == sha;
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
    /// What a new server writes itself ([`written_again`]).
    own: Vec<String>,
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
        if written_again(dir, &rel)? {
            out.own.push(dest);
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

/// Whether `rel` in `dir`'s server is one that only a server wrote: the recipe leaves it out, as a new server
/// writes its own at the start. With one of these in it a changed plugin can't be loaded alone, as the
/// server reads them only once. Byte for byte, so what somebody has put there always goes along, be it a
/// comment. Whichever version wrote it: none of them has a setting in it, and the version may be another now.
fn written_again(dir: &Path, rel: &Path) -> Result<bool> {
    let known: &[&str] = match rel.to_str() {
        Some("permissions.yml") => &[EMPTY],
        Some("help.yml") => &HELP,
        _ => return Ok(false),
    };
    let (sha256, _) = inputs::sha256_file(&dir.join(SERVER).join(rel))?;
    Ok(known.contains(&sha256.as_str()))
}

const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// What the newest builds of Paper and Purpur 1.20.1 to 1.21.4, 1.21.5 to 1.21.8, and 1.21.10 and 1.21.11
/// write. Paper 26.3 writes neither file. One that isn't here is only slower to build with.
const HELP: [&str; 3] = [
    EMPTY,
    "8a2ea7057ed40d0c6fb42c62c1d0bfdaa28fc07abb22be70e25f146f72ed2f55",
    "cbf20f5a7b16475ad3c584c98937015d1e71d9d4a8a7f1c3bb96a26a39087a5d",
];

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
