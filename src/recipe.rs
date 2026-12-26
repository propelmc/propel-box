//! The recipe `propel box run` builds: a server spec, a `propel.toml`, or both, with the
//! command line's plugins, files, properties, world and memory layered on top.
//!
//! **Server specs** ([`Spec`]) are a recipe's `[server] type`, in the engine's grammar:
//! `<software>@<version>[#<build>]` (`paper@1.21.4`, `purpur@26.2#2618`, `folia@…`,
//! `velocity@3.4.0#…`) or `fabric@<version>[+<loader>]`; a build is a number ≥ 1, a loader only
//! Fabric's, so a typo fails before anything is uploaded. Given with `--recipe`, the spec replaces
//! the recipe's server (and drops a custom `jar`/`url`/`sha256`/`seed_files`, which belong to the
//! old one, before the recipe's inputs are read), but only within its kind: Paper, Purpur and
//! Folia replace each other, a Fabric or Velocity recipe takes only its own software (its mods,
//! plugins and settings are for it).
//!
//! **Local inputs stay confined.** A `--recipe`'s own local paths (`path` plugins and mods,
//! `files[].src`, `world.path`, `server.jar`, Velocity's `forwarding_secret_file`) must be
//! relative, without `..`, and resolve (symlinks followed) inside the recipe's directory, as the
//! engine's own client requires (and, stricter than it, without `\`, which reads differently on
//! Windows); they keep their names as written (a symlinked jar is named by its link, as the engine
//! names it). The command line's host paths are never written into the recipe: each becomes a
//! virtual relative path (`box-cli/plugins/<k>/<name>.jar`, `box-cli/files/<k>/<name>`,
//! `box-cli/world`), so the recipe, and through it the snapshot, doesn't change with where a file
//! sits on this host. Every input is hashed and named by digest ([`crate::inputs`]).
//!
//! **The command line is checked before anything is uploaded,** by the engine's own rules: a
//! `--file` DEST is a `/`-separated relative path in the server directory (normalized as the
//! engine does: `./a//b` is `a/b`; no absolute path, `..` or `\`), never a file Propel writes
//! (`eula.txt`, `server.properties`, `.propel`, `velocity.toml`, `forwarding.secret`, or anything
//! under them; the server jar `paper.jar`) and never one another `--file` already writes. One that the
//! recipe writes too takes its place ([`Built::replaced`]), as `--prop` and `--mem` do. One whose PATH is a folder stands for a `--file` of each file in it, checked the same
//! ([`each_file`]); `--mem` is an even number of MiB in 512..=262144; a `--prop` key or value holds no
//! control character; a `--plugin` that isn't a host path is `modrinth:<project>@<version>`
//! ([`is_remote`] is the engine's test for a source, shared with the recipe's own entries; a URL
//! plugin needs its sha256, so only a recipe's `[[plugins]]` table can name one).
//!
//! **`--prop` values are typed** as the engine reads TOML: `true`/`false`, an integer only when it
//! is written as one (`20`, `-3`; not `007` or `+5`) and within the engine's range (|n| ≤ 2^53 − 1;
//! a long `level-seed` stays a string), else a string.
//!
//! **Smart defaults** (each only when neither the command line nor the recipe says otherwise):
//! - `snapshot.bake = false` (a single-boot build: one server start, without the bake boot, so
//!   each plugin's first start is offline) when every plugin is a local jar whose descriptor
//!   declares no `libraries:`, `loader:` or `bootstrapper:` ([`crate::plugins`]); a Modrinth or
//!   URL plugin, a jar that can't be read, or a file put under `plugins/` or `mods/` (settings may
//!   make a plugin download a driver, say) keeps the bake. A saved server's own files don't: its
//!   plugins started with them before, and what they downloaded into their folders is there. With
//!   another version than the saved one they do, as a plugin may need other files for that.
//!   [`Built::auto_no_bake`] says it was left out this way (a plugin failure then suggests `--bake`).
//! - `snapshot.warmup_join = false` when nothing will log in (`--exec` only) and the server has
//!   plugins, mods, files, a world or a jar of its own: such a snapshot is built often, and skips
//!   its warmup login ([`Built::auto_no_join`]). A plain server keeps it, so that `run` and `start`
//!   share one snapshot. The other way round, [`Built::without_join`] names the snapshot that such a
//!   run made, so that `start` can say why it builds again.
//!
//! **`if_missing` is dropped** from a recipe's `[[files]]`. It is for `propel dev`, which keeps a
//! server's data; a box starts from an empty directory, where it makes no difference. So a runtime
//! up to 0.2.0, which refuses the key, takes the recipe, and the snapshot is the same either way.
//!
//! **`[dev]` is dropped,** too ([`forget_dev`]): the settings of `propel dev`'s session, such as its port. The
//! runtime refuses it, and another port is no other server. What is in it is not looked at.
//!
//! **Snapshot names** ([`Built::name`]) are `box-<what>-<digest>` ([`PREFIX`]): what it runs (the
//! recipe's `name`, else the server and version) and 8 hex digits of the recipe and its inputs'
//! digests, so a name is a cache entry and `propel box ls` / `prune` find Propel Box's own
//! snapshots by the prefix ([`is_box_name`]). `--no-cache` builds are `box-tmp-…` ([`TMP_PREFIX`],
//! [`is_tmp_name`]).

use crate::error::{Error, Result, code};
use crate::inputs::{self, Input, Slot};
use crate::plugins::{self, Verdict};
use crate::{tree, world};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use toml::{Table, Value};

/// The servers a spec may name.
pub const SOFTWARE: &[&str] = &["paper", "purpur", "folia", "fabric", "velocity"];

/// What a recipe is called.
pub const RECIPE: &str = "propel.toml";

/// How to accept the EULA, in the words every Propel tool uses.
const EULA: &str = "Accept it (https://aka.ms/MinecraftEULA) with --eula, or with eula = true in propel.toml";

/// The prefix of every snapshot Propel Box builds.
pub const PREFIX: &str = "box-";
/// The prefix of a `--no-cache` snapshot (also a [`PREFIX`] name).
pub const TMP_PREFIX: &str = "box-tmp-";

/// Whether `name` is a snapshot Propel Box built (and may remove).
pub fn is_box_name(name: &str) -> bool {
    name.starts_with(PREFIX)
}

/// Whether `name` is a `--no-cache` snapshot.
pub fn is_tmp_name(name: &str) -> bool {
    name.starts_with(TMP_PREFIX)
}

/// The largest integer the engine takes in a recipe (`2^53 − 1`, what its JCS hashes exactly).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The engine's `vm.memory_mib` bounds (an even number in between).
const MEM_MIB: std::ops::RangeInclusive<u32> = 512..=262_144;

/// The most files `--file` may add, as a folder can hold any number: each is uploaded by itself, and
/// the build's request, which names them all, may take 2 MiB.
pub const MAX_FILES: usize = 4000;

/// Server-directory paths the engine writes itself: no input may write them or anything under
/// them (the engine's `PROPEL_WRITES`), nor the server jar ([`SERVER_JAR`]).
const PROPEL_WRITES: &[&str] = &[
    "eula.txt",
    "server.properties",
    ".propel",
    "velocity.toml",
    "forwarding.secret",
];

/// The server jar's name in the server directory.
pub const SERVER_JAR: &str = "paper.jar";

/// A version as the engine takes one (`26.3`, `1.21.11-rc3`): safe in a URL path.
fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Whether the engine takes `b` as a server's build.
fn is_build(b: &str) -> bool {
    b.bytes().all(|c| c.is_ascii_digit()) && b.parse::<u32>().is_ok_and(|n| n > 0)
}

/// A server spec, `<software>@<version>[#<build>|+<loader>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub software: String,
    /// What follows the `@`, as given.
    pub version: String,
}

impl Spec {
    pub fn parse(s: &str) -> Result<Spec> {
        let s = s.trim();
        let bad = |m: String| {
            Error::invalid(m).with_hint(
                "A server is <software>@<version>[#<build>], or fabric@<version>[+<loader>]: \
                 e.g. paper@1.21.4, purpur@1.21.4#2400 or fabric@1.21.4+0.16.9",
            )
        };
        let (software, rest) = s
            .split_once('@')
            .ok_or_else(|| bad(format!("{s:?} names no version")))?;
        let software = software.to_ascii_lowercase();
        if !SOFTWARE.contains(&software.as_str()) {
            return Err(bad(format!(
                "{software:?} isn't a server Propel runs ({})",
                SOFTWARE.join(", ")
            )));
        }
        // The engine's `parse_server_type`: `#` first, then `+`.
        let (version, build, loader) = match rest.split_once('#') {
            Some((v, b)) => {
                if !is_build(b) {
                    return Err(bad(format!("{s:?}: the build after '#' must be a number ≥ 1")));
                }
                (v, Some(b), None)
            }
            None => match rest.split_once('+') {
                Some((_, "")) => {
                    return Err(bad(format!("{s:?}: the loader after '+' is missing")));
                }
                Some((v, l)) => (v, None, Some(l)),
                None => (rest, None, None),
            },
        };
        if version.is_empty() {
            return Err(bad(format!("{s:?} names no version")));
        }
        if !valid_version(version) {
            return Err(bad(format!(
                "{s:?}: the version {version:?} has a character a version can't have"
            )));
        }
        if let Some(l) = loader {
            if software != "fabric" {
                return Err(bad(format!(
                    "{s:?}: \"+{l}\" names a Fabric loader; {software} pins a build with #<build>"
                )));
            }
            if !valid_version(l) {
                return Err(bad(format!("{s:?}: {l:?} is not a Fabric loader version")));
            }
        }
        if let (Some(b), "fabric") = (build, software.as_str()) {
            return Err(bad(format!(
                "{s:?}: Fabric has no build numbers; pin its loader with fabric@{version}+<loader> \
                 (not #{b})"
            )));
        }
        Ok(Spec {
            software,
            version: rest.to_owned(),
        })
    }

    /// The recipe's `server.type`.
    pub fn server_type(&self) -> String {
        format!("{}@{}", self.software, self.version)
    }
}

/// What the command line adds to the recipe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layers {
    pub spec: Option<Spec>,
    pub recipe: Option<PathBuf>,
    /// `recipe` is a saved server's (`--from`): its files are what a server had once it was up.
    pub saved: bool,
    /// Plugins, by name (Fabric's mods by id: [`called`]), whose jar is among `plugins`: the recipe's of
    /// that name is left out. The project's own one, and with `--from` whatever the command line brings.
    pub own: Vec<String>,
    /// The entries of [`Built::published`] that turned out to be one of them.
    pub own_published: Vec<(serde_json::Value, String)>,
    pub eula: bool,
    /// Host paths (a jar or a directory of jars), or `modrinth:<project>@<version>`.
    pub plugins: Vec<String>,
    /// `(dest, host path)`: a file, or a folder of them.
    pub files: Vec<(String, PathBuf)>,
    /// `(key, value)`, typed like TOML (`true`, `20`, else a string).
    pub props: Vec<(String, String)>,
    pub world: Option<PathBuf>,
    pub mem_mib: Option<u32>,
    pub bake: Option<bool>,
    /// Whether anything will log in (a `-- <COMMAND>`, or interactive): else no warmup join.
    pub players: bool,
    pub no_cache: bool,
}

