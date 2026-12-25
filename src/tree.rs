//! A folder's files: listed ([`files`]), packed as a tar ([`pack`]: `--world`, `propel box cp`
//! into a box) and unpacked from one ([`unpack`]: `cp` out of a box).
//!
//! **Packing is deterministic,** byte for byte what the engine's `resolve/world.rs` makes: entries
//! in byte order of their relative path (a directory before its contents), GNU headers, mtime 0,
//! uid/gid 0, no owner names, directories 0755, files 0755 when owner-executable else 0644, `/`
//! separators on every platform. Only regular files and directories: a symlink is refused, never
//! followed. A file whose length changes while it is packed fails the pack ("changed while it was
//! packed"), as the engine's does, instead of leaving a corrupt tar.
//!
//! Names are packed as they are ([`Path::to_path_buf`]) or as the engine packs a world's
//! ([`slashed`]), which differ only where a name isn't UTF-8.
//!
//! **Unpacking never trusts the archive:** a plugin in the box may have made anything there, or the
//! `tar` itself.
//! - All of it is unpacked into a new folder on the destination's disk first ([`Staging`]), then
//!   each file is renamed into its place. So a broken archive, a name that this disk can't have, a
//!   full disk or a stop signal leaves the destination as it was, and nobody reads half a file.
//! - A name that is absolute or climbs out with `..` refuses the whole archive; so do two that are
//!   one to this disk (`A` and `a` on most Macs), as one would silently replace the other.
//! - What is written adds up to at most [`MAX_UNPACKED`]; the entries, their names and what
//!   describes one are limited too ([`MAX_ENTRIES`], [`MAX_NAMES`], [`HEADERS`]), so that a small
//!   archive can take neither the disk nor the memory.
//! - Only regular files and directories are made. A hard link to a file of the archive becomes a
//!   copy of it; a symlink, a pipe, a device, or a name that Windows can't have is skipped and
//!   named in [`Unpacked::skipped`].
//! - Nothing is written through a symlink below the destination. One where a directory must go is
//!   refused, one where a file must go is replaced.
//! - Files get this user's default modes, executable or not as in the box; no owner, no times.

use crate::error::{Error, Result};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

/// The most an archive may unpack to.
pub const MAX_UNPACKED: u64 = 16 << 30;
/// The most entries an archive may have, and bytes their names.
const MAX_ENTRIES: u64 = 1_000_000;
const MAX_NAMES: u64 = 256 << 20;
/// The most an archive may say between two files' contents (long names, extended headers): the tar
/// reader keeps that in memory.
const HEADERS: u64 = 1 << 20;

/// Makes the refusal that says `message` of a path, in its caller's words.
pub type Refuse<'a> = &'a dyn Fn(String) -> Error;

/// How much was packed or unpacked: files (not directories) and their bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sum {
    pub files: u64,
    pub bytes: u64,
}

/// What [`unpack`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unpacked {
    pub sum: Sum,
    /// What it left out, and why.
    pub skipped: Vec<String>,
    /// Whether that has a file that was fine in the box, and only this disk can't have it.
    pub lost: bool,
    /// The files that are executable there.
    pub programs: Vec<PathBuf>,
}

/// 8 random hex digits, for a name that no other run uses (time and process id hashed: not secret,
/// only distinct).
pub fn unique() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let h = Sha256::digest(format!("{t}-{}-{n}", std::process::id()).as_bytes());
    hex::encode(&h[..4])
}

/// Why a name in an archive is no path here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsafe {
    /// It is absolute, climbs out with `..`, or is the folder itself.
    Outside,
    /// Windows: a `:` in it names a drive or a file's hidden stream.
    Colon,
}

impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Unsafe::Outside => "lies outside the folder it is in",
            Unsafe::Colon => "has a ':', which a name on Windows can't",
        })
    }
}

/// `name` as a relative path inside an archive's directory.
pub fn safe(name: impl AsRef<Path>) -> Result<PathBuf, Unsafe> {
    let name = name.as_ref();
    if cfg!(windows) && name.to_string_lossy().contains(':') {
        return Err(Unsafe::Colon);
    }
    let mut out = PathBuf::new();
    for c in name.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => return Err(Unsafe::Outside),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Unsafe::Outside);
    }
    Ok(out)
}

/// A name from an archive for people: escaped, as it may hold anything, and not endless.
fn shown(name: &Path) -> String {
    const MOST: usize = 500;
    let s = format!("{name:?}");
    if s.chars().count() <= MOST {
        return s;
    }
    s.chars().take(MOST).chain("…\"".chars()).collect()
}

/// Whether `rel` is macOS's litter, not the user's: `__MACOSX/…`, `.DS_Store`, `._*` AppleDouble
/// files.
pub fn litter(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == "__MACOSX")
        || rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == ".DS_Store" || n.starts_with("._"))
}

