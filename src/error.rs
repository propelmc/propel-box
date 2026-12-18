//! Every failure is an [`Error`]: a stable `code` (the engine's `ErrorCode` names,
//! `docs/api-v1.md` "Error codes", plus Propel Box's own `plugin_failed` and `cancelled`), a
//! message for people, an optional hint (the `propel` command that helps) and structured
//! `details`.
//!
//! **Exit codes** are Propel Box's own, deterministic and documented and come from
//! the code alone ([`exit_code`]) unless the step that failed decides ([`Error::exit_as`]: an
//! `expect_not_matched` of a build's warmup is a boot failure, not an expect timeout):
//!
//! | exit | meaning | codes |
//! |---|---|---|
//! | `0` | every `--expect` matched, the command exited 0 | |
//! | `1` | an internal error | `internal`, anything unknown |
//! | `10` | an `--expect` timed out | `expect_not_matched`, `timeout` |
//! | `11` | the server failed to build or boot | `boot_failed`, `restore_failed`, `guest_crashed`, `step_failed`, `snapshot_stale`, `unsupported_snapshot`, `flush_failed`, `download_failed`, `remote_*` |
//! | `12` | a plugin failed to load or enable | `plugin_failed` |
//! | `13` | the Propel runtime is unavailable or full | `daemon_unreachable`, `unauthorized`, `version_mismatch`, `capacity_exhausted`, `env_unsupported`, `not_implemented`, `infra_kvm_entry_failed`, `in_use` |
//! | `14` | a configuration or argument error (a missing EULA included) | `invalid_argument`, `recipe_invalid`, `not_found`, `name_conflict`, `durable_ineligible` |
//! | `130`, `143` | stopped by `SIGINT` / `SIGTERM` (Ctrl-C, Ctrl-Break) | `cancelled` |
//!
//! In `-- <COMMAND>` mode a command's own non-zero exit code is passed through instead.
//!
//! With `--json` an error prints as the engine prints one: `{"error": {"code", "message",
//! "retryable", "details"?, "hint"?}}`.

use serde::Serialize;
use serde_json::Value;
use std::fmt;

/// The codes Propel Box produces itself; relayed engine errors may carry any other.
pub mod code {
    pub const INTERNAL: &str = "internal";
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    pub const RECIPE_INVALID: &str = "recipe_invalid";
    pub const DAEMON_UNREACHABLE: &str = "daemon_unreachable";
    pub const VERSION_MISMATCH: &str = "version_mismatch";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const NOT_FOUND: &str = "not_found";
    pub const IN_USE: &str = "in_use";
    pub const NAME_CONFLICT: &str = "name_conflict";
    pub const TIMEOUT: &str = "timeout";
    pub const EXPECT_NOT_MATCHED: &str = "expect_not_matched";
    pub const CAPACITY_EXHAUSTED: &str = "capacity_exhausted";
    pub const ENV_UNSUPPORTED: &str = "env_unsupported";
    pub const NOT_IMPLEMENTED: &str = "not_implemented";
    pub const BOOT_FAILED: &str = "boot_failed";
    pub const RESTORE_FAILED: &str = "restore_failed";
    pub const GUEST_CRASHED: &str = "guest_crashed";
    /// Propel Box's own: a plugin failed to load or enable at the snapshot's boot.
    pub const PLUGIN_FAILED: &str = "plugin_failed";
    /// Propel Box's own: stopped by a signal.
    pub const CANCELLED: &str = "cancelled";
}

/// Propel Box's exit codes.
pub mod exit {
    pub const PASS: u8 = 0;
    pub const INTERNAL: u8 = 1;
    pub const EXPECT: u8 = 10;
    pub const BOOT: u8 = 11;
    pub const PLUGIN: u8 = 12;
    pub const ENGINE: u8 = 13;
    pub const CONFIG: u8 = 14;
    pub const SIGINT: u8 = 130;
    pub const SIGTERM: u8 = 143;
}

/// The exit code of `code` (1 for a code this build doesn't know).
pub fn exit_code(code: &str) -> u8 {
    match code {
        "expect_not_matched" | "timeout" => exit::EXPECT,
        "boot_failed"
        | "restore_failed"
        | "guest_crashed"
        | "step_failed"
        | "snapshot_stale"
        | "unsupported_snapshot"
        | "flush_failed"
        | "download_failed"
        | "remote_fetch_failed"
        | "remote_store_failed" => exit::BOOT,
        "plugin_failed" => exit::PLUGIN,
        "daemon_unreachable"
        | "unauthorized"
        | "version_mismatch"
        | "capacity_exhausted"
        | "env_unsupported"
        | "not_implemented"
        | "infra_kvm_entry_failed"
        | "in_use" => exit::ENGINE,
        "invalid_argument" | "recipe_invalid" | "not_found" | "name_conflict" | "durable_ineligible" => {
            exit::CONFIG
        }
        "cancelled" => exit::SIGINT,
        _ => exit::INTERNAL,
    }
}

