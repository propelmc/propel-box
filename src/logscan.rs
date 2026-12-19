//! Plugin failures in a server's log.
//!
//! A plugin that fails to load or enable doesn't stop the server: it logs and runs on without it,
//! so a test would pass or fail for the wrong reason. `propel box run` reads the log right after
//! the spawn (from the snapshot's first boot, where plugins load and enable) and fails fast
//! (exit 12) when a line matches one of [`PATTERNS`]: Paper's and Bukkit's, Velocity's and Fabric
//! Loader's words for a plugin or mod that didn't come up. Lines are compared without ANSI colours.
//!
//! **Few false positives:** a line that carries a log level (`[12:00:01 INFO]:`, Fabric's
//! `[12:00:01] [main/INFO]:`) counts only at `WARN`, `ERROR`, `SEVERE` or `FATAL`, so a plugin's own
//! chatter or a player's chat at `INFO` never fails a run; a line without one (an exception's
//! `Caused by:`, a stack trace) counts as it is.
//!
//! **While a snapshot is built**, the runtime can watch for the same lines itself ([`fail_on_log`]) and
//! stop there, rather than finish a snapshot nobody will use.

use crate::api::strip_ansi;

/// What Paper, Bukkit, Velocity and Fabric Loader log when a plugin or mod doesn't load or
/// enable.
pub const PATTERNS: &[&str] = &[
    // Bukkit and Paper (`SimplePluginManager`, `CraftServer`, Paper's plugin loader).
    "Could not load '",
    "Could not load plugin",
    "Error occurred while enabling",
    "(Is it up to date?)",
    "Error loading plugin",
    "Error preparing plugin context",
    "InvalidPluginException",
    "UnknownDependencyException",
    "InvalidDescriptionException",
    "Failed to initialize plugin",
    "Cannot load plugin",
    // Velocity (`VelocityPluginManager`, `VelocityServer`).
    "Unable to load plugin",
    "Can't create plugin",
    "Couldn't pass ProxyInitializeEvent to",
    // Fabric Loader.
    "Incompatible mods found",
    "Mod resolution failed",
    "Could not execute entrypoint stage",
];

/// The levels a failure is logged at.
const FAILURE_LEVELS: &[&str] = &["WARN", "WARNING", "ERROR", "SEVERE", "FATAL"];
/// The levels that are never one.
const OTHER_LEVELS: &[&str] = &["INFO", "DEBUG", "TRACE", "FINE", "CONFIG"];

/// At most this many failure lines are reported.
const MAX: usize = 8;

/// The level of a log line (`[12:00:01 ERROR]: …`, `[12:00:01] [main/WARN]: …`), when it starts
/// with one: what is in brackets before the first `]: `.
fn level(line: &str) -> Option<&str> {
    if !line.starts_with('[') {
        return None;
    }
    let head = &line[..line.find("]:")?];
    head.split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| FAILURE_LEVELS.contains(w) || OTHER_LEVELS.contains(w))
}

/// Whether `line` (ANSI-stripped) says a plugin failed.
fn is_failure(line: &str) -> bool {
    PATTERNS.iter().any(|p| line.contains(p)) && level(line).is_none_or(|l| FAILURE_LEVELS.contains(&l))
}

/// Regexes for the lines [`failures`] finds, for the runtime to stop a build at: those without a
/// level only where no bracket starts them (a regex can't say "a bracket, but no level").
pub fn fail_on_log() -> Vec<String> {
    let patterns: Vec<String> = PATTERNS.iter().map(|p| regex::escape(p)).collect();
    let patterns = patterns.join("|");
    let levels = FAILURE_LEVELS.join("|");
    vec![
        format!(r"^(?:[^\[].*)?(?:{patterns})"),
        // `[12:00:01 ERROR]: …`, `[12:00:01] [main/ERROR]: …`: the level before the first `]:`.
        format!(r"^\[(?:[^\]]*\] \[)?[^\]]*[^A-Za-z\]](?:{levels})\]:.*(?:{patterns})"),
    ]
}

