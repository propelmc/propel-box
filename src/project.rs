//! `--project [DIR]`: the server of a project's `propel.toml` with the plugin that the project built,
//! and what `run` and `start` do in a folder with a `propel.toml` when they are told nothing else.
//!
//! [`find`] turns a project into what the command line could have said: its recipe as `--recipe` and
//! its jar as the first `--plugin`, so the snapshot is the same one either way. A SERVER replaces
//! the recipe's server and `--recipe` the project's recipe, both as ever; the plugin stays.
//!
//! **A project is one folder,** as for `propel dev`: DIR, or the current one. None is searched for
//! above it, but an error names it. In a build of several projects it is the one with the plugin;
//! where only the folder above has a `propel.toml`, `--recipe propel.toml --project paper` takes both.
//!
//! **Which jar** ([`pick`]): the one that `build/propel/metadata.json` names, which `propel dev`
//! itself writes with each build, else the one plugin in `build/libs` (Maven: `target`). Of a plain jar
//! and the one with everything in it (`-all`, `-shaded`; Maven's `original-…`), the latter.
//!
//! **An old plugin is never taken for a new one.** The jar that was picked is compared with all
//! others there, and with the sources and scripts of the whole build ([`newer`]):
//! - One of the same plugin that was built after a change that the picked one doesn't have, or that has
//!   another version and isn't older: nobody can tell which is meant, an error with the names. The
//!   picked one can be right (the change doesn't matter to it), so the hint is to build all anew.
//! - A broken one ([`plugins::Broken`]) for which the same holds is an error, too: it is what is to
//!   be tried. So is a newer one that doesn't even say which plugin it is.
//! - Else a newer source is a warning. Gradle leaves a jar alone when nothing in it changes, so it
//!   can't be sure. Propel Box builds nothing.
//!
//! A `--plugin` that is the project's plugin (by its name) goes before all of this.
//!
//! A folder with a `propel.toml` that nothing builds has no plugin; it is its recipe alone.

use crate::ctx::Os;
use crate::error::{Error, Result};
use crate::plugins::{self, Broken, Descriptor};
use crate::recipe::{self, Layers, RECIPE};
use crate::ui::Ui;
use crate::units;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

const METADATA: &str = "build/propel/metadata.json";
const SETTINGS: &[&str] = &["settings.gradle.kts", "settings.gradle"];
const SCRIPTS: &[&str] = &["build.gradle.kts", "build.gradle"];
const MAVEN: &str = "pom.xml";

/// A plugin jar, or a broken one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Jar<T = Descriptor> {
    path: PathBuf,
    built: SystemTime,
    is: T,
}

/// The jars where a build puts them, but those that are no plugins.
#[derive(Debug, Default)]
struct Jars {
    plugins: Vec<Jar>,
    broken: Vec<Jar<Broken>>,
}

/// What a project gives to a server.
#[derive(Debug, Clone)]
pub struct Project {
    dir: PathBuf,
    /// Its `propel.toml`, unless `--recipe` names another.
    recipe: Option<PathBuf>,
    plugin: Option<Jar>,
    name: Option<String>,
    /// The `--plugin` that is there in place of the project's.
    instead: Option<String>,
    /// A source newer than the plugin.
    changed: Option<PathBuf>,
    build: String,
}

/// The project in `dir` (the current folder: empty), put into `layers`.
pub fn find(dir: &Path, layers: &mut Layers, os: Os) -> Result<Project> {
    if !here(dir).is_dir() {
        let e = Error::not_found(format!("--project {}: no such folder", dir.display()));
        // `--project paper@1.21.4`: the option took what was meant as the server.
        let server = dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| n.contains('@'));
        return Err(match server {
            Some(s) => e.with_hint(format!("Name the server first: {s} --project")),
            None => e,
        });
    }
    let own = dir.join(RECIPE);
    let recipe = layers.recipe.is_none().then(|| own.clone());
    if recipe.is_some() && !own.is_file() {
        let e = Error::not_found(if dir.as_os_str().is_empty() {
            "There is no propel.toml here".to_owned()
        } else {
            format!("There is no propel.toml in {}", dir.display())
        });
        return Err(e.with_hint(match above(dir) {
            // One project of a build whose recipe is at the top, or just a folder in a project.
            Some(p) if is_built(dir) => {
                let recipe = typed(&p.join(RECIPE), os);
                let option = if dir.as_os_str().is_empty() {
                    "--project".to_owned()
                } else {
                    format!("--project {}", typed(dir, os))
                };
                format!("Take the one above it: --recipe {recipe} {option}")
            }
            Some(p) => format!("The project is above it: --project {}", typed(&p, os)),
            None => "'propel dev init' writes one, or name a server (paper@1.21.4)".to_owned(),
        }));
    }
    let from = layers.recipe.get_or_insert(own).clone();
    let mut project = Project {
        dir: dir.to_path_buf(),
        recipe,
        plugin: None,
        name: None,
        instead: None,
        changed: None,
        build: build_command(dir, os, false),
    };
    let Some(libs) = libs(dir) else {
        return Ok(project);
    };
    let software = recipe::software(layers)?;
    let typed_recipe = typed(&from, os);
    if !recipe::is_paper(&software) {
        return Err(Error::invalid(format!(
            "Propel Box finds the built plugins of Paper projects, and this one's server is {software}"
        ))
        .with_hint(format!("Name the jar: --recipe {typed_recipe} --plugin JAR")));
    }

    let look = Look {
        dir,
        jars: jars(&libs),
        libs,
        recipe: typed_recipe,
        build: &project.build,
        anew: build_command(dir, os, true),
        os,
    };
    // Before anything about the project's own can be unclear.
    if let Some(name) = look.name()
        && let Some(p) = given(&layers.plugins, &name)
    {
        project.name = Some(name.clone());
        layers.own.push(name);
        project.instead = Some(p);
        return Ok(project);
    }
    let (jar, changed) = look.pick()?;
    project.name = Some(jar.is.name.clone());
    layers.own.push(jar.is.name.clone());
    layers.plugins.insert(0, jar.path.display().to_string());
    project.changed = changed;
    project.plugin = Some(jar);
    Ok(project)
}

impl Project {
    /// What its plugin is called, if it has one.
    pub fn plugin(&self) -> Option<&String> {
        self.name.as_ref()
    }

    /// Says what was found, as nobody named it.
    pub fn show(&self, ui: &mut Ui) {
        if let Some(r) = &self.recipe {
            let changed = std::fs::metadata(r).and_then(|m| m.modified()).map_or_else(
                |_| String::new(),
                |t| format!(", changed {} ago", units::human_age(age(t))),
            );
            ui.info("Recipe", &format!("{} (this project's{changed})", r.display()));
        }
        if let Some(j) = &self.plugin {
            let built = units::human_age(age(j.built));
            ui.info(
                "Plugin",
                &format!("{} (this project's, built {built} ago)", j.path.display()),
            );
        } else if let Some(p) = &self.instead {
            ui.info(
                "Plugin",
                &format!("{p} (--plugin, in place of this project's own)"),
            );
        } else {
            ui.info("Plugin", "none: there is no Gradle or Maven build here");
        }
        if let Some(c) = &self.changed {
            ui.warning(&format!("{} is newer than the plugin", c.display()));
            ui.detail(&format!("Run {} if you haven't since", self.build));
        }
    }

