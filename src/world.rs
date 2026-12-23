//! `--world <path>`: a world directory, or an archive of one (`.tar`, `.tar.gz`/`.tgz`, `.zip`),
//! as the deterministic tar blob the engine extracts as `<level-name>/` ([`crate::tree::pack`],
//! which repeats the engine's `resolve/world.rs` byte for byte, so the same world is the same
//! blob and the same snapshot whichever client packed it).
//!
//! **Archives are unpacked into scratch first,** never next to the user's files: only files and
//! directories, no entry that climbs out (`..`, absolute paths), at most [`MAX_UNPACKED`] bytes in
//! all (an archive bomb is refused, not left to fill the disk), then packed as above. macOS's
//! litter (`__MACOSX/`, `.DS_Store`, `._*` AppleDouble files) is skipped. An archive whose
//! `level.dat` is not at its root but under its single top-level directory (`MyWorld/level.dat`,
//! as worlds are usually zipped; hidden entries beside it don't count) is packed from that
//! directory.
//!
//! **`--world` must be a world:** the directory packed (given, or found in an archive) has a
//! `level.dat` at its root, else it is refused before anything is uploaded. A recipe's own
//! `world.path` is packed as the engine's client packs it, without that check.

use crate::error::{Error, Result};
use crate::tree::{self, MAX_UNPACKED, safe};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// A packed world: the tar in scratch, its sha256 and size.
#[derive(Debug)]
pub struct Packed {
    pub tar: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    /// Scratch to remove once uploaded (the tar, an unpacked archive).
    scratch: Vec<PathBuf>,
}

impl Drop for Packed {
    fn drop(&mut self) {
        for p in self.scratch.drain(..) {
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}

fn invalid(m: impl Into<String>) -> Error {
    Error::invalid(m).with_hint("--world takes a world directory, or a .tar, .tar.gz, .tgz or .zip of one")
}

/// What an archive is, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tar,
    TarGz,
    Zip,
}

fn kind(p: &Path) -> Option<Kind> {
    let name = p.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(Kind::TarGz)
    } else if name.ends_with(".tar") {
        Some(Kind::Tar)
    } else if name.ends_with(".zip") {
        Some(Kind::Zip)
    } else {
        None
    }
}

/// Packs `path` (a directory or an archive) into `scratch`. `need_level`: refuse a world without
/// a `level.dat` at its root (`--world`).
pub fn prepare(path: &Path, scratch: &Path, need_level: bool) -> Result<Packed> {
    prepare_capped(path, scratch, need_level, MAX_UNPACKED)
}

fn prepare_capped(path: &Path, scratch: &Path, need_level: bool, cap: u64) -> Result<Packed> {
    let meta = std::fs::metadata(path).map_err(|e| invalid(format!("--world {}: {e}", path.display())))?;
    let id = tree::unique();
    let tar = scratch.join(format!("propel-box-world-{id}.tar"));
    let mut cleanup = Vec::new();
    let root = if meta.is_dir() {
        path.to_path_buf()
    } else {
        let k = kind(path).ok_or_else(|| {
            invalid(format!(
                "--world {}: not a directory or a known archive",
                path.display()
            ))
        })?;
        let dir = scratch.join(format!("propel-box-world-{id}"));
        cleanup.push(dir.clone());
        let unpacked = unpack(path, k, &dir, cap);
        if let Err(e) = unpacked {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        world_root(&dir)
    };
    if need_level && !root.join("level.dat").is_file() {
        for d in &cleanup {
            let _ = std::fs::remove_dir_all(d);
        }
        return Err(invalid(format!(
            "--world {}: no level.dat at its root (a world directory has one)",
            path.display()
        )));
    }
    cleanup.push(tar.clone());
    let mut packed = Packed {
        tar: tar.clone(),
        sha256: String::new(),
        bytes: 0,
        scratch: cleanup,
    };
    let f = std::fs::File::create(&tar).map_err(|e| Error::io(tar.display(), &e))?;
    let mut w = Hashing {
        inner: std::io::BufWriter::new(f),
        h: Sha256::new(),
        n: 0,
    };
    tree::pack(&root, &mut w, &|m| invalid(format!("--world: {m}")))?;
    w.flush().map_err(|e| Error::io(tar.display(), &e))?;
    packed.sha256 = hex::encode(w.h.finalize());
    packed.bytes = w.n;
    Ok(packed)
}

/// The directory to pack in an unpacked archive: its single top-level directory (hidden entries
/// beside it ignored) when `level.dat` is there and not at the root.
fn world_root(dir: &Path) -> PathBuf {
    if dir.join("level.dat").is_file() {
        return dir.to_path_buf();
    }
    let entries: Vec<_> = std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    match entries.as_slice() {
        [only] if only.is_dir() && only.join("level.dat").is_file() => only.clone(),
        _ => dir.to_path_buf(),
    }
}

/// Whether an archive entry is macOS's litter, not the world's: `__MACOSX/…`, `.DS_Store`,
/// `._*` AppleDouble files.
fn litter(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == "__MACOSX")
        || rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == ".DS_Store" || n.starts_with("._"))
}

