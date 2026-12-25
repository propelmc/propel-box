//! Saved servers, which `propel box snapshot` writes and `--from` starts from: each is a folder in
//! Propel's home, `box-saved/NAME`, with
//! - `propel.toml`: an ordinary recipe, so that `--from NAME` is `--recipe` with a shorter name;
//! - `server/`: what that recipe names, as it was in the box's server directory;
//! - `saved.json`: what it is ([`Saved`]). It is written last: a folder without it is no saved server.
//!
//! **They can't be made again,** so only [`Store::remove`] ends one: `propel box prune NAME`. Its name
//! never looks like a box snapshot's (`box-…`), nor like a snapshot's id ([`name`]).
//!
//! **All or nothing** ([`Store::begin`], [`Store::put`]): a new one is made in a folder of its own,
//! `.new.…`, and renamed once it is whole. One it replaces is `.old.NAME` for that moment, and comes
//! back if the program was killed in it ([`Store::find`]). What a killed one left goes with the next
//! `snapshot` or `prune` ([`Store::tidy`]). `.lock` says whether one is being written.
//!
//! **They may hold secrets** (a database's password in a plugin's configuration): only this user can
//! read them.
//!
//! **The recipe of a running box** ([`Store::keep_recipe`]) is here too, `box-recipes/SNAPSHOT.toml`:
//! the runtime doesn't tell what a snapshot was built from. Without its files, so a few hundred bytes.

use crate::cli::valid_name;
use crate::ctx::{Ctx, Os};
use crate::error::{Error, Result};
use crate::recipe::{PREFIX, RECIPE};
use crate::tree;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The folder with the server's files in a saved one.
pub const SERVER: &str = "server";
const ABOUT: &str = "saved.json";
const NEW: &str = ".new.";
const OLD: &str = ".old.";

/// How long the recipe of a box is kept after its last start.
const RECIPE_AGE: Duration = Duration::from_secs(90 * 86_400);

/// A saved server, as its `saved.json` says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    /// The box it was.
    #[serde(rename = "box")]
    pub from: String,
    /// `paper@1.21.4#232`.
    pub server: String,
    pub saved_at: String,
    pub files: u64,
    pub bytes: u64,
}

/// `name`, if a saved server may be called that.
pub fn name(name: &str) -> Result<&str> {
    // Windows knows these as devices, whatever follows a dot.
    let stem = name.split('.').next().unwrap_or_default();
    let numbered = |s: &str| s.len() == 4 && s.as_bytes()[3].is_ascii_digit();
    let device = matches!(stem, "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt")) && numbered(stem));
    let why = if name.starts_with(PREFIX) {
        "names that begin with 'box-' are those of Propel Box's own snapshots"
    } else if !valid_name(name) {
        "lowercase letters, digits, '.', '_' and '-', at most 63, starting with a letter or digit"
    } else if device || name.ends_with('.') {
        "Windows can't have a folder of that name"
    } else {
        return Ok(name);
    };
    Err(
        Error::invalid(format!("A saved server can't be called {name:?}: {why}"))
            .with_hint("Choose a --name"),
    )
}

/// Where they are.
pub struct Store {
    saved: PathBuf,
    recipes: PathBuf,
}

/// One that is being written; it goes when dropped.
pub struct New {
    pub dir: PathBuf,
    /// Held as long as it is written.
    _lock: File,
}

impl Drop for New {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Makes `dir`, for this user alone.
fn private(dir: &Path) -> Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir).map_err(|e| Error::io(dir.display(), &e))
}