    /// The same for `--json`.
    pub fn json(&self) -> Value {
        json!({
            "dir": here(&self.dir),
            "recipe": self.recipe,
            "plugin": self.plugin.as_ref().map(|j| json!({
                "path": j.path, "name": j.is.name, "version": j.is.version,
                "age_s": age(j.built).as_secs(),
            })),
            "changed_since": self.changed,
        })
    }
}

/// `dir` as a path that can be read: the current one is empty, so that what is in it reads short.
fn here(dir: &Path) -> &Path {
    if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    }
}

/// `path` as it is typed after an option.
pub fn typed(path: &Path, os: Os) -> String {
    let p = here(path).display().to_string();
    let plain = |c: char| c.is_alphanumeric() || "/\\._-+:".contains(c);
    match os {
        Os::Windows if !p.chars().all(plain) => format!("\"{p}\""),
        Os::Windows => p,
        _ if !p.chars().all(|c| plain(c) && c != '\\') => format!("'{}'", p.replace('\'', "'\\''")),
        _ => p,
    }
}

/// `rel`, written with `/`, in `dir`: in this system's way, as it is shown.
fn under(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(dir.to_path_buf(), |p, part| p.join(part))
}

fn age(t: SystemTime) -> Duration {
    // In whole seconds, as every age is said.
    Duration::from_secs(t.elapsed().unwrap_or_default().as_secs())
}

fn has(dir: &Path, files: &[&str]) -> bool {
    files.iter().any(|f| dir.join(f).is_file())
}

/// Whether Gradle or Maven builds `dir`.
fn is_built(dir: &Path) -> bool {
    has(dir, SCRIPTS) || has(dir, SETTINGS) || has(dir, &[MAVEN])
}

fn is_maven(dir: &Path) -> bool {
    has(dir, &[MAVEN]) && !has(dir, SCRIPTS) && !has(dir, SETTINGS)
}

/// Where `dir`'s build puts its jars, if it has one. A project whose build is all said at the top
/// has no script, and `target` is also what other tools call their folder.
fn libs(dir: &Path) -> Option<PathBuf> {
    let (gradle, target) = (under(dir, "build/libs"), dir.join("target"));
    if is_maven(dir) {
        Some(target)
    } else if is_built(dir) || gradle.is_dir() {
        Some(gradle)
    } else {
        (!jars(&target).plugins.is_empty()).then_some(target)
    }
}

/// `dir` and every folder above it, as they are reached from here.
fn upwards(dir: &Path) -> Vec<PathBuf> {
    let depth = here(dir).canonicalize().map_or(1, |d| d.ancestors().count());
    let up = |p: &PathBuf| {
        Some(match p.components().next_back() {
            Some(Component::Normal(_)) if !p.is_symlink() => p.parent()?.to_path_buf(),
            _ => p.join(".."),
        })
    };
    std::iter::successors(Some(dir.to_path_buf()), up)
        .take(depth)
        .collect()
}

/// The folder above `dir` that has a `propel.toml`.
pub fn above(dir: &Path) -> Option<PathBuf> {
    upwards(dir)
        .into_iter()
        .skip(1)
        .find(|d| d.join(RECIPE).is_file())
}

/// What builds `dir`'s plugin, quoted: `'./gradlew build' in paper`. `anew`: also what is up to date.
fn build_command(dir: &Path, os: Os, anew: bool) -> String {
    let (wrapper, tool, task) = if is_maven(dir) {
        ("mvnw", "mvn", "package")
    } else if is_built(dir) || under(dir, "build/libs").is_dir() {
        ("gradlew", "gradle", "build")
    } else {
        return "what builds it".to_owned();
    };
    // A build of several projects has it at the top.
    let up = upwards(dir).iter().position(|d| d.join(wrapper).is_file());
    let task = format!("{}{task}", if anew { "clean " } else { "" });
    let program = match up.map(|n| "../".repeat(n)) {
        Some(up) if os == Os::Windows => format!(".\\{}{wrapper}", up.replace('/', "\\")),
        Some(up) if up.is_empty() => format!("./{wrapper}"),
        Some(up) => format!("{up}{wrapper}"),
        None => tool.to_owned(),
    };
    if dir.as_os_str().is_empty() {
        format!("'{program} {task}'")
    } else {
        format!("'{program} {task}' in {}", dir.display())
    }
}

/// The `--plugin` that is a jar of the plugin `name`, or has one in it.
fn given(plugins: &[String], name: &str) -> Option<String> {
    let is = |p: &&String| {
        let jars = recipe::jars(Path::new(p), "--plugin", None).unwrap_or_default();
        jars.iter()
            .any(|(jar, _)| plugins::name(jar).is_some_and(|n| n == name))
    };
    plugins.iter().find(is).cloned()
}

/// The jars in `libs`, by name.
fn jars(libs: &Path) -> Jars {
    let mut out = Jars::default();
    for (path, _) in recipe::jars(libs, "", None).unwrap_or_default() {
        let Ok(built) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
            continue;
        };
        match plugins::describe(&path) {
            Ok(Some(is)) => out.plugins.push(Jar { path, built, is }),
            Ok(None) => {}
            Err(is) => out.broken.push(Jar { path, built, is }),
        }
    }
    out
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Whether the jar `whole` has all of `part` and more, by their names.
fn is_part(part: &Path, whole: &Path) -> bool {
    let (part, whole) = (stem(part), stem(whole));
    ["-all", "-shaded"]
        .iter()
        .any(|e| whole.strip_suffix(e) == Some(&part))
        || part.strip_prefix("original-") == Some(&whole)
}

/// `jars` without those that another one of them has all of.
fn whole<'a>(jars: &[&'a Jar]) -> Vec<&'a Jar> {
    let part = |j: &Jar| jars.iter().any(|o| is_part(&j.path, &o.path));
    jars.iter().copied().filter(|j| !part(j)).collect()
}

/// What there is to pick a project's plugin from.
struct Look<'a> {
    dir: &'a Path,
    libs: PathBuf,
    jars: Jars,
    /// The recipe and the build command, for hints.
    recipe: String,
    build: &'a str,
    /// The latter, with the old jars gone.
    anew: String,
    os: Os,
}

