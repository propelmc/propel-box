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
//! **Why it failed** is in the exception that the server logs after such a line ([`why`]).
//!
//! **A command that threw** ([`thrown`]) is told by the stack trace that the server logs for it, and by
//! nothing that a server words in its own way: each names the command in what it says before the first
//! frame. A trace that doesn't is somebody else's: of a task, or of what a plugin caught and logged. Seen on
//! Paper 1.19.4 to 26.3, Purpur, Folia and Velocity. Fabric logs a message without a trace, which isn't found.
//!
//! **While a snapshot is built**, the runtime can watch for the same lines itself ([`fail_on_log`]) and
//! stop there, rather than finish a snapshot nobody will use.

//!
//! **Expected lines** ([`EXPECTED`]): a server Propel builds has no network and runs as the root of
//! its own VM, so its first boot always logs a few errors and warnings that mean nothing, with
//! their stack traces. The log under a failure leaves them out ([`without_expected`]), and
//! `propel box logs --boot`, which prints everything, says so ([`has_expected`]).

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
    // Two jars of one plugin, only one of which runs. (With a backtick in place of the quote it is also
    // said of a name that another plugin `provides`, and there both do.)
    AMBIGUOUS,
    // Velocity (`VelocityPluginManager`, `VelocityServer`).
    "Unable to load plugin",
    "Can't create plugin",
    "Couldn't pass ProxyInitializeEvent to",
    // Fabric Loader.
    "Incompatible mods found",
    "Mod resolution failed",
    "Could not execute entrypoint stage",
];

pub const AMBIGUOUS: &str = "Ambiguous plugin name '";

/// What every server logs in Propel, or any new one, that is no problem.
pub const EXPECTED: &[&str] = &[
    // No network while the snapshot is built.
    "Failed to request yggdrasil public key",
    "[PaperVersionFetcher]",
    "Error obtaining version information!",
    // Root, in a VM of its own.
    "YOU ARE RUNNING THIS SERVER AS AN ADMINISTRATIVE OR ROOT USER",
    "YOU ARE OPENING YOURSELF UP TO POTENTIAL RISKS",
    "/root-minecraft-server",
    // Offline mode, for the warmup login and bots (the lines after its first are its own).
    "SERVER IS RUNNING IN OFFLINE/INSECURE MODE!",
    "The server will make no attempt to authenticate usernames",
    "it also opens up the ability for hackers to connect",
    "To change this, set \"online-mode\" to \"true\"",
    // No terminal; the game's own on any new server (its JVM's `Unsafe`, a flat world's defaults).
    "Advanced terminal features are not available",
    "WARNING: A terminally deprecated method in sun.misc.Unsafe",
    "WARNING: sun.misc.Unsafe::",
    "WARNING: Please consider reporting this to the maintainers of class",
    "No key layers in MapLike",
    // What the runtime adds to the JVM.
    "Sharing is only supported for boot loader classes",
    "[propel-guard] ",
    "[propel-renew] ",
];