/// The lines of `text` that say a plugin failed (ANSI-stripped, each once, at most a few).
pub fn failures(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let plain = strip_ansi(line);
        let plain = plain.trim_end();
        if is_failure(plain) && !out.iter().any(|l| l == plain) {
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

    /// Whether the runtime would stop a build at `line`.
    fn stops(line: &str) -> bool {
        regex::RegexSet::new(fail_on_log()).unwrap().is_match(line)
    }

    #[test]
    fn finds_each_servers_failures() {
        for hit in [
            // Paper / Bukkit.
            "[12:00:01 ERROR]: [ModernPluginLoadingStrategy] Could not load plugin 'Broken.jar' in folder 'plugins'",
            "[12:00:01 ERROR]: Error occurred while enabling Broken v1.0 (Is it up to date?)",
            "[12:00:01 ERROR]: Ambiguous plugin name: null initializing Broken v1.0 (Is it up to date?)",
            "[12:00:01 ERROR]: Error loading plugin: Broken.jar",
            "[12:00:01 ERROR]: Error preparing plugin context: Broken.jar",
            "[12:00:01 WARN]: Could not load 'plugins/Broken.jar' in folder 'plugins'",
            "org.bukkit.plugin.UnknownDependencyException: Unknown/missing dependency plugins: [Vault]",
            "Caused by: org.bukkit.plugin.InvalidDescriptionException: Invalid plugin.yml",
            // Velocity.
            "[12:00:01 ERROR]: Unable to load plugin plugins/broken.jar",
            "[12:00:01 ERROR]: Can't create plugin broken",
            "[12:00:01 ERROR]: Couldn't pass ProxyInitializeEvent to broken 1.0",
            // Fabric Loader.
            "[12:00:01] [main/ERROR]: Incompatible mods found!",
            "net.fabricmc.loader.impl.FormattedException: Mod resolution failed",
            "[12:00:01] [main/FATAL]: Could not execute entrypoint stage 'main' due to errors, provided by 'broken'!",
            // No level at all: as it is.
            "Cannot load plugin Broken",
        ] {
            assert_eq!(failures(hit), [hit], "{hit}");
            assert!(stops(hit), "{hit}");
        }
        for miss in [
            // A plugin's own chatter, a player's chat: INFO never counts.
            "[12:00:01 INFO]: [Shop] Could not load 'prices.yml', using defaults",
            "[12:00:01 INFO]: <Steve> Cannot load plugin, is it up to date?",
            "[12:00:01] [Server thread/INFO]: Unable to load plugin data for Steve",
            "[12:00:01 DEBUG]: Error loading plugin cache",
            // Look-alikes that are no failure.
            "[12:00:01 INFO]: Loading 2 plugins",
            "[12:00:01 INFO]: [LuckPerms] Enabling LuckPerms v5.5.71",
            "[12:00:01 WARN]: Can't keep up! Is the server overloaded?",
            "[12:00:01] [main/INFO]: Loading 42 mods:",
        ] {
            assert!(failures(miss).is_empty(), "{miss}");
            assert!(!stops(miss), "{miss}");
        }
        // The level is what is before the first `]:`.
        let quoted = "[12:00:01 INFO]: [x ERROR]: Could not load 'y'";
        assert!(failures(quoted).is_empty() && !stops(quoted));
        // No level behind a bracket: found once the server is up, no reason to stop the build.
        let unlevelled = "[Shop] Could not load 'prices.yml'";
        assert!(!failures(unlevelled).is_empty() && !stops(unlevelled));
        assert_eq!(level("[12:00:01 SEVERE]: x"), Some("SEVERE"));
        assert_eq!(level("[12:00:01] [main/WARN]: x"), Some("WARN"));
        assert_eq!(level("[Shop] Could not load"), None);
        assert_eq!(level("no bracket ERROR]: x"), None);
        assert_eq!(level("[12:00:01 x]: y"), None);
    }

    #[test]
    fn tails() {
        assert_eq!(tail("a\n\nb\n\x1b[1mc\x1b[0m\n", 2), ["b", "c"]);
        assert_eq!(tail("a\n", 5), ["a"]);
        assert!(tail("", 3).is_empty());
    }
}