impl Look<'_> {
    /// What the project's plugin is called, if that is clear before one jar is picked.
    fn name(&self) -> Option<String> {
        if let Some((said, _)) = metadata(self.dir)
            && let Ok(Some(d)) = plugins::describe(&said)
        {
            return Some(d.name);
        }
        let first = &self.jars.plugins.first()?.is.name;
        let one = self.jars.plugins.iter().all(|j| j.is.name == *first);
        one.then(|| first.clone())
    }

    /// The project's plugin, and the newest source that it doesn't have (module doc).
    fn pick(&self) -> Result<(Jar, Option<PathBuf>)> {
        let jar = match metadata(self.dir) {
            Some((path, _)) if path.is_file() => {
                let built = std::fs::metadata(&path).and_then(|m| m.modified());
                let built = built.map_err(|e| Error::io(path.display(), &e))?;
                match plugins::describe(&path) {
                    Ok(Some(is)) => Jar { path, built, is },
                    Ok(None) => return Err(self.broken(&path, "it has no plugin.yml or no classes")),
                    Err(b) => return Err(self.broken(&path, &b.why)),
                }
            }
            // Named, but not built since: an older one isn't it.
            named => self.only(named.as_ref())?,
        };
        let newer = newer(&top(self.dir), jar.built);
        // Since when a jar has a change that this one doesn't.
        let since = newer.first().map(|(t, _)| *t);
        let in_doubt = |is: &Descriptor, built: SystemTime| {
            is.name == jar.is.name
                && (since.is_some_and(|t| built >= t) || (is.version != jar.is.version && built >= jar.built))
        };
        let others = self.jars.plugins.iter().filter(|o| o.path != jar.path);
        let rivals: Vec<&Jar> = others.filter(|o| in_doubt(&o.is, o.built)).collect();
        if !rivals.is_empty() {
            let mut all = whole(&rivals);
            all.insert(0, &jar);
            return Err(self.which(&all));
        }
        let broken = self.jars.broken.iter().find(|b| match &b.is.is {
            Some(is) => in_doubt(is, b.built),
            None => b.built > jar.built,
        });
        if let Some(b) = broken {
            return Err(self.broken(&b.path, &b.is.why));
        }
        Ok((jar, newer.into_iter().next_back().map(|(_, p)| p)))
    }

    /// The one plugin in the build's folder, built after what the metadata `named` if it did.
    fn only(&self, named: Option<&(PathBuf, SystemTime)>) -> Result<Jar> {
        let after = |t: SystemTime| named.is_none_or(|(_, since)| t > *since);
        let all: Vec<&Jar> = (self.jars.plugins.iter()).filter(|j| after(j.built)).collect();
        let found = whole(&all);
        match (&found[..], self.jars.broken.iter().find(|b| after(b.built))) {
            ([jar], _) => Ok((*jar).clone()),
            ([], Some(b)) => Err(self.broken(&b.path, &b.is.why)),
            // What dev built may be up to date, or from before a change of the version.
            ([], None) => Err(match named {
                Some((said, _)) => self.not_built(&format!("{} isn't there", said.display()), &self.anew),
                None => self.not_built(&format!("no plugin jar in {}", self.libs.display()), self.build),
            }),
            _ => Err(self.which(&found)),
        }
    }

    fn by_hand(&self) -> String {
        format!("--recipe {} --plugin JAR", self.recipe)
    }

    fn which(&self, jars: &[&Jar]) -> Error {
        let names: Vec<String> = jars.iter().map(|j| j.path.display().to_string()).collect();
        let e = Error::invalid(format!("Which is this project's plugin: {}?", names.join(", ")));
        e.with_hint(match self.name() {
            Some(_) => format!("Run {}, or name one with --plugin", self.anew),
            None => format!("Name it: {}", self.by_hand()),
        })
    }

    fn broken(&self, jar: &Path, why: &str) -> Error {
        let e = Error::invalid(format!("Propel Box can't use {}: {why}", jar.display()));
        e.with_hint(format!(
            "Put it right and run {}, or name one: {}",
            self.anew,
            self.by_hand()
        ))
    }

    fn not_built(&self, why: &str, build: &str) -> Error {
        let e = Error::not_found(format!("This project's plugin isn't built: {why}"));
        let below = below(self.dir);
        let Some(first) = below.first() else {
            return e.with_hint(format!(
                "Run {build}, or name the jar if it is elsewhere: {}",
                self.by_hand()
            ));
        };
        let names: Vec<String> = below.iter().map(|d| d.display().to_string()).collect();
        e.with_hint(format!(
            "There is one in {}: --recipe {} --project {}",
            names.join(", "),
            self.recipe,
            typed(first, self.os),
        ))
    }
}

/// The jar that `propel dev`'s last build of `dir` named, and when it did.
fn metadata(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    let file = dir.join(METADATA);
    let v: Value = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
    let since = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
    Some((under(dir, v.get("jarPath")?.as_str()?), since))
}

/// The folders in `dir` that have a built plugin: other projects of the same build.
fn below(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(here(dir))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| dir.join(e.file_name()))
        .filter(|d| libs(d).is_some_and(|l| !jars(&l).plugins.is_empty()))
        .collect();
    out.sort();
    out
}

/// The top of the build that `dir` is in: other projects of it can be in the plugin's jar.
fn top(dir: &Path) -> PathBuf {
    let mut up = upwards(dir).into_iter();
    let found = if is_maven(dir) {
        up.rfind(|d| has(d, &[MAVEN]))
    } else {
        up.find(|d| has(d, SETTINGS))
    };
    found.unwrap_or_else(|| dir.to_path_buf())
}

/// What a jar of the build in `top` is made of and that changed after `built`, the oldest first: the
/// `src` of every project but its tests, and whatever says how to build it.
fn newer(top: &Path, built: SystemTime) -> Vec<(SystemTime, PathBuf)> {
    let mut found = Vec::new();
    let mut todo = vec![(top.to_path_buf(), false)];
    while let Some((dir, in_src)) = todo.pop() {
        for e in std::fs::read_dir(here(&dir)).into_iter().flatten().flatten() {
            let (path, name) = (dir.join(e.file_name()), e.file_name());
            let name = name.to_string_lossy();
            let Ok(kind) = e.file_type() else { continue };
            // Hidden: tools' own, and editors' unsaved files.
            if name.starts_with('.') {
                continue;
            }
            // Of links only a `src` is followed, so none leads in circles.
            let src = !in_src && name == "src" && path.is_dir();
            if kind.is_dir() || src {
                let skipped = match &*name {
                    "node_modules" => true,
                    "build" | "target" => !in_src,
                    "test" => in_src && dir.ends_with("src"),
                    _ => false,
                };
                if !skipped {
                    todo.push((path, in_src || src));
                }
            } else if kind.is_file()
                && (in_src || is_script(&dir, &name))
                && let Ok(t) = e.metadata().and_then(|m| m.modified())
                && t > built
            {
                found.push((t, path));
            }
        }
    }
    found.sort();
    found
}

