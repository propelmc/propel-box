//! Saved servers, which `propel box snapshot` writes and `--from` starts from: each is a folder in
//! Propel's home, `box-saved/NAME`, with
//! - `propel.toml`: an ordinary recipe, so that `--from NAME` is `--recipe` with a shorter name;
//! - `server/`: what that recipe names, as it was in the box's server directory;
//! - `left-out/`: what was there too, but can't be in a recipe;
//! - `saved.json`: what it is ([`Saved`]). A folder where that can't be read ([`Saved::damaged`]) counts,
//!   so that nothing takes its place unasked, but no server starts from it.
//!
//! **They can't be made again,** so only [`Store::remove`] ends one: `propel box prune NAME`. Its name
//! never looks like a box snapshot's (`box-…`), nor like a snapshot's id ([`name`]). What the user was
//! asked about is what goes ([`Over`]), not another one that came meanwhile.
//!
//! **All or nothing** ([`Store::begin`], [`Store::put`]): a new one is made in a folder of its own,
//! `.new.…`, and renamed once it is whole and on the disk. One it replaces is `.old.NAME` for that
//! moment, and comes back if the program was killed in it ([`Store::find`]). So `.old.NAME` is always a
//! whole one: what goes is called `.new.…` first ([`Store::discard`]). What a killed one left goes with
//! the next `snapshot` or `prune` ([`Store::tidy`]).
//!
//! **Three locks,** which end with the program: `.lock`, shared, by all that work here, but for
//! [`Store::tidy`], which has it alone and removes the files of the other two; `.box.ID` as long as that
//! box is saved, as two would turn its saving on and off across each other; `.name.NAME` for the moment in
//! which that server's folder gets another name, and shared while its files are read for a start.
//!
//! **They may hold secrets** (a database's password in a plugin's configuration): only this user can
//! read them.
//!
//! **The recipe of a running box** ([`Store::keep_recipe`]) is here too, `box-recipes/SNAPSHOT.toml`:
//! the runtime doesn't tell what a snapshot was built from. Without its files, so a few hundred bytes.

use crate::cli::valid_name;
use crate::ctx::{Ctx, Os};
use crate::error::{Error, Result, code};
use crate::recipe::{PREFIX, RECIPE};
use crate::tree;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The folder with the server's files in a saved one.
pub const SERVER: &str = "server";
/// The folder with those that its recipe can't have.
pub const LEFT_OUT: &str = "left-out";
const ABOUT: &str = "saved.json";
const NEW: &str = ".new.";
const OLD: &str = ".old.";
const BOX: &str = ".box.";
const NAME: &str = ".name.";

/// How long another program may read a saved server that is to be replaced.
const NAME_WAIT: Duration = Duration::from_secs(60);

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
    /// Its `saved.json` can't be read, so the others say nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub damaged: bool,
}

/// What may go for a new one, or by [`Store::remove`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Over {
    /// Whatever is there (`--yes`).
    Any,
    /// Only what the user knows of, by [`Store::mark`].
    Only(Option<Vec<u8>>),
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
    _locks: [Lock; 2],
}

