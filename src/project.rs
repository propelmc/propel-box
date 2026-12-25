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
//! **Which jar** ([`pick`]): plugin jars are those in `build/libs` (Maven: `target`) with a descriptor
//! whose main class is in them, which leaves sources out. Of a plain jar and the one with everything in
//! it (`-all`, `-shaded`; Maven's `original-…`), the latter. `build/propel/metadata.json`, which
//! `propel dev`'s builds write, names the jar, whether or not that was built: it counts unless a
//! newer jar of another version says that it is from before. Anything that isn't clear is an error with the
//! names: an old plugin is never taken without a word. A `--plugin` that is the same plugin (by its
//! name) goes before the project's.
//!
//! **Old jars:** a source file or build script newer than the jar is a warning, no error. Gradle
//! leaves a jar alone when nothing in it changes, so it can't be sure. Propel Box builds nothing.
//!
//! A folder with a `propel.toml` that nothing builds has no plugin; it is its recipe alone.

use crate::ctx::Os;
use crate::error::{Error, Result};
use crate::plugins::{self, Descriptor};
use crate::recipe::{self, Layers};
use crate::ui::Ui;
use crate::units;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const RECIPE: &str = "propel.toml";
const METADATA: &str = "build/propel/metadata.json";
const GRADLE: &[&str] = &[
    "build.gradle.kts",
    "build.gradle",
    "settings.gradle.kts",
    "settings.gradle",
];
const MAVEN: &str = "pom.xml";

/// A plugin jar.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Jar {
    path: PathBuf,
    built: SystemTime,
    descriptor: Descriptor,
}

/// What a project gives to a server.
#[derive(Debug, Clone)]
pub struct Project {
    dir: PathBuf,
    /// Its `propel.toml`, unless `--recipe` names another.
    recipe: Option<PathBuf>,
    plugin: Option<Jar>,
    /// The `--plugin` that is there in place of the project's.
    instead: Option<String>,
    /// A source newer than the plugin.
    changed: Option<PathBuf>,
    build: String,
}

/// The project in `dir` (the current folder: empty), put into `layers`.
pub fn find(dir: &Path, layers: &mut Layers, os: Os) -> Result<Project> {
    let shown = |p: &Path| p.display().to_string();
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
                let option = format!("--project {}", shown(dir));
                let recipe = shown(&p.join(RECIPE));
                format!("Take the one above it: --recipe {recipe} {}", option.trim_end())
            }
            Some(p) => format!("The project is above it: --project {}", shown(&p)),
            None => "'propel dev init' writes one, or name a server (paper@1.21.4)".to_owned(),
        }));
    }
    if let Some(r) = &recipe {
        layers.recipe = Some(r.clone());
    }
    let mut project = Project {
        dir: dir.to_path_buf(),
        recipe,
        plugin: None,
        instead: None,
        changed: None,
        build: build_command(dir, os),
    };
    if !["build/libs", "target"].iter().any(|d| dir.join(d).is_dir()) && !is_built(dir) {
        return Ok(project);
    }
    let software = recipe::software(layers)?;
    if !matches!(software.as_str(), "paper" | "purpur" | "folia") {
        return Err(Error::invalid(format!(
            "Propel Box finds the built plugins of Paper projects, and this one's server is {software}"
        ))
        .with_hint("Name the jar: --recipe propel.toml --plugin JAR"));
    }

    let given = given(&layers.plugins);
    let jars = plugin_jars(&libs(dir));
    let same = |name: &str| given.iter().find(|(_, n)| n == name).map(|(p, _)| p.clone());
    // Before anything about the project's own can be unclear.
    if let Some((jar, p)) = jars.iter().find_map(|j| same(&j.descriptor.name).map(|p| (j, p))) {
        layers.own = Some(jar.descriptor.name.clone());
        project.instead = Some(p);
        return Ok(project);
    }
    let jar = pick(dir, jars, &project.build)?;
    if let Some(p) = same(&jar.descriptor.name) {
        layers.own = Some(jar.descriptor.name);
        project.instead = Some(p);
        return Ok(project);
    }
    layers.own = Some(jar.descriptor.name.clone());
    layers.plugins.insert(0, shown(&jar.path));
    project.changed = newer_source(dir, jar.built);
    project.plugin = Some(jar);
    Ok(project)
}

