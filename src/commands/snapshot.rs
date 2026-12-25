//! `propel box snapshot BOX [--name NAME] [--stop]`: saves what a running box has become, to start new
//! servers from (`--from NAME`, [`crate::saved`]).
//!
//! **Files, not memory.** What is saved is the server directory without what the runtime or the server
//! makes again (`PACK`), and a recipe that puts it back ([`recipe`]). So it doesn't expire, it starts
//! with another jar of the user's plugin, and any later runtime can build it. A box's memory can do
//! neither: the old plugin runs in it.
//!
//! **The recipe** is the one that the box was started with, which its start kept
//! ([`crate::saved::Store::keep_recipe`]), but for the files, and with the server's build pinned. Its
//! warmup commands are left out: what they did is saved. Without it (another machine started the box,
//! or an older Propel Box) the server, its memory and `server.properties` are asked for, and the
//! rest, such as Java options, isn't in it, which is said.
//!
//! **While it runs** ([`Paused`]): `save-off` and `save-all flush`, so that the worlds are whole and
//! stay so while they are packed in the box, then `save-on`; only then they are fetched. If saving
//! was off before, it stays off. Killed in between (SIGKILL), it leaves saving off and a mark in the
//! box: the next `snapshot` of that box turns it on again, as does `propel box reset`. What a plugin has
//! only in memory isn't in the files. A database that is open is mostly copied well (LuckPerms' H2 and
//! CoreProtect's SQLite were), but it may be halfway through a change, so it is named.
//!
//! **`--stop`** ends the server as its console's `stop` does: each plugin's `onDisable` runs, and all is
//! saved and closed. The runtime ends a box whose JVM exits, and its files are in its memory. So a
//! small agent ([`HOLD`]) is loaded before, with the JDK that every box has, and keeps the JVM in its
//! shutdown until the files are out. If that can't be loaded nothing was done. If something fails later,
//! the same command works again for 15 minutes.
//!
//! **What isn't in it is said:** files beyond the [`MAX_FILES`] that fit beside the world (whole
//! folders, those with the most files), and what [`crate::tree::unpack`] leaves out.
//!
//! `--json`: `{name, box, server, path, files, bytes, saved_at, stopped, warnings}`.

use super::cp::{Guest, STEP, Scratch, Stage, WORK, broke_off, failed, on_archive};
use super::{Out, find_box};
use crate::api::{ExecRequest, Snapshot};
use crate::cli::SnapshotArgs;
use crate::error::{Error, Result, code, exit};
use crate::recipe::{self, MAX_FILES, RECIPE, SERVER_JAR};
use crate::saved::{self, SERVER, Saved, Store};
use crate::tree::{self, Sum};
use crate::units;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use toml::{Table, Value};

/// How long the server may take to save its worlds, or to stop.
const SAVE: Duration = Duration::from_secs(120);

/// The agent that keeps a stopping JVM.
const HOLD: &str = include_str!("Hold.java");
/// Where it is in the box, and where the mark of [`Paused`] is.
const HELD: &str = "/tmp/propel-box-hold";
const MARK: &str = "/tmp/propel-box-save-off";

/// Loads [`HOLD`], $2, into the server's JVM, by way of the folder $1. Says `held` when the server has
/// stopped already.
const ARM: &str = r#"if [ -e "$1/stopped" ]; then echo held; exit; fi
rm -rf -- "$1"; mkdir -m 700 -- "$1" && cd -- "$1" && printf %s "$2" > Hold.java || exit
PATH=$PATH:/opt/jdk/bin
small='-J-Xmx64m -J-XX:+UseSerialGC -J-XX:TieredStopAtLevel=1'
javac $small Hold.java && echo 'Agent-Class: Hold' > manifest &&
jar $small --create --file hold.jar --manifest manifest Hold.class || exit
for p in /proc/[0-9]*; do
  case $(readlink "$p/exe") in */java) pid=${p#/proc/}; break; esac
done
said=$(jcmd $small "$pid" JVMTI.agent_load "$1/hold.jar" "$1")
case $said in *"return code: 0"*) ;; *) printf '%s\n' "$said" >&2; exit 1; esac"#;