/// A lock file. Unlocked when dropped, and not only closed: a program that is being started just then
/// has the open file for a moment, too.
#[derive(Debug)]
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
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
    fn entries(&self) -> Result<Vec<String>> {
        let read = match fs::read_dir(&self.saved) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            read => read.map_err(|e| Error::io(self.saved.display(), &e))?,
        };
        let names = read.flatten().filter_map(|e| e.file_name().into_string().ok());
        let mut names: Vec<String> = names.collect();
        names.sort();
        Ok(names)
    }

    /// The saved servers, by name.
    pub fn list(&self) -> Result<Vec<Saved>> {
        let mut names = self.entries()?;
        for n in &mut names {
            if let Some(old) = n.strip_prefix(OLD) {
                *n = old.to_owned();
            }
        }
        names.sort();
        names.dedup();
        Ok(names.iter().filter_map(|n| self.find(n)).collect())
    }

    fn old(&self, name: &str) -> PathBuf {
        self.saved.join(format!("{OLD}{name}"))
    }

    /// The saved server called `name`.
    pub fn find(&self, name: &str) -> Option<Saved> {
        if name.starts_with('.') || !valid_name(name) {
            return None;
        }
        let dir = self.dir(name);
        // Killed after the old one had gone, and before the new one was there; or that is now.
        if !dir.exists()
            && self.old(name).exists()
            && let Ok(_held) = self.hold(name)
        {
            // If that can't be, it is found there ([`Store::place`]).
            let _ = self.bring_back(name);
        }
        let about = self.mark(name)?;
        // Whoever renamed or copied the folder means that one.
        Some(match serde_json::from_slice::<Saved>(&about) {
            Ok(about) => Saved {
                name: name.to_owned(),
                ..about
            },
            Err(_) => Saved {
                name: name.to_owned(),
                from: "?".into(),
                server: "unreadable".into(),
                saved_at: String::new(),
                files: 0,
                bytes: 0,
                damaged: true,
            },
        })
    }

    /// Gives the old one its name again if there is no new one. Only with [`Store::hold`].
    fn bring_back(&self, name: &str) -> Result<()> {
        let (dir, old) = (self.dir(name), self.old(name));
        if dir.exists() || !old.exists() {
            return Ok(());
        }
        fs::rename(&old, &dir).map_err(|e| Error::io(old.display(), &e))
    }

    /// Where the saved server `name` is now.
    fn place(&self, name: &str) -> PathBuf {
        let (dir, old) = (self.dir(name), self.old(name));
        if !dir.exists() && old.exists() { old } else { dir }
    }

    /// What tells the saved server `name` from one that comes in its place: its `saved.json`, empty if
    /// that can't be read. `None`: there is no such folder.
    pub fn mark(&self, name: &str) -> Option<Vec<u8>> {
        let dir = self.place(name);
        dir.exists()
            .then(|| fs::read(dir.join(ABOUT)).unwrap_or_default())
    }

    /// The one called `name`, to start from, and what keeps it as it is until that is dropped (none in a
    /// home that can't be written to); or the error that there is none.
    pub fn get(&self, name: &str) -> Result<(Saved, Option<[Lock; 2]>)> {
        let mut saved = self.find(name);
        let mut held = None;
        if saved.is_some()
            && let Ok(files) = self.both(name)
        {
            wait(|| files[1].0.try_lock_shared())?;
            held = Some(files);
            saved = self.find(name);
        }
        match saved {
            Some(s) if s.damaged => Err(Error::invalid(format!(
                "The saved server {name} can't be read: its {ABOUT} is missing or damaged"
            ))
            .with_hint(format!(
                "Did a newer Propel save it? 'propel update'. Else try '--recipe {}'",
                self.dir(name).display()
            ))),
            Some(s) => Ok((s, held)),
            None => {
                let e = Error::not_found(format!("No saved server is called {name:?}"));
                let all: Vec<String> = self.list()?.into_iter().map(|s| s.name).collect();
                Err(e.with_hint(if all.is_empty() {
                    format!("'propel box snapshot BOX --name {name}' saves a running box")
                } else {
                    format!("There is {}", all.join(", "))
                }))
            }
        }
    }

    /// One of the lock files.
    fn open(&self, name: &str) -> Result<Lock> {
        let path = self.saved.join(name);
        let mut o = File::options();
        o.create(true).truncate(false).write(true);
        o.open(&path).map(Lock).map_err(|e| Error::io(path.display(), &e))
    }

    /// `.lock`, taken, and the one of `name`, not yet: [`Store::tidy`] removes no file that is in use.
    fn both(&self, name: &str) -> Result<[Lock; 2]> {
        let lock = self.open(".lock")?;
        lock.0
            .lock_shared()
            .map_err(|e| Error::io(self.saved.display(), &e))?;
        Ok([lock, self.open(&format!("{NAME}{name}"))?])
    }

    /// Held while the folder of `name` gets another one.
    fn hold(&self, name: &str) -> Result<[Lock; 2]> {
        let files = self.both(name)?;
        wait(|| files[1].0.try_lock())?;
        Ok(files)
    }

    /// A new, empty folder for the box `id`, which people call `handle`.
    pub fn begin(&self, id: &str, handle: &str) -> Result<New> {
        private(&self.saved)?;
        let io = |e: std::io::Error| Error::io(self.saved.display(), &e);
        let lock = self.open(".lock")?;
        lock.0.lock_shared().map_err(io)?;
        let this = self.open(&format!("{BOX}{id}"))?;
        match this.0.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(
                    Error::new(code::IN_USE, format!("{handle} is being saved already"))
                        .with_hint("Try again once that is done"),
                );
            }
            Err(TryLockError::Error(e)) => return Err(io(e)),
        }
        let new = New {
            dir: self.saved.join(format!("{NEW}{}", tree::unique())),
            _locks: [lock, this],
        };
        private(&new.dir)?;
        Ok(new)
    }

    /// Makes `new`, which has all of it, the saved server that `about` says, in place of one of that
    /// name if that is what `over` says.
    pub fn put(&self, new: &New, about: &Saved, over: &Over) -> Result<()> {
        let name = &about.name;
        let file = new.dir.join(ABOUT);
        let text = serde_json::to_string_pretty(about).map_err(|e| Error::internal(e.to_string()))?;
        fs::write(&file, text).map_err(|e| Error::io(file.display(), &e))?;
        close(&new.dir)?;
        let _held = self.hold(name)?;
        self.bring_back(name)?;
        self.same(name, over)?;
        self.swap(name, &new.dir)
    }

    /// Gives the folder `new` the name `name`, and removes the one that had it.
    fn swap(&self, name: &str, new: &Path) -> Result<()> {
        let (dir, old) = (self.dir(name), self.old(name));
        let io = |e: std::io::Error| Error::io(dir.display(), &e);
        let replaced = dir.exists();
        if replaced {
            if old.exists() {
                self.discard(&old).map_err(io)?;
            }
            fs::rename(&dir, &old).map_err(io)?;
        }
        if let Err(e) = fs::rename(new, &dir) {
            if replaced {
                let _ = fs::rename(&old, &dir);
            }
            return Err(io(e));
        }
        // The old one goes only when the new one has its name on the disk, too.
        flush(&self.saved, true).map_err(io)?;
        if replaced {
            let _ = self.discard(&old);
        }
        Ok(())
    }

    /// Refuses when `name` isn't what `over` says.
    fn same(&self, name: &str, over: &Over) -> Result<()> {
        match over {
            Over::Only(was) if self.mark(name) != *was => Err(Error::new(
                code::NAME_CONFLICT,
                format!("Another {name} was saved or removed meanwhile, so nothing was changed"),
            )
            .with_hint("Look at 'propel box ls', and run the same command again")),
            _ => Ok(()),
        }
    }

    /// Removes the folder `dir`, which is no saved server from the first moment on.
    fn discard(&self, dir: &Path) -> std::io::Result<()> {
        let gone = self.saved.join(format!("{NEW}{}", tree::unique()));
        fs::rename(dir, &gone)?;
        fs::remove_dir_all(&gone)
    }

    /// Removes the saved server `name`, if it is what `over` says.
    pub fn remove(&self, name: &str, over: &Over) -> Result<()> {
        let io = |e: std::io::Error| Error::io(self.dir(name).display(), &e);
        let _held = self.hold(name)?;
        self.bring_back(name)?;
        self.same(name, over)?;
        // One that it replaced, or else that comes back.
        if self.old(name).exists() {
            self.discard(&self.old(name)).map_err(io)?;
        }
        self.discard(&self.dir(name)).map_err(io)
    }

    /// Removes what a killed `snapshot` or `prune` left, unless one is at work: how many.
    pub fn tidy(&self) -> usize {
        let Ok(lock) = self.open(".lock") else { return 0 };
        if lock.0.try_lock().is_err() {
            return 0;
        }
        let left = self.entries().unwrap_or_default();
        for lock in left.iter().filter(|n| n.starts_with(BOX) || n.starts_with(NAME)) {
            let _ = fs::remove_file(self.saved.join(lock));
        }
        // An old one was only on its way if there is no new one: it may be the only copy.
        let gone = |n: &&String| match n.strip_prefix(OLD) {
            Some(name) => {
                let there = self.dir(name).exists();
                let _ = self.bring_back(name);
                there
            }
            None => n.starts_with(NEW),
        };
        left.iter()
            .filter(gone)
            .filter(|n| fs::remove_dir_all(self.saved.join(n)).is_ok())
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

/// Takes a lock that others hold only for a moment.
fn wait(lock: impl Fn() -> Result<(), TryLockError>) -> Result<()> {
    let end = Instant::now() + NAME_WAIT;
    loop {
        match lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Error::new(
                    code::IN_USE,
                    "Another Propel Box is reading or replacing a saved server",
                )
                .with_hint("Try again once that is done"));
            }
            Err(TryLockError::Error(e)) => return Err(Error::io("the lock of the saved servers", &e)),
        }
    }
}