/// Whether repeating the identical request can succeed without changing anything (the engine's
/// table, for errors Propel Box makes itself).
pub fn retryable(code: &str) -> bool {
    matches!(
        code,
        "daemon_unreachable"
            | "capacity_exhausted"
            | "infra_kvm_entry_failed"
            | "download_failed"
            | "remote_fetch_failed"
            | "remote_store_failed"
    )
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub code: String,
    pub message: String,
    /// What to run or do next, shown dim under the message.
    pub hint: Option<String>,
    /// More lines of explanation (a log tail), shown dim under the message, before the hint.
    pub detail: Vec<String>,
    /// Structured data, by code (boxed: errors stay small on the happy path).
    pub details: Box<Value>,
    /// The engine's `retryable`, for a relayed error.
    pub retryable: bool,
    /// The exit code the failing step chose, over the code's.
    pub exit: Option<u8>,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Error {
        Error {
            code: code.to_owned(),
            message: message.into(),
            hint: None,
            detail: Vec::new(),
            details: Box::new(Value::Null),
            retryable: retryable(code),
            exit: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Error {
        Error::new(code::INTERNAL, message)
    }

    pub fn invalid(message: impl Into<String>) -> Error {
        Error::new(code::INVALID_ARGUMENT, message)
    }

    pub fn not_found(message: impl Into<String>) -> Error {
        Error::new(code::NOT_FOUND, message)
    }

    pub fn unreachable(message: impl Into<String>) -> Error {
        Error::new(code::DAEMON_UNREACHABLE, message)
    }

    /// Stopped by signal `sig` (`SIGINT` 2, `SIGTERM` 15): exit 128 + `sig`.
    pub fn cancelled(sig: i32) -> Error {
        let exit = if sig == crate::signals::SIGTERM {
            exit::SIGTERM
        } else {
            exit::SIGINT
        };
        Error::new(code::CANCELLED, "Stopped").exit_as(exit)
    }

    /// An I/O failure on `what` (a path or an action), as `internal`.
    pub fn io(what: impl fmt::Display, e: &std::io::Error) -> Error {
        Error::internal(format!("{what}: {e}"))
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Error {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_detail(mut self, line: impl Into<String>) -> Error {
        self.detail.push(line.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Error {
        self.details = Box::new(details);
        self
    }

    /// Exits with `code` whatever the error's code says.
    pub fn exit_as(mut self, code: u8) -> Error {
        self.exit = Some(code);
        self
    }

    /// An error of a snapshot build: what the server's build or first boot ran into is a boot
    /// failure (exit 11), its warmup's `expect` included; a recipe or argument error stays 14 and
    /// an engine problem 13.
    pub fn in_build(self) -> Error {
        match exit_code(&self.code) {
            exit::CONFIG | exit::ENGINE | exit::SIGINT => self,
            _ if self.exit.is_some() => self,
            _ => self.exit_as(exit::BOOT),
        }
    }

    /// `details.kind`: what a `not_found` or `in_use` is about (`snapshot`, `store`, …).
    pub fn kind(&self) -> Option<&str> {
        self.details.get("kind").and_then(Value::as_str)
    }

    /// The runtime's snapshot store was busy (`in_use` of kind `store`): its lock is try-only, so
    /// a build, spawn or upload is refused at once while a removal holds it, and a removal while
    /// any of those runs. Nothing was done: the same request may be sent again.
    pub fn store_busy(&self) -> bool {
        self.code == code::IN_USE && self.kind() == Some("store")
    }

    /// The runtime itself failed: it doesn't answer, refuses our token, or speaks another API. A
    /// runtime only missing a feature (`version_mismatch` naming `details.feature`) is up.
    pub fn runtime_down(&self) -> bool {
        match self.code.as_str() {
            code::DAEMON_UNREACHABLE | code::UNAUTHORIZED => true,
            code::VERSION_MISMATCH => self.details.get("feature").is_none(),
            _ => false,
        }
    }

    pub fn exit_code(&self) -> u8 {
        self.exit.unwrap_or_else(|| exit_code(&self.code))
    }

    /// The `--json` body.
    pub fn to_json(&self) -> Value {
        #[derive(Serialize)]
        struct Body<'a> {
            code: &'a str,
            message: &'a str,
            retryable: bool,
            #[serde(skip_serializing_if = "Value::is_null")]
            details: &'a Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            hint: Option<&'a str>,
        }
        serde_json::json!({ "error": Body {
            code: &self.code,
            message: &self.message,
            retryable: self.retryable,
            details: self.details.as_ref(),
            hint: self.hint.as_deref(),
        }})
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_are_box_codes() {
        assert_eq!(exit_code("expect_not_matched"), 10);
        assert_eq!(exit_code("timeout"), 10);
        assert_eq!(exit_code("boot_failed"), 11);
        assert_eq!(exit_code("restore_failed"), 11);
        assert_eq!(exit_code("download_failed"), 11);
        assert_eq!(exit_code("plugin_failed"), 12);
        assert_eq!(exit_code("capacity_exhausted"), 13);
        assert_eq!(exit_code("daemon_unreachable"), 13);
        assert_eq!(exit_code("in_use"), 13);
        assert_eq!(exit_code("invalid_argument"), 14);
        assert_eq!(exit_code("recipe_invalid"), 14);
        assert_eq!(exit_code("not_found"), 14);
        assert_eq!(exit_code("cancelled"), 130);
        assert_eq!(exit_code("internal"), 1);
        assert_eq!(exit_code("something_new"), 1);
    }

    #[test]
    fn retryable_follows_the_engine() {
        assert!(retryable("capacity_exhausted"));
        assert!(retryable("daemon_unreachable"));
        assert!(!retryable("invalid_argument"));
        assert!(Error::unreachable("x").retryable);
    }

    #[test]
    fn build_errors_are_boot_failures() {
        assert_eq!(Error::new("expect_not_matched", "w").in_build().exit_code(), 11);
        assert_eq!(Error::new("download_failed", "d").in_build().exit_code(), 11);
        assert_eq!(Error::new("recipe_invalid", "r").in_build().exit_code(), 14);
        assert_eq!(Error::new("capacity_exhausted", "c").in_build().exit_code(), 13);
        assert_eq!(Error::cancelled(2).in_build().exit_code(), 130);
        assert_eq!(Error::cancelled(15).in_build().exit_code(), 143);
        assert_eq!(Error::internal("i").exit_as(12).in_build().exit_code(), 12);
    }

    #[test]
    fn json_body_matches_the_engine_shape() {
        let e = Error::new("capacity_exhausted", "full")
            .with_hint("stop one")
            .with_details(serde_json::json!({"need": 1}));
        let v = e.to_json();
        assert_eq!(v["error"]["code"], "capacity_exhausted");
        assert_eq!(v["error"]["retryable"], true);
        assert_eq!(v["error"]["details"]["need"], 1);
        assert_eq!(v["error"]["hint"], "stop one");
        let bare = Error::invalid("nope").to_json();
        assert!(bare["error"].get("details").is_none());
        assert!(bare["error"].get("hint").is_none());
        assert_eq!(e.to_string(), "full");
        assert_eq!(e.kind(), None);
        assert_eq!(
            Error::invalid("x")
                .with_details(serde_json::json!({"kind": "store"}))
                .kind(),
            Some("store")
        );
    }

    #[test]
    fn store_busy_and_runtime_down() {
        let busy = Error::new(code::IN_USE, "x").with_details(serde_json::json!({"kind": "store"}));
        assert!(busy.store_busy() && !busy.runtime_down());
        let used = Error::new(code::IN_USE, "x").with_details(serde_json::json!({"kind": "snapshot"}));
        assert!(!used.store_busy());
        assert!(
            !Error::invalid("x")
                .with_details(serde_json::json!({"kind": "store"}))
                .store_busy()
        );
        assert!(Error::unreachable("x").runtime_down());
        assert!(Error::new(code::UNAUTHORIZED, "x").runtime_down());
        assert!(Error::new(code::VERSION_MISMATCH, "api 2").runtime_down());
        let feature = Error::new(code::VERSION_MISMATCH, "no blobs")
            .with_details(serde_json::json!({"feature": "blobs"}));
        assert!(!feature.runtime_down(), "a missing feature on a healthy runtime");
        assert!(!Error::internal("x").runtime_down());
        assert!(!Error::cancelled(2).runtime_down());
    }

    #[test]
    fn constructors_set_codes() {
        assert_eq!(Error::internal("a").code, code::INTERNAL);
        assert_eq!(Error::invalid("a").code, code::INVALID_ARGUMENT);
        assert_eq!(Error::not_found("a").code, code::NOT_FOUND);
        assert_eq!(Error::unreachable("a").code, code::DAEMON_UNREACHABLE);
        let io = Error::io("/x", &std::io::Error::other("bad"));
        assert_eq!(io.message, "/x: bad");
        let d = Error::invalid("x").with_detail("one").with_detail("two");
        assert_eq!(d.detail, ["one", "two"]);
    }
}