impl Store {
    /// In Propel's home: `PROPEL_HOME`, else `~/.propel` (`%LOCALAPPDATA%\propel`).
    pub fn of(ctx: &Ctx) -> Result<Store> {
        let dir = |key: &str| ctx.env.non_empty(key).map(PathBuf::from);
        let home = dir("PROPEL_HOME").or_else(|| match ctx.os {
            Os::Windows => Some(dir("LOCALAPPDATA")?.join("propel")),
            _ => Some(dir("HOME")?.join(".propel")),
        });
        let home = home.ok_or_else(|| {
            Error::invalid("There is no folder for saved servers").with_hint("Set PROPEL_HOME to one")
        })?;
        Ok(Store {
            saved: home.join("box-saved"),
            recipes: home.join("box-recipes"),
        })
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        self.saved.join(name)
    }

    /// The recipe of the saved server `name`.
    pub fn recipe(&self, name: &str) -> PathBuf {
        self.dir(name).join(RECIPE)
    }

    /// What is in the folder, by name.
    fn entries(&self) -> Vec<String> {
        let read = fs::read_dir(&self.saved).into_iter().flatten().flatten();
        let mut names: Vec<String> = read.filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        names
    }

    /// The saved servers, by name.
    pub fn list(&self) -> Vec<Saved> {
        let mut names: Vec<String> = self.entries();
        for n in &mut names {
            if let Some(old) = n.strip_prefix(OLD) {
                *n = old.to_owned();
            }
        }
        names.sort();
        names.dedup();
        names.iter().filter_map(|n| self.find(n)).collect()
    }

    /// The saved server called `name`.
    pub fn find(&self, name: &str) -> Option<Saved> {
        if name.starts_with('.') || !valid_name(name) {
            return None;
        }
        let dir = self.dir(name);
        // Killed after the old one had gone, and before the new one was there.
        if !dir.exists() && self.saved.join(format!("{OLD}{name}")).exists() {
            let _ = fs::rename(self.saved.join(format!("{OLD}{name}")), &dir);
        }
        let about = fs::read(dir.join(ABOUT)).ok()?;
        let about: Saved = serde_json::from_slice(&about).ok()?;
        // Whoever renamed or copied the folder means that one.
        Some(Saved {
            name: name.to_owned(),
            ..about
        })
    }

    /// The one called `name`, or the error that there is none.
    pub fn get(&self, name: &str) -> Result<Saved> {
        self.find(name).ok_or_else(|| {
            let e = Error::not_found(format!("No saved server is called {name:?}"));
            let all: Vec<String> = self.list().into_iter().map(|s| s.name).collect();
            e.with_hint(if all.is_empty() {
                format!("'propel box snapshot BOX --name {name}' saves a running box")
            } else {
                format!("There is {}", all.join(", "))
            })
        })
    }

    fn lock(&self) -> Result<File> {
        let path = self.saved.join(".lock");
        let mut o = File::options();
        o.create(true).truncate(false).write(true);
        o.open(&path).map_err(|e| Error::io(path.display(), &e))
    }

    /// A new, empty folder for one.
    pub fn begin(&self) -> Result<New> {
        private(&self.saved)?;
        let lock = self.lock()?;
        lock.lock_shared()
            .map_err(|e| Error::io(self.saved.display(), &e))?;
        let new = New {
            dir: self.saved.join(format!("{NEW}{}", tree::unique())),
            _lock: lock,
        };
        private(&new.dir)?;
        Ok(new)
    }

    /// Makes `new`, which has all of it, the saved server that `about` says, in place of one of that
    /// name.
    pub fn put(&self, new: &New, about: &Saved) -> Result<()> {
        let file = new.dir.join(ABOUT);
        let text = serde_json::to_string_pretty(about).map_err(|e| Error::internal(e.to_string()))?;
        fs::write(&file, text).map_err(|e| Error::io(file.display(), &e))?;
        close(&new.dir)?;
        let (dir, old) = (
            self.dir(&about.name),
            self.saved.join(format!("{OLD}{}", about.name)),
        );
        let moved = |r: std::io::Result<()>| r.map_err(|e| Error::io(dir.display(), &e));
        let replaced = dir.exists();
        if replaced {
            let _ = fs::remove_dir_all(&old);
            moved(fs::rename(&dir, &old))?;
        }
        if let Err(e) = fs::rename(&new.dir, &dir) {
            if replaced {
                let _ = fs::rename(&old, &dir);
            }
            return moved(Err(e));
        }
        let _ = fs::remove_dir_all(&old);
        Ok(())
    }