/// Every entry under `root`, relative, sorted (a directory before its contents).
fn entries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        let dir = root.join(&rel);
        for e in std::fs::read_dir(&dir).map_err(|e| Error::io(dir.display(), &e))? {
            let e = e.map_err(|e| Error::io(dir.display(), &e))?;
            let child = rel.join(e.file_name());
            if e.file_type()
                .map_err(|err| Error::io(e.path().display(), &err))?
                .is_dir()
            {
                dirs.push(child.clone());
            }
            out.push(child);
        }
    }
    out.sort();
    Ok(out)
}

/// The refusal of something that is neither a regular file nor a directory.
fn not_plain(path: &Path) -> String {
    format!(
        "{} is not a file or directory (a symlink?); only those can go into a server",
        path.display()
    )
}

/// [`all_files`] without [`litter`].
pub fn files(root: &Path, refuse: Refuse<'_>) -> Result<Vec<PathBuf>> {
    let mut all = all_files(root, refuse)?;
    all.retain(|rel| !litter(rel));
    Ok(all)
}

/// Every regular file under `root`, relative, sorted. Anything but files and directories is refused.
pub fn all_files(root: &Path, refuse: Refuse<'_>) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for rel in entries(root)? {
        let full = root.join(&rel);
        let t = std::fs::symlink_metadata(&full)
            .map_err(|e| Error::io(full.display(), &e))?
            .file_type();
        if t.is_file() {
            out.push(rel);
        } else if !t.is_dir() {
            return Err(refuse(not_plain(&full)));
        }
    }
    Ok(out)
}

/// `rel` with `/` separators; what isn't UTF-8 in it is replaced, as the engine does.
pub fn slashed(rel: &Path) -> String {
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

/// Whether a file with this mode is executable: by its owner.
pub fn executable(mode: u32) -> bool {
    mode & 0o100 != 0
}

/// The mode a packed entry gets.
fn packed_mode(is_dir: bool, mode: u32) -> u32 {
    if is_dir || executable(mode) { 0o755 } else { 0o644 }
}

#[cfg(unix)]
fn mode_of(m: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode()
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> u32 {
    0o644
}

/// The mode the regular file `m` describes is packed with.
pub fn file_mode(m: &std::fs::Metadata) -> u32 {
    packed_mode(false, mode_of(m))
}

/// Exactly the bytes a file had when it was opened: more or fewer once it is read means that it
/// changed meanwhile ([`Steady::changed`]).
pub struct Steady {
    inner: std::io::Take<std::fs::File>,
    pub len: u64,
    n: u64,
}

impl Steady {
    pub fn open(path: &Path) -> std::io::Result<Steady> {
        let f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        Ok(Steady {
            inner: f.take(len),
            len,
            n: 0,
        })
    }

    /// Why what was read isn't the file, if it isn't.
    pub fn changed(&self, path: &Path) -> Option<String> {
        let now = self.inner.get_ref().metadata().map(|m| m.len()).ok();
        (self.n != self.len || now != Some(self.len)).then(|| {
            format!(
                "{} changed while it was packed (stop what writes it, then re-run)",
                path.display()
            )
        })
    }
}

impl Read for Steady {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k as u64;
        Ok(k)
    }
}

/// Writes the deterministic tar of `root` into `w`, each entry under what `name` makes of its
/// relative path.
pub fn pack<N: AsRef<Path>>(
    root: &Path,
    w: impl Write,
    name: impl Fn(&Path) -> N,
    refuse: Refuse<'_>,
) -> Result<Sum> {
    let mut sum = Sum::default();
    let mut b = tar::Builder::new(w);
    b.follow_symlinks(false);
    let io = |p: &Path, e: std::io::Error| Error::io(format!("pack {}", p.display()), &e);
    for rel in entries(root)? {
        let full = root.join(&rel);
        let m = std::fs::symlink_metadata(&full).map_err(|e| io(&full, e))?;
        let mut h = tar::Header::new_gnu();
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        let ft = m.file_type();
        h.set_mode(packed_mode(ft.is_dir(), mode_of(&m)));
        if ft.is_dir() {
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            b.append_data(&mut h, name(&rel), std::io::empty())
                .map_err(|e| io(&full, e))?;
        } else if ft.is_file() {
            // The size comes from the open file, and exactly that many bytes are packed: a file
            // that changes while it is read fails the pack instead of corrupting the tar.
            let mut body = Steady::open(&full).map_err(|e| io(&full, e))?;
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(body.len);
            b.append_data(&mut h, name(&rel), &mut body)
                .map_err(|e| io(&full, e))?;
            if let Some(why) = body.changed(&full) {
                return Err(refuse(why));
            }
            sum.files += 1;
            sum.bytes += body.len;
        } else {
            return Err(refuse(not_plain(&full)));
        }
    }
    b.into_inner()
        .and_then(|mut w| w.flush())
        .map_err(|e| io(root, e))?;
    Ok(sum)
}

/// Asked while unpacking, again and again: an error ends it.
pub type GoOn<'a> = &'a dyn Fn() -> Result<()>;

/// A new folder on the disk that `dest` is or will be on, for what then moves there. It goes with
/// all that is in it when dropped.
struct Staging(PathBuf);

impl Staging {
    fn new(dest: &Path) -> Result<Staging> {
        let near = dest.ancestors().find(|p| p.is_dir()).unwrap_or(Path::new("."));
        let dir = near.join(format!(".propel-box-{}", unique()));
        std::fs::create_dir(&dir).map_err(|e| Error::io(dir.display(), &e))?;
        Ok(Staging(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mkdirs(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir.display(), &e))
}

/// Moves the file `from` to `to`, over a file or symlink there.
fn settle(from: &Path, to: &Path) -> Result<()> {
    match std::fs::rename(from, to) {
        // Another disk is mounted in the destination.
        Err(e) if e.kind() == ErrorKind::CrossesDevices => across(from, to),
        r => r,
    }
    .map_err(|e| Error::io(shown(to), &e))
}

/// [`settle`] to another disk: a copy there first, beside its place.
fn across(from: &Path, to: &Path) -> std::io::Result<()> {
    let beside = to.with_file_name(format!(".propel-box-{}", unique()));
    let moved = std::fs::copy(from, &beside).and_then(|_| std::fs::rename(&beside, to));
    if moved.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    moved
}

/// What was packed in a box, gunzipped, from its scratch file. It ends with an error when `go_on`
/// says so, or after `left` bytes.
struct Source<'a> {
    inner: flate2::read::GzDecoder<std::fs::File>,
    left: &'a Cell<u64>,
    go_on: GoOn<'a>,
}

impl<'a> Source<'a> {
    fn open(archive: &Path, left: &'a Cell<u64>, go_on: GoOn<'a>) -> Result<Source<'a>> {
        let f = std::fs::File::open(archive).map_err(|e| broken(&e, go_on))?;
        let inner = flate2::read::GzDecoder::new(f);
        Ok(Source { inner, left, go_on })
    }
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.go_on)().is_err() {
            return Err(std::io::Error::other("stopped"));
        }
        let most = usize::try_from(self.left.get()).map_or(buf.len(), |left| left.min(buf.len()));
        if most == 0 && !buf.is_empty() {
            return Err(std::io::Error::other("it says more than it may"));
        }
        let n = self.inner.read(&mut buf[..most])?;
        self.left.set(self.left.get() - n as u64);
        Ok(n)
    }
}