/// Waits a while for the file `stopped` in the folder $1.
const WAIT: &str = r#"n=0
until [ -e "$1/stopped" ]; do
  [ "$n" -lt 30 ] || exit 1
  n=$((n + 1)); sleep 0.1
done"#;

/// Makes the file $1; says `there` if it was.
const SET_MARK: &str = r#"if [ -e "$1" ]; then echo there; else : > "$1"; fi"#;
const NO_MARK: &str = r#"rm -f -- "$1""#;

/// Packs the server directory, without what is made again and what the recipe has. $1: the server jar,
/// or empty: not that. Exits 1 when files changed meanwhile.
const PACK: &str = on_archive!(
    r#"jar=$1; shift
for f in * .[!.]*; do
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then continue; fi
  case $f in
    cache | crash-reports | debug | libraries | logs | lost+found | versions | .console_history) ;;
    .fabric | .mixin.out | .paper-remapped | .propel* | eula.txt | server.properties) ;;
    paper.jar) [ -z "$jar" ] || set -- "$@" "./$f" ;;
    *) set -- "$@" "./$f" ;;
  esac
done
tar -c -z -f "$d/archive" --exclude '*/session.lock' --exclude './plugins/.paper-remapped' \
  --exclude './plugins/spark/tmp' "$@"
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
    if let Some(old) = store.find(name) {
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
        spinner: ui.spin(&format!("{what} {}", inst.handle())),
    };
    let mut stopped = false;
    let took = take(&guest, &store, name, &snap, kept, a.stop.then_some(&mut stopped));
    guest.spinner.finish();
    if took.is_err() && stopped {
        ui.warning(&format!(
            "The server of {} has stopped, and nothing is saved",
            inst.handle()
        ));
        ui.detail("Its files stay for 15 minutes: run the same command again");
    }
    let mut took = took?;
    if a.stop
        && let Err(e) = super::manage::end(&client, &inst)
    {
        let what = format!("Couldn't remove {}: {}", inst.handle(), e.message);
        took.warnings.push(what);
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
}

/// Saves the box as `name`.
fn take(
    guest: &Guest<'_>,
    store: &Store,
    name: &str,
    snap: &Snapshot,
    kept: Option<Table>,
    stopped: Option<&mut bool>,
) -> Result<Took> {
    let mut warnings = Vec::new();
    store.tidy();
    // Before the box is touched: whether there is a place for it.
    let new = store.begin()?;
    let props = guest.done("read its server.properties", "cat server.properties", [], STEP)?;
    let props = properties(&props);
    if kept.is_none() {
        warnings.push(format!(
            "The recipe that {} was started with isn't here: its server, memory and server.properties \
             are saved, but no Java options or other settings",
            guest.name
        ));
    }
    let base = kept.unwrap_or_else(|| unknown(snap, &props));
    let own_jar = base.get("server").is_some_and(|s| s.get("jar").is_some());

    let stop = stopped.is_some();
    let paused = match stopped {
        Some(stopped) => {
            stop_server(guest)?;
            *stopped = true;
            None
        }
        None => Some(Paused::new(guest)?),
    };
    let (scratch, f) = Scratch::new(guest.ctx)?;
    {
        let stage = Stage::new(guest, None);
        stage.open()?;
        let jar = if own_jar { SERVER_JAR } else { "" };
        let what = format!("pack the files of {}", guest.name);
        let r = guest.run(&what, PACK, [stage.dir.clone(), jar.to_owned()], WORK)?;
        if let Some(p) = paused {
            p.resume()?;
        }
        let len = r.stdout.trim().parse::<u64>().ok();
        let len = match (r.status, len) {
            (0 | 1, Some(len)) => len,
            (0, None) => return Err(broke_off()),
            _ => return Err(failed(&what, &r)),
        };
        if r.status == 1 {
            warnings.push(changed(&r.stderr));
        }
        guest.receive(&stage, f, len)?;
    }
    let server = new.dir.join(SERVER);
    let unpacked = tree::unpack(&scratch.0, &server, &|| guest.ctx.check_stopped())?;
    let level = props.get("level-name").map_or("world", String::as_str);
    let mut left = unpacked.skipped;
    let files = beside(&server, level, &mut left)?;
    if !stop {
        warnings.extend(databases(&server, &files));
    }
    let has_level = server.join(level).is_dir();
    if !has_level {
        warnings.push(format!("There is no world {level:?} in {}", guest.name));
    }
    warnings.extend(left.iter().map(|l| format!("Left out {l}")));
    let warmup = base
        .get("snapshot")
        .and_then(|s| s.get("warmup")?.as_array())
        .is_some_and(|w| !w.is_empty());
    if warmup {
        warnings.push(format!(
            "Left out the recipe's warmup commands: what they did is saved. If one has to run each \
             time, add it in {}",
            store.recipe(name).display()
        ));
    }
    let sum = size(&server)?;
    let t = recipe(base, name, snap, has_level.then_some(level), &files);
    let text = toml::to_string(&t).map_err(|e| Error::internal(format!("write the recipe: {e}")))?;
    let file = new.dir.join(RECIPE);
    let text = format!(
        "# {name}, saved from the box {} by 'propel box snapshot'\n{text}",
        guest.name
    );
    std::fs::write(&file, text).map_err(|e| Error::io(file.display(), &e))?;
    let saved = Saved {
        name: name.to_owned(),
        from: guest.name.to_owned(),
        server: snap.server(),
        saved_at: units::rfc3339(SystemTime::now()),
        files: sum.files,
        bytes: sum.bytes,
    };
    store.put(&new, &saved)?;
    Ok(Took { saved, warnings })
}