/// The recipe to build, and what it needs.
#[derive(Debug)]
pub struct Built {
    /// `propel.toml` text.
    pub toml: String,
    /// Of that, what `propel box snapshot` can't read off the box: all but its files, and without what
    /// Propel Box decided about the build. A server jar of one's own is there by its whole path here.
    pub kept: String,
    pub inputs: Vec<Input>,
    /// The snapshot name.
    pub name: String,
    /// The base recipe's `propel.lock`, sent (never written).
    pub lock: Option<String>,
    /// The base recipe's path, for the engine's messages.
    pub origin: Option<String>,
    /// What it runs, for people: `purpur@26.2#2618`.
    pub label: String,
    pub software: String,
    /// Why the bake was kept although Propel Box would leave it out, in words for the user.
    pub baked_for: Option<String>,
    /// The bake was left out automatically (`snapshot.bake = false` from the plugins' descriptors,
    /// not asked for): each plugin's first start was offline, so `--bake` may fix a plugin failure.
    pub auto_no_bake: bool,
    /// Its warmup login was left out because nothing will log in (no `warmup_join` in the recipe).
    pub auto_no_join: bool,
    /// The snapshot that a run with nothing but `--exec` makes of the same server, if that is another
    /// one ([`Built::auto_no_join`]).
    pub without_join: Option<String>,
    /// Where the recipe would have put a file that a `--file` puts there now.
    pub replaced: Vec<String>,
    /// What the recipe says of [`Layers::own`], left out: the entry or jar, and the plugin's name.
    pub left_out: Vec<(String, String)>,
    /// The recipe's plugins that only the runtime can fetch, as it takes them. One of them may be in
    /// [`Layers::own`], so there are none without it.
    pub published: Vec<serde_json::Value>,
    /// Kept until the world is uploaded.
    _world: Option<world::Packed>,
}

fn recipe_invalid(m: impl Into<String>) -> Error {
    Error::new(code::RECIPE_INVALID, m)
}

/// The table at `key` in `t`, created when missing.
fn table<'t>(t: &'t mut Table, key: &str) -> Result<&'t mut Table> {
    let v = t.entry(key).or_insert_with(|| Value::Table(Table::new()));
    v.as_table_mut()
        .ok_or_else(|| recipe_invalid(format!("{key}: must be a table")))
}

/// The array at `key` in `t`, created when missing.
fn array<'t>(t: &'t mut Table, key: &str) -> Result<&'t mut Vec<Value>> {
    let v = t.entry(key).or_insert_with(|| Value::Array(Vec::new()));
    v.as_array_mut()
        .ok_or_else(|| recipe_invalid(format!("{key}: must be an array")))
}

