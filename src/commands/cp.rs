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
//! refused before it starts (not on gVisor, where the server directory is an overlay in memory that
//! `run_mib` doesn't cap and `df` says is endless). The folder always goes again ([`Stage`]), also
//! after an error or a stop signal; one still being written to can't come back, as its directory
//! is gone.
//!
//! **Into the box** go regular files and directories only: a symlink inside SRC is refused, as in a
//! world ([`crate::tree`]). A single file is written beside its place and renamed into it, so a
//! plugin never reads half of one; a folder's files are replaced one after another. They are the
//! server's own (root), executable or not as here, and as new as the copy.
//!
//! **Out of the box** nothing is trusted ([`crate::tree::unpack`]), and nothing is written here
//! before all of it has arrived. What isn't a file or a folder is left out, with a warning. That
//! files changed while `tar` read them (its exit 1) is a warning too.
//!
//! **Output:** what was copied and how long it took; `--json`: `{box, from, to, files, bytes,
//! warnings}`, `to` being where it ended up. A SRC that isn't there is `not_found` (14), like other
//! wrong arguments.

use super::{Out, find_box};
use crate::api::{SHELL_CAPTURE, ShellExecRequest, ShellExecResponse, strip_ansi};
use crate::cli::CpArgs;
use crate::client::Client;
use crate::ctx::{Ctx, Os};
use crate::error::{Error, Result, code, exit};
use crate::tree::{self, Steady, Sum};
use crate::ui::Spinner;
use crate::units;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How much of the archive one argument carries: 120000 base64 characters, under Linux's 128 KiB.
const PIECE: usize = 90_000;
/// How many such arguments a request has: 720000 characters, under the runtime's 1 MiB line.
const PIECES: usize = 6;
/// How much of the archive comes out at once.
const READ: u64 = 189_000;

// As base64, broken into lines of 76, what is read stays within what the runtime keeps of an output.
const _: () = assert!((READ as usize).div_ceil(3) * 4 * 77 / 76 < SHELL_CAPTURE);
const _: () = assert!(PIECE.is_multiple_of(3) && PIECE / 3 * 4 < 128 << 10);
const _: () = assert!(PIECE / 3 * 4 * PIECES < (1 << 20) - (64 << 10));

/// How long a step in the box may take.
const STEP: Duration = Duration::from_secs(60);
/// How long packing or unpacking there may take.
const WORK: Duration = Duration::from_secs(15 * 60);

/// What each argument is: `dir`, `file`, `other` or `none`, a line each.
const KINDS: &str = r#"for p; do
  if [ -d "$p" ]; then echo dir
  elif [ -f "$p" ]; then echo file
  elif [ -e "$p" ] || [ -L "$p" ]; then echo other
  else echo none
  fi
done"#;

/// Makes the folder $1; then the free space there and in the server directory, as `df` says it: a
/// line each, empty if it doesn't.
const OPEN: &str = r#"mkdir -m 700 -- "$1" || exit
for d in "$1" .; do printf '%s\n' "$(df -Pk "$d" | tail -n 1)"; done"#;

/// Appends the base64 pieces after $1 to it.
const APPEND: &str = r#"f=$1; shift
for c; do printf %s "$c"; done | base64 -d >> "$f""#;

/// Unpacks the file in $1 into the folder $2 as $3, and renames it to $4, with mode $5.
const PUT_FILE: &str = r#"trap 'rm -f -- "$3"' EXIT
mkdir -p -- "$2" && gzip -dc < "$1" > "$3" && chmod -- "$5" "$3" && mv -f -- "$3" "$4""#;

/// Unpacks the tar $1 into the folder $2 (`-m`: as new as now, `-o`: as this user's).
const PUT_DIR: &str = r#"mkdir -p -- "$2" && cd -- "$2" && tar -x -z -m -o -f "$1""#;

/// Packs the file $1 into $2; its size there, and whether $1 is executable.
const TAKE_FILE: &str = r#"gzip -c < "$1" > "$2" && wc -c < "$2" && if [ -x "$1" ]; then echo x; fi"#;

/// Packs what is in the folder $1 into $2; its size there. Exits 1 when files changed meanwhile.
const TAKE_DIR: &str = r#"cd -- "$1" || exit 2
tar -c -z -f "$2" .
s=$?
[ "$s" -le 1 ] || exit "$s"
wc -c < "$2"
exit "$s""#;

