//! `propel box cp SRC DEST`: a file or a folder into a running box, or out of it.
//!
//! **The sides** ([`side`]): exactly one is `BOX:PATH`, a path in the server directory (relative,
//! without `..` or `\`; empty: the directory itself). A `/` or `\` before the `:` makes it a path
//! here (`./a:b`), and so does a single drive letter on Windows (such a box goes by its id).
//!
//! **Where it goes** ([`under_own_name`]) is `docker cp`'s: into DEST under its own name when DEST is
//! a folder or ends in `/`, else DEST is the new name; `SRC/.` copies what is in a folder. Unlike
//! docker, missing folders are made. Files that are there are replaced, others stay.
//!
//! **How** ([`Guest`]): the runtime has no route for files, so this is the shell shape of
//! `POST …/exec`, which every released runtime has. A gzipped tar (one file: just gzipped) goes in as
//! base64 arguments ([`PIECE`], [`PIECES`]) and comes out as base64 text ([`READ`]), each within what
//! Linux takes as an argument, the runtime's 1 MiB line into the guest and what it keeps of an
//! output. The scripts are POSIX sh and use only options that GNU's and BSD's tools share (the tests
//! run them on macOS too). A path is never part of a script: it is an argument, `./` before it.
//! A snapshot built with `debug_exec = false` refuses all of it (13).
//!
//! **The archive waits in the guest's `/tmp`** (a tmpfs, `vm.tmp_mib`, 256 MiB by default), in a
//! folder of its own. Not in `/run` (`vm.run_mib`, 768 MiB), although it is larger: that is where
//! everything the server writes goes, its directory being an overlay there, and the server's own
//! writes would fail once it is full. For the same reason a copy into the box that wouldn't fit is
//! refused before it starts. (On gVisor only `/tmp` has a limit: the server directory is an overlay
//! in the machine's memory there, which `run_mib` doesn't cap and `df` says is endless.)
//!
//! **Out of the box** it may wait in `/run` all the same, if anything goes wrong in `/tmp`, which may
//! be full of something else ([`Guest::packed`]). Only if it fits there with room to spare, also in the
//! box's memory, where both are: a kernel that runs out of it ends the server, and with it the box.
//!
//! **The folder always goes again** ([`Stage`]), also after an error or a stop signal. The runtime
//! doesn't end a script whose client left, so each one that may take long first says there which
//! process group it is, and [`CLEAN`] ends that. It moves the folder away before: a
//! script that hasn't said so by then finds none, and ends by itself.
//!
//! **Into the box** go regular files and directories only: a symlink inside SRC is refused, as in a
//! world ([`crate::tree`]). All of it is unpacked beside its place first and then renamed into it,
//! so a plugin never reads half a file. A folder's files are replaced one after another, so a stop
//! while that goes on leaves some of the old ones. A symlink to a folder in the box stays, and the
//! files go where it leads. They are the server's own (root), executable or not as here, and as new
//! as the copy.
//!
//! **Out of the box** nothing is trusted, and nothing is written here before all of it has arrived
//! and was read ([`crate::tree::unpack`]). DEST may be a symlink of the user's own; nothing goes
//! through one below it. What isn't a file or a folder is left out, with a warning. That files
//! changed while `tar` read them (its exit 1) is a warning too; `gzip` doesn't notice that of a
//! single file.
//!
//! **Output:** what was copied and how long it took; `--json`: `{box, from, to, files, bytes,
//! warnings}`, `to` being where it ended up. Wrong arguments exit with 14, as does a SRC that isn't
//! there (`not_found`), what doesn't fit, and a script that failed in the box; one that took too
//! long with 10, a box without `debug_exec` with 13; an answer that isn't the script's with 1.

use super::{Out, find_box};
use crate::api::{SHELL_ARG, SHELL_CAPTURE, SHELL_LINE, ShellExecRequest, ShellExecResponse, strip_ansi};
use crate::cli::CpArgs;
use crate::client::Client;
use crate::ctx::{Ctx, Os};
use crate::error::{Error, Result, code, exit};
use crate::recipe::server_path;
use crate::signals::AGAIN;
use crate::tree::{self, Steady, Sum};
use crate::ui::Spinner;
use crate::units;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// How much of the archive one argument carries: 120000 base64 characters, under Linux's 128 KiB.
const PIECE: usize = 90_000;
/// How many such arguments a request has: 720000 characters, under the runtime's 1 MiB line.
const PIECES: usize = 6;
/// How much of the archive comes out at once.
const READ: u64 = 189_000;