/// What a plugin that downloads something at its first start logs without a network.
const OFFLINE: &[&str] = &[
    "UnknownHostException",
    "UnresolvedAddressException",
    "ConnectException",
    "NoRouteToHostException",
    "Network is unreachable",
    "Temporary failure in name resolution",
    "Connection refused",
    "timed out",
    // What it could not download is then missing.
    "NoClassDefFoundError",
    "ClassNotFoundException",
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

/// Whether `line` is one of a stack trace that says where in the code it was.
pub fn is_code(line: &str) -> bool {
    let l = line.trim_start();
    l != line && (l.starts_with("at ") || l.starts_with("... "))
}

/// Whether `line` belongs to the exception logged before it.
pub fn is_trace(line: &str) -> bool {
    let l = line.trim_start();
    ["at ", "... ", "Caused by: ", "Suppressed: "]
        .iter()
        .any(|p| l.starts_with(p))
        || l.split([':', ' ']).next().is_some_and(|class| {
            class.contains('.') && (class.ends_with("Exception") || class.ends_with("Error"))
        })
}

/// An exception that a console command threw.
#[derive(Debug, PartialEq, Eq)]
pub struct Thrown {
    /// The log line that its stack trace came with.
    pub at: usize,
    /// The exception behind all the others, with its message.
    pub exception: String,
}

/// The exception that `command` threw, as `lines` tell, what the server logged since (without colours).
///
/// It is told by the stack trace that a server logs for it, and by the command itself, which each server
/// names in what it says before the first frame. A trace without it is of a task, or of what a plugin
/// caught and logged. Propel Dev has the same in `cli/…/session/ThrownByCommand.kt`: change both.
pub fn thrown(lines: &[String], command: &str) -> Option<Thrown> {
    // The console takes it with or without the slash.
    let command = command.trim();
    let command = command.strip_prefix('/').unwrap_or(command);
    if command.is_empty() {
        return None;
    }
    let mut at = 0;
    for logged in lines.chunk_by(|_, next| !is_stamped(next)) {
        let said = logged
            .iter()
            .position(|l| is_frame(l))
            .map(|frame| &logged[..frame]);
        if let Some([head, more @ ..]) = said
            && (is_about(head, command) || more.iter().any(|l| invokes(l, command)))
        {
            let cause = logged.iter().rev().find_map(|l| l.strip_prefix("Caused by: "));
            let exception = cause.unwrap_or_else(|| more.first().unwrap_or(head));
            let exception = exception.chars().take(WIDE).collect();
            return Some(Thrown { at, exception });
        }
        at += logged.len();
    }
    None
}

/// Whether the log line `head` ends with `command` as somebody typed it: `… /shop load`, `… "shop load"`.
fn is_about(head: &str, command: &str) -> bool {
    ["\"", "'"]
        .iter()
        .flat_map(|q| [format!("{q}{command}{q}"), format!("{q}/{command}{q}")])
        .chain([format!(" /{command}")])
        .any(|typed| head.trim_end().ends_with(&typed))
}

/// Whether an exception says that it is of `command`, and not of a longer one: `… command shop load for …`.
fn invokes(line: &str, command: &str) -> bool {
    line.split_once(&format!(" command {command}"))
        .is_some_and(|(_, after)| after.is_empty() || after.starts_with(" for "))
}

/// Whether `line` begins a new log entry: with the time in brackets, as `[12:00:01 INFO]: …` and
/// `[12:00:01] [main/INFO]: …` do. What follows it without one, such as a stack trace, belongs to it.
pub fn is_stamped(line: &str) -> bool {
    let time = line.strip_prefix('[').and_then(|l| l.split([' ', ']']).next());
    time.is_some_and(|time| {
        let parts: Vec<&str> = time.split(':').collect();
        parts.len() == 3 && (parts.iter()).all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether the last entry of `lines` may go on after them: a stack trace comes with a warning or an error.
pub fn may_go_on(lines: &[String]) -> bool {
    let entry = lines.iter().rfind(|l| is_stamped(l));
    entry.is_some_and(|l| level(l).is_some_and(|level| FAILURE_LEVELS.contains(&level)))
}

/// Whether `line` is a call of a stack trace, and not just an answer that is indented.
fn is_frame(line: &str) -> bool {
    line.starts_with(char::is_whitespace)
        && frame(line).is_some_and(|(code, _)| {
            (code.split_once('(')).is_some_and(|(call, rest)| {
                !call.is_empty() && !call.contains(char::is_whitespace) && rest.contains(')')
            })
        })
}

/// Where the frames of a server's own code start: the JDK, the servers and what they are made of.
const SERVER_CODE: &[&str] = &[
    "java.",
    "javax.",
    "jdk.",
    "sun.",
    "com.sun.",
    "net.minecraft.",
    "com.mojang.",
    "org.bukkit.",
    "org.spigotmc.",
    "io.papermc.",
    "com.destroystokyo.paper.",
    "org.purpurmc.",
    "com.velocitypowered.",
    "net.fabricmc.",
    "org.spongepowered.asm.",
];

/// What [`why`] has at most: frames of each exception, lines of all of them, characters of a line.
const FRAMES: usize = 5;
const WHY: usize = 24;
const WIDE: usize = 500;

/// The code of a stack frame (`shop.Main.onEnable(Main.java:3)`), and the jar that the server says it is
/// from: before it (`Shop.jar//shop.Main…`, its class loader) or after it (`~[Shop.jar:?]`).
fn frame(line: &str) -> Option<(&str, Option<&str>)> {
    let at = line.trim_start().strip_prefix("at ")?;
    let call = at.find('(').unwrap_or(at.len());
    // `java.base/` is a module.
    let (loader, code) = match at[..call].rfind('/') {
        Some(i) => (&at[..i], &at[i + 1..]),
        None => ("", at),
    };
    let after = at.rsplit_once('[').map_or("", |(_, from)| from);
    let named = [loader.split('/').next(), after.split(':').next()];
    let jar = named.into_iter().flatten().find(|j| j.ends_with(".jar"));
    Some((code, jar))
}

/// The exception that `lines`, a log without colours, has right after its line `failure`: its line,
/// its causes and of each the first frames of the plugin's own code, a line each. Empty if none is there.
pub fn why(lines: &[String], failure: &str) -> Vec<String> {
    let after = lines.iter().skip_while(|l| *l != failure).skip(1);
    let trace: Vec<&str> = after.map(String::as_str).take_while(|l| !is_stamped(l)).collect();
    // The jar of a frame that isn't the server's (`None`: the server doesn't say).
    let jar = |l: &str| {
        let (code, jar) = frame(l)?;
        let known = SERVER_CODE.iter().any(|p| code.starts_with(p));
        (!known).then(|| jar.map(str::to_owned))
    };
    // The server called the plugin, and that may have called a library: of the first exception with
    // such frames (its causes come after it), the last one is the plugin's.
    let own = (trace.split(|l| l.starts_with("Caused by: ")))
        .find_map(|e| e.iter().rev().find_map(|l| jar(l)))
        .flatten();
    let mut out = Vec::new();
    let mut frames = 0;
    for l in trace {
        let text = l.trim_start();
        if text.starts_with("at ") {
            if frames == FRAMES || jar(l).is_none_or(|j| own.is_some() && j != own) {
                continue;
            }
            frames += 1;
        } else if text.starts_with("... ") {
            continue;
        } else {
            frames = 0;
        }
        out.push(l.chars().take(WIDE).collect());
        if out.len() == WHY {
            break;
        }
    }
    out
}

/// Whether `line` (ANSI-stripped) is an [`EXPECTED`] one.
fn is_expected(line: &str) -> bool {
    EXPECTED.iter().any(|p| line.contains(p)) || {
        // The frame of stars around the warning about root.
        let text = line.split_once("]: ").map_or("", |(_, t)| t);
        text.len() > 8 && text.bytes().all(|b| b == b'*')
    }
}

/// Whether `text` has [`EXPECTED`] lines.
pub fn has_expected(text: &str) -> bool {
    text.lines().any(|l| is_expected(&strip_ansi(l)))
}

/// The non-empty lines of `text`, ANSI-stripped, without the [`EXPECTED`] ones and their stack
/// traces (a line that says a plugin failed always stays).
pub fn without_expected(text: &str) -> Vec<String> {
    let mut skipping = false;
    text.lines()
        .map(|l| strip_ansi(l).trim_end().to_owned())
        .filter(|l| !l.is_empty())
        .filter(|l| {
            skipping = !is_failure(l) && (is_expected(l) || (skipping && is_trace(l)));
            !skipping
        })
        .collect()
}

/// Whether the log of a failed plugin (`lines`, without the expected ones) looks like it wanted the
/// network, or something it would have downloaded; not when its jar has no main class.
pub fn wanted_network(lines: &[String]) -> bool {
    !lines.iter().any(|l| l.contains("Cannot find main class"))
        && lines
            .iter()
            .filter(|l| level(l).is_none_or(|v| FAILURE_LEVELS.contains(&v)))
            .any(|l| OFFLINE.iter().any(|p| l.contains(p)))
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

    fn of(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    /// What a server logs for a command that threw, by the words of each.
    fn log_of(said: &str) -> Vec<String> {
        of(&format!(
            "[12:00:01 INFO]: about to throw\n{said}\n\tat shop.Shop.onCommand(Shop.java:18) ~[?:?]\n\
             Caused by: java.lang.RuntimeException: java.io.IOException: no: file\n\
             \tat shop.Shop.load(Shop.java:9) ~[?:?]\n\t... 9 more\n\
             Caused by: java.io.IOException: no: file\n\t... 10 more\n[12:00:01 INFO]: An unexpected error"
        ))
    }

    #[test]
    fn a_command_that_threw_is_known_on_every_server() {
        let bukkit = "org.bukkit.command.CommandException: Unhandled exception executing command 'shop' in \
                      plugin Shop v1";
        for said in [
            format!("[12:00:01 ERROR]: Command exception: /shop load a\n{bukkit}"),
            format!(
                "[12:00:01 WARN]: Unexpected exception while parsing console command \"shop load a\"\n{bukkit}"
            ),
            "[12:00:01 ERROR]: An error occurred while running this command.\n\
             java.util.concurrent.CompletionException: java.lang.RuntimeException: Unable to invoke command \
             shop load a for com.velocitypowered.proxy.console.VelocityConsole@77733679"
                .to_owned(),
        ] {
            for command in ["shop load a", "/shop load a", " shop load a "] {
                let found = thrown(&log_of(&said), command).expect(&said);
                assert_eq!(
                    (found.at, found.exception.as_str()),
                    (1, "java.io.IOException: no: file")
                );
            }
            for other in ["shop load ab", "hop load a", "shop load", "load a", "", "/"] {
                assert_eq!(thrown(&log_of(&said), other), None, "{other:?}");
            }
        }
    }

    #[test]
    fn an_exception_without_a_cause_is_named_itself() {
        let log = of(
            "[12:00:01 ERROR]: Command exception: /shop\njava.lang.IllegalStateException: one\ntwo\n\tat a.B.c(B.java:1)",
        );
        assert_eq!(
            thrown(&log, "shop").unwrap().exception,
            "java.lang.IllegalStateException: one"
        );
        let log = of("java.lang.Error: /shop\n\tat a.B.c(B.java:1)");
        assert_eq!(thrown(&log, "shop").unwrap().exception, "java.lang.Error: /shop");
    }

    #[test]
    fn an_exception_of_something_else_is_not_the_commands() {
        let trace = "java.lang.IllegalStateException: no\n\tat shop.Shop.run(Shop.java:18) ~[?:?]";
        for said in [
            // Caught and logged, by the plugin that the command is named after too.
            "[12:00:01 ERROR]: [Shop] own problem",
            "[12:00:01 ERROR]: [shop] own problem",
            "[12:00:01] [Server thread/ERROR]: [shop] own problem",
            "[12:00:01 WARN]: [Shop] Task #2 for Shop v1 generated an exception",
        ] {
            assert_eq!(thrown(&of(&format!("{said}\n{trace}")), "shop"), None, "{said}");
        }
        // Its name is in the message of an exception, a path or a package, or somebody typed more.
        for said in [
            "[12:00:01 ERROR]: Command exception: /shop load\njava.lang.IllegalStateException: no shop",
            "[12:00:01 ERROR]: Could not save plugins/shop\njava.io.IOException: plugins/shop",
            "[12:00:01 ERROR]: Command exception: /list\nshop.Problem: a command shop has",
        ] {
            assert_eq!(thrown(&of(&format!("{said}\n{trace}")), "shop"), None, "{said}");
        }
        assert_eq!(thrown(&[], "shop"), None);
        assert_eq!(thrown(&of(trace), "/"), None);
    }

    #[test]
    fn an_answer_that_only_looks_like_a_trace_is_none() {
        let head = "[12:00:01 INFO]: You ran /shop";
        for answer in [
            "\n  at world 1, 2\n  ... and 3 more",
            "\n\tat spawn (world)",
            "\n[1, 2]\n\t... 9 more",
            "\n[12:00:01 WARN]: [Task] own problem\n\tat shop.Shop.run(Shop.java:18)",
            "",
        ] {
            assert_eq!(thrown(&of(&format!("{head}{answer}")), "shop"), None, "{answer}");
        }
    }

    #[test]
    fn the_message_of_an_exception_can_have_lines_like_a_list() {
        let log = of(
            "[12:00:01 ERROR]: Command exception: /shop\njava.lang.IllegalStateException: not in\n[1, 2]\n\tat \
             java.base/shop.Shop$$Lambda/0x01.run(Unknown Source)",
        );
        let found = thrown(&log, "shop").unwrap();
        assert_eq!(found.exception, "java.lang.IllegalStateException: not in");
        assert_eq!(why(&log, &log[found.at])[1], "[1, 2]");
    }

    #[test]
    fn an_entry_that_warns_may_go_on() {
        for (log, goes_on) in [
            ("[12:00:01 ERROR]: Command exception: /shop", true),
            ("[12:00:01] [main/WARN]: no\njava.lang.Error: x", true),
            ("[12:00:01 ERROR]: no\n[12:00:01 INFO]: done", false),
            ("no log at all", false),
        ] {
            assert_eq!(may_go_on(&of(log)), goes_on, "{log}");
        }
    }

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
            "[12:00:01 ERROR]: [ModernPluginLoadingStrategy] Ambiguous plugin name 'Shop' for files 'plugins/a.jar' and 'plugins/b.jar' in 'plugins'",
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
            "[12:00:01 WARN]: [Shop] No translation 'de' for files in lang/",
            "[12:00:01 WARN]: Ambiguous plugin name `Vault'. It is also provided by `Treasury'",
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
    fn the_exception_behind_a_failure_without_the_servers_part() {
        let failure = "[12:00:01 ERROR]: Error occurred while enabling Shop v1 (Is it up to date?)";
        let log = |after: &str| -> Vec<String> {
            let log = format!(
                "[12:00:01 INFO]: before\n{failure}\n{after}[12:00:01 INFO]: after\n\tat shop.Later.x(L.java:1)\n"
            );
            log.lines().map(str::to_owned).collect()
        };
        let wants = |after: &str, want: &str| {
            assert_eq!(why(&log(after), failure), want.lines().collect::<Vec<_>>());
        };
        wants(
            "java.lang.IllegalStateException: no database\n\
             \tat shop.Main.onEnable(Main.java:9) ~[Shop.jar:?]\n\
             \tat org.bukkit.plugin.java.JavaPlugin.setEnabled(JavaPlugin.java:279) ~[paper-api.jar:?]\n\
             \tat java.base/java.lang.Thread.run(Thread.java:1583) ~[?:?]\n\
             Caused by: java.io.IOException: refused\nby the host\n\
             \tat com.zaxxer.Pool.get(Pool.java:1) ~[pool-1.jar:?]\n\
             \tat Shop.jar//shop.Db.open(Db.java:4) ~[Shop.jar:?]\n\
             \t... 9 more\n",
            "java.lang.IllegalStateException: no database\n\
             \tat shop.Main.onEnable(Main.java:9) ~[Shop.jar:?]\n\
             Caused by: java.io.IOException: refused\nby the host\n\
             \tat Shop.jar//shop.Db.open(Db.java:4) ~[Shop.jar:?]",
        );
        // As a newer Paper names it.
        wants(
            "a.B: x\n\tat Shop.jar//shop.Main.a(Main.java:1) ~[?:?]\n\tat java.base/java.lang.X.y(X.java) ~[?:?]\n",
            "a.B: x\n\tat Shop.jar//shop.Main.a(Main.java:1) ~[?:?]",
        );
        wants(
            "a.B: x\n\tat Vault.jar//vault.Api.b(Api.java:1) ~[?:?]\n\tat Shop.jar//shop.Main.a(Main.java:1) ~[?:?]\n",
            "a.B: x\n\tat Shop.jar//shop.Main.a(Main.java:1) ~[?:?]",
        );
        // Where the server doesn't name jars, all but its own.
        wants(
            "shop.Odd: x\n\tat knot//shop.Main.a(Main.java:1)\n\tat java.base/java.lang.X.y(X.java)\n",
            "shop.Odd: x\n\tat knot//shop.Main.a(Main.java:1)",
        );
        // None of the plugin's: at least what happened.
        wants(
            "org.bukkit.plugin.InvalidPluginException: no main\n\tat org.bukkit.X.y(X.java:1)\n",
            "org.bukkit.plugin.InvalidPluginException: no main",
        );
        wants("", "");
        // Limits: of an exception's frames, of all lines, and of a line.
        let deep = "\tat shop.Main.deep(Main.java:1) ~[Shop.jar:?]\n".repeat(50);
        assert_eq!(why(&log(&format!("a.B: x\n{deep}")), failure).len(), 1 + FRAMES);
        let many = format!("Caused by: a.B: x\n{deep}").repeat(50);
        assert_eq!(why(&log(&many), failure).len(), WHY);
        let wide = why(&log(&"\u{e9}".repeat(9999)), failure);
        assert_eq!(wide[0].chars().count(), WIDE);
    }

    #[test]
    fn expected_lines_go_with_their_traces() {
        let log = "[12:00:01 INFO]: Starting\n\n\
            \x1b[31m[12:00:01 ERROR]: Failed to request yggdrasil public key\x1b[0m\n\
            com.mojang.authlib.exceptions.MinecraftClientException: Failed to read\n\
            \tat java.base/java.lang.Thread.run(Thread.java:1583)\n\
            Caused by: java.net.UnknownHostException: api.minecraftservices.com\n\
            \t... 9 more\n\
            [12:00:02 WARN]: ****************************\n\
            [12:00:02 WARN]: YOU ARE RUNNING THIS SERVER AS AN ADMINISTRATIVE OR ROOT USER. THIS IS NOT ADVISED.\n\
            [12:00:02 ERROR]: Error occurred while enabling X v1 (Is it up to date?)\n\
            java.lang.IllegalStateException: no\n\
            \tat x.Main.onEnable(Main.java:3)\n";
        assert!(has_expected(log));
        let left = without_expected(log);
        assert_eq!(
            left,
            [
                "[12:00:01 INFO]: Starting",
                "[12:00:02 ERROR]: Error occurred while enabling X v1 (Is it up to date?)",
                "java.lang.IllegalStateException: no",
                "\tat x.Main.onEnable(Main.java:3)",
            ]
        );
        assert!(!has_expected(&left.join("\n")));
        assert!(
            !wanted_network(&left),
            "the server's own offline error is no hint"
        );
        // A failure right behind an expected line stays, trace or not.
        let failed = "[12:00:01 ERROR]: Failed to request yggdrasil public key\n\
            org.bukkit.plugin.InvalidPluginException: x\n\tat y\n";
        assert_eq!(
            without_expected(failed),
            ["org.bukkit.plugin.InvalidPluginException: x", "\tat y"]
        );
    }

    #[test]
    fn a_plugin_that_wanted_the_network() {
        let wanted = |l: &[&str]| wanted_network(&l.iter().map(|&l| l.into()).collect::<Vec<_>>());
        assert!(wanted(&[
            "Caused by: java.net.UnknownHostException: repo.example.org"
        ]));
        assert!(wanted(&["java.lang.NoClassDefFoundError: org/h2/Driver"]));
        assert!(!wanted(&["[12:00:01 INFO]: [X] the last session timed out"]));
        assert!(!wanted(&[
            "org.bukkit.plugin.InvalidPluginException: Cannot find main class `x.Main'",
            "Caused by: java.lang.ClassNotFoundException: x.Main",
        ]));
        assert!(!wanted(&["java.lang.NullPointerException"]));
    }
}