    /// Removes the saved server `name`.
    pub fn remove(&self, name: &str) -> Result<()> {
        // No longer a saved server from here on, should it end halfway.
        let dir = self.dir(name);
        let gone = self.saved.join(format!("{NEW}{}", tree::unique()));
        fs::rename(&dir, &gone)
            .and_then(|()| fs::remove_dir_all(&gone))
            .map_err(|e| Error::io(dir.display(), &e))
    }

    /// Removes what a killed `snapshot` or `prune` left, unless one is at work: how many.
    pub fn tidy(&self) -> usize {
        let Ok(lock) = self.lock() else { return 0 };
        if lock.try_lock().is_err() {
            return 0;
        }
        // Brings back what was only on its way.
        self.list();
        let left = self.entries();
        let left = left.iter().filter(|n| n.starts_with(NEW) || n.starts_with(OLD));
        left.filter(|n| fs::remove_dir_all(self.saved.join(n)).is_ok())
            .count()
    }

    /// Keeps the recipe text of the box snapshot `snapshot`, for a later [`Store::kept_recipe`]. It is
    /// only for that, so it never fails a start.
    pub fn keep_recipe(&self, snapshot: &str, toml: &str) {
        let write = || -> Option<()> {
            private(&self.recipes).ok()?;
            let new = self.recipes.join(format!("{NEW}{}", tree::unique()));
            fs::write(&new, toml).ok()?;
            fs::rename(&new, self.recipes.join(format!("{snapshot}.toml"))).ok()
        };
        write();
        for e in fs::read_dir(&self.recipes).into_iter().flatten().flatten() {
            let used = e.metadata().and_then(|m| m.modified()).ok();
            if used
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|a| a > RECIPE_AGE)
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    /// The recipe that the box snapshot `snapshot` was built from, if it was started from here.
    pub fn kept_recipe(&self, snapshot: &str) -> Option<toml::Table> {
        let text = fs::read_to_string(self.recipes.join(format!("{snapshot}.toml"))).ok()?;
        text.parse().ok()
    }
}

/// Makes all in `dir` readable for this user alone.
fn close(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let set = |p: &Path, mode| {
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| Error::io(p.display(), &e))
        };
        set(dir, 0o700)?;
        for e in fs::read_dir(dir).map_err(|e| Error::io(dir.display(), &e))? {
            let e = e.map_err(|e| Error::io(dir.display(), &e))?;
            // No symlink is ever unpacked into it.
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                close(&e.path())?;
            } else {
                set(&e.path(), 0o600)?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestEnv;

    fn store(t: &TestEnv) -> Store {
        Store::of(&t.ctx()).unwrap()
    }

    fn about(name: &str, from: &str) -> Saved {
        Saved {
            name: name.into(),
            from: from.into(),
            server: "paper@1.21.4#232".into(),
            saved_at: "2026-12-01T10:00:00Z".into(),
            files: 1,
            bytes: 2,
        }
    }

    fn save(s: &Store, name: &str, from: &str) {
        let new = s.begin().unwrap();
        fs::write(new.dir.join(RECIPE), from).unwrap();
        s.put(&new, &about(name, from)).unwrap();
    }

    #[test]
    fn where_they_are() {
        let t = TestEnv::new();
        let at = |os, vars: &[(&str, &str)]| {
            let mut ctx = t.ctx();
            ctx.env = crate::ctx::Env::from_pairs(vars.iter().copied());
            ctx.os = os;
            Store::of(&ctx).map(|s| s.dir("a"))
        };
        let under = |parts: &[&str]| parts.iter().collect::<PathBuf>();
        let own = [("PROPEL_HOME", "p"), ("HOME", "h"), ("LOCALAPPDATA", "l")];
        assert_eq!(at(Os::Linux, &own).unwrap(), under(&["p", "box-saved", "a"]));
        assert_eq!(
            at(Os::MacOs, &own[1..]).unwrap(),
            under(&["h", ".propel", "box-saved", "a"])
        );
        assert_eq!(
            at(Os::Windows, &own[1..]).unwrap(),
            under(&["l", "propel", "box-saved", "a"])
        );
        assert_eq!(at(Os::Linux, &[]).unwrap_err().exit_code(), 14);
    }

    #[test]
    fn a_new_one_takes_the_place_of_the_old_only_when_whole() {
        let t = TestEnv::new();
        let s = store(&t);
        assert!(s.list().is_empty() && s.find("a").is_none());
        save(&s, "b", "one");
        save(&s, "a", "one");
        let names = |s: &Store| s.list().into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names(&s), ["a", "b"]);
        // One that is given up leaves nothing, and the old one stays.
        drop(s.begin().unwrap());
        assert_eq!(s.find("a").unwrap().from, "one");
        save(&s, "a", "two");
        assert_eq!(s.find("a").unwrap().from, "two");
        assert_eq!(fs::read_to_string(s.recipe("a")).unwrap(), "two");
        assert_eq!(s.entries(), [".lock", "a", "b"]);
        s.remove("a").unwrap();
        assert!(s.remove("a").is_err());
        assert_eq!(names(&s), ["b"]);
        // A name is no way out of the folder, and one without its last file is none.
        assert!(s.find("../box-saved/b").is_none() && s.find(".lock").is_none());
        fs::create_dir(s.dir("half")).unwrap();
        assert!(s.find("half").is_none());
    }