// As base64, broken into lines of 76, what is read stays within what the runtime keeps of an output.
const _: () = assert!((READ as usize).div_ceil(3) * 4 * 77 / 76 < SHELL_CAPTURE);
const _: () = assert!(PIECE.is_multiple_of(3) && PIECE / 3 * 4 < SHELL_ARG);
const _: () = assert!(PIECE / 3 * 4 * PIECES < SHELL_LINE - (64 << 10));

/// How long a step in the box may take.
pub(super) const STEP: Duration = Duration::from_secs(60);
/// How long packing or unpacking there may take.
pub(super) const WORK: Duration = Duration::from_secs(15 * 60);

/// What each argument is: `dir`, `file`, `other` or `none`, a line each.
const KINDS: &str = r#"for p; do
  if [ -d "$p" ]; then echo dir
  elif [ -f "$p" ]; then echo file
  elif [ -e "$p" ] || [ -L "$p" ]; then echo other
  else echo none
  fi
done"#;

/// Makes the stage's folder $1; then the free space there and in the server directory, as `df` says
/// it, and the free memory: a line each, empty if it isn't known.
const OPEN: &str = r#"mkdir -m 700 -- "$1" || exit
for d in "$1" .; do printf '%s\n' "$(df -Pk "$d" | tail -n 1)"; done
grep MemAvailable: /proc/meminfo 2>/dev/null || echo"#;

/// A script that works on the archive for a while. $d is the stage's folder, its first argument
/// ($1 is the one after that); until it ends, `$d/group` names its process group, which the runtime
/// made for it alone, for [`CLEAN`].
macro_rules! on_archive {
    ($script:literal) => {
        concat!(
            "d=$1; shift; echo $$ > \"$d/group\" || exit\ntrap 'rm -f -- \"$d/group\"' EXIT\n",
            $script
        )
    };
}
pub(super) use on_archive;

/// Appends the base64 pieces after $1 to the archive in the stage's folder $1.
const APPEND: &str = r#"d=$1; shift
for c; do printf %s "$c"; done | base64 -d >> "$d/archive""#;

/// Unpacks the archive, one file, into the folder $1 as $2, and renames that to $3, with mode $4.
const PUT_FILE: &str = on_archive!(
    r#"mkdir -p -- "$1" && gzip -dc < "$d/archive" > "$2" && chmod -- "$4" "$2" && mv -f -- "$2" "$3" ||
{ s=$?; rm -f -- "$2"; exit "$s"; }"#
);

/// Unpacks the archive, a tar, into the new folder $1 (`-m`: as new as now, `-o`: as this user's),
/// and renames what is in it into the folder $2, a path from there: a folder that $2 doesn't have as
/// a whole, else the files in it. Not `tar` right into $2: where that has a symlink to a folder,
/// GNU's replaces it, or refuses to write through it. What is in the way is found before.
const PUT_DIR: &str = on_archive!(
    r#"export to="$2" move='mv -f -- "$@" "$0"'
mkdir -p -- "$1" && cd -- "$1" && tar -x -z -m -o -f "$d/archive" &&
find . -print0 > "$d/names" && xargs -0 sh -c 's=0
for p; do
  if [ -d "$p" ]; then [ -d "$to/$p" ] || [ ! -e "$to/$p" ]; else [ ! -d "$to/$p" ]; fi ||
  { s=1; printf "%s is a folder on one side and a file on the other\n" "$p" >&2; }
done
exit $s' sh < "$d/names" && mkdir -p -- "$to" && xargs -0 sh -c 'for p; do
  if [ ! -d "$p" ]; then continue
  elif [ -d "$to/$p" ]; then
    find "$p" -mindepth 1 -maxdepth 1 -type f -exec sh -c "$move" "$to/$p" {} +
  else mv -- "$p" "$to/$p"
  fi || exit
done' sh < "$d/names""#
);

/// Packs the file $2; the archive's size, and `x` if its owner may execute it. With an $1 it says only
/// how large the archive is, as all scripts for [`Guest::packed`] do.
const TAKE_FILE: &str = on_archive!(
    r#"if [ "$1" ]; then gzip -c < "$2" | wc -c; exit; fi; shift
gzip -c < "$1" > "$d/archive" && wc -c < "$d/archive" || exit
case $(ls -ldL "$1") in -??[xs]*) echo x; esac"#
);

/// Packs what is in the folder $2; the archive's size. Exits 1 when files changed meanwhile.
const TAKE_DIR: &str = on_archive!(
    r#"cd -- "$2" || exit 2
if [ "$1" ]; then tar -c -z -f - . | wc -c; exit; fi
tar -c -z -f "$d/archive" .
s=$?
[ "$s" -le 1 ] || exit "$s"
wc -c < "$d/archive"
exit "$s""#
);

/// $3 bytes of the archive in the stage's folder $1, from byte $2 (the first is 1) on.
const READ_AT: &str = r#"tail -c "+$2" "$1/archive" | head -c "$3" | base64"#;