/// $3 bytes of $1 from byte $2 (the first is 1) on.
const READ_AT: &str = r#"tail -c "+$2" "$1" | head -c "$3" | base64"#;

/// Removes its arguments (again when something was just being written there).
const CLEAN: &str = r#"rm -rf -- "$@" || { sleep 1; rm -rf -- "$@"; }"#;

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
    // Without what its end said, which would hide that it is a file.
    let path = Path::new(s).components().collect();
    Ok(Side::Here(Place::new(path, last)))
}

/// The path of the argument `s` in the server directory: without `.` and doubled `/`.
fn in_box(s: &str, path: &str) -> Result<Place<String>> {
    let parts: Vec<&str> = path.split('/').filter(|p| !matches!(*p, "" | ".")).collect();
    if path.starts_with('/') || path.contains('\\') || parts.contains(&"..") {
        return Err(Error::invalid(format!(
            "{s:?}: a path in a box is relative to its server directory, /-separated (no absolute \
             path, .. or \\)"
        )));
    }
    let last = path.rsplit('/').next().unwrap_or_default();
    let mut p = Place::new(parts.join("/"), last);
    // The server directory itself has no name to copy it under.
    p.contents |= parts.is_empty();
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

/// Whether SRC goes into DEST under its own name, rather than as DEST; else why it can't go there.
/// `folder`: SRC is one; `contents`: only what is in it goes; `at`: what DEST is now; `into`: its
/// path says that it is a folder.
fn under_own_name(folder: bool, contents: bool, at: Kind, into: bool) -> Result<bool, &'static str> {
    match at {
        Kind::Other => Err(NOT_PLAIN),
        Kind::File if folder || into => Err(NO_FOLDER),
        Kind::File => Ok(false),
        Kind::Folder => Ok(!contents),
        Kind::Nothing => Ok(!contents && into),
    }
}

