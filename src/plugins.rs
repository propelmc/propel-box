//! What a plugin jar says about its first start, for the automatic `snapshot.bake = false`.
//!
//! A snapshot built without the bake boot (a single-boot build) starts the server once, offline:
//! fine for a plugin that downloads nothing as it first starts, broken for one that does. Paper
//! downloads a plugin's `libraries:` (`plugin.yml`, `paper-plugin.yml`) and runs a
//! `paper-plugin.yml` `loader:` or `bootstrapper:` that may fetch anything, so a jar declaring
//! any of them keeps the bake. [`inspect`] reads only the jar's descriptor, as plain lines: a
//! top-level key starts at column 0 (indented, list and comment lines are skipped; a key may be
//! quoted; a UTF-8 byte-order mark is ignored); `libraries: []` declares nothing. Anything it
//! can't read or recognise is [`Verdict::Unknown`], which also keeps the bake: a jar that isn't a
//! zip, a descriptor it can't open (encrypted, an unsupported compression) or that isn't UTF-8,
//! one larger than [`LIMIT`], flow-style YAML (`{name: …}`), or none at all. An uncertain jar never
//! risks a broken snapshot, it only costs one boot.

use std::io::{Read, Seek};
use std::path::Path;

/// Largest descriptor read.
pub const LIMIT: u64 = 1 << 20;

/// Where a plugin says what it is; Paper reads the first that is there.
const DESCRIPTORS: &[&str] = &["paper-plugin.yml", "plugin.yml"];

/// The descriptor keys that make Paper fetch or run something as a plugin first starts.
const KEYS: &[&str] = &["libraries", "loader", "bootstrapper"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A Paper or Bukkit plugin that downloads nothing as it starts.
    Plain,
    /// Declares what Paper downloads or runs at start (the key).
    Downloads(&'static str),
    /// Not readable as a plugin (why).
    Unknown(String),
}

/// Which plugin a jar is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// As the server calls it: with `_` for each space.
    pub name: String,
    pub version: Option<String>,
}

/// A jar that should be a plugin, but none that can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub why: String,
    /// Which one it should be, if it says so.
    pub is: Option<Descriptor>,
}

/// The plugin that `jar` is. `None`: it is none, as it has no descriptor or, like a jar of sources, no
/// classes.
pub fn describe(jar: &Path) -> Result<Option<Descriptor>, Broken> {
    let unread = |e: std::io::Error| Broken {
        why: e.to_string(),
        is: None,
    };
    describe_in(std::fs::File::open(jar).map_err(unread)?)
}

/// [`describe`] for a jar's bytes.
pub fn describe_in(jar: impl Read + Seek) -> Result<Option<Descriptor>, Broken> {
    let broken = |why: String, is| Broken { why, is };
    let mut z = zip::ZipArchive::new(jar).map_err(|e| broken(format!("it is not a jar ({e})"), None))?;
    let Some(name) = DESCRIPTORS.iter().find(|n| z.index_for_name(n).is_some()) else {
        return Ok(None);
    };
    if !z.file_names().any(|n| n.is_ok_and(|n| n.ends_with(".class"))) {
        return Ok(None);
    }
    let mut text = String::new();
    let read = (z.by_name(name).map_err(|e| e.to_string()))
        .and_then(|f| f.take(LIMIT).read_to_string(&mut text).map_err(|e| e.to_string()));
    read.map_err(|e| broken(format!("its {name} can't be read ({e})"), None))?;
    if is_flow(&text) {
        let why = format!("its {name} is in flow style ({{…}}), and only one key a line can be read");
        return Err(broken(why, None));
    }
    let value = |key| {
        let (_, v) = keys(&text).find(|(k, _)| *k == key)?;
        let v = v.trim_matches(['"', '\'']);
        (!v.is_empty()).then(|| v.to_owned())
    };
    let plugin = value("name").ok_or_else(|| broken(format!("its {name} has no name"), None))?;
    let is = Descriptor {
        name: plugin.replace(' ', "_"),
        version: value("version"),
    };
    let Some(main) = value("main") else {
        return Err(broken(format!("its {name} names no main class"), Some(is)));
    };
    if z.index_for_name(&format!("{}.class", main.replace('.', "/")))
        .is_none()
    {
        return Err(broken(format!("its main class {main} isn't in it"), Some(is)));
    }
    Ok(Some(is))
}

/// What the plugin in `jar` is called, if it is one that can be read.
pub fn name(jar: &Path) -> Option<String> {
    describe(jar).ok().flatten().map(|d| d.name)
}

/// The `id` of the Fabric mod in `jar`, if it is one that can be read.
pub fn mod_id(jar: &Path) -> Option<String> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(jar).ok()?).ok()?;
    let mut text = String::new();
    let mut f = z.by_name("fabric.mod.json").ok()?.take(LIMIT);
    f.read_to_string(&mut text).ok()?;
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    v["id"].as_str().map(str::to_owned)
}