/// Ends the script that works on the stage's folder $1, if one still does, and removes the folder
/// and what was unpacked to $2.
const CLEAN: &str = r#"mv -- "$1" "$1.gone" && if g=$(cat "$1.gone/group" 2>/dev/null); then kill -s KILL -- "-$g"; fi
rm -rf -- "$1.gone" ${2+"$2"}"#;

/// `propel box cp`.
pub fn cp(out: &Out<'_>, a: &CpArgs) -> Result<u8> {
    let started = Instant::now();
    let (name, job) = match (side(&a.src, out.ctx.os)?, side(&a.dest, out.ctx.os)?) {
        (Side::Here(s), Side::Box(name, d)) => (name, Job::Put(s, d)),
        (Side::Box(name, s), Side::Here(d)) => (name, Job::Take(s, d)),
        (Side::Box(..), Side::Box(..)) => {
            return Err(Error::invalid("SRC and DEST are both in a box")
                .with_hint("Copy it to a folder here first, and from there into the other box"));
        }
        (Side::Here(_), Side::Here(_)) => {
            return Err(Error::invalid("Neither SRC nor DEST is in a box")
                .with_hint("One of them is BOX:PATH, e.g. lab:plugins/MyPlugin/config.yml"));
        }
    };
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &name)?;
    let way = match job {
        Job::Put(..) => "into",
        Job::Take(..) => "out of",
    };
    let guest = Guest {
        ctx: out.ctx,
        client: &client,
        id: &inst.id,
        name: inst.handle(),
        job: "Copying",
        spinner: ui.spin_only(&format!("Copying {way} {}", inst.handle())),
    };
    let copied = match &job {
        Job::Put(s, d) => guest.put(s, d),
        Job::Take(s, d) => guest.take(s, d),
    };
    guest.spinner.finish();
    let c = copied?;
    if out.json {
        out.json_out(&json!({
            "box": inst.handle(), "from": a.src, "to": c.to, "files": c.sum.files,
            "bytes": c.sum.bytes, "warnings": c.warnings,
        }));
        return Ok(exit::PASS);
    }
    for w in &c.warnings {
        ui.warning(w);
    }
    let files = match c.sum.files {
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    let size = units::human_bytes(c.sum.bytes);
    ui.success(
        &format!("Copied {files} ({size}) to {}", c.to),
        Some(started.elapsed()),
    );
    ui.end_view();
    Ok(exit::PASS)
}

/// Which way to copy: from, to.
enum Job {
    Put(Place<PathBuf>, Place<String>),
    Take(Place<String>, Place<PathBuf>),
}

/// What a copy did.
struct Copied {
    /// Where it is now.
    to: String,
    sum: Sum,
    warnings: Vec<String>,
}

/// One of the two arguments.
#[derive(Debug, PartialEq)]
enum Side {
    /// In the box of that name.
    Box(String, Place<String>),
    Here(Place<PathBuf>),
}

/// A path, and what its end says about it.
#[derive(Debug, PartialEq)]
struct Place<P> {
    path: P,
    /// It ends in `/.` (or is `.`): what is in the folder.
    contents: bool,
    /// It ends in `/`: a folder.
    slash: bool,
}

impl<P> Place<P> {
    fn new(path: P, last: &str) -> Place<P> {
        Place {
            path,
            contents: last == ".",
            slash: last.is_empty(),
        }
    }

    /// Whether it can only be a folder.
    fn folder(&self) -> bool {
        self.contents || self.slash
    }
}

fn side(s: &str, os: Os) -> Result<Side> {
    if let Some((name, path)) = s.split_once(':') {
        let drive = os == Os::Windows && name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic();
        if !drive && !name.contains(['/', '\\']) {
            if name.is_empty() {
                return Err(
                    Error::invalid(format!("{s:?}: the box's name before the ':' is missing"))
                        .with_hint(format!("A path here is written './{s}'")),
                );
            }
            return Ok(Side::Box(name.to_owned(), in_box(s, path)?));
        }
    }
    if s.is_empty() {
        return Err(Error::invalid("SRC and DEST can't be empty"));
    }
    let separators: &[char] = if os == Os::Windows { &['/', '\\'] } else { &['/'] };
    let last = s.rsplit(separators).next().unwrap_or_default();
    Ok(Side::Here(Place::new(endless(s, separators).into(), last)))
}

/// `s` without the `/` or `/.` at its end, which would hide that it is a file.
fn endless<'s>(mut s: &'s str, separators: &[char]) -> &'s str {
    loop {
        let named = s.strip_suffix('.').filter(|r| r.ends_with(separators));
        let slashed = named.unwrap_or(s);
        let bare = slashed.trim_end_matches(separators);
        if bare.is_empty() || (separators.contains(&'\\') && bare.ends_with(':')) {
            return slashed; // A root: without its slash it is another path.
        }
        if bare == s {
            return s;
        }
        s = bare;
    }
}