    #[test]
    fn what_a_killed_one_left_is_put_right() {
        let t = TestEnv::new();
        let s = store(&t);
        save(&s, "a", "one");
        // Killed while it wrote.
        let left = s.saved.join(".new.1");
        fs::create_dir(&left).unwrap();
        fs::write(left.join(ABOUT), "{}").unwrap();
        // Killed when the old one had gone and the new one wasn't there.
        fs::rename(s.dir("a"), s.saved.join(".old.a")).unwrap();
        assert_eq!(s.list().len(), 1, "it is back");
        assert!(s.dir("a").exists());
        // Not while one is at work.
        let new = s.begin().unwrap();
        assert_eq!(s.tidy(), 0);
        assert!(left.exists());
        drop(new);
        // Killed before the old one was removed.
        fs::create_dir(s.saved.join(".old.a")).unwrap();
        let (code, _, err) = t.run(&["prune"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("Removed what 2 interrupted snapshot(s) left"),
            "{err}"
        );
        assert_eq!(s.entries(), [".lock", "a"]);
        assert_eq!(s.find("a").unwrap().from, "one");
    }

    #[test]
    fn a_box_recipe_is_kept_for_a_while() {
        let t = TestEnv::new();
        let s = store(&t);
        assert!(s.kept_recipe("box-a-1").is_none());
        s.keep_recipe("box-a-1", "a = 1\n");
        s.keep_recipe("box-b-1", "not toml");
        assert_eq!(s.kept_recipe("box-a-1").unwrap()["a"].as_integer(), Some(1));
        assert!(s.kept_recipe("box-b-1").is_none());
        let long_ago = std::time::SystemTime::now() - RECIPE_AGE - Duration::from_secs(60);
        let old = File::options()
            .write(true)
            .open(s.recipes.join("box-a-1.toml"))
            .unwrap();
        old.set_modified(long_ago).unwrap();
        drop(old);
        s.keep_recipe("box-b-1", "b = 1\n");
        assert!(s.kept_recipe("box-a-1").is_none());
        assert_eq!(fs::read_dir(&s.recipes).unwrap().count(), 1);
    }
}