/// Whether a descriptor is written as `{name: …}`, which [`keys`] can't read.
fn is_flow(yaml: &str) -> bool {
    let first = yaml
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && *l != "---");
    first.is_some_and(|l| l.starts_with('{'))
}

/// A descriptor's top-level keys, each with what is on its line but a comment.
fn keys(yaml: &str) -> impl Iterator<Item = (&str, &str)> {
    let yaml = yaml.strip_prefix('\u{feff}').unwrap_or(yaml);
    let top = yaml.lines().filter(|l| !l.starts_with([' ', '\t', '#', '-']));
    top.filter_map(|l| l.split_once(':')).map(|(k, v)| {
        let v = v.split(" #").next().unwrap_or_default();
        (k.trim_end().trim_matches(['"', '\'']), v.trim())
    })
}

/// Reads `jar`'s `paper-plugin.yml` (else `plugin.yml`).
pub fn inspect(jar: &Path) -> Verdict {
    let f = match std::fs::File::open(jar) {
        Ok(f) => f,
        Err(e) => return Verdict::Unknown(e.to_string()),
    };
    let mut z = match zip::ZipArchive::new(f) {
        Ok(z) => z,
        Err(e) => return Verdict::Unknown(format!("not a jar: {e}")),
    };
    let mut found = false;
    for name in DESCRIPTORS {
        let entry = match z.by_name(name) {
            Ok(e) => e,
            Err(zip::result::ZipError::FileNotFound) => continue,
            Err(e) => return Verdict::Unknown(format!("{name} can't be read: {e}")),
        };
        found = true;
        let mut bytes = Vec::new();
        if entry.take(LIMIT + 1).read_to_end(&mut bytes).is_err() {
            return Verdict::Unknown(format!("{name} isn't readable"));
        }
        if bytes.len() as u64 > LIMIT {
            return Verdict::Unknown(format!("{name} is larger than {LIMIT} bytes"));
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Verdict::Unknown(format!("{name} isn't readable as UTF-8"));
        };
        match downloads(&text) {
            Ok(Some(k)) => return Verdict::Downloads(k),
            Ok(None) => {}
            Err(why) => return Verdict::Unknown(format!("{name} {why}")),
        }
    }
    if found {
        Verdict::Plain
    } else {
        Verdict::Unknown("no plugin.yml or paper-plugin.yml".to_owned())
    }
}