/// The path of the argument `s` in the server directory: without `.` and doubled `/`.
fn in_box(s: &str, path: &str) -> Result<Place<String>> {
    let server = server_path(path).ok_or_else(|| {
        Error::invalid(format!(
            "{s:?}: a path in a box is relative to its server directory, /-separated (no absolute \
             path, .. or \\)"
        ))
    })?;
    let last = path.rsplit('/').next().unwrap_or_default();
    let mut p = Place::new(server, last);
    // The server directory itself has no name to copy it under.
    p.contents |= p.path.is_empty();
    Ok(p)
}

/// What is at a path, symlinks followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Folder,
    File,
    /// A pipe, a device, a symlink to nowhere.
    Other,
    Nothing,
}

fn kind_here(p: &Path) -> Result<Kind> {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => Ok(Kind::Folder),
        Ok(m) if m.is_file() => Ok(Kind::File),
        Ok(_) => Ok(Kind::Other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Kind::Nothing),
        Err(e) => Err(Error::invalid(format!("{}: {e}", p.display()))),
    }
}

const NO_FOLDER: &str = "is a file, not a folder";
const NOT_PLAIN: &str = "is neither a file nor a folder";

/// What is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    File,
    Folder,
    /// What is in a folder.
    Contents,
}

impl Source {
    /// What SRC is, being `kind` and called `name` in messages.
    fn new<P>(kind: Kind, src: &Place<P>, name: &str) -> Result<Source> {
        match kind {
            Kind::Nothing => Err(Error::not_found(format!("There is no {name}"))),
            Kind::Other => Err(Error::invalid(format!("{name} {NOT_PLAIN}"))),
            Kind::File if src.folder() => Err(Error::invalid(format!("{name} {NO_FOLDER}"))),
            Kind::File => Ok(Source::File),
            Kind::Folder if src.contents => Ok(Source::Contents),
            Kind::Folder => Ok(Source::Folder),
        }
    }

    /// Whether it goes into DEST under its own name, rather than as DEST; else why it can't go
    /// there. `at`: what DEST is now; `into`: its path says that it is a folder.
    fn under_own_name(self, at: Kind, into: bool) -> Result<bool, &'static str> {
        match at {
            Kind::Other => Err(NOT_PLAIN),
            Kind::File if self != Source::File || into => Err(NO_FOLDER),
            Kind::File => Ok(false),
            Kind::Folder => Ok(self != Source::Contents),
            Kind::Nothing => Ok(self != Source::Contents && into),
        }
    }

    /// Why it can't replace what is `there` under its own name.
    fn in_the_way(self, there: Kind) -> Option<&'static str> {
        match there {
            Kind::Other => Some(NOT_PLAIN),
            Kind::File if self != Source::File => Some(NO_FOLDER),
            Kind::Folder if self == Source::File => Some("is a folder, not a file"),
            _ => None,
        }
    }
}

/// The name `path` goes by, `..` resolved; `None` for a root.
fn own_name(path: &Path) -> Result<Option<String>> {
    let full;
    let name = match path.file_name() {
        Some(n) => Some(n),
        None => {
            full = path.canonicalize().map_err(|e| Error::io(path.display(), &e))?;
            full.file_name()
        }
    };
    name.map(|n| {
        n.to_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::invalid(format!("{}: its name isn't UTF-8", path.display())))
    })
    .transpose()
}

/// `name` in the folder `dir` of a box (empty: the server directory).
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// A path in the server directory as a script gets it: never like an option.
fn arg(path: &str) -> String {
    format!("./{path}")
}

/// Where an archive may wait in the box.
#[derive(Clone, Copy)]
pub(super) struct Room {
    pub(super) place: &'static str,
    /// Whether to look first if it fits.
    pub(super) measure: bool,
}

const TMP: Room = Room {
    place: "/tmp",
    measure: false,
};
/// The same after a look whether it fits.
pub(super) const TMP_MEASURED: Room = Room {
    place: "/tmp",
    measure: true,
};
pub(super) const RUN: Room = Room {
    place: "/run",
    measure: true,
};

/// An archive that waits in the box.
pub(super) struct Packed<'g, 'a> {
    pub(super) stage: Stage<'g, 'a>,
    pub(super) len: u64,
    /// What the script said else.
    pub(super) said: ShellExecResponse,
}