/// Why SRC (a `folder` or a file) can't replace what is `there` under its own name.
fn in_the_way(folder: bool, there: Kind) -> Option<&'static str> {
    match there {
        Kind::Other => Some(NOT_PLAIN),
        Kind::File if folder => Some(NO_FOLDER),
        Kind::Folder if !folder => Some("is a folder, not a file"),
        _ => None,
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

/// A scratch file here, gone when dropped. Only this user can read it.
struct Scratch(PathBuf);

impl Scratch {
    fn new(ctx: &Ctx) -> Result<(Scratch, std::fs::File)> {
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
struct Guest<'a> {
    ctx: &'a Ctx,
    client: &'a Client<'a>,
    id: &'a str,
    name: &'a str,
    spinner: Spinner,
}

impl Guest<'_> {
    /// Runs `script` with `args`; `what` it does, for messages (`couldn't <what>`).
    fn run(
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
                    "Copying needs a box with debug_exec, and this one was built with 'debug_exec = false'",
                )
                .with_hint("Take that out of [snapshot] in its recipe, and start the box again"),
                // No --expect that timed out: the box didn't do its part.
                code::TIMEOUT => Error::new(
                    code::TIMEOUT,
                    format!(
                        "The box couldn't {what} within {}",
                        units::human_duration(timeout)
                    ),
                )
                .exit_as(exit::ENGINE),
                _ => e,
            })
    }

    /// [`Guest::run`], and its output once it exited 0.
    fn done(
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
        // Off a terminal every step would be a line.
        if self.spinner.animated() {
            self.spinner.substatus(&format!(
                "{} of {}",
                units::human_bytes(done),
                units::human_bytes(total)
            ));
        }
    }

    /// Copies `src` into the box.
    fn put(&self, src: &Place<PathBuf>, dest: &Place<String>) -> Result<Copied> {
        let here = src.path.display();
        let folder = match kind_here(&src.path)? {
            Kind::Nothing => return Err(Error::not_found(format!("There is no {here}"))),
            Kind::Other => return Err(Error::invalid(format!("{here} {NOT_PLAIN}"))),
            Kind::File if src.folder() => return Err(Error::invalid(format!("{here} {NO_FOLDER}"))),
            k => k == Kind::Folder,
        };
        let name = if src.contents { None } else { own_name(&src.path)? };
        let own = name.as_deref().map(|n| join(&dest.path, n));
        let paths: Vec<&str> = std::iter::once(dest.path.as_str())
            .chain(own.as_deref())
            .collect();
        let kinds = self.kinds(&paths)?;
        let refused = |path: &str, why: &str| Error::invalid(format!("{} {why}", self.at(path)));
        let to = match under_own_name(folder, own.is_none(), kinds[0], dest.folder()) {
            Err(why) => return Err(refused(&dest.path, why)),
            Ok(false) => dest.path.clone(),
            Ok(true) => {
                let own = own.unwrap_or_default();
                if let Some(why) = in_the_way(folder, kinds[1]) {
                    return Err(refused(&own, why));
                }
                own
            }
        };

        let (scratch, f) = Scratch::new(self.ctx)?;
        let packed = self.pack(src, folder, &f);
        self.ctx.check_stopped()?;
        let (sum, mode) = packed?;
        let len = f
            .metadata()
            .map_err(|e| Error::io(scratch.0.display(), &e))?
            .len();

        let (parent, _) = to.rsplit_once('/').unwrap_or(("", &to));
        let beside = arg(&join(parent, &format!(".propel-box-cp-{}", tree::unique())));
        let stage = Stage::new(self, (!folder).then(|| beside.clone()));
        stage.room(&stage.open()?, len, sum)?;
        self.send(&stage, f, len)?;
        let what = format!("put the files at {}", self.at(&to));
        let archive = stage.archive();
        if folder {
            self.done(&what, PUT_DIR, [archive, arg(&to)], WORK)?;
        } else {
            let mode = format!("{mode:o}");
            self.done(
                &what,
                PUT_FILE,
                [archive, arg(parent), beside, arg(&to), mode],
                WORK,
            )?;
        }
        Ok(Copied {
            to: self.at(&to),
            sum,
            warnings: Vec::new(),
        })
    }

    /// Packs `src` into `f`: what is in it, and a single file's mode.
    fn pack(&self, src: &Place<PathBuf>, folder: bool, f: &std::fs::File) -> Result<(Sum, u32)> {
        let io = |e: std::io::Error| Error::io(format!("pack {}", src.path.display()), &e);
        let w = UntilStopped {
            ctx: self.ctx,
            inner: std::io::BufWriter::new(f),
        };
        let mut gz = flate2::write::GzEncoder::new(w, flate2::Compression::fast());
        let packed = if folder {
            (tree::pack(&src.path, &mut gz, &|m| Error::invalid(m))?, 0)
        } else {
            let mode = tree::file_mode(&std::fs::metadata(&src.path).map_err(io)?);
            let mut body = Steady::open(&src.path).map_err(io)?;
            std::io::copy(&mut body, &mut gz).map_err(io)?;
            if let Some(why) = body.changed(&src.path) {
                return Err(Error::invalid(why));
            }
            let bytes = body.len;
            (Sum { files: 1, bytes }, mode)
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
            let args = std::iter::once(stage.archive()).chain(pieces);
            self.done("take the files", APPEND, args, STEP)?;
            sent += chunk.len() as u64;
        }
        Ok(())
    }

    /// Copies `src` out of the box.
    fn take(&self, src: &Place<String>, dest: &Place<PathBuf>) -> Result<Copied> {
        let there = self.at(&src.path);
        let folder = match self.kinds(&[&src.path])?[0] {
            Kind::Nothing => {
                return Err(Error::not_found(format!("There is no {there}"))
                    .with_hint("The path is relative to the server directory"));
            }
            Kind::Other => return Err(Error::invalid(format!("{there} {NOT_PLAIN}"))),
            Kind::File if src.folder() => return Err(Error::invalid(format!("{there} {NO_FOLDER}"))),
            k => k == Kind::Folder,
        };
        let refused = |path: &Path, why: &str| Error::invalid(format!("{} {why}", path.display()));
        let at = kind_here(&dest.path)?;
        let to = match under_own_name(folder, src.contents, at, dest.folder()) {
            Err(why) => return Err(refused(&dest.path, why)),
            // The user's own symlink to a file: the file it names is replaced.
            Ok(false) if at == Kind::File => dest.path.canonicalize().unwrap_or(dest.path.clone()),
            Ok(false) => dest.path.clone(),
            Ok(true) => {
                let name = src.path.rsplit('/').next().unwrap_or_default();
                let name = tree::safe(name)
                    .ok_or_else(|| Error::invalid(format!("{name:?} can't be a file's name here")))?;
                let own = dest.path.join(name);
                if let Some(why) = in_the_way(folder, kind_here(&own)?) {
                    return Err(refused(&own, why));
                }
                if folder && own.is_symlink() {
                    return Err(refused(&own, "is a symlink, and nothing is written through one"));
                }
                own
            }
        };

        let (scratch, f) = Scratch::new(self.ctx)?;
        let mut warnings = Vec::new();
        let exec = {
            let stage = Stage::new(self, None);
            stage.open()?;
            let script = if folder { TAKE_DIR } else { TAKE_FILE };
            let what = format!("pack {there}");
            let r = self.run(&what, script, [arg(&src.path), stage.archive()], WORK)?;
            let mut said = r.stdout.split_whitespace();
            let len = said.next().and_then(|n| n.parse::<u64>().ok());
            match (r.status, len) {
                (0, Some(_)) => {}
                (1, Some(_)) if folder => warnings.push(
                    "Some files changed while they were copied; for a world, run \"save-all flush\" first"
                        .to_owned(),
                ),
                _ => return Err(failed(&what, &r)),
            }
            self.receive(&stage, f, len.unwrap_or_default())?;
            said.next() == Some("x")
        };
        self.ctx.check_stopped()?;

        let sum = if folder {
            let u = tree::unpack(&scratch.0, &to, &|| self.ctx.check_stopped())?;
            warnings.extend(u.skipped.iter().map(|s| format!("Left out {s}")));
            u.sum
        } else {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|e| Error::io(parent.display(), &e))?;
            }
            Sum {
                files: 1,
                bytes: tree::unpack_file(&scratch.0, &to, exec)?,
            }
        };
        Ok(Copied {
            to: to.display().to_string(),
            sum,
            warnings,
        })
    }

    /// Writes the stage's archive, `len` bytes long, to `f`.
    fn receive(&self, stage: &Stage<'_, '_>, mut f: std::fs::File, len: u64) -> Result<()> {
        if len > tree::MAX_UNPACKED {
            return Err(broke_off());
        }
        let mut got = 0;
        while got < len {
            self.progress(got, len);
            let n = READ.min(len - got);
            let args = [stage.archive(), (got + 1).to_string(), n.to_string()];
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
fn broke_off() -> Error {
    Error::internal("The box's answer isn't what was asked for; try again")
}

/// The script that should `what` exited with an error: the last lines it said, and what helps.
fn failed(what: &str, r: &ShellExecResponse) -> Error {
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

/// The folder in the guest's `/tmp` that an archive waits in; removed when dropped, whatever
/// happened, with the file being written beside its place.
struct Stage<'g, 'a> {
    guest: &'g Guest<'a>,
    dir: String,
    beside: Option<String>,
}

impl<'g, 'a> Stage<'g, 'a> {
    fn new(guest: &'g Guest<'a>, beside: Option<String>) -> Stage<'g, 'a> {
        Stage {
            guest,
            dir: format!("/tmp/propel-box-cp-{}", tree::unique()),
            beside,
        }
    }

    fn archive(&self) -> String {
        format!("{}/archive", self.dir)
    }

    /// Makes it; the bytes free there and in the server directory, where `df` says it.
    fn open(&self) -> Result<Vec<Option<u64>>> {
        let said = self
            .guest
            .done("make a temporary folder", OPEN, [self.dir.clone()], STEP)?;
        Ok(said
            .lines()
            .map(|l| {
                let kib = l.split_whitespace().nth(3)?.parse::<u64>().ok()?;
                kib.checked_mul(1024)
            })
            .collect())
    }

    /// Refuses an archive of `len` bytes holding `sum` that doesn't fit into what is `free`.
    fn room(&self, free: &[Option<u64>], len: u64, sum: Sum) -> Result<()> {
        // Each file takes whole pages.
        let unpacked = sum.bytes.saturating_add(sum.files.saturating_mul(4096));
        for (need, free, at) in [
            (len, free.first(), "in its /tmp"),
            (unpacked, free.get(1), "for what its server writes"),
        ] {
            if let Some(Some(free)) = free
                && need > *free
            {
                return Err(Error::invalid(format!(
                    "This takes {}, and the box has {} left {at}",
                    units::human_bytes(need),
                    units::human_bytes(*free)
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
        self.guest.client.calm();
        let args = std::iter::once(self.dir.clone()).chain(self.beside.clone());
        let _ = self.guest.run("clean up", CLEAN, args, STEP);
    }
}

#[cfg(test)]
mod tests;
