//! The real binary against the fake runtime (`testkit.rs`), with a script standing in for
//! `propel-engine connect --json`: arguments, real stdio, real signals.

use propel_box::testkit::{FakeEngine, TOKEN};
use std::process::Command;

/// With a home of its own: it must never write to the one of whoever runs the tests.
fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_propel-box"));
    c.env("PROPEL_HOME", concat!(env!("CARGO_TARGET_TMPDIR"), "/home"));
    c
}

#[test]
fn prints_its_version_and_usage() {
    let out = bin().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("propel-box "));
    let out = bin().arg("bogus").output().unwrap();
    assert_eq!(out.status.code(), Some(14));
    let out = bin().args(["run", "--help"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("onEnable() once"));
}

#[test]
fn a_direct_runtime_without_the_engine() {
    let engine = FakeEngine::start();
    let out = bin()
        .args([
            "run",
            "paper@1.21.4",
            "--eula",
            "--exec",
            "list",
            "--expect",
            "ran list",
        ])
        .env("PROPEL_HOST", engine.url())
        .env("PROPEL_API_TOKEN", TOKEN)
        .env_remove("PROPEL_ENGINE")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[12:00:10 INFO]: ran list\n"
    );
    assert!(!err.contains(TOKEN), "the token is never printed");
    assert!(engine.instances().is_empty());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use propel_box::testkit::connect_json;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// A `propel-engine` that answers `connect --json` with `json`.
    fn engine_script(dir: &std::path::Path, json: &str) -> std::path::PathBuf {
        let p = dir.join("propel-engine");
        std::fs::write(
            &p,
            format!("#!/bin/sh\necho 'waking the runtime' >&2\nprintf '%s\\n' '{json}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn runs_through_the_engine_cli() {
        let engine = FakeEngine::start();
        let d = tempfile::tempdir().unwrap();
        let tf = d.path().join("api-token");
        std::fs::write(&tf, TOKEN).unwrap();
        let e = engine_script(
            d.path(),
            &connect_json(&engine.url(), Some(tf.to_str().unwrap()), true),
        );
        let out = bin()
            .args(["run", "paper@1.21.4", "--eula", "--json", "--exec", "list"])
            .env("PROPEL_ENGINE", &e)
            .env_remove("PROPEL_HOST")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{err}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        assert!(!err.contains(TOKEN));

        // The engine found on PATH when PROPEL_ENGINE is unset.
        let out = bin()
            .args(["ls"])
            .env_remove("PROPEL_ENGINE")
            .env_remove("PROPEL_HOST")
            .env("PATH", d.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A closed terminal ends a command, but not under `nohup`.
    #[test]
    fn a_closed_terminal_is_respected() {
        for nohup in [false, true] {
            let engine = FakeEngine::start();
            engine.set_spawn_delay(Duration::from_secs(2));
            let d = tempfile::tempdir().unwrap();
            let own = bin();
            let mut c = if nohup {
                let mut c = Command::new("nohup");
                c.arg(own.get_program());
                c
            } else {
                Command::new(own.get_program())
            };
            let mut child = c
                .args(["start", "paper@1.21.4", "--eula", "--name", "lab"])
                .env("PROPEL_HOME", d.path().join("home"))
                .env("PROPEL_HOST", engine.url())
                .env("PROPEL_API_TOKEN", TOKEN)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while engine.seen_of("POST /v1/instances").is_empty() {
                assert!(Instant::now() < deadline, "the server was never asked for");
                std::thread::sleep(Duration::from_millis(20));
            }
            // SAFETY: kill(2) on our own child's pid.
            #[allow(unsafe_code, reason = "sending SIGHUP to the child under test")]
            unsafe {
                libc::kill(i32::try_from(child.id()).unwrap(), libc::SIGHUP);
            }
            let code = child.wait().unwrap().code();
            assert_eq!(code, Some(if nohup { 0 } else { 143 }), "nohup: {nohup}");
        }
    }

    #[test]
    fn sigterm_stops_the_command_and_cleans_up() {
        let engine = FakeEngine::start();
        let d = tempfile::tempdir().unwrap();
        let tf = d.path().join("api-token");
        std::fs::write(&tf, TOKEN).unwrap();
        let e = engine_script(
            d.path(),
            &connect_json(&engine.url(), Some(tf.to_str().unwrap()), true),
        );
        let mut child = bin()
            .args(["run", "paper@1.21.4", "--eula", "--", "sleep", "30"])
            .env("PROPEL_ENGINE", &e)
            .env_remove("PROPEL_HOST")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while engine.instances().is_empty() {
            assert!(Instant::now() < deadline, "the server never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: kill(2) on our own child's pid.
        #[allow(unsafe_code, reason = "sending SIGTERM to the child under test")]
        unsafe {
            libc::kill(i32::try_from(child.id()).unwrap(), libc::SIGTERM);
        }
        let t0 = Instant::now();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(143));
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert!(engine.instances().is_empty(), "the server was removed");
    }
}