/// Why reading the archive failed: `go_on` said so, or it isn't whole.
fn broken(e: &std::io::Error, go_on: GoOn<'_>) -> Error {
    match go_on() {
        Err(stop) => stop,
        Ok(()) => Error::internal(format!("The box's archive is broken: {e}")),
    }
}

const LESS: &str = "Nothing was written; copy less at once";

fn too_much(cap: u64) -> Error {
    Error::invalid(format!(
        "The files take more than {} in all",
        crate::units::human_bytes(cap)
    ))
    .with_hint(LESS)
}

/// Files being written, up to a cap.
struct Writer<'a> {
    sum: Sum,
    cap: u64,
    go_on: GoOn<'a>,
}

impl Writer<'_> {
    /// Writes all of `r` to the new file `to`, whose name in messages is `name`.
    fn write(&mut self, to: &Path, name: &Path, r: &mut dyn Read, exec: bool) -> Result<()> {
        let io = |e: std::io::Error| Error::io(shown(name), &e);
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, if exec { 0o777 } else { 0o666 });
        #[cfg(not(unix))]
        let _ = exec;
        let mut f = o.open(to).map_err(|e| {
            // Windows denies access instead, where it is a folder that is there.
            if e.kind() == ErrorKind::AlreadyExists || to.is_dir() {
                same_name(name)
            } else {
                io(e)
            }
        })?;
        let mut buf = [0; 64 << 10];
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(broken(&e, self.go_on)),
            };
            self.sum.bytes += n as u64;
            if self.sum.bytes > self.cap {
                return Err(too_much(self.cap));
            }
            f.write_all(&buf[..n]).map_err(io)?;
        }
        self.sum.files += 1;
        Ok(())
    }
}

fn same_name(name: &Path) -> Error {
    Error::invalid(format!(
        "{} is there twice, as far as this disk can tell (upper and lower case may be one to it)",
        shown(name)
    ))
    .with_hint("Nothing was written; copy such files one at a time, under other names")
}

/// Puts the one file in the `.gz` at `archive` at `dest`, in folders made when missing, once all of
/// it was read; its size.
pub fn unpack_file(archive: &Path, dest: &Path, exec: bool, go_on: GoOn<'_>) -> Result<u64> {
    let left = Cell::new(u64::MAX);
    let mut source = Source::open(archive, &left, go_on)?;
    let staging = Staging::new(dest)?;
    let staged = staging.0.join("file");
    let mut w = Writer {
        sum: Sum::default(),
        cap: MAX_UNPACKED,
        go_on,
    };
    w.write(&staged, dest, &mut source, exec)?;
    if let Some(parent) = dest.parent() {
        mkdirs(parent)?;
    }
    settle(&staged, dest)?;
    Ok(w.sum.bytes)
}