/// Makes all in `dir` this user's alone (a program stays one), and waits until it is on the disk.
fn close(dir: &Path) -> Result<()> {
    let io = |p: &Path, e: std::io::Error| Error::io(p.display(), &e);
    for e in fs::read_dir(dir).map_err(|e| io(dir, e))? {
        let p = e.map_err(|e| io(dir, e))?.path();
        // No symlink is ever unpacked into it.
        if p.is_dir() {
            close(&p)?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&p).map_err(|e| io(&p, e))?.permissions().mode();
                let mode = if tree::executable(mode) { 0o700 } else { 0o600 };
                fs::set_permissions(&p, fs::Permissions::from_mode(mode)).map_err(|e| io(&p, e))?;
            }
            flush(&p, false).map_err(|e| io(&p, e))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| io(dir, e))?;
    }
    flush(dir, false).map_err(|e| io(dir, e))
}

/// Hands the file or folder `p` to the disk: a crash of the machine doesn't lose it any more. `last`: and
/// all before it, too, which a Mac's disk may keep in its memory otherwise (that takes it a while).
#[cfg(unix)]
fn flush(p: &Path, last: bool) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let f = File::open(p)?;
    if last {
        return f.sync_all();
    }
    // SAFETY: a descriptor that is open until `f` goes.
    #[allow(unsafe_code, reason = "std's sync_all is the slow one of a Mac")]
    match unsafe { libc::fsync(f.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Windows writes a folder's names by itself.
#[cfg(not(unix))]
fn flush(p: &Path, _last: bool) -> std::io::Result<()> {
    if p.is_dir() {
        return Ok(());
    }
    File::options().write(true).open(p)?.sync_all()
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
            damaged: false,
        }
    }

    fn save(s: &Store, name: &str, from: &str) {
        let new = s.begin(from, from).unwrap();
        fs::write(new.dir.join(RECIPE), from).unwrap();
        s.put(&new, &about(name, from), &Over::Any).unwrap();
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
        assert!(s.list().unwrap().is_empty() && s.find("a").is_none());
        fs::create_dir_all(s.saved.parent().unwrap()).unwrap();
        fs::write(&s.saved, "").unwrap();
        assert!(s.list().is_err(), "what can't be read isn't empty");
        fs::remove_file(&s.saved).unwrap();
        save(&s, "b", "one");
        save(&s, "a", "one");
        let names = |s: &Store| s.list().unwrap().into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names(&s), ["a", "b"]);
        // One that is given up leaves nothing, and the old one stays.
        drop(s.begin("i", "i").unwrap());
        assert_eq!(s.find("a").unwrap().from, "one");
        save(&s, "a", "two");
        assert_eq!(s.find("a").unwrap().from, "two");
        assert_eq!(fs::read_to_string(s.recipe("a")).unwrap(), "two");
        s.tidy();
        assert_eq!(s.entries().unwrap(), [".lock", "a", "b"]);
        s.remove("a", &Over::Any).unwrap();
        assert!(s.remove("a", &Over::Any).is_err());
        assert_eq!(names(&s), ["b"]);
        // A name is no way out of the folder.
        assert!(s.find("../box-saved/b").is_none() && s.find(".lock").is_none());
    }

    #[test]
    fn what_the_user_does_not_know_of_is_never_replaced_or_removed() {
        let t = TestEnv::new();
        let s = store(&t);
        // Two of the same new name: nobody was asked about the first one.
        let (one, two) = (s.begin("i-1", "x").unwrap(), s.begin("i-2", "y").unwrap());
        let nothing = Over::Only(s.mark("a"));
        s.put(&one, &about("a", "one"), &nothing).unwrap();
        let e = s.put(&two, &about("a", "two"), &nothing).unwrap_err();
        assert_eq!((e.exit_code(), &*e.code), (14, "name_conflict"));
        assert_eq!(s.find("a").unwrap().from, "one");
        // Another one since the question, for `prune` too.
        let asked = Over::Only(s.mark("a"));
        drop((one, two));
        save(&s, "a", "three");
        assert!(s.remove("a", &asked).is_err());
        let new = s.begin("i", "i").unwrap();
        assert!(s.put(&new, &about("a", "four"), &asked).is_err());
        assert_eq!(s.find("a").unwrap().from, "three");
        s.put(&new, &about("a", "four"), &Over::Only(s.mark("a")))
            .unwrap();
        assert_eq!(s.find("a").unwrap().from, "four");
        // One that can't be read is there, too.
        fs::write(s.dir("a").join(ABOUT), "{}").unwrap();
        fs::create_dir(s.dir("half")).unwrap();
        let all = s.list().unwrap();
        assert!(all.len() == 2 && all.iter().all(|s| s.damaged), "{all:?}");
        let e = s.get("a").unwrap_err();
        assert!(e.message.contains("can't be read"), "{}", e.message);
    }

    #[test]
    fn one_box_is_saved_once_at_a_time() {
        let t = TestEnv::new();
        let s = store(&t);
        let one = s.begin("i-1", "lab").unwrap();
        let e = s.begin("i-1", "lab").err().unwrap();
        assert_eq!((e.exit_code(), &*e.message), (13, "lab is being saved already"));
        s.begin("i-2", "other").unwrap();
        drop(one);
        s.begin("i-1", "lab").unwrap();
    }

    #[test]
    fn one_that_is_read_stays_as_it_is_meanwhile() {
        let t = TestEnv::new();
        let s = store(&t);
        save(&s, "a", "one");
        let (_, held) = s.get("a").unwrap();
        assert!(s.get("a").is_ok(), "others may read it, too");
        let read = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                store(&t).remove("a", &Over::Any).unwrap();
                assert!(read.load(std::sync::atomic::Ordering::SeqCst));
            });
            std::thread::sleep(Duration::from_millis(200));
            assert!(s.dir("a").exists());
            read.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(held);
        });
        assert!(s.find("a").is_none());
        // While one is replaced, the old one isn't brought back.
        save(&s, "a", "one");
        let held = s.hold("a").unwrap();
        fs::rename(s.dir("a"), s.old("a")).unwrap();
        std::thread::scope(|scope| {
            let found = scope.spawn(|| store(&t).find("a"));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!s.dir("a").exists());
            fs::rename(s.old("a"), s.dir("a")).unwrap();
            drop(held);
            assert_eq!(found.join().unwrap().unwrap().from, "one");
        });
    }

    #[test]
    fn the_old_one_is_back_when_the_new_one_can_not_be_put_there() {
        let t = TestEnv::new();
        let s = store(&t);
        save(&s, "a", "one");
        let new = s.begin("i", "i").unwrap();
        // The new one is gone when it should get its name.
        let e = s.swap("a", &s.saved.join("nothing")).unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert_eq!(s.find("a").unwrap().from, "one");
        assert!(!s.old("a").exists());
        drop(new);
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
        assert_eq!(s.list().unwrap().len(), 1, "it is back");
        assert!(s.dir("a").exists());
        // The same for tidying, which doesn't look for it first.
        fs::rename(s.dir("a"), s.old("a")).unwrap();
        fs::create_dir(s.saved.join(".new.2")).unwrap();
        fs::remove_dir_all(&left).unwrap();
        assert_eq!(s.tidy(), 1);
        assert!(s.dir("a").exists() && !s.old("a").exists());
        fs::create_dir(&left).unwrap();
        // Not while one is at work.
        let new = s.begin("i", "i").unwrap();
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
        assert_eq!(s.entries().unwrap(), [".lock", "a"]);
        assert_eq!(s.find("a").unwrap().from, "one");
        // The same, and then its name is removed: that doesn't bring back the old one.
        fs::create_dir(s.old("a")).unwrap();
        assert_eq!(t.run(&["prune", "a", "-y"]).0, 0);
        assert!(s.list().unwrap().is_empty() && !s.old("a").exists());
    }

    /// Whatever keeps it from getting its name back.
    #[cfg(unix)]
    #[test]
    fn the_only_copy_is_never_tidied_away() {
        let t = TestEnv::new();
        let s = store(&t);
        save(&s, "a", "one");
        save(&s, "b", "one");
        fs::rename(s.dir("a"), s.old("a")).unwrap();
        // While another one is read.
        let (_, held) = s.get("b").unwrap();
        s.tidy();
        assert!(s.old("a").exists());
        drop(held);
        // Something is in the way that is no folder.
        std::os::unix::fs::symlink("nowhere", s.dir("a")).unwrap();
        assert_eq!(t.run(&["prune"]).0, 0);
        assert_eq!(fs::read_to_string(s.old("a").join(RECIPE)).unwrap(), "one");
        assert_eq!(s.find("a").unwrap().from, "one", "it is still known");
        let new = s.begin("i", "i").unwrap();
        assert!(s.put(&new, &about("a", "two"), &Over::Any).is_err());
        assert!(s.old("a").exists());
        fs::remove_file(s.dir("a")).unwrap();
        assert_eq!(s.find("a").unwrap().from, "one");
        assert!(s.dir("a").exists());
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