/// Whether the file `name` in `dir` says how to build something.
fn is_script(dir: &Path, name: &str) -> bool {
    [MAVEN, "gradle.properties"].contains(&name)
        || name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
        || (name.ends_with(".toml") && dir.ends_with("gradle"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::Ctx;
    use crate::plugins::tests::jar as zip;
    use crate::testkit::TestEnv;

    const TOML: &str = "[server]\ntype = \"paper@1.21.4\"\neula = true\n";

    /// Writes `text` to `path`, last changed `ago` seconds ago.
    fn put(path: &Path, text: &str, ago: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        aged(path, ago);
    }

    fn aged(path: &Path, ago: u64) {
        let f = std::fs::File::options().append(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(ago))
            .unwrap();
    }

    /// The jar of the plugin `name`, built `ago` seconds ago.
    fn plugin(path: &Path, name: &str, version: &str, ago: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let yml = format!("name: {name}\nversion: '{version}'\nmain: a.b.Main\n");
        zip(path, &[("plugin.yml", &yml), ("a/b/Main.class", "x")]);
        aged(path, ago);
    }

    /// A project of Gradle's in the current folder, built four minutes ago.
    fn project(t: &TestEnv) -> (Ctx, PathBuf) {
        let ctx = t.ctx();
        let dir = ctx.dir.clone();
        put(&dir.join("propel.toml"), TOML, 7200);
        put(&dir.join("build.gradle.kts"), "", 7200);
        put(&dir.join("gradlew"), "", 7200);
        put(&dir.join("src/main/java/a/b/Main.java"), "", 3600);
        plugin(&dir.join("build/libs/shop-1.0.jar"), "Shop", "1.0", 240);
        (ctx, dir)
    }

    /// `path` as a hint has it; where Windows' tests are, it needs quotes.
    fn hinted(path: &Path) -> String {
        typed(path, Os::Linux)
    }

    /// The recipe that the last build was asked for, and its uploads' names.
    fn asked(t: &TestEnv) -> String {
        let posts = t.engine.seen_of("POST /v1/snapshots");
        posts.last().expect("a build").body["recipe"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_project_is_its_recipe_and_its_plugin() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        let run = |args: &[&str]| t.run_with(&ctx, args);
        let (code, _, err) = run(&["start"]);
        assert_eq!(code, 0, "{err}");
        let jar = under(&dir, "build/libs/shop-1.0.jar");
        let (jar, toml) = (jar.display(), dir.join("propel.toml"));
        assert!(
            err.contains(&format!("Plugin  {jar} (this project's, built 4m0")),
            "{err}"
        );
        assert!(
            err.contains(&format!("Recipe  {} (this project's, changed 2h", toml.display())),
            "{err}"
        );
        assert!(!err.contains("newer than"), "{err}");
        assert!(asked(&t).contains("box-cli/plugins/0/shop-1.0.jar"));

        // The same snapshot as when all is said.
        let (code, _, err) = run(&[
            "start",
            "--recipe",
            toml.to_str().unwrap(),
            "--plugin",
            &jar.to_string(),
        ]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("cache hit") && !err.contains("this project's"),
            "{err}"
        );
        // The option, with its folder or without, and more plugins beside it.
        let here = dir.to_str().unwrap();
        for more in [
            &["--project"][..],
            &["--project", "."],
            &["--project", here],
            &["--project", "--name", "x"],
        ] {
            let mut args = vec!["start"];
            args.extend(more);
            let (code, _, err) = run(&args);
            assert_eq!(code, 0, "{more:?}: {err}");
            assert!(err.contains("cache hit"), "{more:?}: {err}");
        }
        assert_eq!(run(&["start", "--plugin", "modrinth:luckperms@5.5.71"]).0, 0);
        let recipe = asked(&t);
        assert!(
            recipe.contains("luckperms") && recipe.contains("shop-1.0.jar"),
            "{recipe}"
        );

        let (code, out, _) = run(&["run", "--exec", "list", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["project"]["plugin"]["name"], "Shop");
        assert_eq!(v["project"]["plugin"]["version"], "1.0");
        assert!(v["project"]["plugin"]["age_s"].as_u64().unwrap() >= 240);
        assert_eq!(v["project"]["changed_since"], Value::Null);
    }

    #[test]
    fn the_dev_table_makes_no_other_server() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        let toml = dir.join("propel.toml");
        let path = toml.to_str().unwrap();
        for args in [
            &["start"][..],
            &["start", "--project"],
            &["start", "--recipe", path],
            &["start", "purpur@1.21.4", "--project"],
            &["run", "--recipe", path, "--project", "--exec", "list"],
        ] {
            put(&toml, TOML, 60);
            assert_eq!(t.run_with(&ctx, args).0, 0);
            let without = asked(&t);
            for dev in ["port = 25580\nmode = \"swap\"", "of_a_newer_one = [{ a = 1 }]"] {
                put(&toml, &format!("{TOML}\n[dev]\n{dev}\n"), 60);
                let (code, _, err) = t.run_with(&ctx, args);
                assert_eq!(code, 0, "{args:?}: {err}");
                assert!(err.contains("cache hit"), "{args:?}: {err}");
                assert_eq!(asked(&t), without, "{args:?}");
            }
        }
        // What `snapshot` makes a saved server's recipe of.
        let store = crate::saved::Store::of(&ctx).unwrap();
        let boxes = t.engine.instances();
        assert!(!boxes.is_empty());
        for b in boxes {
            let kept = store.kept_recipe(b["snapshot_name"].as_str().unwrap()).unwrap();
            assert!(!kept.contains_key("dev"), "{kept:?}");
        }
    }

    #[test]
    fn a_server_or_a_recipe_goes_before_the_projects() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        // Alone, it is a clean server.
        let (code, _, err) = t.run_with(&ctx, &["start", "purpur@1.21.4", "--eula"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            !asked(&t).contains("shop") && !err.contains("this project's"),
            "{err}"
        );
        // With --project, its plugin runs on that server, with the rest of the recipe.
        let (code, _, err) = t.run_with(&ctx, &["start", "purpur@1.21.4", "--project"]);
        assert_eq!(code, 0, "{err}");
        assert!(asked(&t).contains("purpur@1.21.4") && asked(&t).contains("shop-1.0.jar"));
        // Another recipe in place of the project's, which then needs none.
        let other = dir.join("ci/other.toml");
        put(&other, &TOML.replace("1.21.4", "1.20.6"), 0);
        std::fs::remove_file(dir.join("propel.toml")).unwrap();
        let other = other.to_str().unwrap();
        let (code, _, err) = t.run_with(&ctx, &["start", "--project", "--recipe", other]);
        assert_eq!(code, 0, "{err}");
        assert!(asked(&t).contains("paper@1.20.6") && asked(&t).contains("shop-1.0.jar"));
        assert!(!err.contains("Recipe  ") && err.contains("Plugin  "), "{err}");
        // The order that the option's folder can't be told from a server in.
        let (code, _, err) = t.run_with(&ctx, &["start", "--project", "paper@1.21.4"]);
        assert_eq!(code, 14);
        assert!(
            err.contains("Name the server first: paper@1.21.4 --project"),
            "{err}"
        );
    }

    #[test]
    fn no_project() {
        let t = TestEnv::new();
        let (mut ctx, dir) = project(&t);
        let start = |ctx: &Ctx, args: &[&str]| {
            let (code, _, err) = t.run_with(ctx, args);
            assert_eq!(code, 14, "{err}");
            err
        };
        // In a folder below: none is taken, but named.
        ctx.dir = dir.join("src/main");
        let top = hinted(&dir);
        let err = start(&ctx, &["start"]);
        assert!(
            err.contains("Name a server") && err.contains(&format!("the project above: --project {top}\n")),
            "{err}"
        );
        let err = start(&ctx, &["start", "--project"]);
        assert!(err.contains("There is no propel.toml in "), "{err}");
        assert!(err.contains(&format!("above it: --project {top}")), "{err}");
        put(&ctx.dir.join("build.gradle"), "", 0);
        let err = start(&ctx, &["start", "--project"]);
        let recipe = hinted(&dir.join("propel.toml"));
        let hint = format!("above it: --recipe {} --project {}\n", recipe, hinted(&ctx.dir));
        assert!(err.contains(&hint), "{err}");
        // Nowhere.
        std::fs::remove_file(dir.join("propel.toml")).unwrap();
        ctx.dir = dir;
        assert!(start(&ctx, &["start"]).contains("Name a server"));
        assert!(start(&ctx, &["start", "--project"]).contains("'propel dev init' writes one"));
        let err = start(&ctx, &["start", "--project", "nope"]);
        assert!(err.contains("nope: no such folder"), "{err}");
        let err = start(&ctx, &["start", "--project", "src"]);
        assert!(
            err.contains("There is no propel.toml in ") && err.contains("src"),
            "{err}"
        );
        assert!(t.engine.seen_of("POST /v1/snapshots").is_empty());
    }

    #[test]
    fn a_plugin_that_is_not_built() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        std::fs::remove_dir_all(dir.join("build")).unwrap();
        let start = || {
            let (code, _, err) = t.run_with(&ctx, &["start"]);
            assert_eq!(code, 14, "{err}");
            err
        };
        let err = start();
        assert!(
            err.contains("plugin isn't built: no plugin jar in ") && err.contains("libs"),
            "{err}"
        );
        assert!(
            err.contains("'./gradlew build'") && err.contains("--recipe"),
            "{err}"
        );
        // Of a build of several projects, the one that has a plugin.
        plugin(&dir.join("paper/build/libs/shop.jar"), "Shop", "1.0", 0);
        let err = start();
        let (toml, paper) = (dir.join("propel.toml"), dir.join("paper"));
        let hint = format!("--recipe {} --project {}", hinted(&toml), hinted(&paper));
        assert!(err.contains(&hint), "{err}");
        let (toml, project) = (toml.to_str().unwrap(), paper.to_str().unwrap());
        let args = ["start", "--recipe", toml, "--project", project];
        assert_eq!(t.run_with(&ctx, &args).0, 0, "and that works");
        // The jar that dev's build names, but which isn't there: no older one in its place.
        plugin(&dir.join("build/libs/shop-1.0.jar"), "Shop", "1.0", 240);
        let meta = dir.join(METADATA);
        put(&meta, r#"{"jarPath": "build/libs/shop-1.1.jar"}"#, 60);
        std::fs::remove_dir_all(&paper).unwrap();
        let err = start();
        assert!(
            err.contains("shop-1.1.jar isn't there") && err.contains("'./gradlew clean build'"),
            "{err}"
        );
        // One that is no plugin.
        zip(&dir.join("build/libs/shop-1.1.jar"), &[("a", "")]);
        let err = start();
        assert!(
            err.contains("Propel Box can't use")
                && err.contains("shop-1.1.jar: it has no plugin.yml or no classes"),
            "{err}"
        );
    }

    /// Which jar it is with `--plugin`s `more`, and what it lacks; both by the file's name.
    fn found(dir: &Path, more: &[&Path]) -> Result<(String, Option<String>)> {
        let more: Vec<String> = more.iter().map(|p| p.display().to_string()).collect();
        let mut l = Layers {
            plugins: more.clone(),
            ..Layers::default()
        };
        let p = find(dir, &mut l, Os::Linux)?;
        assert_eq!(l.own, ["Shop"]);
        assert_eq!(l.plugins.len(), more.len() + usize::from(p.plugin.is_some()));
        let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_owned();
        let jar = p
            .plugin
            .map_or_else(|| PathBuf::from(p.instead.unwrap()), |j| j.path);
        Ok((name(&jar), p.changed.as_deref().map(name)))
    }

    fn which(dir: &Path) -> String {
        found(dir, &[]).unwrap().0
    }

    #[test]
    fn which_jar() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        let libs = under(&dir, "build/libs");
        // Sources have the descriptor too, but no classes; and a library.
        zip(
            &libs.join("shop-1.0-src.jar"),
            &[
                ("plugin.yml", "name: Shop\nversion: 1.1\nmain: a.b.Main\n"),
                ("a/b/Main.java", ""),
            ],
        );
        zip(&libs.join("shop-api-1.0.jar"), &[("a/Api.class", "")]);
        assert_eq!(which(&dir), "shop-1.0.jar");
        // Shadow's, although the plain one is newer.
        for whole in ["shop-1.0-shaded.jar", "shop-1.0-all.jar"] {
            plugin(&libs.join(whole), "Shop", "1.0", 250);
            assert_eq!(which(&dir), whole);
            std::fs::remove_file(libs.join(whole)).unwrap();
        }
        plugin(&libs.join("shop-1.0-all.jar"), "Shop", "1.0", 250);
        // The one that the build named.
        let named = r#"{"jarPath": "build/libs/shop-1.0.jar"}"#;
        put(&dir.join(METADATA), named, 230);
        assert_eq!(which(&dir), "shop-1.0.jar");
        // Not after a newer version was built without dev: then it isn't clear. Nor when both
        // have the same time, as from an archive.
        let new = libs.join("shop-1.1.jar");
        plugin(&new, "Shop", "1.1", 10);
        let same = std::fs::metadata(libs.join("shop-1.0.jar"))
            .unwrap()
            .modified()
            .unwrap();
        for time in [None, Some(same)] {
            if let Some(time) = time {
                let f = std::fs::File::options().append(true).open(&new).unwrap();
                f.set_modified(time).unwrap();
            }
            let e = found(&dir, &[]).unwrap_err();
            assert_eq!(e.exit_code(), 14);
            assert!(
                e.message.contains("shop-1.0.jar, ") && e.message.contains("shop-1.1.jar?"),
                "{e}"
            );
        }
        // As the hint says, --plugin decides, whatever its file is called.
        let elsewhere = t.dir.path().join("mine.jar");
        plugin(&elsewhere, "Shop", "2", 0);
        assert_eq!(found(&dir, &[&new]).unwrap().0, "shop-1.1.jar");
        assert_eq!(found(&dir, &[&elsewhere]).unwrap().0, "mine.jar");
        // The named one is gone and a plain one was built since: the old one with all in it isn't it.
        put(&dir.join(METADATA), r#"{"jarPath": "build/libs/gone.jar"}"#, 230);
        plugin(&libs.join("shop-1.0.jar"), "Shop", "1.0", 1);
        std::fs::remove_file(&new).unwrap();
        assert_eq!(which(&dir), "shop-1.0.jar");
        plugin(&libs.join("shop-1.0.jar"), "Shop", "1.0", 240);
        put(&dir.join(METADATA), named, 230);
        // An older version is just that.
        plugin(&new, "Shop", "0.9", 300);
        assert_eq!(which(&dir), "shop-1.0.jar");
    }

    #[test]
    fn a_jar_with_a_change_that_the_picked_one_lacks() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        let libs = under(&dir, "build/libs");
        let source = dir.join("src/main/java/a/b/Main.java");
        // The build names it differently now, with the same version: what dev built last is old.
        put(
            &dir.join(METADATA),
            r#"{"jarPath": "build/libs/shop-1.0.jar"}"#,
            230,
        );
        let renamed = libs.join("shop-paper-1.0.jar");
        plugin(&renamed, "Shop", "1.0", 100);
        plugin(&libs.join("original-shop-paper-1.0.jar"), "Shop", "1.0", 100);
        assert_eq!(which(&dir), "shop-1.0.jar", "nothing changed in between");
        aged(&source, 200);
        let e = found(&dir, &[]).unwrap_err();
        assert!(e.message.contains("shop-1.0.jar, ") && e.message.contains("shop-paper-1.0.jar?"));
        assert!(!e.message.contains("original"), "{e}");
        // Also when more has changed since.
        put(&dir.join("src/main/java/a/b/New.java"), "", 5);
        assert!(found(&dir, &[]).is_err());
        assert_eq!(found(&dir, &[&renamed]).unwrap().0, "shop-paper-1.0.jar");
        // Another plugin's jar is no answer to that.
        std::fs::remove_file(libs.join("original-shop-paper-1.0.jar")).unwrap();
        plugin(&renamed, "ShopTest", "1.0", 100);
        let old = ("shop-1.0.jar".to_owned(), Some("New.java".to_owned()));
        assert_eq!(found(&dir, &[]).unwrap(), old);

        // Without Shadow by now, or built by 'gradle jar': its old jar isn't the plugin.
        std::fs::remove_dir_all(dir.join("build")).unwrap();
        plugin(&libs.join("shop-1.0-all.jar"), "Shop", "1.0", 90000);
        plugin(&libs.join("shop-1.0.jar"), "Shop", "1.0", 1);
        let e = found(&dir, &[]).unwrap_err();
        assert!(e.message.contains("shop-1.0-all.jar, "), "{e}");
        // The old one can be right, when the change doesn't matter to it: both anew, none deleted.
        let hint = format!(
            "Run './gradlew clean build' in {}, or name one with --plugin",
            dir.display()
        );
        assert_eq!(e.hint.as_deref(), Some(hint.as_str()));
    }

    #[test]
    fn a_broken_jar_is_not_passed_over() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        let libs = under(&dir, "build/libs");
        let new = libs.join("shop-1.1.jar");
        let broken_is = |path: &Path, name: &str, version: &str, ago| {
            let yml = format!("name: {name}\nversion: '{version}'\nmain: a.b.Mian\n");
            zip(path, &[("plugin.yml", &yml), ("a/b/Main.class", "x")]);
            aged(path, ago);
        };
        let broken = |path: &Path, ago| broken_is(path, "Shop", "1.1", ago);
        let said = |why: &str| {
            let e = found(&dir, &[]).unwrap_err();
            assert_eq!(e.exit_code(), 14);
            let at = format!("Propel Box can't use {}: {why}", new.display());
            assert!(e.message.contains(&at), "{e}");
            let hint = e.hint.unwrap_or_default();
            let toml = dir.join("propel.toml");
            let name = format!("--recipe {} --plugin JAR", hinted(&toml));
            assert!(
                hint.contains("'./gradlew clean build'") && hint.contains(&name),
                "{hint}"
            );
        };
        broken(&new, 10);
        said("its main class a.b.Mian isn't in it");
        // One that is still being written.
        put(&new, "PK", 10);
        said("it is not a jar");
        // The one that dev's build names.
        put(
            &dir.join(METADATA),
            r#"{"jarPath": "build/libs/shop-1.1.jar"}"#,
            5,
        );
        said("it is not a jar");
        aged(&new, 9000);
        said("it is not a jar");
        std::fs::remove_file(dir.join(METADATA)).unwrap();
        // From before, it is nobody's.
        put(&new, "PK", 9000);
        assert_eq!(which(&dir), "shop-1.0.jar");
        broken(&new, 9000);
        assert_eq!(which(&dir), "shop-1.0.jar");
        // The only one.
        std::fs::remove_file(libs.join("shop-1.0.jar")).unwrap();
        said("its main class");
        // A plain jar whose classes are in another project's: Shadow's has them all.
        std::fs::remove_file(&new).unwrap();
        plugin(&libs.join("shop-1.0-all.jar"), "Shop", "1.0", 240);
        let plain = libs.join("shop-1.0.jar");
        broken_is(&plain, "Shop", "1.0", 239);
        assert_eq!(which(&dir), "shop-1.0-all.jar");
        // Nor is one of another plugin what is to be tried.
        broken_is(&libs.join("tests.jar"), "ShopTest", "1.1", 10);
        assert_eq!(which(&dir), "shop-1.0-all.jar");
        // But when a source changed in between, it is from a later build.
        put(&dir.join("src/main/java/a/b/Main.java"), "", 100);
        assert_eq!(which(&dir), "shop-1.0-all.jar");
        aged(&plain, 50);
        let e = found(&dir, &[]).unwrap_err();
        let at = format!("Propel Box can't use {}: its main", plain.display());
        assert!(e.message.contains(&at), "{e}");
    }

    #[test]
    fn a_change_anywhere_in_the_build() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        put(&dir.join("settings.gradle.kts"), "", 7200);
        let paper = dir.join("paper");
        plugin(&paper.join("build/libs/shop.jar"), "Shop", "1.0", 240);
        put(&paper.join("propel.toml"), TOML, 0);
        put(&dir.join("core/src/build/C.java"), "", 7200);
        for (file, counts) in [
            ("core/src/main/java/a/C.java", true),
            ("core/src/main/java/a/build/target/C.java", true),
            ("modules/deep/src/main/resources/x.txt", true),
            ("buildSrc/src/main/kotlin/x.gradle.kts", true),
            ("build.gradle.kts", true),
            ("paper/build.gradle", true),
            ("settings.gradle.kts", true),
            ("gradle.properties", true),
            ("gradle/libs.versions.toml", true),
            // Not in a jar.
            ("core/src/test/java/a/T.java", false),
            ("core/build/generated/src/main/java/G.java", false),
            ("web/node_modules/x/src/index.js", false),
            ("core/src/main/java/a/.C.java.swp", false),
            (".gradle/src/x", false),
            ("run/config/paper.toml", false),
            ("README.md", false),
        ] {
            put(&dir.join(file), "", 10);
            let name = Path::new(file).file_name().unwrap().to_str().unwrap();
            for project in [&dir, &paper] {
                let changed = found(project, &[]).unwrap().1;
                assert_eq!(changed.as_deref(), counts.then_some(name), "{file}");
            }
            aged(&dir.join(file), 7200);
        }
        // Maven's, up to the topmost.
        for f in ["settings.gradle.kts", "build.gradle.kts", "paper/build.gradle"] {
            std::fs::remove_file(dir.join(f)).unwrap();
        }
        plugin(&paper.join("target/shop.jar"), "Shop", "1.0", 240);
        put(&paper.join("pom.xml"), "", 7200);
        put(&dir.join("pom.xml"), "", 10);
        assert_eq!(found(&paper, &[]).unwrap().1.as_deref(), Some("pom.xml"));
    }

    #[cfg(unix)]
    #[test]
    fn sources_through_a_link() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        let shared = t.dir.path().join("shared");
        put(&shared.join("main/java/New.java"), "", 5);
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        std::os::unix::fs::symlink(&shared, dir.join("src")).unwrap();
        std::os::unix::fs::symlink(&dir, shared.join("circle")).unwrap();
        put(&dir.join("notes.txt"), "", 1);
        assert_eq!(found(&dir, &[]).unwrap().1.as_deref(), Some("New.java"));
        // A project reached through one is in the build where it really is.
        put(&dir.join("settings.gradle"), "", 1);
        std::fs::create_dir(dir.join("paper")).unwrap();
        let link = t.dir.path().join("link");
        std::os::unix::fs::symlink(dir.join("paper"), &link).unwrap();
        assert_eq!(top(&link), link.join(".."));
        assert_eq!(top(&dir.join("paper")), dir);
    }

    #[test]
    fn a_plugin_named_beside_the_projects_own_goes_first() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        let mine = dir.join("try/shop.jar");
        plugin(&mine, "Shop", "2", 0);
        let (code, _, err) = t.run_with(&ctx, &["start", "--plugin", mine.to_str().unwrap()]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("(--plugin, in place of this project's own)"),
            "{err}"
        );
        assert!(!asked(&t).contains("shop-1.0.jar"), "{}", asked(&t));

        // Another plugin that the build makes is one more, when it is known which is the project's.
        let tests = dir.join("build/libs/shop-1.0-test.jar");
        plugin(&tests, "ShopTest", "1.0", 230);
        let meta = dir.join(METADATA);
        put(&meta, r#"{"jarPath": "build/libs/shop-1.0.jar"}"#, 230);
        let args = ["start", "--plugin", tests.to_str().unwrap()];
        let (code, _, err) = t.run_with(&ctx, &args);
        assert_eq!(code, 0, "{err}");
        let both = asked(&t);
        assert!(
            both.contains("shop-1.0.jar") && both.contains("shop-1.0-test.jar"),
            "{both}"
        );
        assert_eq!(found(&dir, &[&mine]).unwrap().0, "shop.jar");
        // When it isn't, --plugin can't say it either; the hint is what works.
        std::fs::remove_file(meta).unwrap();
        let (code, _, err) = t.run_with(&ctx, &args);
        let toml = dir.join("propel.toml");
        let hint = format!("Name it: --recipe {} --plugin JAR", hinted(&toml));
        assert!(code == 14 && err.contains(&hint), "{err}");
    }

    #[test]
    fn mavens_jars() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        std::fs::remove_file(dir.join("build.gradle.kts")).unwrap();
        put(&dir.join("pom.xml"), "", 7200);
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 14);
        assert!(err.contains("target") && err.contains("'mvn package'"), "{err}");
        plugin(&dir.join("target/original-shop.jar"), "Shop", "1.0", 9);
        plugin(&dir.join("target/shop.jar"), "Shop", "1.0", 9);
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 0, "{err}");
        let jar = under(&dir, "target/shop.jar");
        assert!(err.contains(&jar.display().to_string()), "{err}");
    }

    #[test]
    fn an_old_jar_is_said() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        put(&dir.join("src/test/java/T.java"), "", 5);
        assert!(!t.run_with(&ctx, &["start"]).2.contains("newer than"));
        put(&dir.join("src/main/resources/plugin.yml"), "", 20);
        put(&dir.join("src/main/java/a/New.java"), "", 10);
        let (code, _, err) = t.run_with(&ctx, &["start", "-q"]);
        assert_eq!(code, 0);
        assert!(err.contains("New.java is newer than the plugin"), "{err}");
        assert!(err.contains("Run './gradlew build'"), "{err}");
        let (_, out, _) = t.run_with(&ctx, &["start", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(
            v["project"]["changed_since"]
                .as_str()
                .unwrap()
                .ends_with("New.java")
        );
    }

    #[test]
    fn the_recipes_own_plugin_is_left_out() {
        let t = TestEnv::new();
        let (ctx, dir) = project(&t);
        let toml = |plugins: &str| {
            put(
                &dir.join("propel.toml"),
                &format!("plugins = {plugins}\n{TOML}"),
                0,
            )
        };
        plugin(&dir.join("libs/shop-0.9.jar"), "Shop", "0.9", 0);
        plugin(&dir.join("libs/eco.jar"), "Eco", "3", 0);
        plugin(&dir.join("old/shop.jar"), "Shop", "0.8", 0);
        toml(r#"["old/shop.jar", "libs", "modrinth:luckperms@5.5.71"]"#);
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 0, "{err}");
        for p in ["old/shop.jar", "libs/shop-0.9.jar"] {
            assert!(
                err.contains(&format!(
                    "{p} in the recipe is left out: this project's own build"
                )),
                "{err}"
            );
        }
        let recipe = asked(&t);
        assert!(!recipe.contains("old/"), "{recipe}");
        assert!(
            recipe.contains("luckperms") && recipe.contains("libs"),
            "{recipe}"
        );
        let body = &t.engine.seen_of("POST /v1/snapshots")[0].body.to_string();
        assert!(
            body.contains("eco.jar") && !body.contains("shop-0.9.jar"),
            "{body}"
        );
        // A published version of it, which only the runtime can look into: once, for a new build.
        let jar = |name: &str| {
            let p = dir.join("published.jar");
            plugin(&p, name, "0.9", 0);
            std::fs::read(p).unwrap()
        };
        let url = json!({"url": "https://example.org/s.jar", "sha256": "ab"});
        t.engine.publish(&json!("modrinth:shop@0.9"), jar("Shop"));
        t.engine
            .publish(&json!("modrinth:luckperms@5.5.71"), jar("LuckPerms"));
        t.engine.publish(&url, jar("Shop"));
        toml(
            r#"["modrinth:shop@0.9", "modrinth:luckperms@5.5.71",
                {source = "url", url = "https://example.org/s.jar", sha256 = "ab"}]"#,
        );
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 0, "{err}");
        for p in ["modrinth:shop@0.9", "https://example.org/s.jar"] {
            assert!(
                err.contains(&format!(
                    "{p} in the recipe is left out: this project's own build"
                )),
                "{err}"
            );
        }
        let recipe = asked(&t);
        assert!(
            !recipe.contains("shop@") && !recipe.contains("example.org") && recipe.contains("luckperms"),
            "{recipe}"
        );
        toml(r#"["modrinth:luckperms@5.5.71", "libs"]"#);
        let looks = || t.engine.seen_of("POST /v1/plugins/resolve").len();
        let before = looks();
        for _ in 0..2 {
            assert_eq!(t.run_with(&ctx, &["start"]).0, 0);
        }
        assert_eq!(looks(), before + 1);
        // What it can't find is the build's to say.
        toml(r#"["modrinth:nope@1"]"#);
        assert_eq!(t.run_with(&ctx, &["start"]).0, 0);
        assert!(asked(&t).contains("nope@1"));
        toml(r#"["old/shop.jar"]"#);
        // With --recipe alone nothing is anybody's own.
        let file = dir.join("propel.toml");
        assert_eq!(
            t.run_with(&ctx, &["start", "--recipe", file.to_str().unwrap()]).0,
            0
        );
        assert!(asked(&t).contains("old/shop.jar"));
    }

    #[test]
    fn a_folder_that_nothing_builds_is_its_recipe() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        put(&ctx.dir.join("propel.toml"), TOML, 0);
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Plugin  none: there is no Gradle or Maven"), "{err}");
        // `target` is also what others call their folder, but a plugin in it counts.
        put(&ctx.dir.join("target/debug/x"), "", 0);
        assert!(t.run_with(&ctx, &["start"]).2.contains("Plugin  none"));
        plugin(&ctx.dir.join("target/shop.jar"), "Shop", "1.0", 60);
        put(&ctx.dir.join("src/lib.rs"), "", 0);
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 0, "{err}");
        let jar = under(&ctx.dir, "target/shop.jar");
        assert!(err.contains(&format!("Plugin  {}", jar.display())), "{err}");
        assert!(err.contains("Run what builds it if you haven't since"), "{err}");
        // A mod's or a proxy plugin's project isn't one of ours to find the jar in.
        put(&ctx.dir.join("build.gradle"), "", 0);
        put(
            &ctx.dir.join("propel.toml"),
            "[server]\ntype = \"velocity@3.4.0\"\n",
            0,
        );
        let (code, _, err) = t.run_with(&ctx, &["start"]);
        assert_eq!(code, 14);
        assert!(
            err.contains("server is velocity") && err.contains("--plugin JAR"),
            "{err}"
        );
    }

    #[test]
    fn hints_can_be_typed() {
        let p = Path::new;
        assert_eq!(typed(p(""), Os::Linux), ".");
        assert_eq!(typed(p("a/b-1_0.jar"), Os::Linux), "a/b-1_0.jar");
        assert_eq!(typed(p("my plugin's"), Os::MacOs), r"'my plugin'\''s'");
        assert_eq!(typed(p(r"..\paper"), Os::Windows), r"..\paper");
        assert_eq!(typed(p(r"C:\my plugin"), Os::Windows), r#""C:\my plugin""#);

        // Short from where the user is, whatever that folder is called in full.
        assert_eq!(upwards(p(""))[..3], [p(""), p(".."), &under(p(".."), "..")]);
        assert_eq!(upwards(p("src"))[..3], [p("src"), p(""), p("..")]);

        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.dir = ctx.dir.join("my plugin");
        put(&ctx.dir.join("propel.toml"), TOML, 0);
        put(&ctx.dir.join("build.gradle"), "", 0);
        let toml = ctx.dir.join("propel.toml");
        let (_, _, err) = t.run_with(&ctx, &["start"]);
        let hint = format!(
            "Run 'gradle build' in {}, or name the jar if it is elsewhere: --recipe '{}' --plugin JAR\n",
            ctx.dir.display(),
            toml.display()
        );
        assert!(err.contains(&hint), "{err}");
        plugin(&ctx.dir.join("on paper/build/libs/x.jar"), "Shop", "1.0", 0);
        let (_, _, err) = t.run_with(&ctx, &["start"]);
        let hint = format!(
            "--recipe '{}' --project '{}'\n",
            toml.display(),
            ctx.dir.join("on paper").display()
        );
        assert!(err.contains(&hint), "{err}");
        ctx.dir = ctx.dir.join("on paper");
        let (_, _, err) = t.run_with(&ctx, &["start"]);
        assert!(
            err.contains(&format!("--project '{}'\n", toml.parent().unwrap().display())),
            "{err}"
        );
    }

    #[test]
    fn what_builds_it() {
        let d = tempfile::tempdir().unwrap();
        let paper = d.path().join("paper");
        std::fs::create_dir_all(&paper).unwrap();
        let at = format!(" in {}", paper.display());
        assert_eq!(build_command(&paper, Os::Linux, false), "what builds it");
        put(&paper.join("build.gradle"), "", 0);
        assert_eq!(
            build_command(&paper, Os::Linux, false),
            format!("'gradle build'{at}")
        );
        put(&d.path().join("gradlew"), "", 0);
        assert_eq!(
            build_command(&paper, Os::Linux, false),
            format!("'../gradlew build'{at}")
        );
        assert_eq!(
            build_command(&paper, Os::Windows, false),
            format!("'.\\..\\gradlew build'{at}")
        );
        assert_eq!(
            build_command(&paper, Os::Linux, true),
            format!("'../gradlew clean build'{at}")
        );
        std::fs::remove_file(paper.join("build.gradle")).unwrap();
        put(&paper.join("pom.xml"), "", 0);
        put(&paper.join("mvnw"), "", 0);
        assert_eq!(
            build_command(&paper, Os::MacOs, false),
            format!("'./mvnw package'{at}")
        );
    }
}