fn unpack(archive: &Path, k: Kind, dst: &Path, cap: u64) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| Error::io(dst.display(), &e))?;
    let bad = |m: String| invalid(format!("--world {}: {m}", archive.display()));
    let mut room = cap;
    let too_big = || {
        bad(format!(
            "unpacks to more than {} in all; a world that large isn't one to test with",
            crate::units::human_bytes(cap)
        ))
    };
    let f = std::fs::File::open(archive).map_err(|e| bad(e.to_string()))?;
    match k {
        Kind::Zip => {
            let mut z = zip::ZipArchive::new(f).map_err(|e| bad(e.to_string()))?;
            for i in 0..z.len() {
                let mut e = z.by_index(i).map_err(|e| bad(e.to_string()))?;
                let name = e
                    .name()
                    .map(|n| n.to_string())
                    .map_err(|er| bad(er.to_string()))?;
                if e.is_symlink() {
                    return Err(bad(format!(
                        "{name:?} is a symlink; a world holds only files and directories"
                    )));
                }
                let rel = safe(name.replace('\\', "/"))
                    .ok_or_else(|| bad(format!("{name:?} lies outside the archive")))?;
                if litter(&rel) {
                    continue;
                }
                let out = dst.join(&rel);
                if e.is_dir() {
                    std::fs::create_dir_all(&out).map_err(|e| Error::io(out.display(), &e))?;
                    continue;
                }
                let exec = e.unix_mode().is_some_and(|m| m & 0o100 != 0);
                if !write_file(&out, &mut e, exec, &mut room)? {
                    return Err(too_big());
                }
            }
        }
        Kind::Tar | Kind::TarGz => {
            let r: Box<dyn Read> = if k == Kind::TarGz {
                Box::new(flate2::read::GzDecoder::new(f))
            } else {
                Box::new(f)
            };
            let mut a = tar::Archive::new(r);
            for e in a.entries().map_err(|e| bad(e.to_string()))? {
                let mut e = e.map_err(|e| bad(e.to_string()))?;
                let t = e.header().entry_type();
                let name = e
                    .path()
                    .map_err(|e| bad(e.to_string()))?
                    .to_string_lossy()
                    .into_owned();
                if matches!(t, tar::EntryType::XGlobalHeader | tar::EntryType::XHeader) {
                    continue;
                }
                if !(t.is_file() || t.is_dir()) {
                    return Err(bad(format!(
                        "{name:?} is a {t:?}; a world holds only files and directories"
                    )));
                }
                let Some(rel) = safe(&name) else {
                    if name.trim_matches(['.', '/']).is_empty() {
                        continue; // "./"
                    }
                    return Err(bad(format!("{name:?} lies outside the archive")));
                };
                if litter(&rel) {
                    continue;
                }
                let out = dst.join(&rel);
                if t.is_dir() {
                    std::fs::create_dir_all(&out).map_err(|e| Error::io(out.display(), &e))?;
                    continue;
                }
                let exec = e.header().mode().is_ok_and(|m| m & 0o100 != 0);
                if !write_file(&out, &mut e, exec, &mut room)? {
                    return Err(too_big());
                }
            }
        }
    }
    Ok(())
}

/// Writes `r` to `out`, taking its length from `room`; `false` (the file cut short) once the
/// archive's files add up to more than the cap.
fn write_file(out: &Path, r: &mut dyn Read, exec: bool, room: &mut u64) -> Result<bool> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent.display(), &e))?;
    }
    let mut f = std::fs::File::create(out).map_err(|e| Error::io(out.display(), &e))?;
    let n = std::io::copy(&mut r.take(room.saturating_add(1)), &mut f)
        .map_err(|e| Error::io(out.display(), &e))?;
    if n > *room {
        return Ok(false);
    }
    *room -= n;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if exec { 0o755 } else { 0o644 };
        let _ = f.set_permissions(std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = exec;
    Ok(true)
}

struct Hashing<W> {
    inner: W,
    h: Sha256,
    n: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let k = self.inner.write(buf)?;
        self.h.update(&buf[..k]);
        self.n += k as u64;
        Ok(k)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(dir: &Path) {
        std::fs::create_dir_all(dir.join("region")).unwrap();
        std::fs::write(dir.join("level.dat"), b"level").unwrap();
        std::fs::write(dir.join("region/r.0.0.mca"), b"chunk").unwrap();
    }