impl Project {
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
                "path": j.path, "name": j.descriptor.name, "version": j.descriptor.version,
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

/// `rel`, written with `/`, in `dir`: in this system's way, as it is shown.
fn under(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(dir.to_path_buf(), |p, part| p.join(part))
}

fn age(t: SystemTime) -> Duration {
    // In whole seconds, as every age is said.
    Duration::from_secs(t.elapsed().unwrap_or_default().as_secs())
}

/// Whether Gradle or Maven builds `dir`.
fn is_built(dir: &Path) -> bool {
    GRADLE.iter().any(|f| dir.join(f).is_file()) || dir.join(MAVEN).is_file()
}

fn is_maven(dir: &Path) -> bool {
    dir.join(MAVEN).is_file() && !GRADLE.iter().any(|f| dir.join(f).is_file())
}

/// Where `dir`'s build puts its jars.
fn libs(dir: &Path) -> PathBuf {
    under(dir, if is_maven(dir) { "target" } else { "build/libs" })
}

/// The folder above `dir` that has a `propel.toml`.
pub fn above(dir: &Path) -> Option<PathBuf> {
    let dir = here(dir).canonicalize().ok()?;
    let found = dir.ancestors().skip(1).find(|d| d.join(RECIPE).is_file())?;
    Some(found.to_path_buf())
}

/// What builds `dir`'s plugin, quoted: `'./gradlew build' in paper`.
fn build_command(dir: &Path, os: Os) -> String {
    let (wrapper, tool, task) = if is_maven(dir) {
        ("mvnw", "mvn", "package")
    } else {
        ("gradlew", "gradle", "build")
    };
    // A build of several projects has it at the top.
    let up = here(dir).canonicalize().ok().and_then(|d| {
        let n = d.ancestors().position(|d| d.join(wrapper).is_file())?;
        Some("../".repeat(n))
    });
    let program = match up {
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

/// The local jars that `--plugin` names, with their plugins' names.
fn given(plugins: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for p in plugins {
        for (jar, _) in recipe::jars(Path::new(p), "--plugin", None).unwrap_or_default() {
            if let Some(d) = plugins::describe(&jar) {
                out.push((p.clone(), d.name));
            }
        }
    }
    out
}

/// The plugin jars in `libs`, by name, without those that another one has all of.
fn plugin_jars(libs: &Path) -> Vec<Jar> {
    let found: Vec<Jar> = recipe::jars(libs, "", None)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(path, _)| jar(path))
        .collect();
    let stem = |j: &Jar| {
        j.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let stems: Vec<String> = found.iter().map(stem).collect();
    let has = |s: String| stems.contains(&s);
    found
        .into_iter()
        .filter(|j| {
            let s = stem(j);
            let whole = has(format!("{s}-all")) || has(format!("{s}-shaded"));
            let original = s.strip_prefix("original-").is_some_and(|s| has(s.to_owned()));
            !whole && !original
        })
        .collect()
}

fn jar(path: PathBuf) -> Option<Jar> {
    let descriptor = plugins::describe(&path)?;
    let built = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
    Some(Jar {
        path,
        built,
        descriptor,
    })
}

/// The one of `jars` that is `dir`'s plugin (module doc).
fn pick(dir: &Path, mut jars: Vec<Jar>, build: &str) -> Result<Jar> {
    if let Some((said, since)) = metadata(dir) {
        match jar(said.clone()) {
            Some(j) => {
                let version = &j.descriptor.version;
                if !jars
                    .iter()
                    .any(|o| o.built > j.built && o.descriptor.version != *version)
                {
                    return Ok(j);
                }
            }
            None if said.is_file() => {
                return Err(Error::invalid(format!(
                    "{} has no plugin.yml that names a plugin and its main class",
                    said.display()
                ))
                .with_hint("Name the jar: --recipe propel.toml --plugin JAR"));
            }
            // Named, but not built since: an older one isn't it.
            None => {
                jars.retain(|j| j.built > since);
                if jars.is_empty() {
                    return Err(not_built(dir, &format!("{} isn't there", said.display()), build));
                }
            }
        }
    }
    match jars.len() {
        0 => {
            let why = format!("no plugin jar in {}", libs(dir).display());
            Err(not_built(dir, &why, build))
        }
        1 => Ok(jars.remove(0)),
        _ => {
            let names: Vec<String> = jars.iter().map(|j| j.path.display().to_string()).collect();
            Err(
                Error::invalid(format!("Which is this project's plugin: {}?", names.join(", ")))
                    .with_hint("Delete the old ones, or name one with --plugin"),
            )
        }
    }
}

/// The jar that `propel dev`'s last build of `dir` named, and when it did.
fn metadata(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    let file = dir.join(METADATA);
    let v: Value = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
    let since = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
    Some((under(dir, v.get("jarPath")?.as_str()?), since))
}

fn not_built(dir: &Path, why: &str, build: &str) -> Error {
    let e = Error::not_found(format!("This project's plugin isn't built: {why}"));
    let below = below(dir);
    let Some(first) = below.first() else {
        return e.with_hint(format!(
            "Run {build}, or take the server alone with --recipe {}",
            dir.join(RECIPE).display()
        ));
    };
    e.with_hint(format!(
        "There is one in {}: --recipe {} --project {first}",
        below.join(", "),
        dir.join(RECIPE).display(),
    ))
}

/// The folders in `dir` that have a built plugin: other projects of the same build.
fn below(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(here(dir))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| dir.join(e.file_name()))
        .filter(|d| !plugin_jars(&libs(d)).is_empty())
        .map(|d| d.display().to_string())
        .collect();
    out.sort();
    out
}

/// The newest of `dir`'s sources and build scripts, if it is newer than `built`. Tests aren't in a jar.
fn newer_source(dir: &Path, built: SystemTime) -> Option<PathBuf> {
    let mut todo = vec![dir.join("src")];
    todo.extend(GRADLE.iter().chain(&[MAVEN]).map(|f| dir.join(f)));
    let tests = dir.join("src/test");
    let mut newest = None;
    while let Some(p) = todo.pop() {
        // Of a link itself, so none leads in circles.
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if m.is_dir() && p != tests {
            todo.extend(
                std::fs::read_dir(&p)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        } else if m.is_file()
            && let Ok(t) = m.modified()
            && t > built
            && newest.as_ref().is_none_or(|(n, _)| t > *n)
        {
            newest = Some((t, p));
        }
    }
    newest.map(|(_, p)| p)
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
        let top = dir.canonicalize().unwrap().display().to_string();
        let err = start(&ctx, &["start"]);
        assert!(
            err.contains("Name a server") && err.contains(&format!("run it in {top}")),
            "{err}"
        );
        let err = start(&ctx, &["start", "--project"]);
        assert!(err.contains("There is no propel.toml in "), "{err}");
        assert!(err.contains(&format!("above it: --project {top}")), "{err}");
        put(&ctx.dir.join("build.gradle"), "", 0);
        let err = start(&ctx, &["start", "--project"]);
        let recipe = under(Path::new(&top), "propel.toml");
        let hint = format!(
            "above it: --recipe {} --project {}\n",
            recipe.display(),
            ctx.dir.display()
        );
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
        let hint = format!("--recipe {} --project {}", toml.display(), paper.display());
        assert!(err.contains(&hint), "{err}");
        let args = hint.split(' ');
        let args: Vec<&str> = ["start"].into_iter().chain(args).collect();
        assert_eq!(t.run_with(&ctx, &args).0, 0, "and that works");
        // The jar that dev's build names, but which isn't there: no older one in its place.
        plugin(&dir.join("build/libs/shop-1.0.jar"), "Shop", "1.0", 240);
        let meta = dir.join(METADATA);
        put(&meta, r#"{"jarPath": "build/libs/shop-1.1.jar"}"#, 60);
        std::fs::remove_dir_all(&paper).unwrap();
        let err = start();
        assert!(err.contains("shop-1.1.jar isn't there"), "{err}");
        // One that is no plugin.
        put(&dir.join("build/libs/shop-1.1.jar"), "x", 60);
        assert!(start().contains("no plugin.yml that names a plugin"));
    }

    #[test]
    fn which_jar() {
        let t = TestEnv::new();
        let (_, dir) = project(&t);
        let libs = dir.join("build/libs");
        let find = |more: &[&str]| {
            let mut l = Layers {
                plugins: more.iter().map(|s| (*s).to_owned()).collect(),
                ..Layers::default()
            };
            let p = find(&dir, &mut l, Os::Linux)?;
            assert_eq!(l.own.as_deref(), Some("Shop"));
            assert_eq!(l.plugins.len(), 1.max(more.len()));
            let j = p
                .plugin
                .map(|j| j.path.file_name().unwrap().to_str().unwrap().to_owned());
            Ok::<_, Error>(j.or(p.instead).unwrap())
        };
        // Sources have the descriptor too, but no main class; and a library.
        zip(
            &libs.join("shop-1.0-sources.jar"),
            &[
                ("plugin.yml", "name: Shop\nmain: a.b.Main\n"),
                ("a/b/Main.java", ""),
            ],
        );
        zip(&libs.join("shop-api-1.0.jar"), &[("a/Api.class", "")]);
        assert_eq!(find(&[]).unwrap(), "shop-1.0.jar");
        // Shadow's, although the plain one is newer.
        plugin(&libs.join("shop-1.0-all.jar"), "Shop", "1.0", 250);
        assert_eq!(find(&[]).unwrap(), "shop-1.0-all.jar");
        // The one that the build named.
        put(
            &dir.join(METADATA),
            r#"{"jarPath": "build/libs/shop-1.0.jar"}"#,
            230,
        );
        assert_eq!(find(&[]).unwrap(), "shop-1.0.jar");
        // Not after a newer version was built without dev: then it isn't clear.
        let new = libs.join("shop-1.1.jar");
        plugin(&new, "Shop", "1.1", 10);
        let e = find(&[]).unwrap_err();
        assert_eq!(e.exit_code(), 14);
        assert!(
            e.message.contains("shop-1.0-all.jar, ") && e.message.contains("shop-1.1.jar"),
            "{e}"
        );
        // As the hint says, --plugin decides, whatever its file is called.
        let elsewhere = t.dir.path().join("mine.jar");
        plugin(&elsewhere, "Shop", "2", 0);
        for p in [&new, &elsewhere] {
            let p = p.to_str().unwrap();
            assert_eq!(find(&[p]).unwrap(), p);
        }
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
                err.contains(&format!("{p} in the recipe is this project's own plugin")),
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
    fn what_builds_it() {
        let d = tempfile::tempdir().unwrap();
        let paper = d.path().join("paper");
        std::fs::create_dir_all(&paper).unwrap();
        let at = format!(" in {}", paper.display());
        assert_eq!(build_command(&paper, Os::Linux), format!("'gradle build'{at}"));
        put(&d.path().join("gradlew"), "", 0);
        assert_eq!(
            build_command(&paper, Os::Linux),
            format!("'../gradlew build'{at}")
        );
        assert_eq!(
            build_command(&paper, Os::Windows),
            format!("'.\\..\\gradlew build'{at}")
        );
        put(&paper.join("pom.xml"), "", 0);
        put(&paper.join("mvnw"), "", 0);
        assert_eq!(build_command(&paper, Os::MacOs), format!("'./mvnw package'{at}"));
    }
}
