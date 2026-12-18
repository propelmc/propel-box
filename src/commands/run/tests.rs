//! Tests of `run` and `start` against the fake runtime (`testkit.rs`).

use crate::testkit::{Reply, TestEnv};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;

const PAPER: [&str; 3] = ["run", "paper@1.21.4", "--eula"];

fn args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut v = PAPER.to_vec();
    v.extend_from_slice(extra);
    v
}

/// Stops `ctx` with `sig` after `ms`.
fn stop_later(flag: &'static std::sync::atomic::AtomicI32, sig: i32, ms: u64) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        flag.store(sig, Ordering::SeqCst);
    })
}

#[test]
fn runs_checks_and_cleans_up() {
    let t = TestEnv::new();
    t.engine.on_exec(
        "list",
        &["\x1b[0m[12:00:10 INFO]: There are 0 of a max of 20 players online:"],
    );
    let (code, out, err) = t.run(&args(&[
        "--exec",
        "list",
        "--expect",
        "players online",
        "--exec",
        "save-all",
    ]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "[12:00:10 INFO]: There are 0 of a max of 20 players online:\n"
    );
    assert!(err.contains("paper 1.21.4 · built in"), "{err}");
    assert!(
        err.contains("ran save-all"),
        "an unchecked step's output is shown: {err}"
    );
    assert!(t.engine.instances().is_empty(), "the server is gone");
    assert_eq!(t.engine.snapshots().len(), 1, "the snapshot stays cached");

    let build = &t.engine.seen_of("POST /v1/snapshots")[0].body;
    assert_eq!(build["store"], "disk");
    assert_eq!(build["force"], false);
    assert_eq!(build["max_age_s"], 86400);
    assert!(build["name"].as_str().unwrap().starts_with("box-paper-1.21.4-"));
    assert!(build["recipe"].as_str().unwrap().contains("warmup_join = false"));
    assert!(build.get("inputs").is_none());
    let spawn = &t.engine.seen_of("POST /v1/instances")[0].body;
    assert_eq!(spawn["wait_capacity_ms"], 60000);
    assert!(spawn["name"].as_str().unwrap().starts_with("box-"));
    assert!(spawn.get("metadata").is_none());
    let exec = &t.engine.seen_of("POST /v1/instances/")[0].body;
    assert_eq!(
        exec,
        &json!({"line": "list", "expect": "players online", "timeout_ms": 30000})
    );

    // Again: the snapshot is a cache hit.
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0);
    assert!(err.contains("cache hit"), "{err}");
}

#[test]
fn a_failed_expect_is_exit_10_and_json_says_so() {
    let t = TestEnv::new();
    let (code, out, err) = t.run(&args(&[
        "--exec",
        "list",
        "--expect",
        "nobody",
        "--timeout",
        "2s",
    ]));
    assert_eq!(code, 10);
    assert_eq!(out, "");
    assert!(err.contains("printed nothing matching"), "{err}");
    assert!(err.contains("ran list"), "the lines it printed: {err}");
    assert!(t.engine.instances().is_empty());
    assert_eq!(
        t.engine.seen_of("POST /v1/instances/")[0].body["timeout_ms"],
        2000
    );

    let (code, out, err) = t.run(&args(&["--exec", "list", "--expect", "nobody", "--json"]));
    assert_eq!(code, 10);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["exit"], 10);
    assert_eq!(v["error"]["code"], "expect_not_matched");
    assert_eq!(v["execs"][0]["line"], "list");
    assert!(v["instance"]["id"].is_string());
    let e: Value = serde_json::from_str(err.trim()).unwrap();
    assert_eq!(e["error"]["code"], "expect_not_matched");

    let (code, out, _) = t.run(&args(&["--exec", "list", "--expect", "ran", "--json"]));
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["execs"][0]["matched"], "[12:00:10 INFO]: ran list");
    assert_eq!(v["server"]["type"], "paper");
    assert_eq!(v["snapshot"]["cached"], true);
}