    fn names(tar: &Path) -> Vec<(String, u32)> {
        let mut a = tar::Archive::new(std::fs::File::open(tar).unwrap());
        a.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    e.header().mode().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn packs_a_directory_deterministically() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        world(&w);
        let a = prepare(&w, d.path(), true).unwrap();
        let b = prepare(&w, d.path(), true).unwrap();
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.bytes, std::fs::metadata(&a.tar).unwrap().len());
        assert_eq!(
            names(&a.tar),
            [
                ("level.dat".to_owned(), 0o644),
                ("region".to_owned(), 0o755),
                ("region/r.0.0.mca".to_owned(), 0o644)
            ]
        );
        let tar = a.tar.clone();
        drop(a);
        assert!(!tar.exists());
    }

    #[test]
    fn archives_pack_like_their_directory() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("MyWorld");
        world(&w);
        let dir = prepare(&w, d.path(), true).unwrap();

        // A .tar.gz with the world under a top-level directory.
        let tgz = d.path().join("w.tgz");
        let gz =
            flate2::write::GzEncoder::new(std::fs::File::create(&tgz).unwrap(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        b.append_dir_all("MyWorld", &w).unwrap();
        b.into_inner().unwrap().finish().unwrap();
        assert_eq!(prepare(&tgz, d.path(), true).unwrap().sha256, dir.sha256);

        // A plain .tar with the world at its root.
        let t = d.path().join("w.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&t).unwrap());
        b.append_dir_all(".", &w).unwrap();
        b.into_inner().unwrap();
        assert_eq!(prepare(&t, d.path(), true).unwrap().sha256, dir.sha256);

        // A .zip, as a file manager makes one.
        let z = d.path().join("w.zip");
        let mut zw = zip::ZipWriter::new(std::fs::File::create(&z).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        zw.add_directory("MyWorld/", o).unwrap();
        zw.add_directory("MyWorld/region/", o).unwrap();
        zw.start_file("MyWorld/level.dat", o).unwrap();
        zw.write_all(b"level").unwrap();
        zw.start_file("MyWorld/region/r.0.0.mca", o).unwrap();
        zw.write_all(b"chunk").unwrap();
        zw.finish().unwrap();
        assert_eq!(prepare(&z, d.path(), true).unwrap().sha256, dir.sha256);
    }

    #[test]
    fn refuses_what_is_not_a_world() {
        let d = tempfile::tempdir().unwrap();
        let e = prepare(&d.path().join("none"), d.path(), true).unwrap_err();
        assert_eq!(e.code, "invalid_argument");
        let f = d.path().join("w.rar");
        std::fs::write(&f, b"x").unwrap();
        assert!(
            prepare(&f, d.path(), true)
                .unwrap_err()
                .message
                .contains("known archive")
        );
        let z = d.path().join("bad.zip");
        std::fs::write(&z, b"not a zip").unwrap();
        assert!(prepare(&z, d.path(), true).is_err());

        // A zip entry that climbs out.
        let z = d.path().join("evil.zip");
        let mut zw = zip::ZipWriter::new(std::fs::File::create(&z).unwrap());
        zw.start_file("../evil", zip::write::SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"x").unwrap();
        zw.finish().unwrap();
        assert!(
            prepare(&z, d.path(), true)
                .unwrap_err()
                .message
                .contains("outside")
        );
        assert!(!d.path().join("evil").exists());

        // A tar entry that climbs out, and one that is a link.
        let t = d.path().join("evil.tar");
        let mut data = Vec::new();
        {
            let mut b = tar::Builder::new(&mut data);
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_entry_type(tar::EntryType::Regular);
            h.as_gnu_mut().unwrap().name[..7].copy_from_slice(b"../evil");
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
            b.finish().unwrap();
        }
        std::fs::write(&t, &data).unwrap();
        assert!(
            prepare(&t, d.path(), true)
                .unwrap_err()
                .message
                .contains("outside")
        );
        let t = d.path().join("link.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&t).unwrap());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "l", "/etc/passwd").unwrap();
        b.into_inner().unwrap();
        assert!(
            prepare(&t, d.path(), true)
                .unwrap_err()
                .message
                .contains("Symlink")
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_and_keeps_exec_bits() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        world(&w);
        std::fs::set_permissions(w.join("level.dat"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let p = prepare(&w, d.path(), true).unwrap();
        assert_eq!(names(&p.tar)[0].1, 0o755);
        std::os::unix::fs::symlink("/etc/passwd", w.join("link")).unwrap();
        assert!(
            prepare(&w, d.path(), true)
                .unwrap_err()
                .message
                .contains("symlink")
        );
    }

    /// A zip of `files` (`None`: a directory).
    fn zip_of(path: &Path, files: &[(&str, Option<&[u8]>)]) {
        let mut zw = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        for (name, data) in files {
            match data {
                None => zw.add_directory(*name, o).unwrap(),
                Some(d) => {
                    zw.start_file(*name, o).unwrap();
                    zw.write_all(d).unwrap();
                }
            }
        }
        zw.finish().unwrap();
    }

    #[test]
    fn macos_litter_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("MyWorld");
        world(&w);
        let dir = prepare(&w, d.path(), true).unwrap();
        // As Finder's "Compress" makes it: __MACOSX/ beside the world, .DS_Store and ._ files in it.
        let z = d.path().join("finder.zip");
        zip_of(
            &z,
            &[
                ("MyWorld/", None),
                ("MyWorld/level.dat", Some(b"level")),
                ("MyWorld/.DS_Store", Some(b"junk")),
                ("MyWorld/region/", None),
                ("MyWorld/region/r.0.0.mca", Some(b"chunk")),
                ("MyWorld/region/._r.0.0.mca", Some(b"fork")),
                ("__MACOSX/", None),
                ("__MACOSX/MyWorld/._level.dat", Some(b"fork")),
                (".DS_Store", Some(b"junk")),
            ],
        );
        assert_eq!(prepare(&z, d.path(), true).unwrap().sha256, dir.sha256);
        // A tar from macOS: ._ files, and a hidden entry beside the world's directory.
        let t = d.path().join("mac.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&t).unwrap());
        b.append_dir_all("MyWorld", &w).unwrap();
        for name in ["._MyWorld", ".hidden", "MyWorld/._level.dat"] {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, &b"x"[..]).unwrap();
        }
        b.into_inner().unwrap();
        assert_eq!(prepare(&t, d.path(), true).unwrap().sha256, dir.sha256);
        assert!(litter(Path::new("a/__MACOSX/b")));
        assert!(!litter(Path::new("a/.DS_Store_not")));
    }

    #[test]
    fn a_world_has_a_level_dat() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir_all(w.join("region")).unwrap();
        std::fs::write(w.join("region/r.0.0.mca"), b"chunk").unwrap();
        let e = prepare(&w, d.path(), true).unwrap_err();
        assert_eq!(e.code, "invalid_argument");
        assert!(e.message.contains("no level.dat at its root"), "{}", e.message);
        // A recipe's own world.path is packed as the engine packs it.
        assert!(prepare(&w, d.path(), false).is_ok());
        // An archive of two worlds, or of a world one level too deep: refused, scratch removed.
        let z = d.path().join("two.zip");
        zip_of(&z, &[("A/level.dat", Some(b"a")), ("B/level.dat", Some(b"b"))]);
        let e = prepare(&z, d.path(), true).unwrap_err();
        assert!(e.message.contains("no level.dat at its root"), "{}", e.message);
        let z = d.path().join("deep.zip");
        zip_of(&z, &[("a/b/level.dat", Some(b"a"))]);
        assert!(prepare(&z, d.path(), true).is_err());
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("propel-box-world-"))
            .collect();
        assert!(left.is_empty(), "scratch left: {left:?}");
    }

    #[test]
    fn an_archive_bomb_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let z = d.path().join("big.zip");
        let zeros = vec![0u8; 4096];
        zip_of(
            &z,
            &[
                ("level.dat", Some(&zeros[..1024])),
                ("region/r.0.0.mca", Some(&zeros)),
            ],
        );
        let e = prepare_capped(&z, d.path(), true, 4096).unwrap_err();
        assert_eq!(e.code, "invalid_argument");
        assert!(
            e.message.contains("unpacks to more than 4.0 KiB"),
            "{}",
            e.message
        );
        assert!(
            prepare_capped(&z, d.path(), true, 5120).is_ok(),
            "exactly the cap fits"
        );
        let t = d.path().join("big.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&t).unwrap());
        let mut h = tar::Header::new_gnu();
        h.set_size(4096);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, "level.dat", &zeros[..]).unwrap();
        b.into_inner().unwrap();
        assert!(
            prepare_capped(&t, d.path(), true, 100)
                .unwrap_err()
                .message
                .contains("unpacks to more than")
        );
        assert_eq!(MAX_UNPACKED, 16 << 30);
    }

    #[test]
    fn a_missing_directory_is_its_own_root() {
        assert_eq!(
            world_root(Path::new("/nonexistent")),
            PathBuf::from("/nonexistent")
        );
    }
}