/// Ends the server in the ordinary way, but keeps the box.
fn stop_server(guest: &Guest<'_>) -> Result<()> {
    let what = "get ready to keep the files of a stopped server";
    guest.spinner.substatus("getting ready");
    if guest
        .done(what, ARM, [HELD.to_owned(), HOLD.to_owned()], STEP)?
        .trim()
        == "held"
    {
        return Ok(());
    }
    guest.spinner.substatus("the server is stopping");
    let end = Instant::now() + SAVE;
    console(guest, "stop", None)?;
    loop {
        let r = guest.run("wait for its server", WAIT, [HELD.to_owned()], STEP)?;
        if r.status == 0 {
            return Ok(());
        }
        guest.ctx.check_stopped()?;
        if Instant::now() > end {
            return Err(Error::new(
                code::TIMEOUT,
                format!(
                    "The server of {} didn't stop within {}",
                    guest.name,
                    units::human_duration(SAVE)
                ),
            )
            .with_hint(format!("'propel box logs {}' shows what it is doing", guest.name)));
        }
    }
}

/// A console line, and what the server said to it.
fn console(guest: &Guest<'_>, line: &str, expect: Option<&str>) -> Result<Vec<String>> {
    let req = ExecRequest {
        line: line.to_owned(),
        expect: expect.map(str::to_owned),
        timeout_ms: units::millis(SAVE),
    };
    guest.client.exec(guest.id, &req).map(|r| r.lines)
}

/// The worlds' files stay as they are until this is dropped.
struct Paused<'g, 'a> {
    guest: &'g Guest<'a>,
    /// Whether saving was on before.
    resume: bool,
}

impl<'g, 'a> Paused<'g, 'a> {
    /// Saves the worlds, and turns the server's own saving off.
    fn new(guest: &'g Guest<'a>) -> Result<Paused<'g, 'a>> {
        let marked = guest.done("take a note", SET_MARK, [MARK.to_owned()], STEP)?;
        // From here on it is turned on again, whatever happens.
        let mut p = Paused { guest, resume: true };
        let said = console(guest, "save-off", None)?;
        // By someone else, unless one of these was killed.
        p.resume = marked.trim() == "there" || !said.iter().any(|l| l.contains("already"));
        console(guest, "save-all flush", Some("Saved the game")).map_err(|e| {
            let mut e = match e.code.as_str() {
                code::EXPECT_NOT_MATCHED | code::TIMEOUT => Error::new(
                    "flush_failed",
                    format!("The server of {} didn't save its worlds", guest.name),
                ),
                _ => return e,
            };
            e.hint = Some("--stop saves them by stopping the server".into());
            e
        })?;
        Ok(p)
    }

    fn resume(mut self) -> Result<()> {
        self.on()
    }