/// A scratch file here, gone when dropped. Only this user can read it.
pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(ctx: &Ctx) -> Result<(Scratch, std::fs::File)> {
        let path = ctx.temp.join(format!("propel-box-cp-{}", tree::unique()));
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let f = o.open(&path).map_err(|e| Error::io(path.display(), &e))?;
        Ok((Scratch(path), f))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes until a stop signal: packing a large folder takes a while.
struct UntilStopped<'c, W> {
    ctx: &'c Ctx,
    inner: W,
}

impl<W: Write> Write for UntilStopped<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.ctx.stopped().is_some() {
            return Err(std::io::Error::other("stopped"));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The box, as its shell sees it.
pub(super) struct Guest<'a> {
    pub(super) ctx: &'a Ctx,
    pub(super) client: &'a Client<'a>,
    pub(super) id: &'a str,
    pub(super) name: &'a str,
    /// What it is asked for, for messages: `Copying`.
    pub(super) job: &'static str,
    pub(super) spinner: Spinner,
}

/// How long [`Guest::calmly`] waits after a stop signal before it says so: mostly it is done by then.
const PATIENCE: Duration = Duration::from_secs(1);

impl Guest<'_> {
    /// [`Client::calmly`], which says what it waits for if that takes a while after a stop signal.
    pub(super) fn calmly<T>(&self, f: impl FnOnce() -> T) -> T {
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let spinner = &self.spinner;
        let (signal, poll) = (self.ctx.signal, self.ctx.poll);
        std::thread::scope(|s| {
            s.spawn(move || {
                let mut since = None;
                while ended.recv_timeout(poll) == Err(RecvTimeoutError::Timeout) {
                    match signal.load(Ordering::SeqCst) {
                        0 => {}
                        flag if flag & AGAIN != 0 => break,
                        _ if since.get_or_insert_with(Instant::now).elapsed() >= PATIENCE => {
                            spinner.substatus("waiting for the runtime; Ctrl-C again to stop waiting");
                            break;
                        }
                        _ => {}
                    }
                }
            });
            let done = self.client.calmly(f);
            drop(end);
            done
        })
    }

    /// Runs `script` with `args`; `what` it does, for messages (`couldn't <what>`).
    pub(super) fn run(
        &self,
        what: &str,
        script: &str,
        args: impl IntoIterator<Item = String>,
        timeout: Duration,
    ) -> Result<ShellExecResponse> {
        let argv = ["sh", "-c", script, "sh"].map(str::to_owned).into_iter();
        let req = ShellExecRequest {
            shell: true,
            argv: argv.chain(args).collect(),
            timeout_ms: units::millis(timeout),
        };
        self.client
            .shell(self.id, &req)
            .map_err(|e| match e.code.as_str() {
                code::ENV_UNSUPPORTED => Error::new(
                    code::ENV_UNSUPPORTED,
                    format!(
                        "{} needs a box with debug_exec, and this one was built with 'debug_exec = false'",
                        self.job
                    ),
                )
                .with_hint("Take that out of [snapshot] in its recipe, and start the box again"),
                code::TIMEOUT => Error::new(
                    code::TIMEOUT,
                    format!(
                        "The box couldn't {what} within {}",
                        units::human_duration(timeout)
                    ),
                ),
                _ => e,
            })
    }

    /// [`Guest::run`], and its output once it exited 0.
    pub(super) fn done(
        &self,
        what: &str,
        script: &str,
        args: impl IntoIterator<Item = String>,
        timeout: Duration,
    ) -> Result<String> {
        let r = self.run(what, script, args, timeout)?;
        if r.status == 0 {
            Ok(r.stdout)
        } else {
            Err(failed(what, &r))
        }
    }

    fn kinds(&self, paths: &[&str]) -> Result<Vec<Kind>> {
        let args = paths.iter().map(|p| arg(p));
        let said = self.done("look at the path", KINDS, args, STEP)?;
        let kinds: Vec<Kind> = said
            .lines()
            .map(|l| match l {
                "dir" => Kind::Folder,
                "file" => Kind::File,
                "none" => Kind::Nothing,
                _ => Kind::Other,
            })
            .collect();
        if kinds.len() == paths.len() {
            Ok(kinds)
        } else {
            Err(broke_off())
        }
    }

    /// `path` in this box, for people.
    fn at(&self, path: &str) -> String {
        format!("{}:{path}", self.name)
    }

    fn progress(&self, done: u64, total: u64) {
        let (done, total) = (units::human_bytes(done), units::human_bytes(total));
        self.spinner.substatus(&format!("{done} of {total}"));
    }

    /// Copies `src` into the box.
    fn put(&self, src: &Place<PathBuf>, dest: &Place<String>) -> Result<Copied> {
        let source = Source::new(kind_here(&src.path)?, src, &src.path.display().to_string())?;
        let name = match source {
            Source::Contents => None,
            _ => own_name(&src.path)?,
        };
        // A root has no name: what is in it goes.
        let source = if name.is_none() { Source::Contents } else { source };
        let own = name.as_deref().map(|n| join(&dest.path, n));
        let paths: Vec<&str> = std::iter::once(dest.path.as_str())
            .chain(own.as_deref())
            .collect();
        let kinds = self.kinds(&paths)?;
        let refused = |path: &str, why: &str| Error::invalid(format!("{} {why}", self.at(path)));
        let to = match source.under_own_name(kinds[0], dest.folder()) {
            Err(why) => return Err(refused(&dest.path, why)),
            Ok(false) => dest.path.clone(),
            Ok(true) => {
                let own = own.unwrap_or_default();
                if let Some(why) = source.in_the_way(kinds[1]) {
                    return Err(refused(&own, why));
                }
                own
            }
        };

        let (scratch, f) = Scratch::new(self.ctx)?;
        let packed = self.pack(&src.path, &f);
        self.ctx.check_stopped()?;
        let (sum, mode) = packed?;
        let len = f
            .metadata()
            .map_err(|e| Error::io(scratch.0.display(), &e))?
            .len();

        let what = format!("put the files at {}", self.at(&to));
        let (parent, last) = to.rsplit_once('/').unwrap_or(("", &to));
        let beside = arg(&join(parent, &format!(".propel-box-cp-{}", tree::unique())));
        let mut stage = Stage::at(self, TMP.place);
        stage.beside = Some(beside.clone());
        stage.open()?.room(len, sum)?;
        self.send(&stage, f, len)?;
        let dir = stage.dir.clone();
        match mode {
            Some(mode) => {
                let args = [dir, arg(parent), beside, arg(&to), format!("{mode:o}")];
                self.done(&what, PUT_FILE, args, WORK)?
            }
            None => self.done(&what, PUT_DIR, [dir, beside, format!("../{last}")], WORK)?,
        };
        Ok(Copied {
            to: self.at(&to),
            sum,
            warnings: Vec::new(),
        })
    }

    /// Packs the file or folder `src` into `f`: what is in it, and a single file's mode.
    fn pack(&self, src: &Path, f: &std::fs::File) -> Result<(Sum, Option<u32>)> {
        let io = |e: std::io::Error| Error::io(format!("pack {}", src.display()), &e);
        let w = UntilStopped {
            ctx: self.ctx,
            inner: std::io::BufWriter::new(f),
        };
        let mut gz = flate2::write::GzEncoder::new(w, flate2::Compression::fast());
        let packed = if src.is_dir() {
            let sum = tree::pack(src, &mut gz, Path::to_path_buf, &|m| Error::invalid(m))?;
            (sum, None)
        } else {
            let mode = tree::file_mode(&std::fs::metadata(src).map_err(io)?);
            let mut body = Steady::open(src).map_err(io)?;
            std::io::copy(&mut body, &mut gz).map_err(io)?;
            if let Some(why) = body.changed(src) {
                return Err(Error::invalid(why));
            }
            let bytes = body.len;
            (Sum { files: 1, bytes }, Some(mode))
        };
        gz.finish().and_then(|mut w| w.flush()).map_err(io)?;
        Ok(packed)
    }

    /// Sends the `len` bytes of `f` into the stage's archive.
    fn send(&self, stage: &Stage<'_, '_>, mut f: std::fs::File, len: u64) -> Result<()> {
        f.rewind().map_err(|e| Error::io("read the archive", &e))?;
        let mut sent = 0;
        while sent < len {
            self.progress(sent, len);
            let mut chunk = Vec::with_capacity(PIECE * PIECES);
            Read::by_ref(&mut f)
                .take((PIECE * PIECES) as u64)
                .read_to_end(&mut chunk)
                .map_err(|e| Error::io("read the archive", &e))?;
            let pieces = chunk.chunks(PIECE).map(|c| BASE64.encode(c));
            let args = std::iter::once(stage.dir.clone()).chain(pieces);
            self.done("take the files", APPEND, args, STEP)?;
            sent += chunk.len() as u64;
        }
        Ok(())
    }

    /// Copies `src` out of the box.
    fn take(&self, src: &Place<String>, dest: &Place<PathBuf>) -> Result<Copied> {
        let there = self.at(&src.path);
        let source = Source::new(self.kinds(&[&src.path])?[0], src, &there).map_err(|e| {
            if e.code == code::NOT_FOUND {
                e.with_hint("The path is relative to the server directory")
            } else {
                e
            }
        })?;
        let refused = |path: &Path, why: &str| Error::invalid(format!("{} {why}", path.display()));
        let to = match source.under_own_name(kind_here(&dest.path)?, dest.folder()) {
            Err(why) => return Err(refused(&dest.path, why)),
            Ok(false) => dest.path.clone(),
            Ok(true) => {
                let name = src.path.rsplit('/').next().unwrap_or_default();
                let name = tree::safe(name).map_err(|why| Error::invalid(format!("{name:?} {why}")))?;
                let own = dest.path.join(name);
                if let Some(why) = source.in_the_way(kind_here(&own)?) {
                    return Err(refused(&own, why));
                }
                if source == Source::Folder && own.is_symlink() {
                    return Err(refused(&own, "is a symlink, and nothing is written through one"));
                }
                own
            }
        };

        let (scratch, f) = Scratch::new(self.ctx)?;
        let mut warnings = Vec::new();
        let exec = {
            let script = match source {
                Source::File => TAKE_FILE,
                _ => TAKE_DIR,
            };
            let packed = self.packed(&format!("pack {there}"), script, &[arg(&src.path)], &[TMP, RUN])?;
            if packed.said.status == 1 {
                warnings.push(
                    "Some files changed while they were copied; for a world, run \"save-all flush\" first"
                        .to_owned(),
                );
            }
            self.receive(&packed.stage, f, packed.len)?;
            packed.said.stdout.split_whitespace().nth(1) == Some("x")
        };
        self.ctx.check_stopped()?;

        let go_on = || self.ctx.check_stopped();
        let sum = if source == Source::File {
            // The user's own symlink to a file stays, and the file it names is replaced.
            let own_link = to == dest.path && to.is_symlink();
            let real = own_link.then(|| to.canonicalize().ok()).flatten();
            Sum {
                files: 1,
                bytes: tree::unpack_file(&scratch.0, real.as_ref().unwrap_or(&to), exec, &go_on)?,
            }
        } else {
            let u = tree::unpack(&scratch.0, &to, &go_on)?;
            warnings.extend(u.skipped.iter().map(|s| format!("Left out {s}")));
            u.sum
        };
        Ok(Copied {
            to: to.display().to_string(),
            sum,
            warnings,
        })
    }

    /// Packs with `script` in the first of `rooms` where that works. After any failure the next one is
    /// tried: what is wrong with a place is seldom said as it is. `script`: an [`on_archive`] that gets
    /// what is to measure, then `args`, and exits 1 when files changed meanwhile.
    pub(super) fn packed(
        &self,
        what: &str,
        script: &str,
        args: &[String],
        rooms: &[Room],
    ) -> Result<Packed<'_, '_>> {
        let mut before: Option<Error> = None;
        for room in rooms {
            let mut e = match self.packed_in(what, script, args, *room) {
                Ok(p) => return Ok(p),
                Err(e) => e,
            };
            self.ctx.check_stopped()?;
            if let Some(b) = before.filter(|b| *b != e) {
                let lines = std::iter::once(b.message).chain(b.detail);
                e.detail.extend(lines);
            }
            before = Some(e);
        }
        Err(before.unwrap_or_else(broke_off))
    }

    fn packed_in(&self, what: &str, script: &str, args: &[String], room: Room) -> Result<Packed<'_, '_>> {
        let stage = Stage::at(self, room.place);
        let free = stage.open()?;
        let args = |measure: &str| {
            let own = [stage.dir.clone(), measure.to_owned()];
            own.into_iter().chain(args.iter().cloned())
        };
        if room.measure {
            let need = self.done(what, script, args("measure"), WORK)?;
            let need: u64 = need.trim().parse().map_err(|_| broke_off())?;
            free.archive(need, room, self.name)?;
        }
        let said = self.run(what, script, args(""), WORK)?;
        let len = said.stdout.split_whitespace().next();
        let len = match (said.status, len.and_then(|n| n.parse::<u64>().ok())) {
            (0 | 1, Some(len)) => len,
            (0, None) => return Err(broke_off()),
            _ => return Err(failed(what, &said)),
        };
        Ok(Packed { stage, len, said })
    }

    /// Writes the stage's archive, `len` bytes long, to `f`.
    pub(super) fn receive(&self, stage: &Stage<'_, '_>, mut f: std::fs::File, len: u64) -> Result<()> {
        if len > tree::MAX_UNPACKED {
            return Err(broke_off());
        }
        let mut got = 0;
        while got < len {
            self.progress(got, len);
            let n = READ.min(len - got);
            let args = [stage.dir.clone(), (got + 1).to_string(), n.to_string()];
            let mut text = self.done("hand out the files", READ_AT, args, STEP)?;
            text.retain(|c| !c.is_ascii_whitespace());
            let bytes = BASE64.decode(&text).map_err(|_| broke_off())?;
            if bytes.len() as u64 != n {
                return Err(broke_off());
            }
            f.write_all(&bytes)
                .map_err(|e| Error::io("write what the box sent", &e))?;
            got += n;
        }
        Ok(())
    }
}

