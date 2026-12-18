//! Plugin failures in a server's log.
//!
//! A plugin that fails to load or enable doesn't stop the server: it logs and runs on without it,
//! so a test would pass or fail for the wrong reason. `propel box run` reads the log right after
//! the spawn (from the snapshot's first boot, where plugins load and enable) and fails fast
//! (exit 12) when a line matches one of [`PATTERNS`], Paper's and Bukkit's words for a plugin that
//! didn't come up. Lines are compared without ANSI colours.

use crate::api::strip_ansi;

/// What Paper and Bukkit log when a plugin doesn't load or enable.
pub const PATTERNS: &[&str] = &[
    "Could not load '",
    "Could not load plugin",
    "Error occurred while enabling",
    "InvalidPluginException",
    "UnknownDependencyException",
    "InvalidDescriptionException",
    "Failed to initialize plugin",
    "Cannot load plugin",
];

/// At most this many failure lines are reported.
const MAX: usize = 8;

/// The lines of `text` that say a plugin failed (ANSI-stripped, each once, at most a few).
pub fn failures(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let plain = strip_ansi(line);
        let plain = plain.trim_end();
        if PATTERNS.iter().any(|p| plain.contains(p)) && !out.iter().any(|l| l == plain) {
            out.push(plain.to_owned());
            if out.len() == MAX {
                break;
            }
        }
    }
    out
}

/// The last `n` non-empty lines of `text`, ANSI-stripped.
pub fn tail(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<String> = text
        .lines()
        .map(|l| strip_ansi(l).trim_end().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "[12:00:01 INFO]: Loading 2 plugins\n\
        [12:00:01 ERROR]: Could not load 'plugins/Broken.jar' in folder 'plugins'\n\
        org.bukkit.plugin.InvalidPluginException: Cannot find main class `x.Main'\n\
        \x1b[31m[12:00:02 ERROR]: Error occurred while enabling Other v1 (Is it up to date?)\x1b[0m\n\
        [12:00:02 ERROR]: Error occurred while enabling Other v1 (Is it up to date?)\n\
        [12:00:03 INFO]: Done (2.1s)! For help, type \"help\"\n";

    #[test]
    fn finds_plugin_failures() {
        assert_eq!(
            failures(LOG),
            [
                "[12:00:01 ERROR]: Could not load 'plugins/Broken.jar' in folder 'plugins'",
                "org.bukkit.plugin.InvalidPluginException: Cannot find main class `x.Main'",
                "[12:00:02 ERROR]: Error occurred while enabling Other v1 (Is it up to date?)",
            ]
        );
        assert!(failures("[INFO]: Done (1s)!\n").is_empty());
        let many: String = (0..20).map(|i| format!("Cannot load plugin {i}\n")).collect();
        assert_eq!(failures(&many).len(), MAX);
    }

    #[test]
    fn tails() {
        assert_eq!(tail("a\n\nb\n\x1b[1mc\x1b[0m\n", 2), ["b", "c"]);
        assert_eq!(tail("a\n", 5), ["a"]);
        assert!(tail("", 3).is_empty());
    }
}