    fn on(&mut self) -> Result<()> {
        if std::mem::take(&mut self.resume) {
            console(self.guest, "save-on", None)?;
        }
        self.guest
            .done("remove a note", NO_MARK, [MARK.to_owned()], STEP)
            .map(drop)
    }
}

impl Drop for Paused<'_, '_> {
    fn drop(&mut self) {
        if self.resume {
            // After a stop signal too.
            self.guest.client.calm();
            let _ = self.on();
        }
    }
}

/// What `tar` says of files that changed while it read them, by name.
fn changed(stderr: &str) -> String {
    const MOST: usize = 5;
    let names: Vec<String> = stderr
        .lines()
        .filter_map(|l| Some(l.split_once("./")?.1.split_once(": ")?.0))
        .map(|n| n.chars().filter(|c| !c.is_control()).collect())
        .collect();
    let mut some = names[..names.len().min(MOST)].join(", ");
    if names.len() > MOST {
        some.push_str(&format!(" and {} more", names.len() - MOST));
    }
    if some.is_empty() {
        some = "some files".to_owned();
    }
    format!("Changed while it was copied, so maybe not whole: {some}")
}

/// The `KEY=VALUE` lines of a `server.properties`.
fn properties(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|l| !l.starts_with(['#', '!']))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_owned(),
                v.trim().replace("\\:", ":").replace("\\=", "="),
            )
        })
        .collect()
}

/// The recipe of a box whose own isn't known: what the runtime and its `server.properties` say.
fn unknown(snap: &Snapshot, props: &BTreeMap<String, String>) -> Table {
    let g = &snap.guest.server;
    let mut server = Table::new();
    server.insert("type".into(), snap.server().into());
    server.insert("eula".into(), true.into());
    // A jar of one's own has no build.
    if recipe::is_paper(&g.kind) && g.build.is_none() {
        server.insert("type".into(), g.kind.clone().into());
        server.insert("jar".into(), SERVER_JAR.into());
    }
    // The port is the runtime's to say.
    let props = props.iter().filter(|(k, _)| *k != "server-port");
    let props: Table = props.map(|(k, v)| (k.clone(), recipe::prop_value(v))).collect();
    server.insert("properties".into(), props.into());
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

/// `base` as the recipe of the saved server: with its files, the build of the server that it ran, and
/// without what was only for the box.
fn recipe(mut base: Table, name: &str, snap: &Snapshot, level: Option<&str>, files: &Files) -> Table {
    if let Some(server) = base.get_mut("server").and_then(Value::as_table_mut) {
        if server.contains_key("jar") {
            server.insert("jar".into(), format!("{SERVER}/{SERVER_JAR}").into());
        } else if !server.contains_key("url") && !snap.guest.server.kind.is_empty() {
            server.insert("type".into(), snap.server().into());
        }
    }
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

/// The files in `server` beside the world `level`. What the recipe can't have goes from there, and is
/// named in `left`.
fn beside(server: &Path, level: &str, left: &mut Vec<String>) -> Result<Files> {
    let mut out = Files::default();
    let mut rest = Vec::new();
    for rel in tree::files(server, &|m| Error::internal(m))? {
        if rel.starts_with(level) {
            continue;
        }
        let dest = tree::slashed(&rel);
        if rel.to_str().is_none() || recipe::server_path(&dest).as_deref() != Some(&dest) {
            left.push(format!("{rel:?} (a recipe can't name it)"));
            gone(&server.join(&rel))?;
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
            gone(&server.join(rel))?;
        }
        left.push(format!(
            "{} ({n} files, and at most {MAX_FILES} fit beside the world)",
            tree::slashed(&most)
        ));
    }
    out.others = rest.iter().map(|r| tree::slashed(r)).collect();
    Ok(out)
}

/// All that is in `server`.
fn size(server: &Path) -> Result<Sum> {
    let mut sum = Sum::default();
    for rel in tree::files(server, &|m| Error::internal(m))? {
        let m = std::fs::metadata(server.join(&rel)).map_err(|e| Error::io(rel.display(), &e))?;
        sum.files += 1;
        sum.bytes += m.len();
    }
    Ok(sum)
}

fn gone(file: &Path) -> Result<()> {
    std::fs::remove_file(file).map_err(|e| Error::io(file.display(), &e))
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