/// Unpacks the `.tar.gz` at `archive` into the directory `dest` (made when missing). By the module
/// doc's rules.
pub fn unpack(archive: &Path, dest: &Path, go_on: GoOn<'_>) -> Result<Unpacked> {
    unpack_capped(archive, dest, go_on, MAX_UNPACKED)
}

fn unpack_capped(archive: &Path, dest: &Path, go_on: GoOn<'_>, cap: u64) -> Result<Unpacked> {
    let staging = Staging::new(dest)?;
    let root = &staging.0;
    let unpacked = stage(archive, root, go_on, cap)?;
    let entries = entries(root)?;
    for rel in &entries {
        check_free(&dest.join(rel), root.join(rel).is_dir())?;
    }
    // From here on it is a rename per file: better all of them than some.
    go_on()?;
    mkdirs(dest)?;
    for rel in &entries {
        let (from, to) = (root.join(rel), dest.join(rel));
        if from.is_dir() {
            mkdirs(&to)?;
        } else {
            settle(&from, &to)?;
        }
    }
    Ok(unpacked)
}

/// Unpacks the `.tar.gz` at `archive` into the new, empty directory `root`.
fn stage(archive: &Path, root: &Path, go_on: GoOn<'_>, cap: u64) -> Result<Unpacked> {
    let outside = |name: &Path| {
        Error::internal(format!(
            "The box's archive names {}, which lies outside the folder copied; nothing was written",
            shown(name)
        ))
    };
    let bad = |e: std::io::Error| broken(&e, go_on);
    let mut w = Writer {
        sum: Sum::default(),
        cap,
        go_on,
    };
    let mut skipped = Vec::new();
    let (mut lost, mut programs) = (false, Vec::new());
    // The folders made: one that is there without being among them has a name like another's.
    let mut made = BTreeSet::new();
    let (mut count, mut names) = (0, 0);
    let left = Cell::new(HEADERS);
    let mut a = tar::Archive::new(Source::open(archive, &left, go_on)?);
    for e in a.entries().map_err(bad)? {
        let mut e = e.map_err(bad)?;
        // What the reader takes until it has the next entry: this one's contents, read below or
        // skipped, and what describes the next.
        let size = match e.header().entry_type() {
            tar::EntryType::GNUSparse => e.header().entry_size().map_err(bad)?,
            _ => e.size(),
        };
        left.set(size.saturating_add(HEADERS));
        let name = e.path().map_err(bad)?.into_owned();
        count += 1;
        names += name.as_os_str().len() as u64;
        if count > MAX_ENTRIES || names > MAX_NAMES {
            return Err(Error::invalid("These are too many files").with_hint(LESS));
        }
        if name.components().all(|c| c == Component::CurDir) {
            continue; // "./", the folder itself
        }
        let rel = match safe(&name) {
            Ok(rel) => rel,
            Err(Unsafe::Outside) => return Err(outside(&name)),
            Err(why @ Unsafe::Colon) => {
                skipped.push(format!("{} (it {why})", shown(&name)));
                lost = true;
                continue;
            }
        };
        let mut skip = |what: &str| skipped.push(format!("{} ({what})", shown(&rel)));
        let to = root.join(&rel);
        let mut folder = |rel: &Path| -> Result<()> {
            let missing: Vec<&Path> = rel
                .ancestors()
                .take_while(|d| !d.as_os_str().is_empty() && !made.contains(*d))
                .collect();
            for d in missing.into_iter().rev() {
                std::fs::create_dir(root.join(d)).map_err(|e| match e.kind() {
                    ErrorKind::AlreadyExists => same_name(d),
                    _ => Error::io(shown(d), &e),
                })?;
                made.insert(d.to_path_buf());
            }
            Ok(())
        };
        let parent = rel.parent().unwrap_or(Path::new(""));
        match e.header().entry_type() {
            tar::EntryType::Directory => folder(&rel)?,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                folder(parent)?;
                let exec = e.header().mode().is_ok_and(executable);
                if w.sum.bytes.saturating_add(size) > cap {
                    return Err(too_much(cap));
                }
                w.write(&to, &rel, &mut e, exec)?;
                if exec {
                    programs.push(rel);
                }
            }
            tar::EntryType::Link => {
                let of = e.link_name().map_err(bad)?.unwrap_or_default().into_owned();
                let of = safe(&of).map_err(|_| outside(&of))?;
                let of = root.join(of);
                if !of.is_file() {
                    skip("a link to a file that wasn't copied");
                    continue;
                }
                folder(parent)?;
                let mut f = std::fs::File::open(&of).map_err(|e| Error::io(shown(&rel), &e))?;
                let exec = f.metadata().is_ok_and(|m| executable(mode_of(&m)));
                w.write(&to, &rel, &mut f, exec)?;
            }
            tar::EntryType::XGlobalHeader => {}
            tar::EntryType::Symlink => skip("a symlink"),
            tar::EntryType::Fifo => skip("a named pipe"),
            tar::EntryType::Char | tar::EntryType::Block => skip("a device"),
            _ => skip("neither a file nor a folder"),
        }
    }
    // Past the tar's end: the checksum of all of it.
    left.set(u64::MAX);
    std::io::copy(&mut a.into_inner(), &mut std::io::sink()).map_err(bad)?;
    Ok(Unpacked {
        sum: w.sum,
        skipped,
        lost,
        programs,
    })
}

