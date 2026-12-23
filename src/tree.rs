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
//! **Unpacking never trusts the archive:** a plugin in the box may have made anything there, or the
//! `tar` itself.
//! - All of it is read before any of it is written: its checksum, every name (one that is absolute
//!   or climbs out with `..` refuses the whole archive), what is in the way in the destination,
//!   and that it adds up to at most [`MAX_UNPACKED`].
//! - Only regular files and directories are made. A hard link to a file of the archive becomes a
//!   copy of it; a symlink, a pipe or a device is skipped and named in [`Unpacked::skipped`].
//! - Nothing is written through a symlink below the destination. One where a directory must go is
//!   refused; one where a file must go is replaced, as each file is written beside its place and
//!   renamed into it ([`place`]), so nobody reads half of one.
//! - Files get this user's default modes, executable or not as in the box; no owner, no times.

use crate::error::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// The most an archive may unpack to.
pub const MAX_UNPACKED: u64 = 16 << 30;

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
}

/// A part of a name that no other run uses, for scratch files.
pub fn unique() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos:x}", std::process::id())
}

/// `name` as a relative path inside an archive's directory, or `None` when it would climb out (or
/// is the directory itself). On Windows a `:` too: it names a drive or a file's hidden stream.
pub fn safe(name: impl AsRef<Path>) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in name.as_ref().components() {
        match c {
            Component::Normal(n) if !(cfg!(windows) && n.to_string_lossy().contains(':')) => out.push(n),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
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

/// Every regular file under `root`, relative, sorted. Anything but files and directories is
/// refused.
pub fn files(root: &Path, refuse: Refuse<'_>) -> Result<Vec<PathBuf>> {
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

/// `rel` with `/` separators.
pub fn slashed(rel: &Path) -> String {
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

/// The mode a packed entry gets.
fn packed_mode(is_dir: bool, mode: u32) -> u32 {
    if is_dir || mode & 0o100 != 0 { 0o755 } else { 0o644 }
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

/// Writes the deterministic tar of `root` into `w`.
pub fn pack(root: &Path, w: impl Write, refuse: Refuse<'_>) -> Result<Sum> {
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
            b.append_data(&mut h, slashed(&rel), std::io::empty())
                .map_err(|e| io(&full, e))?;
        } else if ft.is_file() {
            // The size comes from the open file, and exactly that many bytes are packed: a file
            // that changes while it is read fails the pack instead of corrupting the tar.
            let mut body = Steady::open(&full).map_err(|e| io(&full, e))?;
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(body.len);
            let appended = b.append_data(&mut h, slashed(&rel), &mut body);
            if let Some(why) = body.changed(&full) {
                return Err(refuse(why));
            }
            appended.map_err(|e| io(&full, e))?;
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

/// Writes `r` to `dest`: beside it first, then renamed into its place, over a file or symlink
/// there. Its length.
pub fn place(dest: &Path, r: &mut dyn Read, exec: bool) -> Result<u64> {
    let tmp = dest.with_file_name(format!(".propel-box-{}", unique()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, if exec { 0o777 } else { 0o666 });
    #[cfg(not(unix))]
    let _ = exec;
    let placed = o.open(&tmp).and_then(|mut f| {
        let n = std::io::copy(r, &mut f)?;
        drop(f);
        std::fs::rename(&tmp, dest)?;
        Ok(n)
    });
    placed.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::io(dest.display(), &e)
    })
}

/// What an entry of an archive becomes.
enum Item {
    Dir,
    File,
    /// A hard link to this file of the archive.
    Same(PathBuf),
    /// Nothing, as it is this.
    Skip(&'static str),
}

type Entry<'a> = tar::Entry<'a, flate2::read::GzDecoder<std::fs::File>>;

fn broken(e: std::io::Error) -> Error {
    Error::internal(format!("The box's archive is broken: {e}"))
}

fn too_much(cap: u64) -> Error {
    Error::invalid(format!(
        "The files take more than {} in all; copy less at once",
        crate::units::human_bytes(cap)
    ))
}

/// Reads the `.tar.gz` at `archive` to its end, giving `each` every entry with its safe path.
fn read(archive: &Path, each: &mut dyn FnMut(&Path, Item, &mut Entry<'_>) -> Result<()>) -> Result<()> {
    let outside = |name: &Path| {
        Error::internal(format!(
            "The box's archive names {name:?}, which lies outside the folder copied; nothing was written"
        ))
    };
    let f = std::fs::File::open(archive).map_err(broken)?;
    let mut a = tar::Archive::new(flate2::read::GzDecoder::new(f));
    for e in a.entries().map_err(broken)? {
        let mut e = e.map_err(broken)?;
        let name = e.path().map_err(broken)?.into_owned();
        if name.components().all(|c| c == Component::CurDir) {
            continue; // "./", the folder itself
        }
        let rel = safe(&name).ok_or_else(|| outside(&name))?;
        let item = match e.header().entry_type() {
            tar::EntryType::Directory => Item::Dir,
            tar::EntryType::Regular | tar::EntryType::Continuous => Item::File,
            tar::EntryType::Link => {
                let to = e.link_name().map_err(broken)?.unwrap_or_default().into_owned();
                Item::Same(safe(&to).ok_or_else(|| outside(&to))?)
            }
            tar::EntryType::XGlobalHeader => continue,
            tar::EntryType::Symlink => Item::Skip("a symlink"),
            tar::EntryType::Fifo => Item::Skip("a named pipe"),
            tar::EntryType::Char | tar::EntryType::Block => Item::Skip("a device"),
            _ => Item::Skip("neither a file nor a folder"),
        };
        each(&rel, item, &mut e)?;
    }
    // Past the tar's end: the checksum of all of it.
    std::io::copy(&mut a.into_inner(), &mut std::io::sink()).map_err(broken)?;
    Ok(())
}

/// Puts the one file in the `.gz` at `archive` at `dest`, once all of it was read; its size.
pub fn unpack_file(archive: &Path, dest: &Path, exec: bool) -> Result<u64> {
    let open = || -> std::io::Result<_> {
        let f = flate2::read::GzDecoder::new(std::fs::File::open(archive)?);
        Ok(f.take(MAX_UNPACKED + 1))
    };
    let n = open()
        .and_then(|mut r| std::io::copy(&mut r, &mut std::io::sink()))
        .map_err(broken)?;
    if n > MAX_UNPACKED {
        return Err(too_much(MAX_UNPACKED));
    }
    place(dest, &mut open().map_err(broken)?, exec)
}

/// Refuses what is in the way of `rel` (a directory when `dir`) under `root`.
fn check_free(root: &Path, rel: &Path, dir: bool) -> Result<()> {
    let mut at = root.to_path_buf();
    let mut left = rel.components().count();
    for c in rel.components() {
        at.push(c);
        left -= 1;
        let t = match std::fs::symlink_metadata(&at) {
            Ok(m) => m.file_type(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(at.display(), &e)),
        };
        let why = match left > 0 || dir {
            true if t.is_symlink() => "is a symlink, and nothing is written through one",
            true if !t.is_dir() => "is a file, and a folder must go there",
            false if t.is_dir() => "is a folder, and a file must go there",
            _ => continue,
        };
        return Err(Error::invalid(format!("{} {why}", at.display()))
            .with_hint("Nothing was written; move it away, or copy into another folder"));
    }
    Ok(())
}

/// Unpacks the `.tar.gz` at `archive` into the directory `dest` (made when missing), asking `go_on`
/// before each entry. By the module doc's rules.
pub fn unpack(archive: &Path, dest: &Path, go_on: &dyn Fn() -> Result<()>) -> Result<Unpacked> {
    unpack_capped(archive, dest, go_on, MAX_UNPACKED)
}

fn unpack_capped(archive: &Path, dest: &Path, go_on: &dyn Fn() -> Result<()>, cap: u64) -> Result<Unpacked> {
    let mut skipped = Vec::new();
    // The entries left out, by their place in the archive.
    let mut left_out = BTreeSet::new();
    let mut at = 0u64;
    let mut sizes: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut total = 0u64;
    read(archive, &mut |rel, item, e| {
        go_on()?;
        at += 1;
        let size = match item {
            Item::Dir => return check_free(dest, rel, true),
            Item::File => e.size(),
            Item::Same(of) => match sizes.get(&of) {
                Some(n) => *n,
                None => {
                    left_out.insert(at);
                    skipped.push(format!("{rel:?} (a link to a file that wasn't copied)"));
                    return Ok(());
                }
            },
            Item::Skip(what) => {
                left_out.insert(at);
                skipped.push(format!("{rel:?} ({what})"));
                return Ok(());
            }
        };
        check_free(dest, rel, false)?;
        total = total.saturating_add(size);
        if total > cap {
            return Err(too_much(cap));
        }
        sizes.insert(rel.to_path_buf(), size);
        Ok(())
    })?;
    let mkdir = |d: &Path| std::fs::create_dir_all(d).map_err(|e| Error::io(d.display(), &e));
    mkdir(dest)?;
    at = 0;
    read(archive, &mut |rel, item, e| {
        go_on()?;
        at += 1;
        if left_out.contains(&at) {
            return Ok(());
        }
        let to = dest.join(rel);
        if let Item::Dir = item {
            return mkdir(&to);
        }
        mkdir(to.parent().unwrap_or(dest))?;
        if let Item::Same(of) = item {
            let of = dest.join(of);
            let mut f = std::fs::File::open(&of).map_err(|e| Error::io(of.display(), &e))?;
            let exec = f.metadata().is_ok_and(|m| mode_of(&m) & 0o100 != 0);
            return place(&to, &mut f, exec).map(drop);
        }
        let exec = e.header().mode().is_ok_and(|m| m & 0o100 != 0);
        place(&to, e, exec).map(drop)
    })?;
    Ok(Unpacked {
        sum: Sum {
            files: sizes.len() as u64,
            bytes: sizes.values().sum(),
        },
        skipped,
    })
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

    #[test]
    fn a_file_that_cannot_be_placed_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let to = d.path().join("dir");
        std::fs::create_dir(&to).unwrap();
        std::fs::write(to.join("x"), "x").unwrap();
        assert!(place(&to, &mut &b"y"[..], false).is_err());
        assert!(place(&d.path().join("none/x"), &mut &b"y"[..], false).is_err());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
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
        let sum = pack(&from, &mut gz, &refuse).unwrap();
        gz.finish().unwrap();
        assert_eq!(sum, Sum { files: 2, bytes: 8 });
        let out = d.path().join("out");
        assert_eq!(unpack(&a, &out, &go_on).unwrap().sum, sum);
        assert_eq!(text(out.join(&long)), "long");
        assert!(out.join("empty").is_dir());
        assert!(pack(&d.path().join("none"), std::io::sink(), &refuse).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_refused_in_a_folder() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), "a").unwrap();
        std::os::unix::fs::symlink("a", d.path().join("b")).unwrap();
        for e in [
            files(d.path(), &refuse).unwrap_err(),
            pack(d.path(), std::io::sink(), &refuse).unwrap_err(),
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
        let e = pack(&w, Grow(w.join("level.dat"), false), &refuse).unwrap_err();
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
        assert_eq!(unpack_file(&a, &to, true).unwrap(), 5000);
        assert_eq!(std::fs::read(&to).unwrap(), [7; 5000]);
        let whole = std::fs::read(&a).unwrap();
        std::fs::write(&a, &whole[..whole.len() - 6]).unwrap();
        let e = unpack_file(&a, &d.path().join("cut"), false).unwrap_err();
        assert!(e.message.contains("archive is broken"), "{e}");
        assert!(!d.path().join("cut").exists());
        assert!(unpack_file(&d.path().join("none"), &to, false).is_err());
    }

    #[test]
    fn safe_paths() {
        assert_eq!(safe("a/./b"), Some(PathBuf::from("a/b")));
        assert_eq!(safe("/abs"), None);
        assert_eq!(safe("."), None);
        assert_eq!(safe("a/../b"), None);
        assert_eq!(safe("a:b").is_none(), cfg!(windows));
    }
}
