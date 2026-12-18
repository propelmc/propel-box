//! The recipe `propel box run` builds: a server spec, a `propel.toml`, or both, with the
//! command line's plugins, files, properties, world and memory layered on top.
//!
//! **Server specs** ([`Spec`]) are a recipe's `[server] type`: `paper@1.21.4`,
//! `purpur@26.2#2618`, `folia@…`, `velocity@3.4.0#…`, `fabric@1.21.4[+loader]`. Given with
//! `--recipe`, the spec replaces the recipe's server (and drops a custom `jar`/`url`/`sha256`/
//! `seed_files`, which belong to the old one).
//!
//! **Local inputs stay confined.** A `--recipe`'s own local paths (`path` plugins and mods,
//! `files[].src`, `world.path`, `server.jar`, Velocity's `forwarding_secret_file`) must be
//! relative, without `..`, and resolve (symlinks followed) inside the recipe's directory, exactly
//! as the engine's own client requires; they keep their names in the recipe. The command line's
//! host paths are never written into the recipe: each becomes a virtual relative path
//! (`box-cli/plugins/<k>/<name>.jar`, `box-cli/files/<k>/<name>`, `box-cli/world`), so the
//! recipe, and through it the snapshot, doesn't change with where a file sits on this host. Every
//! input is hashed and named by digest ([`crate::inputs`]).
//!
//! **Smart defaults** (each only when neither the command line nor the recipe says otherwise):
//! - `snapshot.bake = false` (a single-boot build: one server start, not two) when every plugin is
//!   a local jar whose descriptor declares no `libraries:` or `loader:` ([`crate::plugins`]); a
//!   Modrinth or URL plugin, or a jar that can't be read, keeps the bake.
//! - `snapshot.warmup_join = false` when nothing will log in (`--exec` only): the build skips its
//!   warmup login.
//!
//! **Snapshot names** ([`Built::name`]) are `box-<what>-<digest>`: what it runs (the recipe's
//! `name`, else the server and version) and 8 hex digits of the recipe and its inputs' digests,
//! so a name is a cache entry and `propel box ls` / `prune` find Propel Box's own snapshots by the
//! `box-` prefix. `--no-cache` builds are `box-tmp-…`.

use crate::error::{Error, Result, code};
use crate::inputs::{self, Input, Slot};
use crate::plugins::{self, Verdict};
use crate::world;
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use toml::{Table, Value};