/// Refuses what is in the way at `to`, where a directory (`dir`) or a file goes. What is above it
/// was looked at before.
fn check_free(to: &Path, dir: bool) -> Result<()> {
    let t = match std::fs::symlink_metadata(to) {
        Ok(m) => m.file_type(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(shown(to), &e)),
    };
    let why = match dir {
        true if t.is_symlink() => "is a symlink, and nothing is written through one",
        true if !t.is_dir() => "is a file, and a folder must go there",
        false if t.is_dir() => "is a folder, and a file must go there",
        _ => return Ok(()),
    };
    Err(Error::invalid(format!("{} {why}", shown(to)))
        .with_hint("Nothing was written; move it away, or copy into another folder"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refuse(m: String) -> Error {
        Error::invalid(m)
    }

    fn go_on() -> Result<()> {
        Ok(())
    }

    /// A `.tar.gz` of `entries`: name, type, link target, content. Names go in as they are, however
    /// hostile.
    fn tgz(path: &Path, entries: &[(&str, tar::EntryType, &str, &[u8])]) {
        let gz =
            flate2::write::GzEncoder::new(std::fs::File::create(path).unwrap(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        for (name, t, link, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*t);
            h.set_mode(if name.ends_with(".sh") { 0o755 } else { 0o644 });
            h.set_size(data.len() as u64);
            let g = h.as_gnu_mut().unwrap();
            g.name[..name.len()].copy_from_slice(name.as_bytes());
            g.linkname[..link.len()].copy_from_slice(link.as_bytes());
            h.set_cksum();
            b.append(&h, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
    }

    const FILE: tar::EntryType = tar::EntryType::Regular;
    const DIR: tar::EntryType = tar::EntryType::Directory;
    const LINK: tar::EntryType = tar::EntryType::Link;
    const SYMLINK: tar::EntryType = tar::EntryType::Symlink;
    const FIFO: tar::EntryType = tar::EntryType::Fifo;

    fn text(p: impl AsRef<Path>) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn unpacks_files_folders_and_hard_links() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        tgz(
            &a,
            &[
                ("./", DIR, "", b""),
                ("./early", LINK, "./b/x", b""),
                ("./b/", DIR, "", b""),
                ("./b/x", FILE, "", b"one"),
                ("./same", LINK, "./b/x", b""),
                ("./run.sh", FILE, "", b"#!/bin/sh"),
                ("./empty/", DIR, "", b""),
                ("deep/er/y", FILE, "", b""),
            ],
        );
        let out = d.path().join("out/here");
        let u = unpack(&a, &out, &go_on).unwrap();
        assert_eq!(u.sum, Sum { files: 4, bytes: 15 });
        assert_eq!(u.skipped, [r#""early" (a link to a file that wasn't copied)"#]);
        assert_eq!(text(out.join("b/x")), "one");
        assert_eq!(text(out.join("same")), "one");
        assert_eq!(text(out.join("deep/er/y")), "");
        assert!(out.join("empty").is_dir());
        assert!(!out.join("early").exists());
        #[cfg(unix)]
        {
            let mode = |n: &str| mode_of(&std::fs::metadata(out.join(n)).unwrap()) & 0o100;
            assert_eq!((mode("run.sh"), mode("b/x")), (0o100, 0));
        }
        // Again, over what is there.
        tgz(&a, &[("b/x", FILE, "", b"two")]);
        unpack(&a, &out, &go_on).unwrap();
        assert_eq!(text(out.join("b/x")), "two");
        assert_eq!(text(out.join("same")), "one", "a copy, not a link");
        assert_eq!(
            files(&out, &refuse).unwrap(),
            ["b/x", "deep/er/y", "run.sh", "same"].map(PathBuf::from),
            "nothing left beside them"
        );
    }

    #[test]
    fn a_hostile_archive_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let out = d.path().join("out");
        for (name, link, t) in [
            ("../evil", "", FILE),
            ("/evil", "", FILE),
            ("ok/../../evil", "", FILE),
            ("../evil/", "", DIR),
            ("evil", "../../etc/passwd", LINK),
        ] {
            tgz(&a, &[("fine", FILE, "", b"x"), (name, t, link, b"")]);
            let e = unpack(&a, &out, &go_on).unwrap_err();
            assert!(e.message.contains("outside the folder copied"), "{name}: {e}");
            assert!(!out.exists(), "{name}");
        }
        // Cut off, or not an archive at all.
        tgz(&a, &[("fine", FILE, "", &[7; 5000])]);
        let whole = std::fs::read(&a).unwrap();
        for bytes in [&whole[..whole.len() - 6], &whole[..20], b"no"] {
            std::fs::write(&a, bytes).unwrap();
            let e = unpack(&a, &out, &go_on).unwrap_err();
            assert!(e.message.contains("archive is broken"), "{e}");
            assert!(!out.exists());
        }
    }

    #[test]
    fn links_pipes_and_devices_are_left_out() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        tgz(
            &a,
            &[
                ("x", FILE, "", b"x"),
                // The same name again: it doesn't touch the file.
                ("x", SYMLINK, "/etc/passwd", b""),
                ("pipe", tar::EntryType::Fifo, "", b""),
                ("null", tar::EntryType::Char, "", b""),
                ("disk", tar::EntryType::Block, "", b""),
                ("odd", tar::EntryType::new(b'V'), "", b""),
                ("pax", tar::EntryType::XGlobalHeader, "", b""),
                // Through the symlink that isn't there: a folder of its own.
                ("to", SYMLINK, "/tmp", b""),
                ("to/y", FILE, "", b"y"),
            ],
        );
        let out = d.path().join("out");
        let u = unpack(&a, &out, &go_on).unwrap();
        assert_eq!(u.sum.files, 2);
        assert!(!u.lost, "nobody could have them");
        assert_eq!(
            u.skipped,
            [
                r#""x" (a symlink)"#,
                r#""pipe" (a named pipe)"#,
                r#""null" (a device)"#,
                r#""disk" (a device)"#,
                r#""odd" (neither a file nor a folder)"#,
                r#""to" (a symlink)"#,
            ]
        );
        assert_eq!(text(out.join("x")), "x");
        assert_eq!(text(out.join("to/y")), "y");
        assert!(!out.join("to").is_symlink());
        // Only Windows can't have this one.
        tgz(&a, &[("a:b", FILE, "", b"x")]);
        let u = unpack(&a, &d.path().join("colon"), &go_on).unwrap();
        assert_eq!(
            (u.lost, u.skipped.len()),
            (cfg!(windows), usize::from(cfg!(windows)))
        );
    }

    #[test]
    fn what_is_in_the_way_is_found_before_anything_is_written() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let out = d.path().join("out");
        std::fs::create_dir_all(out.join("folder")).unwrap();
        std::fs::write(out.join("file"), "mine").unwrap();
        for (name, t, why) in [
            ("file/x", FILE, "is a file, and a folder must go there"),
            ("file", DIR, "is a file, and a folder must go there"),
            ("folder", FILE, "is a folder, and a file must go there"),
        ] {
            tgz(&a, &[("first", FILE, "", b"x"), (name, t, "", b"")]);
            let e = unpack(&a, &out, &go_on).unwrap_err();
            assert!(e.message.contains(why), "{e}");
            assert_eq!(e.exit_code(), 14);
            assert!(!out.join("first").exists());
        }
        assert_eq!(text(out.join("file")), "mine");
        // A stop ends it too.
        tgz(&a, &[("first", FILE, "", b"x")]);
        assert_eq!(
            unpack(&a, &out, &|| Err(Error::cancelled(2))).unwrap_err().code,
            "cancelled"
        );
        assert!(!out.join("first").exists());
    }

    #[cfg(unix)]
    #[test]
    fn nothing_goes_through_a_symlink() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let (out, other) = (d.path().join("out"), d.path().join("other"));
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("file"), "mine").unwrap();
        symlink(&other, out.join("dir")).unwrap();
        symlink(other.join("file"), out.join("file")).unwrap();
        for (name, t) in [("dir/x", FILE), ("dir", DIR)] {
            tgz(&a, &[(name, t, "", b"")]);
            let e = unpack(&a, &out, &go_on).unwrap_err();
            assert!(e.message.contains("is a symlink"), "{e}");
        }
        assert!(!other.join("x").exists());
        // One where a file goes is replaced, not followed.
        tgz(&a, &[("file", FILE, "", b"box"), ("dir2", FILE, "", b"")]);
        unpack(&a, &out, &go_on).unwrap();
        assert_eq!(text(out.join("file")), "box");
        assert_eq!(text(other.join("file")), "mine");
    }

    #[test]
    fn more_than_the_cap_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let out = d.path().join("out");
        // A hard link counts again: it becomes a copy.
        tgz(&a, &[("x", FILE, "", &[0; 600]), ("y", LINK, "x", b"")]);
        let e = unpack_capped(&a, &out, &go_on, 1000).unwrap_err();
        assert!(e.message.contains("more than 1000 B in all"), "{e}");
        assert!(!out.exists());
        assert_eq!(unpack_capped(&a, &out, &go_on, 1200).unwrap().sum.bytes, 1200);
    }

    /// Writes header after header: `t` with a body of `n` bytes, which gzip makes next to nothing.
    fn bomb(path: &Path, headers: &[(tar::EntryType, u64)]) {
        let f = std::fs::File::create(path).unwrap();
        let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
        for (t, n) in headers {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*t);
            h.set_path("x").unwrap();
            h.set_size(*n);
            h.set_cksum();
            gz.write_all(h.as_bytes()).unwrap();
            let body = std::io::repeat(b'a').take(n.next_multiple_of(512));
            std::io::copy(&mut { body }, &mut gz).unwrap();
        }
        gz.finish().unwrap();
    }

    #[test]
    fn what_describes_a_file_is_limited() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let out = d.path().join("out");
        for t in [
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
            tar::EntryType::XHeader,
        ] {
            bomb(&a, &[(FILE, 3 << 20), (t, 2 * HEADERS), (FILE, 0)]);
            let e = unpack(&a, &out, &go_on).unwrap_err();
            assert!(e.message.contains("says more than it may"), "{t:?}: {e}");
            assert!(!out.exists());
        }
        // Contents, read or skipped, don't count.
        bomb(&a, &[(FILE, 3 << 20), (SYMLINK, 0), (DIR, 0), (FIFO, 3 << 20)]);
        let e = unpack(&a, &out, &go_on).unwrap_err();
        assert!(e.message.contains("is there twice"), "{e}");
        bomb(&a, &[(FIFO, 3 << 20), (FILE, 3 << 20)]);
        assert_eq!(unpack(&a, &out, &go_on).unwrap().sum.bytes, 3 << 20);
    }

    #[test]
    fn two_files_of_one_name_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        // Whether this disk tells upper from lower case.
        std::fs::write(d.path().join("case"), "").unwrap();
        let same = d.path().join("CASE").exists();
        for (one, other, refused) in [
            (("x", FILE), ("x", FILE), true),
            (("x", FILE), ("x/y", FILE), true),
            (("x/y", FILE), ("x", FILE), true),
            (("Name", FILE), ("name", FILE), same),
            (("Dir/x", FILE), ("dir/y", FILE), same),
            (("Dir", DIR), ("dir", DIR), same),
            (("dir", DIR), ("dir/y", FILE), false),
        ] {
            tgz(&a, &[(one.0, one.1, "", b""), (other.0, other.1, "", b"")]);
            match unpack(&a, &out, &go_on) {
                Err(e) if refused => assert!(e.message.contains("is there twice"), "{e}"),
                r => assert_eq!(r.is_err(), refused, "{one:?} {other:?}: {r:?}"),
            }
            if refused {
                assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "{one:?} {other:?}");
            }
            std::fs::remove_dir_all(&out).unwrap();
            std::fs::create_dir(&out).unwrap();
        }
    }

    #[test]
    fn a_stop_ends_it_anywhere_and_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.tgz");
        let gz = d.path().join("a.gz");
        let to = d.path().join("to");
        tgz(&a, &[("x", FILE, "", &[7; 200_000]), ("dir/y", FILE, "", b"y")]);
        std::fs::copy(&a, &gz).unwrap();
        for folder in [true, false] {
            let run = |go_on: GoOn<'_>| match folder {
                true => unpack(&a, &to, go_on).map(drop),
                false => unpack_file(&gz, &to, false, go_on).map(drop),
            };
            // How often it asks when nobody stops it; then a stop at each of these.
            let asked = Cell::new(0);
            let count = || {
                asked.set(asked.get() + 1);
                Ok(())
            };
            run(&count).unwrap();
            let all = asked.get();
            assert!(all > 3, "{all}");
            let _ = std::fs::remove_dir_all(&to).or_else(|_| std::fs::remove_file(&to));
            for stop in 1..=all {
                let left = Cell::new(stop);
                let e = run(&|| {
                    left.set(left.get() - 1);
                    if left.get() <= 0 {
                        Err(Error::cancelled(2))
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err();
                assert_eq!(e.code, "cancelled", "{stop} of {all}");
                assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2, "{stop} of {all}");
            }
        }
    }

    #[test]
    fn a_file_that_cannot_be_placed_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let from = d.path().join("from");
        std::fs::write(&from, "x").unwrap();
        let dir = d.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("x"), "x").unwrap();
        for to in [dir.clone(), d.path().join("none/x")] {
            assert!(settle(&from, &to).is_err());
            assert!(across(&from, &to).is_err());
        }
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2);
        // To another disk it is a copy.
        across(&from, &dir.join("x")).unwrap();
        across(&from, &dir.join("new")).unwrap();
        assert_eq!(text(dir.join("new")), "x");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn packs_and_unpacks_a_folder() {
        let d = tempfile::tempdir().unwrap();
        let from = d.path().join("from");
        std::fs::create_dir_all(from.join("empty")).unwrap();
        std::fs::create_dir_all(from.join("sub")).unwrap();
        // Longer than a tar header's name field.
        let long = format!("sub/{}", "n".repeat(150));
        std::fs::write(from.join(&long), b"long").unwrap();
        std::fs::write(from.join("-rf"), b"dash").unwrap();
        let a = d.path().join("a.tgz");
        let mut gz =
            flate2::write::GzEncoder::new(std::fs::File::create(&a).unwrap(), flate2::Compression::fast());
        let sum = pack(&from, &mut gz, Path::to_path_buf, &refuse).unwrap();
        gz.finish().unwrap();
        assert_eq!(sum, Sum { files: 2, bytes: 8 });
        let out = d.path().join("out");
        assert_eq!(unpack(&a, &out, &go_on).unwrap().sum, sum);
        assert_eq!(text(out.join(&long)), "long");
        assert!(out.join("empty").is_dir());
        assert!(pack(&d.path().join("none"), std::io::sink(), slashed, &refuse).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_refused_in_a_folder() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), "a").unwrap();
        std::os::unix::fs::symlink("a", d.path().join("b")).unwrap();
        for e in [
            files(d.path(), &refuse).unwrap_err(),
            pack(d.path(), std::io::sink(), slashed, &refuse).unwrap_err(),
        ] {
            assert!(
                e.message.contains("b is not a file or directory (a symlink?)"),
                "{e}"
            );
        }
    }

    #[test]
    fn a_file_that_changes_while_packed_fails_the_pack() {
        struct Grow(PathBuf, bool);
        impl Write for Grow {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if !self.1 {
                    // The header went out; the file grows before its body is read.
                    self.1 = true;
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(&self.0)?
                        .write_all(b"more")?;
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir(&w).unwrap();
        std::fs::write(w.join("level.dat"), b"lvl").unwrap();
        let e = pack(&w, Grow(w.join("level.dat"), false), slashed, &refuse).unwrap_err();
        assert!(e.message.contains("changed while it was packed"), "{}", e.message);
        // One file by itself, cut short.
        let f = w.join("level.dat");
        let mut s = Steady::open(&f).unwrap();
        std::fs::write(&f, "l").unwrap();
        std::io::copy(&mut s, &mut std::io::sink()).unwrap();
        assert!(s.changed(&f).is_some());
        let mut s = Steady::open(&f).unwrap();
        std::io::copy(&mut s, &mut std::io::sink()).unwrap();
        assert_eq!(s.changed(&f), None);
    }

    #[test]
    fn one_file_is_placed_once_all_of_it_was_read() {
        let d = tempfile::tempdir().unwrap();
        let (a, to) = (d.path().join("a.gz"), d.path().join("to"));
        let mut gz =
            flate2::write::GzEncoder::new(std::fs::File::create(&a).unwrap(), flate2::Compression::fast());
        gz.write_all(&[7; 5000]).unwrap();
        gz.finish().unwrap();
        assert_eq!(unpack_file(&a, &to, true, &go_on).unwrap(), 5000);
        assert_eq!(std::fs::read(&to).unwrap(), [7; 5000]);
        let whole = std::fs::read(&a).unwrap();
        std::fs::write(&a, &whole[..whole.len() - 6]).unwrap();
        let e = unpack_file(&a, &d.path().join("cut/x"), false, &go_on).unwrap_err();
        assert!(e.message.contains("archive is broken"), "{e}");
        assert!(!d.path().join("cut").exists());
        assert!(unpack_file(&d.path().join("none"), &to, false, &go_on).is_err());
    }

    #[test]
    fn safe_paths() {
        assert_eq!(safe("a/./b"), Ok(PathBuf::from("a/b")));
        for bad in ["/abs", ".", "", "a/../b"] {
            assert_eq!(safe(bad), Err(Unsafe::Outside), "{bad}");
        }
        assert_eq!(safe("a:b").err(), cfg!(windows).then_some(Unsafe::Colon));
        assert!(Unsafe::Colon.to_string().contains("on Windows"));
    }

    #[test]
    fn names_from_an_archive_are_shown_escaped() {
        assert_eq!(shown(Path::new("a\x1b[2J\n")), r#""a\u{1b}[2J\n""#);
        let long = shown(Path::new(&"é".repeat(5000)));
        assert!(long.chars().count() < 510 && long.ends_with("é…\""), "{long}");
    }

    #[test]
    fn macos_litter() {
        for l in ["a/__MACOSX/b", "a/.DS_Store", "._x"] {
            assert!(litter(Path::new(l)), "{l}");
        }
        assert!(!litter(Path::new("a/.DS_Store_not")));
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        for f in ["a", ".DS_Store", "sub/._b", "sub/b"] {
            std::fs::write(d.path().join(f), "x").unwrap();
        }
        assert_eq!(
            files(d.path(), &refuse).unwrap(),
            ["a", "sub/b"].map(PathBuf::from)
        );
        // A copy into a box takes all of them.
        assert_eq!(
            pack(d.path(), std::io::sink(), slashed, &refuse).unwrap().files,
            4
        );
    }
}