/// The top-level key of a plugin descriptor that makes Paper fetch or run something at start.
/// `Err`: the descriptor isn't in the block style this reads.
fn downloads(yaml: &str) -> Result<Option<&'static str>, &'static str> {
    if is_flow(yaml) {
        return Err("is flow-style YAML");
    }
    for (key, value) in keys(yaml) {
        let Some(k) = KEYS.iter().find(|k| **k == key) else {
            continue;
        };
        // `libraries: []` (or `~`, `null`) declares nothing; anything else may.
        if *k == "libraries" && matches!(value, "[]" | "~" | "null") {
            continue;
        }
        return Ok(Some(k));
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// A jar holding `files`.
    pub fn jar(path: &Path, files: &[(&str, &str)]) {
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, text) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(text.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn which_plugin_a_jar_is() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        let class = ("a/B.class", "");
        jar(
            &p,
            &[
                ("plugin.yml", "name: Old\nmain: a.B\n"),
                (
                    "paper-plugin.yml",
                    "\u{feff}'name': \"My Shop\" # it\nx:\n  main: no\nmain: a.B\nversion: '1.0'\n",
                ),
                class,
            ],
        );
        // Paper's own descriptor goes first, and the server writes `_` for a space.
        let is = Descriptor {
            name: "My_Shop".into(),
            version: Some("1.0".into()),
        };
        assert_eq!(describe(&p), Ok(Some(is)));
        jar(&p, &[class]);
        assert_eq!(describe(&p), Ok(None));
        // Sources, whatever they are called.
        jar(&p, &[("plugin.yml", "name: A\nmain: a.B\n"), ("a/B.java", "")]);
        assert_eq!(describe(&p), Ok(None));
        for (yml, why, name) in [
            ("main: a.B\n", "no name", None),
            ("name: A\n", "names no main class", Some("A")),
            (
                "name: A\nmain: a.C\n",
                "its main class a.C isn't in it",
                Some("A"),
            ),
            ("# it\n{name: A, main: a.B}\n", "in flow style ({…})", None),
        ] {
            jar(&p, &[("plugin.yml", yml), class]);
            let b = describe(&p).unwrap_err();
            assert!(b.why.contains(why), "{yml}: {b:?}");
            assert_eq!(b.is.map(|d| d.name).as_deref(), name, "{yml}");
        }
        std::fs::write(&p, b"PK").unwrap();
        assert!(describe(&p).unwrap_err().why.contains("not a jar"));
    }

    #[test]
    fn reads_descriptors() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        jar(&p, &[("plugin.yml", "name: A\nmain: a.A\nversion: 1\n")]);
        assert_eq!(inspect(&p), Verdict::Plain);
        jar(&p, &[("plugin.yml", "name: A\nlibraries:\n  - com.x:y:1\n")]);
        assert_eq!(inspect(&p), Verdict::Downloads("libraries"));
        jar(
            &p,
            &[
                ("paper-plugin.yml", "name: A\n'loader': a.Loader\n"),
                ("plugin.yml", "name: A\n"),
            ],
        );
        assert_eq!(inspect(&p), Verdict::Downloads("loader"));
        jar(
            &p,
            &[("plugin.yml", "name: A\ndepend:\n  libraries: x\n# loader: no\n")],
        );
        assert_eq!(inspect(&p), Verdict::Plain);
        jar(&p, &[("fabric.mod.json", "{}")]);
        assert!(matches!(inspect(&p), Verdict::Unknown(m) if m.contains("no plugin.yml")));
        std::fs::write(&p, b"not a zip").unwrap();
        assert!(matches!(inspect(&p), Verdict::Unknown(m) if m.contains("not a jar")));
        assert!(matches!(inspect(&d.path().join("none.jar")), Verdict::Unknown(_)));
    }

    #[test]
    fn reads_what_paper_runs_at_start() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        let paper = |text: &str| {
            jar(&p, &[("paper-plugin.yml", text)]);
            inspect(&p)
        };
        assert_eq!(
            paper("name: A\nbootstrapper: a.Boot\n"),
            Verdict::Downloads("bootstrapper")
        );
        assert_eq!(
            paper("\u{feff}libraries:\n  - a:b:1\n"),
            Verdict::Downloads("libraries")
        );
        assert_eq!(paper("name: A\nloader : a.L # x\n"), Verdict::Downloads("loader"));
        assert_eq!(
            paper("name: A\n\"libraries\": [a:b:1]\n"),
            Verdict::Downloads("libraries")
        );
        // Empty lists, comments, indentation, look-alikes: nothing.
        for plain in [
            "name: A\nlibraries: []\n",
            "name: A\nlibraries: [] # none yet\n",
            "name: A\nlibraries: ~\n",
            "---\nname: A\n#libraries:\n#  - a:b:1\n",
            "name: A\ndependencies:\n  server:\n    loader: x\n\tbootstrapper: y\n",
            "name: A\nload: POSTWORLD\nloaders: x\n- libraries: x\n",
        ] {
            assert_eq!(paper(plain), Verdict::Plain, "{plain:?}");
        }
        // Flow-style YAML isn't read: unknown.
        for flow in ["{name: A, libraries: [a:b:1]}", "# c\n\n  {\"name\": \"A\"}\n"] {
            assert!(
                matches!(paper(flow), Verdict::Unknown(m) if m.contains("flow-style")),
                "{flow}"
            );
        }
        // Too large to read whole: unknown.
        let big = format!("name: A\n{}", "#".repeat(LIMIT as usize));
        assert!(matches!(paper(&big), Verdict::Unknown(m) if m.contains("larger than")));
        let fits = format!("name: A\n{}", "#".repeat(LIMIT as usize - 8));
        assert_eq!(paper(&fits), Verdict::Plain);
    }

    /// A jar whose `plugin.yml` has `patch` (header offset in the local and central headers,
    /// value) written into both headers.
    fn patched(p: &Path, local: usize, central: usize, value: u8) {
        let mut z = zip::ZipWriter::new(std::fs::File::create(p).unwrap());
        let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        z.start_file("plugin.yml", o).unwrap();
        z.write_all(b"name: A\n").unwrap();
        z.finish().unwrap();
        let mut bytes = std::fs::read(p).unwrap();
        for (sig, at) in [(&b"PK\x03\x04"[..], local), (&b"PK\x01\x02"[..], central)] {
            let i = bytes.windows(4).position(|w| w == sig).unwrap();
            bytes[i + at] = value;
        }
        std::fs::write(p, &bytes).unwrap();
    }

    #[test]
    fn a_descriptor_it_cannot_open_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        // Encrypted (general purpose flag bit 0): the entry can't be opened.
        patched(&p, 6, 8, 1);
        let v = inspect(&p);
        assert!(
            matches!(&v, Verdict::Unknown(m) if m.contains("can't be read")),
            "{v:?}"
        );
        // Compressed by a method this build can't read (bzip2): opened, unreadable.
        patched(&p, 8, 10, 12);
        let v = inspect(&p);
        assert!(
            matches!(&v, Verdict::Unknown(m) if m.contains("isn't readable")),
            "{v:?}"
        );
    }

    #[test]
    fn a_descriptor_that_is_not_text_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        z.start_file("plugin.yml", zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(&[0xff, 0xfe, 0x00]).unwrap();
        z.finish().unwrap();
        assert!(matches!(inspect(&p), Verdict::Unknown(m) if m.contains("UTF-8")));
    }
}