/// A recipe path that is relative and doesn't climb (`..`, a root, a drive): the engine's
/// `is_confined`, and stricter, without `\` (a separator on Windows only, so a path would read
/// differently there).
fn lexically_confined(p: &str) -> bool {
    !p.is_empty()
        && !p.contains('\\')
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// `dir/rel`, canonical and inside `dir`.
fn confine(dir: &Path, rel: &str, what: &str) -> Result<PathBuf> {
    if !lexically_confined(rel) {
        return Err(recipe_invalid(format!(
            "{what}: {rel:?} must be a relative path inside the recipe's directory"
        )));
    }
    let base = dir
        .canonicalize()
        .map_err(|e| recipe_invalid(format!("the recipe's directory {}: {e}", dir.display())))?;
    let full = dir
        .join(rel)
        .canonicalize()
        .map_err(|e| recipe_invalid(format!("{what}: {rel:?}: {e}")))?;
    if !full.starts_with(&base) {
        return Err(recipe_invalid(format!(
            "{what}: {rel:?} resolves outside the recipe's directory (through a symlink); copy it in"
        )));
    }
    Ok(full)
}

pub fn is_jar_name(name: &str) -> bool {
    !name.starts_with('.')
        && Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jar"))
}

/// A path plugin's jars: the file, or every `*.jar` directly in the directory (sorted, hidden
/// skipped), each with its name.
pub fn jars(path: &Path, what: &str, inside: Option<&Path>) -> Result<Vec<(PathBuf, String)>> {
    let meta =
        std::fs::metadata(path).map_err(|e| Error::invalid(format!("{what} {}: {e}", path.display())))?;
    let name_of = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    if meta.is_file() {
        let name = name_of(path)
            .filter(|n| is_jar_name(n))
            .ok_or_else(|| Error::invalid(format!("{what} {}: not a .jar file", path.display())))?;
        return Ok(vec![(path.to_path_buf(), name)]);
    }
    let mut out = Vec::new();
    let entries =
        std::fs::read_dir(path).map_err(|e| Error::invalid(format!("{what} {}: {e}", path.display())))?;
    for e in entries {
        let p = e.map_err(|e| Error::io(path.display(), &e))?.path();
        let Some(name) = name_of(&p).filter(|n| is_jar_name(n)) else {
            continue;
        };
        if !p.is_file() {
            continue;
        }
        if let Some(base) = inside {
            let canon = p.canonicalize().map_err(|e| Error::io(p.display(), &e))?;
            if !canon.starts_with(base) {
                return Err(recipe_invalid(format!(
                    "{what}: {} resolves outside the recipe's directory (through a symlink); copy it in",
                    p.display()
                )));
            }
        }
        out.push((p, name));
    }
    if out.is_empty() {
        return Err(Error::invalid(format!(
            "{what} {}: no .jar files in it",
            path.display()
        )));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

/// A `--prop` value, typed: exactly `true`/`false`, an integer written as one (no sign or leading
/// zero it wouldn't print with) within the engine's range, else a string.
pub fn prop_value(v: &str) -> Value {
    match v {
        "true" => Value::Boolean(true),
        "false" => Value::Boolean(false),
        _ => match v.parse::<i64>() {
            Ok(n) if n.unsigned_abs() <= MAX_SAFE_INTEGER && n.to_string() == v => Value::Integer(n),
            _ => Value::String(v.to_owned()),
        },
    }
}

/// A path in the server directory in the engine's canonical form (`./a//b/` is `a/b`; the directory
/// itself is empty), or `None` when it is absolute, climbs out with `..` or has a `\`.
pub fn server_path(p: &str) -> Option<String> {
    let parts: Vec<&str> = p.split('/').filter(|c| !matches!(*c, "" | ".")).collect();
    let outside = p.starts_with('/') || p.contains('\\') || parts.contains(&"..");
    (!outside).then(|| parts.join("/"))
}

/// A `[[files]]` destination ([`server_path`]), or `None` also when it is the directory itself (the
/// engine's `normalize_dest`).
fn normalize_dest(p: &str) -> Option<String> {
    server_path(p).filter(|p| !p.is_empty())
}

/// Whether a normalized destination is one the engine writes itself, or under one.
pub fn written_by_propel(dest: &str) -> bool {
    dest == SERVER_JAR
        || PROPEL_WRITES
            .iter()
            .any(|r| dest == *r || dest.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')))
}

/// Whether a plugin string names a remote source rather than a path, as the engine reads a
/// recipe's shorthand: `modrinth:…`, `http(s)://…`, or any `<scheme>:` of two or more characters
/// (a single letter, `C:x.jar`, is a path).
fn is_remote(s: &str) -> bool {
    s.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

/// The `--file` options, each one whose PATH is a folder replaced by one per regular file below it
/// (`DEST/<relative path>`, sorted, so that the recipe is the same every time; without macOS's
/// litter, which comes and goes). A symlink in one is refused, as in a world, and a name that isn't
/// UTF-8, which a recipe can't say; a folder without files is a mistake.
fn each_file(files: &[(String, PathBuf)]) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for (dest, src) in files {
        if !src.is_dir() {
            out.push((dest.clone(), src.clone()));
            continue;
        }
        let bad = |m: String| Error::invalid(format!("--file {dest}={}: {m}", src.display()));
        let found = tree::files(src, &bad)?;
        if found.is_empty() {
            return Err(bad("no files in it".into()));
        }
        for rel in found {
            if rel.to_str().is_none() {
                return Err(bad(format!("{rel:?}: its name isn't UTF-8")));
            }
            out.push((format!("{dest}/{}", tree::slashed(&rel)), src.join(rel)));
        }
    }
    if out.len() > MAX_FILES {
        return Err(
            Error::invalid(format!("--file: {} files, at most {MAX_FILES}", out.len()))
                .with_hint("A world goes in with --world, as one file"),
        );
    }
    Ok(out)
}

/// Checks what the command line adds that needs no file's content, by the engine's rules, so a
/// mistake fails before anything is hashed or uploaded.
fn check_flags(l: &Layers) -> Result<()> {
    if let Some(m) = l.mem_mib
        && (!MEM_MIB.contains(&m) || m % 2 != 0)
    {
        return Err(Error::invalid(format!(
            "--mem {m} MiB: must be an even number of MiB from {} to {} (256G)",
            MEM_MIB.start(),
            MEM_MIB.end()
        )));
    }
    for (k, v) in &l.props {
        if k.chars().chain(v.chars()).any(char::is_control) {
            return Err(Error::invalid(format!(
                "--prop {k:?}={v:?}: a key or value can't hold a control character (a line break, a tab)"
            )));
        }
    }
    for p in &l.plugins {
        if !is_remote(p) || Path::new(p).exists() {
            continue;
        }
        let hint = "--plugin takes a .jar, a directory of jars, or modrinth:<project>@<version>";
        if let Some(rest) = p.strip_prefix("modrinth:") {
            match rest.split_once('@') {
                Some((project, version)) if !project.trim().is_empty() && !version.trim().is_empty() => {}
                _ => {
                    return Err(Error::invalid(format!(
                        "--plugin {p}: expected modrinth:<project>@<exact version>"
                    ))
                    .with_hint("e.g. modrinth:luckperms@5.5.71"));
                }
            }
        } else if p.starts_with("http://") || p.starts_with("https://") {
            return Err(
                Error::invalid(format!("--plugin {p}: a URL plugin needs its sha256")).with_hint(
                    "Download the .jar and pass its path, or name it in a recipe (--recipe): a \
                     [[plugins]] table with source = \"url\", url and sha256",
                ),
            );
        } else {
            let scheme = p.split(':').next().unwrap_or_default();
            return Err(Error::invalid(format!(
                "--plugin {p}: no such file, and {scheme:?} isn't a plugin source"
            ))
            .with_hint(hint));
        }
    }
    Ok(())
}

/// Refuses a `--file` whose DEST can't be one; their DESTs ([`each_file`]), normalized.
fn check_files(files: &[(String, PathBuf)]) -> Result<Vec<String>> {
    let mut dests = Vec::new();
    for (dest, _) in files {
        let Some(d) = normalize_dest(dest) else {
            return Err(Error::invalid(format!(
                "--file {dest}: DEST must be a relative path inside the server directory, \
                 /-separated (no absolute path, .. or \\)"
            )));
        };
        if written_by_propel(&d) {
            let e = Error::invalid(format!("--file {dest}: Propel writes {d:?} itself"));
            return Err(if d == "server.properties" {
                e.with_hint("Set server.properties values with --prop KEY=VALUE")
            } else {
                e
            });
        }
        if dests.contains(&d) {
            return Err(Error::invalid(format!(
                "--file {dest}: another --file already writes {d:?}"
            )));
        }
        dests.push(d);
    }
    Ok(dests)
}

/// A server type's software (`paper` in `paper@1.21.4#5`), lowercase.
fn software_of(server_type: &str) -> String {
    server_type
        .split(['@', '#', '+'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// How the paths of the command line's files start in a recipe.
const CLI: &str = "box-cli/";

/// `server_type` without its build or loader: `paper@1.21.4`.
fn version_of(server_type: &str) -> &str {
    server_type.split(['#', '+']).next().unwrap_or_default()
}

/// Replaces the base recipe's server with `spec`'s: only within its kind (Paper, Purpur and Folia
/// replace each other; Fabric and Velocity only themselves), dropping what belonged to the old one.
fn replace_server(t: &mut Table, spec: &Spec) -> Result<()> {
    let server = table(t, "server")?;
    if let Some(old) = server.get("type").and_then(Value::as_str) {
        let old = software_of(old);
        let special = |s: &str| matches!(s, "fabric" | "velocity");
        if old != spec.software && (special(&old) || special(&spec.software)) {
            return Err(Error::invalid(format!(
                "{} can't replace the recipe's {old} server; its plugins, mods and settings are for {old}",
                spec.server_type()
            ))
            .with_hint(format!(
                "Leave the server to the recipe (no spec), or name a {} one",
                if special(&old) {
                    old.as_str()
                } else {
                    "paper, purpur or folia"
                }
            )));
        }
    }
    for k in ["jar", "url", "sha256", "seed_files"] {
        server.remove(k);
    }
    if spec.software != "fabric" {
        server.remove("installer");
    }
    server.insert("type".into(), Value::String(spec.server_type()));
    Ok(())
}

/// `s` as snapshot-name characters: lowercase `[a-z0-9._-]`, nothing else.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches(['-', '.', '_']).to_owned()
}

/// Reads the base recipe: a `propel.toml`, or a directory holding one.
fn load(path: &Path) -> Result<(Table, PathBuf, PathBuf)> {
    let file = if path.is_dir() {
        path.join(RECIPE)
    } else {
        path.to_path_buf()
    };
    let text = std::fs::read_to_string(&file)
        .map_err(|e| Error::invalid(format!("--recipe {}: {e}", file.display())))?;
    let mut t: Table = text
        .parse()
        .map_err(|e: toml::de::Error| recipe_invalid(format!("{}: {}", file.display(), e.message())))?;
    forget_dev(&mut t, &text).map_err(|e| recipe_invalid(format!("{}: {e}", file.display())))?;
    let dir = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok((t, dir, file))
}

/// Moves `[server] plugins`/`mods` shorthand to the top level, as the engine does.
fn hoist(t: &mut Table, key: &str) -> Result<()> {
    let Some(server) = t.get_mut("server").and_then(Value::as_table_mut) else {
        return Ok(());
    };
    let Some(list) = server.remove(key) else {
        return Ok(());
    };
    if t.contains_key(key) {
        return Err(recipe_invalid(format!(
            "{key}: given both under [server] and at the top level; use one"
        )));
    }
    t.insert(key.to_owned(), list);
    Ok(())
}

/// Drops the table `dev` from the recipe `t`, which `text` is (see the module docs). Anything else of that name
/// is a slip, said with its line.
fn forget_dev(t: &mut Table, text: &str) -> std::result::Result<(), String> {
    #[derive(serde::Deserialize)]
    struct Where {
        dev: toml::Spanned<Value>,
    }
    if t.remove("dev").is_none_or(|v| v.is_table()) {
        return Ok(());
    }
    let at = toml::from_str::<Where>(text).map_or(0, |w| w.dev.span().start);
    let line = text.bytes().take(at).filter(|b| *b == b'\n').count() + 1;
    Err(format!("line {line}: dev must be a table, [dev]"))
}

/// Drops `if_missing` from the recipe's `[[files]]` (see the module docs). Anything but a bool
/// stays, for the engine to refuse.
fn forget_if_missing(t: &mut Table) {
    let files = t.get_mut("files").and_then(Value::as_array_mut);
    for f in files.into_iter().flatten().filter_map(Value::as_table_mut) {
        if f.get("if_missing").is_some_and(Value::is_bool) {
            f.remove("if_missing");
        }
    }
}

/// Whether `software` takes Paper's plugins.
pub fn is_paper(software: &str) -> bool {
    matches!(software, "paper" | "purpur" | "folia")
}

/// The software of the server that `l` names, by its spec or else its recipe.
pub fn software(l: &Layers) -> Result<String> {
    if let Some(s) = &l.spec {
        return Ok(s.software.clone());
    }
    let t = l.recipe.as_deref().map(load).transpose()?;
    let kind = t
        .as_ref()
        .and_then(|(t, ..)| t.get("server")?.get("type")?.as_str());
    kind.map(software_of)
        .ok_or_else(|| recipe_invalid("server.type: missing"))
}

/// What the plugin in `jar` is called on a server that is `software`: there by its name, on Fabric by its
/// id. One jar may be both.
pub fn called(jar: &Path, software: &str) -> Option<String> {
    if software == "fabric" {
        plugins::mod_id(jar)
    } else {
        plugins::name(jar)
    }
}

/// Takes the plugins ([`called`]) `own` out of the recipe's list, as dev does with the project's: there
/// is a jar of each already. What is gone, and the jars to skip in a directory that has others too.
fn leave_out(
    t: &mut Table,
    dir: &Path,
    software: &str,
    own: &[String],
    published: &[(serde_json::Value, String)],
) -> (Vec<(String, String)>, BTreeSet<PathBuf>) {
    let (mut gone, mut skip) = (Vec::new(), BTreeSet::new());
    let key = if software == "fabric" { "mods" } else { "plugins" };
    let Some(list) = t.get_mut(key).and_then(Value::as_array_mut) else {
        return (gone, skip);
    };
    list.retain(|p| {
        // A path that isn't there is `base_inputs`' to refuse.
        let Some(rel) = plugin_path(p) else {
            let entry = published_plugin(p);
            let own = published.iter().find(|(p, _)| Some(p) == entry.as_ref());
            gone.extend(own.map(|(p, name)| {
                let entry = p["url"].as_str().or(p.as_str()).unwrap_or_default();
                (entry.to_owned(), name.clone())
            }));
            return own.is_none();
        };
        let Ok(full) = confine(dir, rel, "") else {
            return true;
        };
        let Ok(all) = jars(&full, "", None) else {
            return true;
        };
        let (of, mut mine) = (all.len(), 0);
        for (jar, name) in all {
            let Some(own) = called(&jar, software).filter(|n| own.contains(n)) else {
                continue;
            };
            let entry = if full.is_dir() {
                format!("{}/{name}", rel.trim_end_matches('/'))
            } else {
                rel.to_owned()
            };
            gone.push((entry, own));
            skip.insert(jar);
            mine += 1;
        }
        mine < of
    });
    (gone, skip)
}

/// The path of a `path` plugin entry (a shorthand string or a `source = "path"` table).
fn plugin_path(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => (!is_remote(s)).then_some(s.as_str()),
        Value::Table(t) if t.get("source").and_then(Value::as_str) == Some("path") => t.get("path")?.as_str(),
        _ => None,
    }
}

/// A plugin entry that names where it is published, as `POST /v1/plugins/resolve` takes it.
fn published_plugin(v: &Value) -> Option<serde_json::Value> {
    let Value::Table(t) = v else {
        return v.as_str().filter(|s| is_remote(s)).map(Into::into);
    };
    let of = |k: &str| t.get(k).and_then(Value::as_str);
    match of("source")? {
        "modrinth" => Some(format!("modrinth:{}@{}", of("project")?, of("version")?).into()),
        "url" => Some(serde_json::json!({"url": of("url")?, "sha256": of("sha256")?})),
        _ => None,
    }
}

/// Builds the recipe for `l`. Scratch (a packed world) goes to `scratch`. Nothing is uploaded
/// here: every mistake this can see fails before the caller uploads anything.
pub fn build(l: &Layers, scratch: &Path) -> Result<Built> {
    let files = each_file(&l.files)?;
    check_flags(l)?;
    let cli_dests = check_files(&files)?;
    let mut inputs = Vec::new();
    let mut replaced = Vec::new();
    let mut left_out = Vec::new();
    let mut published = Vec::new();
    // The version that a saved server's files are from.
    let mut saved = None;
    let (mut t, base_name, lock, origin, base_dir) = match &l.recipe {
        Some(p) => {
            let (mut t, dir, file) = load(p)?;
            if l.saved {
                let kind = t.get("server").and_then(|s| s.get("type")?.as_str());
                saved = kind.map(|k| version_of(k).to_owned());
            }
            hoist(&mut t, "plugins")?;
            hoist(&mut t, "mods")?;
            // A spec replaces the recipe's server first: a `jar` it drops is never read.
            if let Some(spec) = &l.spec {
                replace_server(&mut t, spec)?;
            }
            // What a flag replaces is never read either.
            if let Some(files) = t.get_mut("files").and_then(Value::as_array_mut) {
                files.retain(|f| {
                    let dest = f.get("dest").and_then(Value::as_str).and_then(normalize_dest);
                    let kept = dest.as_ref().is_none_or(|d| !cli_dests.contains(d));
                    if !kept {
                        replaced.extend(dest);
                    }
                    kept
                });
            }
            let mut skip = BTreeSet::new();
            if !l.own.is_empty() {
                let kind = t.get("server").and_then(|s| s.get("type")?.as_str());
                let kind = kind.map(software_of).unwrap_or_default();
                (left_out, skip) = leave_out(&mut t, &dir, &kind, &l.own, &l.own_published);
                let plugins = t.get("plugins").and_then(Value::as_array);
                published.extend(plugins.into_iter().flatten().filter_map(published_plugin));
            }
            base_inputs(&t, &dir, &skip, &mut inputs)?;
            forget_if_missing(&mut t);
            let name = t.get("name").and_then(Value::as_str).map(str::to_owned);
            let lock = std::fs::read_to_string(dir.join("propel.lock")).ok();
            (t, name, lock, Some(file.display().to_string()), Some(dir))
        }
        None => {
            let spec = l.spec.as_ref().ok_or_else(|| {
                Error::invalid("Name a server (paper@1.21.4) or a recipe (--recipe propel.toml)")
            })?;
            let mut t = Table::new();
            let mut server = Table::new();
            server.insert("type".into(), Value::String(spec.server_type()));
            t.insert("server".into(), Value::Table(server));
            (t, None, None, None, None)
        }
    };
    let server_type = t
        .get("server")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
        .ok_or_else(|| recipe_invalid("server.type: missing"))?
        .to_owned();
    if let Some((_, b)) = server_type.split_once('#')
        && !is_build(b)
    {
        return Err(recipe_invalid(format!(
            "server.type: {server_type:?}: the build after '#' must be a number ≥ 1"
        )));
    }
    let software = software_of(&server_type);
    let proxy = software == "velocity";

    // The EULA is never implied: --eula, or the recipe's own `eula = true`.
    if !proxy {
        let server = table(&mut t, "server")?;
        if l.eula {
            server.insert("eula".into(), Value::Boolean(true));
        }
        if server.get("eula").and_then(Value::as_bool) != Some(true) {
            return Err(recipe_invalid("The Minecraft EULA isn't accepted").with_hint(EULA));
        }
    }

    // Command-line plugins (mods for Fabric).
    let key = if software == "fabric" { "mods" } else { "plugins" };
    for (k, p) in l.plugins.iter().enumerate() {
        let list_len = t.get(key).and_then(Value::as_array).map_or(0, Vec::len);
        let idx = u32::try_from(list_len).unwrap_or(u32::MAX);
        if is_remote(p) && !Path::new(p).exists() {
            // `modrinth:<project>@<version>` (check_flags refused anything else), as a recipe
            // writes it.
            array(&mut t, key)?.push(Value::String(p.clone()));
            continue;
        }
        let found = jars(Path::new(p), "--plugin", None)?;
        let single = std::fs::metadata(p).is_ok_and(|m| m.is_file());
        let virt = if single {
            format!("{CLI}{key}/{k}/{}", found[0].1)
        } else {
            format!("{CLI}{key}/{k}")
        };
        for (path, name) in &found {
            let slot = if key == "mods" {
                Slot::Mod(idx)
            } else {
                Slot::Plugin(idx)
            };
            inputs.push(inputs::input(slot, path, name)?);
        }
        let mut e = Table::new();
        e.insert("source".into(), Value::String("path".into()));
        e.insert("path".into(), Value::String(virt));
        array(&mut t, key)?.push(Value::Table(e));
    }

    for (k, ((dest, src), d)) in files.iter().zip(&cli_dests).enumerate() {
        let meta = std::fs::metadata(src)
            .map_err(|e| Error::invalid(format!("--file {dest}={}: {e}", src.display())))?;
        if !meta.is_file() {
            return Err(Error::invalid(format!(
                "--file {dest}={}: not a file",
                src.display()
            )));
        }
        let base = src
            .file_name()
            .and_then(|n| n.to_str())
            .map(slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "file".into());
        let idx =
            u32::try_from(t.get("files").and_then(Value::as_array).map_or(0, Vec::len)).unwrap_or(u32::MAX);
        let mut e = Table::new();
        e.insert("src".into(), Value::String(format!("{CLI}files/{k}/{base}")));
        e.insert("dest".into(), Value::String(d.clone()));
        array(&mut t, "files")?.push(Value::Table(e));
        inputs.push(inputs::input(Slot::File(idx), src, d)?);
    }

    if !l.props.is_empty() {
        if proxy {
            return Err(
                Error::invalid("--prop sets server.properties, which Velocity doesn't have")
                    .with_hint("Configure Velocity with [server.velocity] in a recipe (--recipe)"),
            );
        }
        let props = table(table(&mut t, "server")?, "properties")?;
        for (k, v) in &l.props {
            props.insert(k.clone(), prop_value(v));
        }
    }

    let mut packed = None;
    let base_world = match (&l.world, &base_dir) {
        (None, Some(dir)) => match t.get("world").and_then(|w| w.get("path")).and_then(Value::as_str) {
            Some(rel) => {
                let root = confine(dir, rel, "world.path")?;
                if !root.is_dir() {
                    return Err(recipe_invalid(format!("world.path: {rel:?} is not a directory")));
                }
                Some(root)
            }
            None => None,
        },
        _ => None,
    };
    if let Some(w) = l.world.as_ref().or(base_world.as_ref()) {
        if proxy {
            return Err(Error::invalid("--world: Velocity is a proxy and has no world"));
        }
        // `--world` must be a world; a recipe's own `world.path` is taken as the engine takes it.
        let p = world::prepare(w, scratch, base_world.is_none())?;
        inputs.push(Input {
            slot: Slot::World,
            path: p.tar.clone(),
            name: "world".into(),
            sha256: p.sha256.clone(),
            bytes: p.bytes,
        });
        if base_world.is_none() {
            let mut e = Table::new();
            e.insert("path".into(), Value::String(format!("{CLI}world")));
            t.insert("world".into(), Value::Table(e));
        }
        packed = Some(p);
    }

    if let Some(m) = l.mem_mib {
        table(&mut t, "vm")?.insert("memory_mib".into(), Value::Integer(i64::from(m)));
    }

    let mut kept = t.clone();
    kept.retain(|k, _| !["name", "plugins", "mods", "files", "world"].contains(&k));
    if let Some(jar) = inputs.iter().find(|i| i.slot == Slot::ServerJar) {
        let server = table(&mut kept, "server")?;
        server.insert("jar".into(), jar.path.display().to_string().into());
        server.insert("sha256".into(), jar.sha256.clone().into());
    }
    let kept = write(&kept)?;

    let mut baked_for = None;
    let mut auto_no_bake = false;
    let mut auto_no_join = false;
    // The same recipe without its warmup login, where that is Propel Box's to decide.
    let mut joinless = None;
    {
        let has_bake = t.get("snapshot").and_then(|s| s.get("bake")).is_some();
        let has_join = t.get("snapshot").and_then(|s| s.get("warmup_join")).is_some();
        if let Some(b) = l.bake {
            table(&mut t, "snapshot")?.insert("bake".into(), Value::Boolean(b));
        } else if !has_bake {
            match single_boot(&t, &server_type, saved.as_deref(), &inputs) {
                Ok(true) => {
                    table(&mut t, "snapshot")?.insert("bake".into(), Value::Boolean(false));
                    auto_no_bake = true;
                }
                Ok(false) => {}
                Err(why) => baked_for = Some(why),
            }
        }
        if !has_join && !proxy && !plain(&t, &inputs) {
            let mut alone = t.clone();
            table(&mut alone, "snapshot")?.insert("warmup_join".into(), Value::Boolean(false));
            if l.players {
                joinless = Some(alone);
            } else {
                auto_no_join = true;
                t = alone;
            }
        }
    }

    let toml = write(&t)?;
    let label = label(&server_type, &t);
    let what = base_name.unwrap_or_else(|| server_type.replace(['@', '#', '+'], "-"));
    let cached_name = |toml: &str| {
        let mut h = Sha256::new();
        h.update(toml.as_bytes());
        for i in &inputs {
            h.update(format!("\n{:?} {} {}", i.slot, i.name, i.sha256).as_bytes());
        }
        snapshot_name(PREFIX, &what, &hex::encode(h.finalize())[..8])
    };
    let (name, without_join) = if l.no_cache {
        (snapshot_name(TMP_PREFIX, &what, &tree::unique()), None)
    } else {
        let without = joinless.as_ref().map(write).transpose()?;
        (cached_name(&toml), without.as_deref().map(cached_name))
    };
    Ok(Built {
        toml,
        kept,
        inputs,
        name,
        lock,
        origin,
        label,
        software,
        baked_for,
        auto_no_bake,
        auto_no_join,
        without_join,
        replaced,
        left_out,
        published,
        _world: packed,
    })
}

/// The same recipe (`propel.toml` text), whose every plugin starts with the server. It says how to build, not
/// what, so [`Built::name`] stays. The runtime takes the snapshot of that name then, unless plugins were loaded
/// late into it, and what it builds now is any later run's too.
pub fn as_a_whole(toml: &str) -> Result<String> {
    let mut t = parse(toml)?;
    table(&mut t, "snapshot")?.insert("layers".into(), Value::Boolean(false));
    write(&t)
}

fn parse(toml: &str) -> Result<Table> {
    toml.parse()
        .map_err(|e| Error::internal(format!("read the recipe: {e}")))
}

fn write(t: &Table) -> Result<String> {
    toml::to_string(t).map_err(|e| Error::internal(format!("write the recipe: {e}")))
}

/// `<prefix><what>-<tag>`, at most 63 characters.
fn snapshot_name(prefix: &str, what: &str, tag: &str) -> String {
    let mut what = slug(what);
    let room = 63 - prefix.len() - 1 - tag.len();
    what.truncate(room);
    let what = what.trim_end_matches(['-', '.', '_']);
    if what.is_empty() {
        format!("{prefix}{tag}")
    } else {
        format!("{prefix}{what}-{tag}")
    }
}

/// What a recipe runs, for people: `purpur@26.2#2618`, `paper (custom jar)`.
fn label(server_type: &str, t: &Table) -> String {
    let server = t.get("server");
    if server.is_some_and(|s| s.get("jar").or(s.get("url")).is_some()) {
        format!("{server_type} (custom jar)")
    } else {
        server_type.to_owned()
    }
}

/// Whether the recipe is a stock server, whatever its settings.
fn plain(t: &Table, inputs: &[Input]) -> bool {
    inputs.is_empty()
        && !["plugins", "mods", "files", "world"]
            .iter()
            .any(|k| t.contains_key(*k))
        && !t
            .get("server")
            .and_then(Value::as_table)
            .is_some_and(|s| s.contains_key("jar") || s.contains_key("url"))
}

/// Whether the recipe can skip the bake: a Paper-family server whose plugins are all local jars
/// that download nothing at start. `saved`: the version that a saved server's files are from.
/// `Err`: why not, worth saying.
fn single_boot(
    t: &Table,
    server_type: &str,
    saved: Option<&str>,
    inputs: &[Input],
) -> std::result::Result<bool, String> {
    if !is_paper(&software_of(server_type)) {
        return Ok(false);
    }
    let list = t
        .get("plugins")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files = t.get("files").and_then(Value::as_array);
    let files = files.into_iter().flatten().filter_map(|f| {
        let dest = normalize_dest(f.get("dest")?.as_str()?)?;
        Some((dest, f.get("src").and_then(Value::as_str).unwrap_or_default()))
    });
    let (mut jar, mut other) = (None, None);
    for (dest, src) in files {
        let (folder, rest) = dest.split_once('/').unwrap_or((&dest, ""));
        // A server that starts puts the jars in `update` in place of the plugins': other ones.
        let known = saved.is_some() && !src.starts_with(CLI) && !rest.starts_with("update/");
        // A jar that a file puts in plugins/ is a plugin to the engine (it bakes for one).
        if folder == "plugins" && rest.ends_with(".jar") && !rest.contains('/') {
            jar.get_or_insert(dest);
        } else if matches!(folder, "plugins" | "mods") && !known {
            other.get_or_insert(dest);
        }
    }
    if list.is_empty() && jar.is_none() {
        return Ok(false); // nothing to decide: the engine builds single-boot already
    }
    if let Some(d) = jar.or(other) {
        return Err(format!("{d} may make a plugin download something"));
    }
    if let Some(v) = saved.filter(|v| *v != version_of(server_type)) {
        return Err(format!(
            "the server that was saved is {v}, and for another version a plugin may download something"
        ));
    }
    if list.iter().any(|p| plugin_path(p).is_none()) {
        return Err("a plugin from Modrinth or a URL may download something".to_owned());
    }
    for i in inputs.iter().filter(|i| matches!(i.slot, Slot::Plugin(_))) {
        match plugins::inspect(&i.path) {
            Verdict::Plain => {}
            Verdict::Downloads(key) => {
                return Err(format!(
                    "{} declares {key}:, so it may download something",
                    i.name
                ));
            }
            Verdict::Unknown(why) => return Err(format!("{}: {why}", i.name)),
        }
    }
    Ok(true)
}

/// The base recipe's local inputs, confined to its directory, without the plugin jars in `skip`.
fn base_inputs(t: &Table, dir: &Path, skip: &BTreeSet<PathBuf>, out: &mut Vec<Input>) -> Result<()> {
    let base = dir
        .canonicalize()
        .map_err(|e| recipe_invalid(format!("the recipe's directory {}: {e}", dir.display())))?;
    for key in ["plugins", "mods"] {
        let Some(list) = t.get(key).and_then(Value::as_array) else {
            continue;
        };
        for (i, p) in list.iter().enumerate() {
            let Some(rel) = plugin_path(p) else { continue };
            let what = format!("{key}[{i}]");
            let full = confine(dir, rel, &what)?;
            let idx = u32::try_from(i).unwrap_or(u32::MAX);
            // A single jar keeps the name as written (a symlink's, not its target's): it is the
            // jar's name in plugins/, as the engine names it. The canonical path is read.
            let written = Path::new(rel)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned);
            let single = full.is_file();
            for (path, name) in jars(&full, &what, Some(&base))? {
                if skip.contains(&path) {
                    continue;
                }
                let name = match &written {
                    Some(w) if single && is_jar_name(w) => w.clone(),
                    _ if single => {
                        return Err(recipe_invalid(format!(
                            "{what}: {rel:?} is not named as a .jar file"
                        )));
                    }
                    _ => name,
                };
                let slot = if key == "mods" {
                    Slot::Mod(idx)
                } else {
                    Slot::Plugin(idx)
                };
                out.push(inputs::input(slot, &path, &name)?);
            }
        }
    }
    let file = |rel: &str, what: &str| -> Result<PathBuf> {
        let full = confine(dir, rel, what)?;
        if !full.is_file() {
            return Err(recipe_invalid(format!("{what}: {rel:?} is not a file")));
        }
        Ok(full)
    };
    if let Some(files) = t.get("files").and_then(Value::as_array) {
        for (i, f) in files.iter().enumerate() {
            let what = format!("files[{i}].src");
            let Some(src) = f.get("src").and_then(Value::as_str) else {
                continue;
            };
            let full = file(src, &what)?;
            out.push(inputs::input(
                Slot::File(u32::try_from(i).unwrap_or(u32::MAX)),
                &full,
                src,
            )?);
        }
    }
    let server = t.get("server");
    if let Some(j) = server.and_then(|s| s.get("jar")).and_then(Value::as_str) {
        out.push(inputs::input(
            Slot::ServerJar,
            &file(j, "server.jar")?,
            "server.jar",
        )?);
    }
    if let Some(f) = server
        .and_then(|s| s.get("velocity"))
        .and_then(|v| v.get("forwarding_secret_file"))
        .and_then(Value::as_str)
    {
        let what = "server.velocity.forwarding_secret_file";
        out.push(inputs::input(Slot::ForwardingSecret, &file(f, what)?, what)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::tests::jar;

    fn layers(spec: &str) -> Layers {
        Layers {
            spec: Some(Spec::parse(spec).unwrap()),
            eula: true,
            ..Layers::default()
        }
    }

    fn parse(b: &Built) -> Table {
        b.toml.parse().unwrap()
    }

    #[test]
    fn parses_specs() {
        let s = Spec::parse("purpur@26.2#2618").unwrap();
        assert_eq!(s.software, "purpur");
        assert_eq!(s.server_type(), "purpur@26.2#2618");
        assert_eq!(
            Spec::parse(" Paper@1.21.4 ").unwrap().server_type(),
            "paper@1.21.4"
        );
        assert_eq!(
            Spec::parse("fabric@1.21.4+0.16.9").unwrap().version,
            "1.21.4+0.16.9"
        );
        assert_eq!(
            Spec::parse("velocity@3.4.0#12").unwrap().server_type(),
            "velocity@3.4.0#12"
        );
        for (bad, why) in [
            ("paper", "no version"),
            ("paper@", "no version"),
            ("paper@#5", "no version"),
            ("spigot@1.21", "isn't a server"),
            ("paper@1 2", "character"),
            ("@1.21", "isn't a server"),
            ("paper@1.21#0", "number ≥ 1"),
            ("paper@1.21#", "number ≥ 1"),
            ("paper@1.21#x", "number ≥ 1"),
            ("paper@1.21#+5", "number ≥ 1"),
            ("paper@1.21#99999999999", "number ≥ 1"),
            ("paper@1.21+0.16.9", "Fabric loader"),
            ("fabric@1.21+", "loader after '+'"),
            ("fabric@1.21+0 1", "not a Fabric loader"),
            ("fabric@1.21#5", "no build numbers"),
        ] {
            let e = Spec::parse(bad).unwrap_err();
            assert_eq!(e.exit_code(), 14, "{bad}");
            assert!(e.message.contains(why), "{bad}: {}", e.message);
            assert!(e.hint.unwrap().contains("+<loader>"));
        }
    }

    #[test]
    fn a_build_in_a_recipe_is_a_number_too() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("propel.toml");
        for (kind, ok) in [
            ("paper@1.21.4#232", true),
            ("paper@1.21.4#0", false),
            ("paper@1.21.4#", false),
        ] {
            std::fs::write(&file, format!("[server]\ntype = \"{kind}\"\neula = true\n")).unwrap();
            let l = Layers {
                recipe: Some(file.clone()),
                ..Layers::default()
            };
            let built = build(&l, d.path());
            assert_eq!(built.is_ok(), ok, "{kind}");
            if let Err(e) = built {
                assert!(e.message.contains("number ≥ 1"), "{}", e.message);
            }
        }
    }

    #[test]
    fn prop_values_are_typed_as_written() {
        assert_eq!(prop_value("true"), Value::Boolean(true));
        assert_eq!(prop_value("false"), Value::Boolean(false));
        assert_eq!(prop_value("20"), Value::Integer(20));
        assert_eq!(prop_value("-3"), Value::Integer(-3));
        assert_eq!(
            prop_value("9007199254740991"),
            Value::Integer(9_007_199_254_740_991)
        );
        assert_eq!(
            prop_value("-9007199254740991"),
            Value::Integer(-9_007_199_254_740_991)
        );
        for s in [
            "True",
            "007",
            "+5",
            "-0",
            "9007199254740992",
            "-4172144997902289642",
            "1e3",
            "",
        ] {
            assert_eq!(prop_value(s), Value::String(s.into()), "{s}");
        }
    }

    #[test]
    fn flags_are_checked_before_any_upload() {
        let d = tempfile::tempdir().unwrap();
        let ops = d.path().join("ops.json");
        std::fs::write(&ops, "[]").unwrap();
        let err = |l: &Layers| build(l, d.path()).unwrap_err();

        // --prop: no control characters.
        for (k, v) in [
            ("motd", "a\nb"),
            ("mo\rtd", "x"),
            ("motd", "a\tb"),
            ("motd", "\u{7f}"),
        ] {
            let mut l = layers("paper@1.21.4");
            l.props = vec![(k.into(), v.into())];
            let e = err(&l);
            assert_eq!(e.code, "invalid_argument");
            assert!(
                e.message.contains("--prop") && e.message.contains("control"),
                "{}",
                e.message
            );
            assert!(!e.message.contains('\n'), "escaped");
        }

        // --mem: the engine's rule.
        for m in [0, 510, 511, 513, 262_146, 300_000] {
            let mut l = layers("paper@1.21.4");
            l.mem_mib = Some(m);
            let e = err(&l);
            assert!(e.message.contains("--mem") && e.message.contains("even"), "{m}");
        }
        for m in [512, 4096, 262_144] {
            let mut l = layers("paper@1.21.4");
            l.mem_mib = Some(m);
            assert!(build(&l, d.path()).is_ok(), "{m}");
        }

        // --file DEST: inside the server directory, not Propel's, once.
        for (dest, why) in [
            ("", "relative path"),
            (".", "relative path"),
            ("./", "relative path"),
            ("/etc/x", "relative path"),
            ("../x", "relative path"),
            ("a/../../x", "relative path"),
            ("config\\paper.yml", "relative path"),
            ("eula.txt", "Propel writes"),
            ("./server.properties", "Propel writes"),
            (".propel/launch.json", "Propel writes"),
            ("paper.jar", "Propel writes"),
            ("velocity.toml", "Propel writes"),
            ("forwarding.secret", "Propel writes"),
        ] {
            let mut l = layers("paper@1.21.4");
            l.files = vec![(dest.into(), ops.clone())];
            let e = err(&l);
            assert_eq!(e.code, "invalid_argument", "{dest}");
            assert!(e.message.starts_with("--file"), "{dest}: {}", e.message);
            assert!(e.message.contains(why), "{dest}: {}", e.message);
        }
        let mut l = layers("paper@1.21.4");
        l.files = vec![("server.properties".into(), ops.clone())];
        assert!(err(&l).hint.unwrap().contains("--prop"));
        l.files = vec![
            ("ops.json".into(), ops.clone()),
            ("./ops.json".into(), ops.clone()),
        ];
        assert!(err(&l).message.contains("another --file"));
        // Normalized as the engine does; a name only starting like Propel's is fine.
        l.files = vec![
            ("./config//paper.yml/".into(), ops.clone()),
            ("eula.txt.bak".into(), ops.clone()),
            (".propelled".into(), ops.clone()),
        ];
        let b = build(&l, d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["files"][0]["dest"].as_str(), Some("config/paper.yml"));
        assert_eq!(b.inputs[0].name, "config/paper.yml");

        // --plugin: a host path, or modrinth:<project>@<version>.
        let mut l = layers("paper@1.21.4");
        for (p, why) in [
            ("https://example.com/x.jar", "sha256"),
            ("http://example.com/x.jar", "sha256"),
            ("hangar:luckperms", "isn't a plugin source"),
            ("modrinth:luckperms", "modrinth:<project>@<exact version>"),
            ("modrinth:@5", "modrinth:<project>@<exact version>"),
            ("modrinth:luckperms@ ", "modrinth:<project>@<exact version>"),
        ] {
            l.plugins = vec![p.into()];
            let e = err(&l);
            assert!(e.message.contains(why), "{p}: {}", e.message);
            assert!(e.hint.is_some());
        }
    }

    #[test]
    fn remote_plugins_read_as_the_engine_reads_them() {
        for s in ["modrinth:a@1", "https://x/y.jar", "hangar:x", "a.b-c+d:x"] {
            assert!(is_remote(s), "{s}");
        }
        for s in ["C:x.jar", "plugins", "x.jar", "1x:y", ":x", "a_b:x", "./a:b"] {
            assert!(!is_remote(s), "{s}");
        }
        // A host path that only looks like a source is a path (relative: the working directory,
        // the crate's under cargo test).
        // (Unix only: on Windows the name is a file's alternate data stream.)
        let rel = format!("box-test-{}:plugin.jar", tree::unique());
        if cfg!(unix) && std::fs::write(&rel, b"x").is_ok() {
            struct Rm<'a>(&'a str);
            impl Drop for Rm<'_> {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(self.0);
                }
            }
            let _rm = Rm(&rel);
            jar(Path::new(&rel), &[("plugin.yml", "name: O\n")]);
            assert!(is_remote(&rel));
            let d = tempfile::tempdir().unwrap();
            let mut l = layers("paper@1.21.4");
            l.plugins = vec![rel.clone()];
            let b = build(&l, d.path()).unwrap();
            assert_eq!(b.inputs[0].name, rel);
            assert_eq!(
                parse(&b)["plugins"][0]["path"].as_str(),
                Some(format!("box-cli/plugins/0/{rel}").as_str())
            );
        }
    }

    #[test]
    fn box_names() {
        assert!(is_box_name("box-paper-1.21.4-abcd1234"));
        assert!(is_box_name("box-tmp-paper-abcd1234"));
        assert!(!is_box_name("dev-paper"));
        assert!(!is_box_name("boxy"));
        assert!(is_tmp_name("box-tmp-paper-abcd1234"));
        assert!(!is_tmp_name("box-paper-abcd1234"));
    }

    #[test]
    fn a_spec_alone_is_a_recipe() {
        let d = tempfile::tempdir().unwrap();
        let b = build(&layers("paper@1.21.4"), d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["server"]["type"].as_str(), Some("paper@1.21.4"));
        assert_eq!(t["server"]["eula"].as_bool(), Some(true));
        assert!(t.get("snapshot").is_none() && !b.auto_no_join);
        assert_eq!(b.label, "paper@1.21.4");
        assert!(b.name.starts_with("box-paper-1.21.4-"), "{}", b.name);
        assert_eq!(b.name.len(), "box-paper-1.21.4-".len() + 8);
        assert!(b.inputs.is_empty() && b.lock.is_none() && b.origin.is_none());
        // Same recipe, same name; another, another.
        assert_eq!(build(&layers("paper@1.21.4"), d.path()).unwrap().name, b.name);
        let mut l = layers("paper@1.21.4");
        l.players = true;
        let joined = build(&l, d.path()).unwrap();
        assert_eq!(
            joined.name, b.name,
            "'run --exec' and 'start' share a plain server"
        );
        // One with something of its own is built for what runs on it.
        std::fs::write(d.path().join("f"), "x").unwrap();
        l.files = vec![("f".into(), d.path().join("f"))];
        let joined = build(&l, d.path()).unwrap();
        l.players = false;
        let alone = build(&l, d.path()).unwrap();
        assert_ne!(joined.name, alone.name);
        assert!(parse(&joined).get("snapshot").is_none() && !joined.auto_no_join);
        assert_eq!(parse(&alone)["snapshot"]["warmup_join"].as_bool(), Some(false));
        assert!(alone.auto_no_join);
        // The one that players join knows the other's name; nothing else has another.
        assert_eq!(joined.without_join.as_ref(), Some(&alone.name));
        assert!(alone.without_join.is_none() && b.without_join.is_none());
        l.files.clear();
        l.no_cache = true;
        assert!(
            build(&l, d.path())
                .unwrap()
                .name
                .starts_with("box-tmp-paper-1.21.4-")
        );
    }

    #[test]
    fn the_eula_is_never_implied() {
        let d = tempfile::tempdir().unwrap();
        let mut l = layers("paper@1.21.4");
        l.eula = false;
        let e = build(&l, d.path()).unwrap_err();
        assert_eq!(e.exit_code(), 14);
        assert!(e.hint.unwrap().contains("--eula"));
        // Velocity has none, and refuses one.
        let mut v = layers("velocity@3.4.0");
        v.eula = true;
        let t = parse(&build(&v, d.path()).unwrap());
        assert!(t["server"].get("eula").is_none());
        assert!(t.get("snapshot").is_none(), "no warmup_join for a proxy");
        v.props = vec![("motd".into(), "x".into())];
        assert!(build(&v, d.path()).unwrap_err().message.contains("Velocity"));
        v.props.clear();
        v.world = Some(d.path().to_path_buf());
        assert!(build(&v, d.path()).unwrap_err().message.contains("no world"));
        assert!(
            build(&Layers::default(), d.path())
                .unwrap_err()
                .message
                .contains("Name a server")
        );
    }

    #[test]
    fn layers_cli_inputs_with_virtual_paths() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("A.jar");
        jar(&a, &[("plugin.yml", "name: A\n")]);
        let dir = d.path().join("more");
        std::fs::create_dir(&dir).unwrap();
        jar(&dir.join("C.jar"), &[("plugin.yml", "name: C\n")]);
        jar(&dir.join("B.JAR"), &[("plugin.yml", "name: B\n")]);
        jar(&dir.join(".hidden.jar"), &[]);
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let ops = d.path().join("ops list.json");
        std::fs::write(&ops, "[]").unwrap();
        let mut l = layers("purpur@26.2#2618");
        l.plugins = vec![a.display().to_string(), dir.display().to_string()];
        l.files = vec![("ops.json".into(), ops.clone())];
        l.props = vec![
            ("online-mode".into(), "false".into()),
            ("max-players".into(), "5".into()),
            ("motd".into(), "hi".into()),
        ];
        l.mem_mib = Some(3072);
        let b = build(&l, d.path()).unwrap();
        let t = parse(&b);
        let plugins = t["plugins"].as_array().unwrap();
        assert_eq!(plugins[0]["path"].as_str(), Some("box-cli/plugins/0/A.jar"));
        assert_eq!(plugins[1]["path"].as_str(), Some("box-cli/plugins/1"));
        assert_eq!(
            t["files"][0]["src"].as_str(),
            Some("box-cli/files/0/ops-list.json")
        );
        assert_eq!(t["files"][0]["dest"].as_str(), Some("ops.json"));
        assert_eq!(t["server"]["properties"]["online-mode"].as_bool(), Some(false));
        assert_eq!(t["server"]["properties"]["max-players"].as_integer(), Some(5));
        assert_eq!(t["server"]["properties"]["motd"].as_str(), Some("hi"));
        assert_eq!(t["vm"]["memory_mib"].as_integer(), Some(3072));
        assert_eq!(t["snapshot"]["bake"].as_bool(), Some(false));
        assert!(b.baked_for.is_none() && b.auto_no_bake);
        let names: Vec<_> = b.inputs.iter().map(|i| (i.slot, i.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (Slot::Plugin(0), "A.jar"),
                (Slot::Plugin(1), "B.JAR"),
                (Slot::Plugin(1), "C.jar"),
                (Slot::File(0), "ops.json")
            ]
        );
        assert!(
            !b.toml.contains(&d.path().display().to_string()),
            "no host path in the recipe"
        );
    }

    #[test]
    fn the_bake_stays_when_in_doubt() {
        let d = tempfile::tempdir().unwrap();
        let libs = d.path().join("Libs.jar");
        jar(&libs, &[("plugin.yml", "name: L\nlibraries:\n  - a:b:1\n")]);
        let mut l = layers("paper@1.21.4");
        l.plugins = vec![libs.display().to_string()];
        let b = build(&l, d.path()).unwrap();
        assert!(parse(&b)["snapshot"].get("bake").is_none());
        assert!(!b.auto_no_bake);
        assert!(b.baked_for.unwrap().contains("libraries"));
        let odd = d.path().join("Odd.jar");
        jar(&odd, &[]);
        l.plugins = vec![odd.display().to_string()];
        assert!(
            build(&l, d.path())
                .unwrap()
                .baked_for
                .unwrap()
                .contains("no plugin.yml")
        );
        l.plugins.push("modrinth:luckperms@5.5.71".into());
        let b = build(&l, d.path()).unwrap();
        assert!(b.baked_for.as_deref().unwrap().contains("Modrinth"));
        assert_eq!(
            parse(&b)["plugins"][1].as_str(),
            Some("modrinth:luckperms@5.5.71")
        );
        // Asked: as asked.
        l.bake = Some(true);
        let b = build(&l, d.path()).unwrap();
        assert_eq!(parse(&b)["snapshot"]["bake"].as_bool(), Some(true));
        assert!(b.baked_for.is_none());
        l.bake = Some(false);
        let b = build(&l, d.path()).unwrap();
        assert_eq!(parse(&b)["snapshot"]["bake"].as_bool(), Some(false));
        assert!(b.baked_for.is_none() && !b.auto_no_bake, "asked, not automatic");
        // Not a Paper: no decision, mods for Fabric.
        let ok = d.path().join("Ok.jar");
        jar(&ok, &[("plugin.yml", "name: O\n")]);
        let mut f = layers("fabric@1.21.4");
        f.plugins = vec![ok.display().to_string()];
        let b = build(&f, d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["mods"][0]["path"].as_str(), Some("box-cli/mods/0/Ok.jar"));
        assert!(t["snapshot"].get("bake").is_none());
        assert_eq!(b.inputs[0].slot, Slot::Mod(0));
    }

    #[test]
    fn a_file_into_plugins_keeps_the_bake() {
        let d = tempfile::tempdir().unwrap();
        let ok = d.path().join("Ok.jar");
        jar(&ok, &[("plugin.yml", "name: O\n")]);
        let cfg = d.path().join("config.yml");
        std::fs::write(&cfg, "storage-method: mysql\n").unwrap();
        let mut l = layers("paper@1.21.4");
        l.plugins = vec![ok.display().to_string()];
        l.files = vec![("plugins/Ok/config.yml".into(), cfg.clone())];
        let b = build(&l, d.path()).unwrap();
        assert!(parse(&b)["snapshot"].get("bake").is_none());
        assert!(!b.auto_no_bake);
        assert!(b.baked_for.unwrap().contains("plugins/Ok/config.yml"));
        // A jar a file puts in plugins/ is a plugin, even with no other.
        l.plugins.clear();
        l.files = vec![("plugins/Extra.jar".into(), ok.clone())];
        let b = build(&l, d.path()).unwrap();
        assert!(b.baked_for.unwrap().contains("plugins/Extra.jar"));
        // A config file with no plugin: nothing to decide.
        l.files = vec![("plugins/x/config.yml".into(), cfg.clone())];
        let b = build(&l, d.path()).unwrap();
        assert!(b.baked_for.is_none() && !b.auto_no_bake);
        // mods/ too (a Paper with a stray mods/ file and a plugin).
        l.plugins = vec![ok.display().to_string()];
        l.files = vec![("mods".into(), cfg)];
        assert!(build(&l, d.path()).unwrap().baked_for.unwrap().contains("mods"));
    }

    /// Its plugins had their files before, so nothing about them needs a start of its own.
    #[test]
    fn a_saved_servers_files_need_no_bake() {
        let d = tempfile::tempdir().unwrap();
        let server = d.path().join("server/plugins");
        std::fs::create_dir_all(server.join("Ok/libs")).unwrap();
        std::fs::create_dir_all(server.join("update")).unwrap();
        jar(&server.join("Ok.jar"), &[("plugin.yml", "name: Ok\n")]);
        for f in ["Ok/config.yml", "Ok/libs/driver.jar", "update/Ok.jar"] {
            std::fs::write(server.join(f), "x").unwrap();
        }
        let recipe = d.path().join("propel.toml");
        let write = |files: &[&str]| {
            let files = files
                .iter()
                .map(|f| format!("[[files]]\nsrc = \"server/plugins/{f}\"\ndest = \"plugins/{f}\"\n"));
            let head = "plugins = [\"server/plugins\"]\n[server]\ntype = \"paper@1.21.4#7\"\neula = true\n";
            std::fs::write(&recipe, format!("{head}{}", files.collect::<String>())).unwrap();
        };
        let own = ["Ok/config.yml", "Ok/libs/driver.jar"];
        write(&own);
        let saved = Layers {
            recipe: Some(recipe.clone()),
            saved: true,
            ..Layers::default()
        };
        let why = |l: &Layers| {
            let b = build(l, d.path()).unwrap();
            assert_eq!(b.auto_no_bake, b.baked_for.is_none());
            assert_eq!(b.toml.contains("bake = false"), b.auto_no_bake);
            b.baked_for.unwrap_or_default()
        };
        assert_eq!(why(&saved), "");
        // The same version, whatever its build.
        let mut l = saved.clone();
        l.spec = Some(Spec::parse("paper@1.21.4").unwrap());
        assert_eq!(why(&l), "");
        // For another one, what they downloaded may not do.
        for other in ["paper@1.21.5", "purpur@1.21.4"] {
            l.spec = Some(Spec::parse(other).unwrap());
            assert!(why(&l).contains("that was saved is paper@1.21.4,"), "{other}");
        }
        // The same recipe, but nobody says that a server had these files.
        let mut l = saved.clone();
        l.saved = false;
        assert!(why(&l).contains("plugins/Ok/config.yml"));
        // What the command line brings is new to them.
        let new = d.path().join("new.yml");
        std::fs::write(&new, "storage-method: mysql\n").unwrap();
        let mut l = saved.clone();
        l.files = vec![("plugins/Ok/config.yml".into(), new)];
        assert!(why(&l).contains("plugins/Ok/config.yml"));
        let libs = d.path().join("Libs.jar");
        jar(&libs, &[("plugin.yml", "name: L\nlibraries: [a:b:1]\n")]);
        let mut l = saved.clone();
        l.plugins = vec![libs.display().to_string()];
        assert!(why(&l).contains("Libs.jar declares libraries:"));
        // So is a jar that waits to take a plugin's place.
        write(&[own[0], "update/Ok.jar"]);
        assert!(why(&saved).contains("plugins/update/Ok.jar"));
    }

    #[test]
    fn refuses_bad_cli_inputs() {
        let d = tempfile::tempdir().unwrap();
        let mut l = layers("paper@1.21.4");
        l.plugins = vec![d.path().join("none.jar").display().to_string()];
        assert_eq!(build(&l, d.path()).unwrap_err().code, "invalid_argument");
        let txt = d.path().join("a.txt");
        std::fs::write(&txt, "x").unwrap();
        l.plugins = vec![txt.display().to_string()];
        assert!(build(&l, d.path()).unwrap_err().message.contains("not a .jar"));
        l.plugins = vec![d.path().display().to_string()];
        assert!(build(&l, d.path()).unwrap_err().message.contains("no .jar files"));
        l.plugins.clear();
        #[cfg(unix)]
        {
            l.files = vec![("x".into(), "/dev/null".into())];
            assert!(build(&l, d.path()).unwrap_err().message.contains("not a file"));
        }
        l.files = vec![("x".into(), d.path().join("none"))];
        assert!(build(&l, d.path()).is_err());
    }

    #[test]
    fn a_folder_goes_in_file_by_file() {
        let d = tempfile::tempdir().unwrap();
        let seed = d.path().join("seed");
        for (name, text) in [
            ("b.yml", "b"),
            ("a/z.yml", "z"),
            ("a/c d.yml", "c"),
            ("c.yml", "3"),
        ] {
            let p = seed.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        std::fs::create_dir(seed.join("empty")).unwrap();
        // The Finder's, wherever it looked: not the user's.
        std::fs::write(seed.join(".DS_Store"), "x").unwrap();
        std::fs::write(seed.join("a/._z.yml"), "x").unwrap();
        let ops = d.path().join("ops.json");
        std::fs::write(&ops, "[]").unwrap();
        let mut l = layers("paper@1.21.4");
        l.files = vec![
            ("ops.json".into(), ops.clone()),
            ("plugins/Lines/".into(), seed.clone()),
        ];
        let b = build(&l, d.path()).unwrap();
        let dests = |b: &Built| -> Vec<String> {
            let t = parse(b);
            let files = t["files"].as_array().unwrap();
            files
                .iter()
                .map(|f| f["dest"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            dests(&b),
            [
                "ops.json",
                "plugins/Lines/a/c d.yml",
                "plugins/Lines/a/z.yml",
                "plugins/Lines/b.yml",
                "plugins/Lines/c.yml",
            ]
        );
        assert_eq!(b.inputs[1].slot, Slot::File(1));
        assert_eq!(b.inputs[1].path, seed.join("a/c d.yml"));
        assert!(!b.toml.contains(&d.path().display().to_string()));
        // The same from anywhere, and the same as each file by itself.
        let copy = d.path().join("elsewhere");
        std::fs::rename(&seed, &copy).unwrap();
        l.files[1].1 = copy.clone();
        assert_eq!(build(&l, d.path()).unwrap().name, b.name);
        l.files = dests(&b)
            .iter()
            .map(|to| {
                let from = to.strip_prefix("plugins/Lines/").map(|f| copy.join(f));
                (to.clone(), from.unwrap_or(ops.clone()))
            })
            .collect();
        assert_eq!(build(&l, d.path()).unwrap().name, b.name);
        // A name that a recipe can't say. (macOS has no such names.)
        #[cfg(target_os = "linux")]
        {
            let odd: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"\xff.yml");
            std::fs::create_dir(d.path().join("odd")).unwrap();
            std::fs::write(d.path().join("odd").join(odd), "x").unwrap();
            l.files = vec![("x".into(), d.path().join("odd"))];
            let e = build(&l, d.path()).unwrap_err();
            assert!(e.message.contains("isn't UTF-8"), "{e}");
        }
        // Into the server directory itself.
        l.files = vec![(".".into(), copy.join("a"))];
        assert_eq!(dests(&build(&l, d.path()).unwrap()), ["c d.yml", "z.yml"]);

        // Each file is checked as one given by itself.
        let err = |files: Vec<(&str, &Path)>| {
            let mut l = layers("paper@1.21.4");
            l.files = files.into_iter().map(|(to, p)| (to.into(), p.into())).collect();
            let e = build(&l, d.path()).unwrap_err();
            assert_eq!(e.code, "invalid_argument");
            e.message
        };
        assert!(err(vec![("../x", &copy)]).contains("DEST must be a relative path"));
        assert!(err(vec![(".propel", &copy)]).contains("Propel writes"));
        assert!(err(vec![("x/b.yml", &ops), ("x", &copy)]).contains("--file x/b.yml: another --file"));
        assert!(err(vec![("x", &copy.join("empty"))]).contains("no files in it"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&ops, copy.join("link")).unwrap();
            assert!(err(vec![("x", &copy)]).contains("link is not a file or directory (a symlink?)"));
        }
        let many = d.path().join("many");
        std::fs::create_dir(&many).unwrap();
        for i in 0..=MAX_FILES {
            std::fs::write(many.join(i.to_string()), "").unwrap();
        }
        assert!(err(vec![("x", &many)]).contains("4001 files, at most 4000"));
    }

    #[test]
    fn a_world_is_packed_and_named() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir(&w).unwrap();
        std::fs::write(w.join("level.dat"), "x").unwrap();
        let mut l = layers("paper@1.21.4");
        l.world = Some(w);
        let b = build(&l, d.path()).unwrap();
        assert_eq!(parse(&b)["world"]["path"].as_str(), Some("box-cli/world"));
        assert_eq!(b.inputs[0].slot, Slot::World);
        assert!(b.inputs[0].path.exists());
        let tar = b.inputs[0].path.clone();
        drop(b);
        assert!(!tar.exists(), "scratch removed");
    }

    fn recipe(dir: &Path, text: &str) -> PathBuf {
        let p = dir.join("propel.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn if_missing_is_dropped_from_files() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(r.join("a.yml"), "a: 1").unwrap();
        let l = Layers {
            recipe: Some(r.clone()),
            ..Layers::default()
        };
        let built = |more: &str| {
            recipe(
                &r,
                &format!(
                    "[server]\ntype = \"paper@1\"\neula = true\n[[files]]\nsrc = \"a.yml\"\ndest = \"a.yml\"\n{more}"
                ),
            );
            build(&l, d.path()).unwrap()
        };
        let plain = built("");
        for value in ["true", "false"] {
            let dropped = built(&format!("if_missing = {value}\n"));
            assert_eq!(parse(&dropped), parse(&plain), "{value}");
        }
        // Not a bool: kept, so that the engine refuses it.
        let wrong = parse(&built("if_missing = \"yes\"\n"));
        assert_eq!(wrong["files"][0]["if_missing"].as_str(), Some("yes"));
    }

    #[test]
    fn dev_must_be_a_table() {
        let d = tempfile::tempdir().unwrap();
        let server = "[server]\ntype = \"paper@1\"\neula = true\n";
        for (text, line) in [
            (format!("name = \"a\"\n\ndev = 25580\n{server}"), 3),
            (format!("{server}\n[[dev]]\nport = 1\n"), 5),
        ] {
            let l = Layers {
                recipe: Some(recipe(d.path(), &text)),
                ..Layers::default()
            };
            let e = build(&l, d.path()).unwrap_err();
            assert_eq!(e.code, "recipe_invalid");
            let said = format!("propel.toml: line {line}: dev must be a table, [dev]");
            assert!(e.message.ends_with(&said), "{e:?}");
        }
    }

    #[test]
    fn a_recipe_keeps_its_inputs_confined() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(r.join("plugins")).unwrap();
        jar(&r.join("plugins/P.jar"), &[("plugin.yml", "name: P\n")]);
        std::fs::write(r.join("ops.json"), "[]").unwrap();
        std::fs::write(r.join("server.jar"), "jar").unwrap();
        std::fs::write(r.join("propel.lock"), "version = 1\n").unwrap();
        recipe(
            &r,
            "name = \"lp-demo\"\n[server]\ntype = \"paper\"\njar = \"server.jar\"\neula = true\nplugins = [\"plugins\", \"modrinth:x@1\"]\n[[files]]\nsrc = \"ops.json\"\ndest = \"ops.json\"\n",
        );
        let l = Layers {
            recipe: Some(r.clone()),
            players: true,
            ..Layers::default()
        };
        let b = build(&l, d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["plugins"][0].as_str(), Some("plugins"));
        assert!(t["server"].get("plugins").is_none());
        assert_eq!(b.lock.as_deref(), Some("version = 1\n"));
        assert!(b.origin.unwrap().ends_with("propel.toml"));
        assert!(b.name.starts_with("box-lp-demo-"));
        assert_eq!(b.label, "paper (custom jar)");
        let slots: Vec<_> = b.inputs.iter().map(|i| i.slot).collect();
        assert_eq!(slots, [Slot::Plugin(0), Slot::File(0), Slot::ServerJar]);

        // A spec over it replaces the server and its jar.
        let l2 = Layers {
            spec: Some(Spec::parse("purpur@1.21.4").unwrap()),
            ..l.clone()
        };
        let b = build(&l2, d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["server"]["type"].as_str(), Some("purpur@1.21.4"));
        assert!(t["server"].get("jar").is_none());
        assert!(!b.inputs.iter().any(|i| i.slot == Slot::ServerJar));
        // ... and the jar it replaces is never read.
        std::fs::remove_file(r.join("server.jar")).unwrap();
        assert!(build(&l, d.path()).unwrap_err().message.contains("server.jar"));
        assert!(build(&l2, d.path()).is_ok());
        // A --file where the recipe has one: the flag's, and the recipe's is never read.
        let l3 = Layers {
            files: vec![("./ops.json".into(), r.join("mine.json"))],
            ..l2.clone()
        };
        std::fs::rename(r.join("ops.json"), r.join("mine.json")).unwrap();
        let b = build(&l3, d.path()).unwrap();
        assert_eq!(b.replaced, ["ops.json"]);
        let t = parse(&b);
        assert_eq!(t["files"].as_array().unwrap().len(), 1);
        assert_eq!(t["files"][0]["src"].as_str(), Some("box-cli/files/0/mine.json"));
        let files = b.inputs.iter().filter(|i| i.slot == Slot::File(0)).count();
        assert_eq!(files, 1, "{:?}", b.inputs);
        std::fs::rename(r.join("mine.json"), r.join("ops.json")).unwrap();

        // Outside the directory: refused.
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\n[[files]]\nsrc = \"../secret\"\ndest = \"x\"\n",
        );
        std::fs::write(d.path().join("secret"), "s").unwrap();
        let e = build(&l, d.path()).unwrap_err();
        assert_eq!(e.code, "recipe_invalid");
        assert!(e.message.contains("inside the recipe"));
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\nplugins = [\"/etc\"]\n",
        );
        assert!(build(&l, d.path()).is_err());
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\n[[files]]\nsrc = \"plugins\"\ndest = \"x\"\n",
        );
        assert!(build(&l, d.path()).unwrap_err().message.contains("not a file"));
        recipe(
            &r,
            "plugins = []\n[server]\ntype = \"paper@1\"\neula = true\nplugins = []\n",
        );
        assert!(build(&l, d.path()).unwrap_err().message.contains("both"));
        recipe(&r, "[server\n");
        assert_eq!(build(&l, d.path()).unwrap_err().code, "recipe_invalid");
        recipe(&r, "[server]\neula = true\n");
        assert!(build(&l, d.path()).unwrap_err().message.contains("server.type"));
        let gone = Layers {
            recipe: Some(d.path().join("nope.toml")),
            ..Layers::default()
        };
        assert_eq!(build(&gone, d.path()).unwrap_err().code, "invalid_argument");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_recipe_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(r.join("plugins")).unwrap();
        jar(&d.path().join("Out.jar"), &[("plugin.yml", "name: O\n")]);
        std::os::unix::fs::symlink(d.path().join("Out.jar"), r.join("plugins/Out.jar")).unwrap();
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\nplugins = [\"plugins\"]\n",
        );
        let l = Layers {
            recipe: Some(r.clone()),
            ..Layers::default()
        };
        assert!(build(&l, d.path()).unwrap_err().message.contains("symlink"));
        std::os::unix::fs::symlink(d.path(), r.join("up")).unwrap();
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\nplugins = [\"up/Out.jar\"]\n",
        );
        assert!(build(&l, d.path()).unwrap_err().message.contains("symlink"));
    }

    #[test]
    fn a_recipe_world_and_secret() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(r.join("world")).unwrap();
        std::fs::write(r.join("world/level.dat"), "x").unwrap();
        std::fs::write(r.join("forwarding.secret"), "s").unwrap();
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\n[world]\npath = \"world\"\n",
        );
        let l = Layers {
            recipe: Some(r.join("propel.toml")),
            ..Layers::default()
        };
        let b = build(&l, d.path()).unwrap();
        assert_eq!(b.inputs.last().unwrap().slot, Slot::World);
        assert_eq!(parse(&b)["world"]["path"].as_str(), Some("world"));
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\n[world]\npath = \"forwarding.secret\"\n",
        );
        assert!(
            build(&l, d.path())
                .unwrap_err()
                .message
                .contains("not a directory")
        );
        recipe(
            &r,
            "[server]\ntype = \"velocity@3.4.0\"\n[server.velocity]\nforwarding_secret_file = \"forwarding.secret\"\n",
        );
        let b = build(&l, d.path()).unwrap();
        assert_eq!(b.inputs[0].slot, Slot::ForwardingSecret);
        assert_eq!(b.label, "velocity@3.4.0");
    }

    #[test]
    fn a_spec_replaces_a_server_only_within_its_kind() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(&r).unwrap();
        let over = |base: &str, spec: &str| {
            recipe(&r, base);
            build(
                &Layers {
                    recipe: Some(r.clone()),
                    spec: Some(Spec::parse(spec).unwrap()),
                    eula: true,
                    ..Layers::default()
                },
                d.path(),
            )
        };
        let paper = "[server]\ntype = \"paper@1.21.4\"\neula = true\n";
        let fabric = "[server]\ntype = \"fabric@1.21.4\"\ninstaller = \"1.0.1\"\neula = true\n";
        let velocity = "[server]\ntype = \"velocity@3.4.0\"\n";
        for (base, spec, old) in [
            (paper, "fabric@1.21.4", "paper"),
            (paper, "velocity@3.4.0", "paper"),
            (fabric, "paper@1.21.4", "fabric"),
            (velocity, "folia@1.21.4", "velocity"),
        ] {
            let e = over(base, spec).unwrap_err();
            assert!(
                e.message
                    .contains(&format!("can't replace the recipe's {old} server")),
                "{spec}: {}",
                e.message
            );
            assert!(e.hint.unwrap().contains(old));
        }
        // Within its kind: fine, and Fabric keeps its installer.
        assert!(over(paper, "folia@1.21.4").is_ok());
        let t = parse(&over(fabric, "fabric@1.21.5+0.16.9").unwrap());
        assert_eq!(t["server"]["installer"].as_str(), Some("1.0.1"));
        let t = parse(&over(velocity, "velocity@3.4.1").unwrap());
        assert_eq!(t["server"]["type"].as_str(), Some("velocity@3.4.1"));
        // A recipe that names no type yet takes any.
        assert!(over("[server]\neula = true\n", "fabric@1.21.4").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_jar_keeps_its_name_as_written() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("r");
        std::fs::create_dir_all(r.join("store")).unwrap();
        jar(&r.join("store/real-1.2.3.jar"), &[("plugin.yml", "name: R\n")]);
        std::os::unix::fs::symlink("store/real-1.2.3.jar", r.join("Real.jar")).unwrap();
        std::os::unix::fs::symlink("store/real-1.2.3.jar", r.join("Real")).unwrap();
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\nplugins = [\"Real.jar\"]\n",
        );
        let l = Layers {
            recipe: Some(r.clone()),
            ..Layers::default()
        };
        let b = build(&l, d.path()).unwrap();
        assert_eq!(b.inputs[0].name, "Real.jar");
        assert!(
            b.inputs[0].path.ends_with("store/real-1.2.3.jar"),
            "the canonical path is read"
        );
        recipe(
            &r,
            "[server]\ntype = \"paper@1\"\neula = true\nplugins = [\"Real\"]\n",
        );
        assert!(
            build(&l, d.path())
                .unwrap_err()
                .message
                .contains("not named as a .jar")
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(slug("My World!.zip"), "my-world-.zip");
        assert_eq!(slug("--a--"), "a");
        assert_eq!(snapshot_name("box-", "", "abcd1234"), "box-abcd1234");
        let long = "x".repeat(100);
        let n = snapshot_name("box-tmp-", &long, "abcd1234");
        assert_eq!(n.len(), 63);
        assert_eq!(prop_value("-3"), Value::Integer(-3));
        assert_ne!(tree::unique(), tree::unique());
        assert!(plugin_path(&Value::String("modrinth:a@1".into())).is_none());
        assert_eq!(plugin_path(&Value::String("C:x.jar".into())), Some("C:x.jar"));
        assert!(plugin_path(&Value::Integer(1)).is_none());
        assert!(!lexically_confined("a\\b"));
        assert!(lexically_confined("./a/b"));
        let mut t = Table::new();
        t.insert("vm".into(), Value::Integer(1));
        assert!(table(&mut t, "vm").is_err());
        assert!(array(&mut t, "vm").is_err());
    }
}
