//! What a plugin jar says about its first start, for the automatic `snapshot.bake = false`.
//!
//! A snapshot built without the bake boot (a single-boot build) starts the server once, offline:
//! fine for a plugin that downloads nothing as it first starts, broken for one that does. Paper
//! downloads a plugin's `libraries:` (`plugin.yml`, `paper-plugin.yml`) and runs a
//! `paper-plugin.yml` `loader:` that may fetch anything, so a jar declaring either keeps the bake.
//! [`inspect`] reads only the jar's descriptor; anything it can't read or recognise is
//! [`Verdict::Unknown`], which also keeps the bake: an uncertain jar never risks a broken
//! snapshot, it only costs one boot.

use std::io::Read;
use std::path::Path;

/// Largest descriptor read.
const LIMIT: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A Paper or Bukkit plugin that downloads nothing as it starts.
    Plain,
    /// Declares what Paper downloads or runs at start (the key).
    Downloads(&'static str),
    /// Not readable as a plugin (why).
    Unknown(String),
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
    for name in ["paper-plugin.yml", "plugin.yml"] {
        let Ok(entry) = z.by_name(name) else { continue };
        found = true;
        let mut text = String::new();
        if entry.take(LIMIT).read_to_string(&mut text).is_err() {
            return Verdict::Unknown(format!("{name} isn't readable"));
        }
        if let Some(k) = downloads(&text) {
            return Verdict::Downloads(k);
        }
    }
    if found {
        Verdict::Plain
    } else {
        Verdict::Unknown("no plugin.yml or paper-plugin.yml".to_owned())
    }
}

/// The top-level key of a plugin descriptor that makes Paper fetch or run something at start.
fn downloads(yaml: &str) -> Option<&'static str> {
    for line in yaml.lines() {
        // A top-level key starts at column 0.
        let key = line.split(':').next().unwrap_or("").trim_end();
        if line.starts_with([' ', '\t', '#', '-']) || !line.contains(':') {
            continue;
        }
        let key = key.trim_matches(['"', '\'']);
        match key {
            "libraries" => return Some("libraries"),
            "loader" => return Some("loader"),
            _ => {}
        }
    }
    None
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
    fn a_descriptor_that_is_not_text_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jar");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        z.start_file("plugin.yml", zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(&[0xff, 0xfe, 0x00]).unwrap();
        z.finish().unwrap();
        assert!(matches!(inspect(&p), Verdict::Unknown(m) if m.contains("isn't readable")));
    }
}