#[test]
fn refuses_bad_arguments_before_the_runtime() {
    let t = TestEnv::new();
    for (a, want) in [
        (vec!["run", "paper@1.21.4", "--exec", "list"], "EULA"),
        (vec!["run", "--eula"], "Name a server"),
        (vec!["run", "spigot@1", "--eula"], "isn't a server"),
        (vec!["run", "paper@1", "--eula", "--meta", "{"], "--meta"),
        (vec!["run", "paper@1", "--eula", "--label", "Bad Name"], "--label"),
        (vec!["run", "paper@1", "--eula", "--file", "nodest"], "DEST=PATH"),
        (vec!["run", "paper@1", "--eula", "--prop", "x"], "KEY=VALUE"),
        (vec!["run", "paper@1", "--eula", "--mem", "lots"], "lots"),
        (
            vec!["run", "paper@1", "--eula", "--wait-capacity", "soon"],
            "soon",
        ),
        (vec!["start", "--eula"], "Name a server"),
    ] {
        let (code, _, err) = t.run(&a);
        assert_eq!(code, 14, "{a:?}: {err}");
        assert!(err.contains(want), "{a:?}: {err}");
    }
    assert!(t.engine.seen().is_empty(), "nothing reached the runtime");
    assert!(t.runner.calls().is_empty(), "nor the engine CLI");
}

#[test]
fn a_plugin_failure_is_exit_12_and_removes_the_snapshot() {
    let t = TestEnv::new();
    t.engine.set_boot_log(
        "[12:00:01 INFO]: Loading plugins\n[12:00:01 ERROR]: Could not load 'plugins/Broken.jar' in folder 'plugins'\n[12:00:02 INFO]: Done (2.0s)!\n",
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 12, "{err}");
    assert!(err.contains("A plugin failed to load or enable"));
    assert!(err.contains("Could not load 'plugins/Broken.jar'"));
    assert!(err.contains("── log tail ──") && err.contains("Done (2.0s)!"));
    assert!(err.contains("--allow-plugin-errors"));
    assert!(t.engine.instances().is_empty());
    assert!(
        t.engine.snapshots().is_empty(),
        "a broken snapshot would fail again"
    );
    assert!(
        t.engine.seen_of("POST /v1/instances/").is_empty(),
        "no --exec ran"
    );

    // --keep-on-fail leaves both.
    let (code, _, err) = t.run(&args(&["--exec", "list", "--keep-on-fail", "--label", "look"]));
    assert_eq!(code, 12);
    assert!(err.contains("Left look running"), "{err}");
    assert_eq!(t.engine.instances().len(), 1);
    assert_eq!(t.engine.snapshots().len(), 1);

    // --allow-plugin-errors goes on.
    let (code, _, err) = t.run(&args(&["--exec", "list", "--allow-plugin-errors"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("plugin problem(s)"));

    // A cached snapshot is never removed: this run didn't build it.
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 12, "{err}");
    assert_eq!(t.engine.snapshots().len(), 1, "the cached snapshot stays");
}

#[test]
fn build_failures_are_11_or_12() {
    let t = TestEnv::new();
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "boot_failed", "message": "the server never became ready", "retryable": false,
            "details": {"log_tail": ["[ERROR]: Error occurred while enabling Bad v1 (Is it up to date?)", "java.lang.NullPointerException"]}}})
        .to_string()]),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 12, "{err}");
    assert!(err.contains("while the snapshot was built"));
    assert!(err.contains("NullPointerException"));
    let (code, _, err) = t.run(&args(&["--exec", "list", "--allow-plugin-errors"]));
    assert_eq!(code, 11);
    assert!(err.contains("never became ready"));

    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "recipe_invalid", "message": "invalid recipe: server.type: unknown version", "retryable": false}}).to_string()]),
    );
    assert_eq!(t.run(&args(&["--exec", "list"])).0, 14);
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "expect_not_matched", "message": "warmup step 0", "retryable": false}}).to_string()]),
    );
    assert_eq!(
        t.run(&args(&["--exec", "list"])).0,
        11,
        "a warmup's expect is a build failure"
    );
    assert!(t.engine.seen_of("POST /v1/instances").is_empty());
}

#[test]
fn no_cache_builds_fresh_and_removes_the_snapshot() {
    let t = TestEnv::new();
    let (code, _, err) = t.run(&args(&["--exec", "list", "--no-cache"]));
    assert_eq!(code, 0, "{err}");
    let b = &t.engine.seen_of("POST /v1/snapshots")[0].body;
    assert_eq!(b["store"], "memory");
    assert_eq!(b["force"], true);
    assert!(b["name"].as_str().unwrap().starts_with("box-tmp-"));
    assert!(t.engine.snapshots().is_empty());
    assert!(
        t.engine.seen_of("DELETE /v1/snapshots/snp_")[0]
            .target
            .ends_with("?force=true")
    );
}