/// The box answered something other than what its script prints.
pub(super) fn broke_off() -> Error {
    Error::internal("The box's answer isn't what was asked for; try again")
}

/// The script that should `what` exited with an error: the last lines it said, and what helps.
pub(super) fn failed(what: &str, r: &ShellExecResponse) -> Error {
    let mut e = Error::invalid(format!("The box couldn't {what}"));
    let said: Vec<String> = r
        .stderr
        .lines()
        .map(|l| strip_ansi(l).chars().filter(|c| !c.is_control()).collect())
        .filter(|l: &String| !l.trim().is_empty())
        .collect();
    for l in &said[said.len().saturating_sub(5)..] {
        e = e.with_detail(l.chars().take(300).collect::<String>());
    }
    if r.stderr.contains("No space left on device") {
        e = e.with_hint(MORE_ROOM);
    }
    e
}

const MORE_ROOM: &str = "Copy less at once, or give the box more: tmp_mib (what is copied, packed; \
                         default 256) and run_mib (what its server writes; default 768) under [vm] in its recipe";

/// The folder in the guest (in `/tmp`, but for [`Stage::at`]) that an archive waits in; removed when
/// dropped, whatever happened, with what was unpacked beside its place.
pub(super) struct Stage<'g, 'a> {
    guest: &'g Guest<'a>,
    pub(super) dir: String,
    beside: Option<String>,
}