/// The servers a spec may name.
pub const SOFTWARE: &[&str] = &["paper", "purpur", "folia", "fabric", "velocity"];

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
                "A server is <software>@<version>[#<build>], e.g. paper@1.21.4 or purpur@1.21.4#2400",
            )
        };
        let (software, version) = s
            .split_once('@')
            .ok_or_else(|| bad(format!("{s:?} names no version")))?;
        let software = software.to_ascii_lowercase();
        if !SOFTWARE.contains(&software.as_str()) {
            return Err(bad(format!(
                "{software:?} isn't a server Propel runs ({})",
                SOFTWARE.join(", ")
            )));
        }
        if version.is_empty() {
            return Err(bad(format!("{s:?} names no version")));
        }
        if !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '#' | '+'))
        {
            return Err(bad(format!(
                "{s:?}: the version has a character a version can't have"
            )));
        }
        Ok(Spec {
            software,
            version: version.to_owned(),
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
    pub eula: bool,
    /// Host paths (a jar or a directory of jars), or `modrinth:<project>@<version>`.
    pub plugins: Vec<String>,
    /// `(dest, host path)`.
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
    pub inputs: Vec<Input>,
    /// The snapshot name.
    pub name: String,
    /// The base recipe's `propel.lock`, sent (never written).
    pub lock: Option<String>,
    /// The base recipe's path, for the engine's messages.
    pub origin: Option<String>,
    /// What it runs, for people: `purpur 26.2#2618`.
    pub label: String,
    pub software: String,
    /// Why the bake was left out (`Some`), or kept although asked to decide (`None`).
    pub bake_note: Option<String>,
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

/// A recipe path that is relative and doesn't climb (`..`, a root, a drive).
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

fn is_jar_name(name: &str) -> bool {
    !name.starts_with('.')
        && Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jar"))
}

/// A path plugin's jars: the file, or every `*.jar` directly in the directory (sorted, hidden
/// skipped), each with its name.
fn jars(path: &Path, what: &str, inside: Option<&Path>) -> Result<Vec<(PathBuf, String)>> {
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

/// A `--prop` value, typed: `true`/`false`, an integer, else a string.
fn prop_value(v: &str) -> Value {
    match v {
        "true" => Value::Boolean(true),
        "false" => Value::Boolean(false),
        _ => v
            .parse::<i64>()
            .map_or_else(|_| Value::String(v.to_owned()), Value::Integer),
    }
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
        path.join("propel.toml")
    } else {
        path.to_path_buf()
    };
    let text = std::fs::read_to_string(&file)
        .map_err(|e| Error::invalid(format!("--recipe {}: {e}", file.display())))?;
    let t: Table = text
        .parse()
        .map_err(|e: toml::de::Error| recipe_invalid(format!("{}: {}", file.display(), e.message())))?;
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

/// The path of a `path` plugin entry (a shorthand string or a `source = "path"` table).
fn plugin_path(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => {
            let scheme = s.split_once(':').map(|(a, _)| a);
            match scheme {
                Some(a) if a.len() >= 2 && a.chars().all(|c| c.is_ascii_alphanumeric() || c == '+') => None,
                _ => Some(s.as_str()),
            }
        }
        Value::Table(t) if t.get("source").and_then(Value::as_str) == Some("path") => t.get("path")?.as_str(),
        _ => None,
    }
}

/// Builds the recipe for `l`. Scratch (a packed world) goes to `scratch`.
pub fn build(l: &Layers, scratch: &Path) -> Result<Built> {
    let mut inputs = Vec::new();
    let (mut t, base_name, lock, origin, base_dir) = match &l.recipe {
        Some(p) => {
            let (mut t, dir, file) = load(p)?;
            hoist(&mut t, "plugins")?;
            hoist(&mut t, "mods")?;
            base_inputs(&t, &dir, &mut inputs)?;
            // A spec replaces the recipe's server; drop what belonged to the old one.
            if let Some(spec) = &l.spec {
                let server = table(&mut t, "server")?;
                for k in ["jar", "url", "sha256", "seed_files"] {
                    server.remove(k);
                }
                inputs.retain(|i| i.slot != Slot::ServerJar);
                if spec.software != "fabric" {
                    server.remove("installer");
                }
                server.insert("type".into(), Value::String(spec.server_type()));
            }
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
    let software = server_type
        .split(['@', '#', '+'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let proxy = software == "velocity";

    // The EULA is never implied: --eula, or the recipe's own `eula = true`.
    if !proxy {
        let server = table(&mut t, "server")?;
        if l.eula {
            server.insert("eula".into(), Value::Boolean(true));
        }
        if server.get("eula").and_then(Value::as_bool) != Some(true) {
            return Err(recipe_invalid("The Minecraft EULA isn't accepted")
                .with_hint("Accept it (https://aka.ms/MinecraftEULA) with --eula"));
        }
    }

    // Command-line plugins (mods for Fabric).
    let key = if software == "fabric" { "mods" } else { "plugins" };
    for (k, p) in l.plugins.iter().enumerate() {
        let list_len = t.get(key).and_then(Value::as_array).map_or(0, Vec::len);
        let idx = u32::try_from(list_len).unwrap_or(u32::MAX);
        if p.starts_with("modrinth:") {
            array(&mut t, key)?.push(Value::String(p.clone()));
            continue;
        }
        let found = jars(Path::new(p), "--plugin", None)?;
        let single = std::fs::metadata(p).is_ok_and(|m| m.is_file());
        let virt = if single {
            format!("box-cli/{key}/{k}/{}", found[0].1)
        } else {
            format!("box-cli/{key}/{k}")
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

    for (k, (dest, src)) in l.files.iter().enumerate() {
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
        e.insert("src".into(), Value::String(format!("box-cli/files/{k}/{base}")));
        e.insert("dest".into(), Value::String(dest.clone()));
        array(&mut t, "files")?.push(Value::Table(e));
        inputs.push(inputs::input(Slot::File(idx), src, dest)?);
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
        let p = world::prepare(w, scratch)?;
        inputs.push(Input {
            slot: Slot::World,
            path: p.tar.clone(),
            name: "world".into(),
            sha256: p.sha256.clone(),
            bytes: p.bytes,
        });
        if base_world.is_none() {
            let mut e = Table::new();
            e.insert("path".into(), Value::String("box-cli/world".into()));
            t.insert("world".into(), Value::Table(e));
        }
        packed = Some(p);
    }

    if let Some(m) = l.mem_mib {
        table(&mut t, "vm")?.insert("memory_mib".into(), Value::Integer(i64::from(m)));
    }

    let mut bake_note = None;
    {
        let has_bake = t.get("snapshot").and_then(|s| s.get("bake")).is_some();
        let has_join = t.get("snapshot").and_then(|s| s.get("warmup_join")).is_some();
        if let Some(b) = l.bake {
            table(&mut t, "snapshot")?.insert("bake".into(), Value::Boolean(b));
        } else if !has_bake {
            match single_boot(&t, &software, &inputs) {
                Ok(true) => {
                    table(&mut t, "snapshot")?.insert("bake".into(), Value::Boolean(false));
                    bake_note = Some("single boot: no plugin downloads anything at start".to_owned());
                }
                Ok(false) => {}
                Err(why) => bake_note = Some(format!("baking: {why}")),
            }
        }
        if !l.players && !has_join && !proxy {
            table(&mut t, "snapshot")?.insert("warmup_join".into(), Value::Boolean(false));
        }
    }

    let toml = toml::to_string(&t).map_err(|e| Error::internal(format!("write the recipe: {e}")))?;
    let label = label(&server_type, &t);
    let what = base_name.unwrap_or_else(|| server_type.replace(['@', '#', '+'], "-"));
    let mut h = Sha256::new();
    h.update(toml.as_bytes());
    for i in &inputs {
        h.update(format!("\n{:?} {} {}", i.slot, i.name, i.sha256).as_bytes());
    }
    let digest = hex::encode(h.finalize());
    let name = if l.no_cache {
        snapshot_name("box-tmp-", &what, &random_hex())
    } else {
        snapshot_name("box-", &what, &digest[..8])
    };
    Ok(Built {
        toml,
        inputs,
        name,
        lock,
        origin,
        label,
        software,
        bake_note,
        _world: packed,
    })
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

/// 8 random hex digits (time and process id hashed: not secret, only distinct).
pub fn random_hex() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let h = Sha256::digest(format!("{t}-{}-{n}", std::process::id()).as_bytes());
    hex::encode(&h[..4])
}

/// What a recipe runs, for people: `purpur 26.2#2618`, `paper (custom jar)`.
fn label(server_type: &str, t: &Table) -> String {
    match server_type.split_once('@') {
        Some((s, v)) => format!("{s} {v}"),
        None if t
            .get("server")
            .and_then(|s| s.get("jar").or(s.get("url")))
            .is_some() =>
        {
            format!("{server_type} (custom jar)")
        }
        None => server_type.to_owned(),
    }
}

/// Whether the recipe can skip the bake: a Paper-family server whose plugins are all local jars
/// that download nothing at start. `Err`: why not, worth saying.
fn single_boot(t: &Table, software: &str, inputs: &[Input]) -> std::result::Result<bool, String> {
    if !matches!(software, "paper" | "purpur" | "folia") {
        return Ok(false);
    }
    let list = t
        .get("plugins")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        return Ok(false); // nothing to decide: the engine builds single-boot already
    }
    if list.iter().any(|p| plugin_path(p).is_none()) {
        return Err("a Modrinth or URL plugin may download at start".to_owned());
    }
    for i in inputs.iter().filter(|i| matches!(i.slot, Slot::Plugin(_))) {
        match plugins::inspect(&i.path) {
            Verdict::Plain => {}
            Verdict::Downloads(key) => return Err(format!("{} declares {key}:", i.name)),
            Verdict::Unknown(why) => return Err(format!("{}: {why}", i.name)),
        }
    }
    Ok(true)
}

/// The base recipe's local inputs, confined to its directory.
fn base_inputs(t: &Table, dir: &Path, out: &mut Vec<Input>) -> Result<()> {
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
            for (path, name) in jars(&full, &what, Some(&base))? {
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
        for bad in ["paper", "paper@", "spigot@1.21", "paper@1 2", "@1.21"] {
            let e = Spec::parse(bad).unwrap_err();
            assert_eq!(e.exit_code(), 14, "{bad}");
            assert!(e.hint.is_some());
        }
    }

    #[test]
    fn a_spec_alone_is_a_recipe() {
        let d = tempfile::tempdir().unwrap();
        let b = build(&layers("paper@1.21.4"), d.path()).unwrap();
        let t = parse(&b);
        assert_eq!(t["server"]["type"].as_str(), Some("paper@1.21.4"));
        assert_eq!(t["server"]["eula"].as_bool(), Some(true));
        assert_eq!(t["snapshot"]["warmup_join"].as_bool(), Some(false));
        assert!(t["snapshot"].get("bake").is_none());
        assert_eq!(b.label, "paper 1.21.4");
        assert!(b.name.starts_with("box-paper-1.21.4-"), "{}", b.name);
        assert_eq!(b.name.len(), "box-paper-1.21.4-".len() + 8);
        assert!(b.inputs.is_empty() && b.lock.is_none() && b.origin.is_none());
        // Same recipe, same name; another, another.
        assert_eq!(build(&layers("paper@1.21.4"), d.path()).unwrap().name, b.name);
        let mut l = layers("paper@1.21.4");
        l.players = true;
        let joined = build(&l, d.path()).unwrap();
        assert_ne!(joined.name, b.name);
        assert!(parse(&joined).get("snapshot").is_none());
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
        assert!(b.bake_note.as_deref().unwrap().contains("single boot"));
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
        assert!(b.bake_note.unwrap().contains("libraries"));
        let odd = d.path().join("Odd.jar");
        jar(&odd, &[]);
        l.plugins = vec![odd.display().to_string()];
        assert!(
            build(&l, d.path())
                .unwrap()
                .bake_note
                .unwrap()
                .contains("no plugin.yml")
        );
        l.plugins.push("modrinth:luckperms@5.5.71".into());
        let b = build(&l, d.path()).unwrap();
        assert!(b.bake_note.as_deref().unwrap().contains("Modrinth"));
        assert_eq!(
            parse(&b)["plugins"][1].as_str(),
            Some("modrinth:luckperms@5.5.71")
        );
        // Asked: as asked.
        l.bake = Some(true);
        let b = build(&l, d.path()).unwrap();
        assert_eq!(parse(&b)["snapshot"]["bake"].as_bool(), Some(true));
        assert!(b.bake_note.is_none());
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
        l.files = vec![("x".into(), d.path().to_path_buf())];
        assert!(build(&l, d.path()).unwrap_err().message.contains("not a file"));
        l.files = vec![("x".into(), d.path().join("none"))];
        assert!(build(&l, d.path()).is_err());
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
        assert_eq!(b.label, "velocity 3.4.0");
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
        assert_ne!(random_hex(), random_hex());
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