#[test]
fn uploads_local_plugins_and_skips_the_bake() {
    let t = TestEnv::new();
    let jar = t.jar("plugins/Hello.jar", "name: Hello\nmain: a.B\nversion: 1\n");
    let ops = t.path("ops.json");
    std::fs::write(&ops, "[]").unwrap();
    let p = jar.display().to_string();
    let f = format!("ops.json={}", ops.display());
    let (code, _, err) = t.run(&args(&[
        "--plugin", &p, "--file", &f, "--prop", "motd=hi", "--mem", "3G", "--exec", "list",
    ]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("single boot"), "{err}");
    assert_eq!(t.engine.blob_posts(), 2);
    let b = &t.engine.seen_of("POST /v1/snapshots")[0].body;
    assert_eq!(b["inputs"]["plugins"]["0"][0]["name"], "Hello.jar");
    assert!(b["inputs"]["files"]["0"].is_string());
    let recipe = b["recipe"].as_str().unwrap();
    assert!(
        recipe.contains("bake = false")
            && recipe.contains("memory_mib = 3072")
            && recipe.contains("motd = \"hi\""),
        "{recipe}"
    );
    assert!(!recipe.contains(&t.dir.path().display().to_string()));
    // The runtime lacking blobs: exit 13, before anything is sent.
    t.engine_cli(
        0,
        &crate::testkit::connect_json(&t.engine.url(), Some(&t.token_file.display().to_string()), true)
            .replace("\"blobs\",", ""),
        "",
    );
    let (code, _, err) = t.run(&args(&["--plugin", &p, "--exec", "list"]));
    assert_eq!(code, 13);
    assert!(err.contains("propel update"), "{err}");
}

#[test]
fn metadata_needs_the_feature() {
    let t = TestEnv::new();
    let (code, _, err) = t.run(&args(&["--meta", "{\"team\":\"red\"}", "--exec", "list", "-v"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("[server]"), "-v shows the recipe: {err}");
    assert_eq!(
        t.engine.seen_of("POST /v1/instances")[0].body["metadata"],
        json!({"team": "red"})
    );
    t.engine_cli(
        0,
        &crate::testkit::connect_json(&t.engine.url(), Some(&t.token_file.display().to_string()), true)
            .replace("\"instances.metadata\",", ""),
        "",
    );
    let (code, _, err) = t.run(&args(&["--meta", "{}", "--exec", "list"]));
    assert_eq!(code, 13);
    assert!(err.contains("--meta"));
}

#[test]
fn spawn_failures_still_clean_up() {
    let t = TestEnv::new();
    t.engine.script(
        "POST /v1/instances",
        Reply::error(
            503,
            "capacity_exhausted",
            "no room for another 2048 MiB guest",
            json!({"unit": "mib"}),
        ),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--label", "cap"]));
    assert_eq!(code, 13);
    assert!(err.contains("free memory"), "{err}");
    let del = t.engine.seen_of("DELETE /v1/instances/cap");
    assert_eq!(del.len(), 1, "a spawn that may have happened is removed by name");
    assert!(del[0].target.contains("ignore_missing=true"));

    t.engine.script(
        "POST /v1/instances",
        Reply::status(409, "name_conflict", "an instance is already named taken"),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--label", "taken"]));
    assert_eq!(code, 14);
    assert!(err.contains("propel box stop taken"), "{err}");
}

#[test]
fn an_unreachable_runtime_is_13() {
    let t = TestEnv::new();
    t.engine_cli_fails();
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13);
    assert!(err.contains("propel doctor"), "{err}");
    assert!(!err.contains("propel-engine"), "{err}");
}

#[test]
fn start_leaves_it_running() {
    let t = TestEnv::new();
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--label", "dev"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "dev 127.0.0.1:30001\n");
    assert!(err.contains("propel box stop dev"));
    assert_eq!(t.engine.instances().len(), 1);
    assert!(
        !t.engine.seen_of("POST /v1/snapshots")[0].body["recipe"]
            .as_str()
            .unwrap()
            .contains("warmup_join")
    );
    let (code, out, _) = t.run(&["start", "paper@1.21.4", "--eula", "--json"]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["instance"]["address"], "127.0.0.1:30001");
    // A failure cleans up.
    t.engine.set_boot_log("Cannot load plugin X\n");
    let (code, _, _) = t.run(&["start", "paper@1.21.4", "--eula", "--label", "bad"]);
    assert_eq!(code, 12);
    assert!(!t.engine.instances().iter().any(|i| i["name"] == "bad"));
}

#[test]
fn interactive_follows_the_log_until_stopped() {
    let t = TestEnv::new();
    let ctx = t.ctx();
    let h = stop_later(ctx.signal, 2, 300);
    let (code, _, err) = t.run_with(&ctx, &PAPER);
    h.join().unwrap();
    assert_eq!(code, 130, "{err}");
    assert!(err.contains("Join") && err.contains("127.0.0.1:30001"), "{err}");
    assert!(err.contains("restored"), "the log since the restore: {err}");
    assert!(
        !err.contains("Starting minecraft server"),
        "not the first boot's: {err}"
    );
    assert!(err.contains("Cancelled"), "{err}");
    assert!(t.engine.instances().is_empty(), "cleaned up after Ctrl-C");
    assert!(
        t.engine.seen_of("POST /v1/snapshots")[0].body["recipe"]
            .as_str()
            .unwrap()
            .contains("eula = true")
    );
}

#[test]
fn interactive_ends_when_the_server_does() {
    let t = TestEnv::new();
    // The instance looked up after the log ends has crashed.
    t.engine.script(
        "GET /v1/instances/i-2$",
        Reply::json(200, &json!({"id": "i-2", "state": "crashed"})),
    );
    let (code, _, err) = t.run(&PAPER);
    assert_eq!(code, 11, "{err}");
    assert!(err.contains("The server stopped (crashed)"), "{err}");
}

#[cfg(unix)]
mod command {
    use super::*;

    #[test]
    fn a_command_gets_the_server_and_its_exit_code_is_ours() {
        let t = TestEnv::new();
        let script = "echo $PROPEL_SERVER_HOST $PROPEL_SERVER_PORT $PROPEL_SERVER_ADDR $PROPEL_API_ENDPOINT; \
                      echo ${PROPEL_INSTANCE_ID%%-*} $PROPEL_API_TOKEN_FILE; echo oops >&2; exit 3";
        let (code, out, err) = t.run(&args(&["--exec", "list", "--", "/bin/sh", "-c", script]));
        assert_eq!(code, 3, "{err}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            format!("127.0.0.1 30001 127.0.0.1:30001 {}", t.engine.url())
        );
        assert_eq!(lines[1], format!("i {}", t.token_file.display()));
        assert!(err.contains("oops"));
        assert!(t.engine.instances().is_empty());

        // --json: the summary goes to stderr, stdout is the command's.
        let (code, out, err) = t.run(&args(&["--json", "--", "/bin/sh", "-c", "echo hi"]));
        assert_eq!(code, 0);
        assert_eq!(out, "hi\n");
        let summary = err.lines().find(|l| l.starts_with('{')).unwrap();
        let v: Value = serde_json::from_str(summary).unwrap();
        assert_eq!(v["command"]["exit"], 0);
        assert_eq!(v["command"]["argv"][0], "/bin/sh");

        // A command killed by a signal: 128 + it.
        let (code, _, _) = t.run(&args(&["--", "/bin/sh", "-c", "kill -9 $$"]));
        assert_eq!(code, 137);
        let (code, _, err) = t.run(&args(&["--", "/nonexistent/tool"]));
        assert_eq!(code, 127);
        assert!(err.contains("Can't run"));
    }

    #[test]
    fn a_unix_socket_has_no_token_file() {
        let mut t = TestEnv::new();
        let sock = t.path("propel.sock");
        t.engine.serve_unix(&sock);
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_HOST", &format!("unix:{}", sock.display()));
        let (code, out, err) = t.run_with(
            &ctx,
            &args(&[
                "--",
                "/bin/sh",
                "-c",
                "echo ${PROPEL_API_TOKEN_FILE-unset} $PROPEL_API_ENDPOINT",
            ]),
        );
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, format!("unset unix:{}\n", sock.display()));
    }

    #[test]
    fn a_stop_signal_stops_the_command_and_cleans_up() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let h = stop_later(ctx.signal, 15, 300);
        let t0 = std::time::Instant::now();
        let (code, _, err) = t.run_with(&ctx, &args(&["--", "/bin/sh", "-c", "sleep 20"]));
        h.join().unwrap();
        assert_eq!(code, 143, "{err}");
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert!(t.engine.instances().is_empty());
    }
}