impl<'g, 'a> Stage<'g, 'a> {
    /// One in the guest's folder `place`.
    fn at(guest: &'g Guest<'a>, place: &str) -> Stage<'g, 'a> {
        Stage {
            guest,
            dir: format!("{place}/propel-box-cp-{}", tree::unique()),
            beside: None,
        }
    }

    /// Makes it.
    fn open(&self) -> Result<Free> {
        let said = self
            .guest
            .done("make a temporary folder", OPEN, [self.dir.clone()], STEP)?;
        let kib = |l: &str, n: usize| {
            let kib = l.split_whitespace().nth(n)?.parse::<u64>().ok()?;
            kib.checked_mul(1024)
        };
        let memory = said.lines().nth(2).and_then(|l| kib(l, 1));
        let mut free = said.lines().map(|l| kib(l, 3));
        Ok(Free {
            place: free.next().flatten(),
            server: free.next().flatten(),
            memory,
        })
    }
}

/// The bytes free in a box, where it says that.
struct Free {
    /// Where the archive waits.
    place: Option<u64>,
    /// In the server directory.
    server: Option<u64>,
    memory: Option<u64>,
}

/// The most that has to stay free beside an archive.
const SPARE: u64 = 64 << 20;

impl Free {
    /// Refuses an archive of `need` bytes that doesn't fit into `room` of the box `name`: it may have
    /// grown until it is packed, and the server in the box goes on needing its memory, and `/run`.
    fn archive(&self, need: u64, room: Room, name: &str) -> Result<()> {
        let grown = need.saturating_add(need / 8);
        let spared = grown.saturating_add(need.min(SPARE));
        let in_place = if room.place == RUN.place { spared } else { grown };
        for (least, free, at) in [
            (in_place, self.place, format!("in its {}", room.place)),
            (spared, self.memory, "in its memory".to_owned()),
        ] {
            if let Some(free) = free
                && least > free
            {
                return Err(Error::invalid(format!(
                    "Packing the files needs {}, and {name} has only {} left {at}",
                    units::human_bytes(least),
                    units::human_bytes(free)
                ))
                .with_hint(MORE_ROOM));
            }
        }
        Ok(())
    }

    /// Refuses an archive of `len` bytes holding `sum` that doesn't fit.
    fn room(&self, len: u64, sum: Sum) -> Result<()> {
        // Each file takes whole pages.
        let unpacked = sum.bytes.saturating_add(sum.files.saturating_mul(4096));
        for (need, free, at) in [
            (len, self.place, "in its /tmp"),
            (unpacked, self.server, "for what its server writes"),
        ] {
            if let Some(free) = free
                && need > free
            {
                return Err(Error::invalid(format!(
                    "This takes {}, and the box has {} left {at}",
                    units::human_bytes(need),
                    units::human_bytes(free)
                ))
                .with_hint(MORE_ROOM));
            }
        }
        Ok(())
    }
}

impl Drop for Stage<'_, '_> {
    fn drop(&mut self) {
        // After a stop signal too, which would cut an ordinary request short.
        let args = std::iter::once(self.dir.clone()).chain(self.beside.clone());
        let _ = self
            .guest
            .calmly(|| self.guest.run("clean up", CLEAN, args, STEP));
    }
}

#[cfg(test)]
mod tests;
