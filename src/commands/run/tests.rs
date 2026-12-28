//! Tests of `run` and `start` against the fake runtime (`testkit.rs`).

use crate::client;
use crate::testkit::{Reply, TestEnv, features_without};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const PAPER: [&str; 3] = ["run", "paper@1.21.4", "--eula"];

fn args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut v = PAPER.to_vec();
    v.extend_from_slice(extra);
    v
}

/// A [`TestEnv::ctx`] whose stderr is a terminal (without colors).
fn on_a_terminal(t: &TestEnv) -> crate::ctx::Ctx {
    let mut ctx = t.ctx();
    ctx.stderr_tty = true;
    ctx.env.set("NO_COLOR", "1");
    ctx
}

/// What `run` says before the log it follows.
const FOLLOWING: &str = "Following the server log";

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
        out, "[12:00:10 INFO]: There are 0 of a max of 20 players online:\n[12:00:10 INFO]: ran save-all\n",
        "each command's answer, with --expect the line that matched"
    );
    assert!(!err.contains("ran save-all"), "once: {err}");
    assert!(err.contains("Ready · built in"), "{err}");
    assert!(t.engine.instances().is_empty(), "the server is gone");
    assert_eq!(t.engine.snapshots().len(), 1, "the snapshot stays cached");

    let build = &t.engine.seen_of("POST /v1/snapshots")[0].body;
    assert_eq!(build["store"], "disk");
    assert_eq!(build["force"], false);
    assert_eq!(build["max_age_s"], 86400);
    assert!(build["name"].as_str().unwrap().starts_with("box-paper-1.21.4-"));
    assert!(!build["recipe"].as_str().unwrap().contains("warmup_join"));
    assert_eq!(
        err.matches("> save-all").count(),
        1,
        "off a terminal too, a command is printed once: {err}"
    );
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
    assert!(err.contains("Ready · cache hit"), "{err}");
}

#[test]
fn what_runs_is_said() {
    let t = TestEnv::new();
    let (_, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert!(err.contains("Building paper@1.21.4"), "how far it is: {err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["server"]["label"], "paper@1.21.4");
    assert_eq!(v["server"]["memory_mib"], 2048);
    assert_eq!(v["server"]["vcpus"], 4);
    assert!(v["snapshot"]["created_at"].is_string());
    // The build that the version came to, what a plugin can feel, and how old it all is.
    let id = v["snapshot"]["id"].as_str().unwrap();
    let day = std::time::SystemTime::now() - Duration::from_secs(26 * 3600);
    t.engine.edit_snapshot(
        id,
        &json!({"created_at": crate::units::rfc3339(day), "fingerprint": {"memory_mib": 1536}}),
    );
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(
        err.contains("Server  paper@1.21.4#100 · 1.5 GiB, 4 CPUs · snapshot from 1d2h ago"),
        "{err}"
    );
    t.engine
        .edit_snapshot(id, &json!({"fingerprint": {"memory_mib": 1536, "vcpus": 1}}));
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(err.contains("1.5 GiB, 1 CPU ·"), "{err}");
    // A new one has no age. What an older runtime doesn't say is left out.
    let (_, _, err) = t.run(&args(&["--exec", "list", "--no-cache"]));
    assert!(
        err.contains("Server  paper@1.21.4#100 · 2.0 GiB, 4 CPUs\n"),
        "{err}"
    );
    t.engine.edit_snapshot(
        id,
        &json!({"fingerprint": {"memory_mib": 0, "vcpus": 0}, "guest": {"server": {"build": null}}}),
    );
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(err.contains("Server  paper@1.21.4 · snapshot from"), "{err}");
}

#[test]
fn a_command_that_threw_ends_the_run_with_12() {
    let t = TestEnv::new();
    t.engine.on_exec(
        "shop load",
        &[
            "[12:00:01 ERROR]: Command exception: /shop load",
            "java.lang.IllegalStateException: no shop",
            "\tat shop.Shop.load(Shop.java:18)",
        ],
    );
    let (code, out, _) = t.run(&args(&["--exec", "shop load", "--exec", "list", "--json"]));
    assert_eq!(code, 12);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((v["ok"].as_bool(), v["exit"].as_u64()), (Some(false), Some(12)));
    assert_eq!(v["error"]["code"], "command_failed");
    let execs = v["execs"].as_array().unwrap();
    assert_eq!(execs.len(), 1, "what comes after it isn't run");
    assert_eq!(execs[0]["error"]["details"]["lines"].as_array().unwrap().len(), 3);
    assert!(t.engine.instances().is_empty());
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
    assert_eq!(v["execs"][0]["error"]["code"], "expect_not_matched");
    assert!(v["instance"]["id"].is_string());
    assert!(!err.contains("nobody"), "the report has the error: {err}");
    let (_, _, err) = t.run(&args(&["--exec", "list", "--json", "-q"]));
    assert_eq!(err, "", "-q without the progress");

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
        (vec!["run", "paper@1", "--eula", "--name", "Bad Name"], "--name"),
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
    // `run --json` has a report for these too, with the hint that people get.
    let (code, out, err) = t.run(&["run", "paper@1.21.4", "--exec", "list", "--json"]);
    assert_eq!(code, 14);
    assert!(!err.contains("EULA"), "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((&v["ok"], &v["exit"]), (&json!(false), &json!(14)));
    assert_eq!(
        v["error"]["hint"],
        "Accept it (https://aka.ms/MinecraftEULA) with --eula, or with eula = true in propel.toml"
    );
}

#[test]
fn a_run_with_nothing_to_check_needs_a_terminal() {
    let t = TestEnv::new();
    // Stopped already, so that a run which did follow the log would end.
    let mut ctx = t.ctx();
    ctx.signal = Box::leak(Box::new(std::sync::atomic::AtomicI32::new(2)));
    let (code, _, err) = t.run_with(&ctx, &PAPER);
    assert_eq!(code, 14, "{err}");
    assert!(
        err.contains("--exec") && err.contains("'propel box start'"),
        "{err}"
    );
    assert!(t.engine.seen().is_empty(), "before anything is built");
    // `run … 2>&1 | tee run.log` in one: Ctrl-C comes from stdin's.
    ctx.stdin_tty = true;
    ctx.signal = t.ctx().signal;
    let h = t.stop_once_said(&ctx, 2, FOLLOWING);
    let (code, _, err) = t.run_with(&ctx, &PAPER);
    h.join().unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("Following the server log"), "{err}");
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
    assert_eq!(
        err.matches("Could not load 'plugins/Broken.jar'").count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("Done (2.0s)!") && !err.contains("Loading plugins"),
        "{err}"
    );
    assert!(!err.contains("── from the log ──"), "{err}");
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
    let (code, _, err) = t.run(&args(&["--exec", "list", "--keep-on-fail", "--name", "look"]));
    assert_eq!(code, 12);
    assert!(err.contains("Left look running"), "{err}");
    assert_eq!(t.engine.instances().len(), 1);
    assert_eq!(t.engine.snapshots().len(), 1);

    // --allow-plugin-errors goes on.
    let (code, _, err) = t.run(&args(&["--exec", "list", "--allow-plugin-errors"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("plugin problem(s)"));

    // Two jars of one plugin: there is nothing to fix in it.
    let two = TestEnv::new();
    two.engine.set_boot_log(
        "[12:00:01 ERROR]: [ModernPluginLoadingStrategy] Ambiguous plugin name 'Shop' for files 'plugins/a.jar' and 'plugins/b.jar' in 'plugins'\n",
    );
    let (code, _, err) = two.run(&args(&["--exec", "list"]));
    assert!(
        code == 12 && err.contains("Leave out one of the two jars"),
        "{err}"
    );

    // A cached snapshot is never removed: this run didn't build it.
    assert_eq!(t.run(&["stop", "look"]).0, 0);
    let deletes = t.engine.seen_of("DELETE /v1/snapshots").len();
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 12, "{err}");
    assert_eq!(t.engine.snapshots().len(), 1, "the cached snapshot stays");
    assert_eq!(
        t.engine.seen_of("DELETE /v1/snapshots").len(),
        deletes,
        "not even asked"
    );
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
    let (code, out, _) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 12);
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        report["error"]["details"]["failures"],
        json!([{
            "line": "[ERROR]: Error occurred while enabling Bad v1 (Is it up to date?)",
            "exception": ["java.lang.NullPointerException"],
        }])
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--allow-plugin-errors"]));
    assert_eq!(code, 11);
    assert!(err.contains("never became ready"));

    // A line of a plugin's exception that reads like a failure itself is no second one.
    let e = "org.bukkit.plugin.InvalidPluginException: no main class";
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[
            &json!({"event": "error", "error": {"code": "boot_failed", "message": "no", "retryable": false,
            "details": {"log_tail": ["[ERROR]: Could not load 'plugins/Bad.jar' in folder 'plugins'", e]}}})
            .to_string(),
        ]),
    );
    let (_, out, _) = t.run(&args(&["--exec", "list", "--json"]));
    let report: Value = serde_json::from_str(&out).unwrap();
    let details = &report["error"]["details"];
    assert_eq!(details["lines"].as_array().unwrap().len(), 2, "{out}");
    assert_eq!(details["failures"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(details["failures"][0]["exception"], json!([e]), "{out}");

    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "recipe_invalid", "message": "invalid recipe: server.type: unknown version", "retryable": false}}).to_string()]),
    );
    assert_eq!(t.run(&args(&["--exec", "list"])).0, 14);
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "expect_not_matched", "message": "expectation \"frozen\" not matched", "retryable": false, "details": {"expect": "frozen", "lines": ["no"]}}}).to_string()]),
    );
    let (code, out, _) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 11, "a warmup's expect is a build failure");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "boot_failed");
    assert_eq!(v["error"]["details"]["expect"], "frozen");
    let said = v["error"]["message"].as_str().unwrap();
    assert!(
        said.contains("for its snapshot: expectation \"frozen\""),
        "{said}"
    );
    // The runtime's own word for a plugin that failed is one everywhere.
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&json!({"event": "error", "error": {"code": "plugin_load_failed", "message": "MyPlugin", "retryable": false}}).to_string()]),
    );
    assert_eq!(t.run(&args(&["--exec", "list"])).0, 12);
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
    assert!(!err.contains("starts twice"), "{err}");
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
    t.set_features(&features_without(client::LOCAL_INPUTS.feature));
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
    t.set_features(&features_without(client::META.feature));
    let (code, _, err) = t.run(&args(&["--meta", "{}", "--exec", "list"]));
    assert_eq!(code, 13);
    assert!(err.contains("--meta"));
}

#[test]
fn snapshot_clock_restores_at_the_snapshots_time() {
    let t = TestEnv::new();
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("clock"), "{err}");
    let (code, _, err) = t.run(&args(&["--snapshot-clock", "--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("cache hit") && err.contains("the snapshot's clock"),
        "the same snapshot: {err}"
    );
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--snapshot-clock", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["snapshot_clock"], true);
    let spawns = t.engine.seen_of("POST /v1/instances$");
    let from: Vec<Option<&Value>> = spawns.iter().map(|s| s.body.get("clock_from")).collect();
    assert_eq!(from, [None, Some(&json!("snapshot")), Some(&json!("snapshot"))]);

    // A runtime that can't: 13, before anything is built, and an update only where one helps.
    t.set_features(&features_without(client::SNAPSHOT_CLOCK.feature));
    let built = t.engine.seen_of("POST /v1/snapshots").len();
    let (code, _, err) = t.run(&args(&["--snapshot-clock", "--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("can't take --snapshot-clock") && err.contains("propel update"),
        "{err}"
    );
    t.set_backend("gvisor");
    let (code, _, err) = t.run(&args(&["--snapshot-clock", "--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("--snapshot-clock isn't possible on gVisor")
            && err.contains("Run it without --snapshot-clock"),
        "{err}"
    );
    assert_eq!(
        t.engine.seen_of("POST /v1/snapshots").len(),
        built,
        "nothing built"
    );
}

#[test]
fn replay_random_restores_without_entropy() {
    let t = TestEnv::new();
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("random replayed"), "{err}");
    let (code, _, err) = t.run(&args(&["--replay-random", "--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("cache hit") && err.contains("random replayed"),
        "the same snapshot: {err}"
    );
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--replay-random", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["replay_random"], true);
    let spawns = t.engine.seen_of("POST /v1/instances$");
    let entropy: Vec<Option<&Value>> = spawns.iter().map(|s| s.body.get("inject_entropy")).collect();
    assert_eq!(entropy, [None, Some(&json!(false)), Some(&json!(false))]);
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 3);

    // A runtime whose restores don't renew the random state: 13, before anything is built.
    t.set_features(&features_without(client::REPLAY_RANDOM.feature));
    let (code, _, err) = t.run(&args(&["--replay-random", "--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("can't take --replay-random") && err.contains("propel update"),
        "{err}"
    );
    assert!(
        !err.contains("propel-engine") && !err.contains("propel setup"),
        "{err}"
    );
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 3, "nothing built");
    assert_eq!(
        t.engine.seen_of("POST /v1/instances$").len(),
        3,
        "nothing spawned"
    );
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
    let (code, _, err) = t.run(&args(&["--exec", "list", "--name", "cap"]));
    assert_eq!(code, 13);
    assert!(err.contains("free memory"), "{err}");
    assert!(
        t.engine.seen_of("DELETE /v1/instances/cap").is_empty(),
        "a refused spawn left nothing to remove"
    );

    // A name taken by someone else's server: never touched.
    t.engine.add_instance("ins_other", "taken", "snp_theirs");
    t.engine.script(
        "POST /v1/instances",
        Reply::status(409, "name_conflict", "an instance is already named taken"),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--name", "taken"]));
    assert_eq!(code, 14);
    assert!(
        err.contains("Choose another --name") && !err.contains("propel box stop"),
        "Propel Box wouldn't stop theirs: {err}"
    );
    t.engine.edit_instance("ins_other", &json!({"owner": "box"}));
    let (_, _, err) = t.run(&args(&["--exec", "list", "--name", "taken"]));
    assert!(err.contains("propel box stop taken"), "{err}");
    assert!(t.engine.seen_of("DELETE /v1/instances/").is_empty());
    assert_eq!(t.engine.instances().len(), 1, "theirs is still running");
}

#[test]
fn a_spawn_without_an_answer_is_removed_by_name_only_when_ours() {
    let t = TestEnv::new();
    // The build is snp_…01; the answer to the spawn isn't understood. (Its name was free.)
    t.engine.add_instance("ins_ours", "mine", "snp_0000000000000001");
    t.engine
        .script_once("GET /v1/instances/mine", Reply::status(404, "not_found", "none"));
    t.engine.add_instance("ins_theirs", "other", "snp_theirs");
    t.engine.script("POST /v1/instances", Reply::raw(200, "{"));
    let (code, _, _) = t.run(&args(&["--exec", "list", "--name", "mine"]));
    assert_eq!(code, 1);
    let left: Vec<_> = t.engine.instances().iter().map(|i| i["name"].clone()).collect();
    assert_eq!(left, ["other"], "ours went, by name");
    let (code, _, _) = t.run(&args(&["--exec", "list", "--name", "other"]));
    assert_eq!(code, 1);
    assert_eq!(t.engine.instances().len(), 1, "theirs stays");
}

#[test]
fn a_stopped_start_leaves_the_box_that_has_the_name() {
    let t = TestEnv::new();
    let lab = ["start", "paper@1.21.4", "--eula", "--name", "lab"];
    assert_eq!(t.run(&lab).0, 0);
    // From the same snapshot, stopped before the runtime can refuse the name.
    t.engine.set_spawn_delay(Duration::from_secs(20));
    let ctx = t.ctx();
    let h = t.stop_once_said(&ctx, 2, "\u{279c}  Server");
    let (code, _, err) = t.run_with(&ctx, &lab);
    h.join().unwrap();
    assert_eq!(code, 130, "{err}");
    assert_eq!(t.engine.instances().len(), 1, "it runs on: {err}");
}

#[test]
fn a_server_that_did_not_get_up_in_time_is_no_failed_check() {
    let late = || Reply::status(408, "timeout", "the clock step took too long");
    for (at, code) in [
        ("POST /v1/snapshots", "boot_failed"),
        ("POST /v1/instances", "restore_failed"),
        ("GET /v1/instances/i-", "restore_failed"),
    ] {
        let t = TestEnv::new();
        t.engine.script(at, late());
        let (exit, out, err) = t.run(&args(&["--exec", "list", "--json"]));
        assert_eq!(exit, 11, "{at}: {err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], code, "{at}");
    }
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
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--name", "lab"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "lab 127.0.0.1:30001\n");
    assert!(err.contains("propel box stop lab"));
    assert_eq!(t.engine.instances().len(), 1);
    assert!(
        !t.engine.seen_of("POST /v1/snapshots")[0].body["recipe"]
            .as_str()
            .unwrap()
            .contains("warmup_join")
    );
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--json"]);
    assert_eq!(code, 0);
    assert!(err.contains("Building paper@1.21.4"), "how far it is: {err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["instance"]["address"], "127.0.0.1:30001");
    // A failure cleans up.
    t.engine.set_boot_log("Cannot load plugin X\n");
    let (code, _, _) = t.run(&["start", "paper@1.21.4", "--eula", "--name", "bad"]);
    assert_eq!(code, 12);
    assert!(!t.engine.instances().iter().any(|i| i["name"] == "bad"));
}

#[test]
fn interactive_follows_the_log_until_stopped() {
    let t = TestEnv::new();
    let ctx = on_a_terminal(&t);
    // The log's last line: one that Ctrl-C comes before isn't printed.
    let h = t.stop_once_said(&ctx, 2, "INFO]: restored");
    let (code, _, err) = t.run_with(&ctx, &PAPER);
    h.join().unwrap();
    assert_eq!(code, 0, "Ctrl-C is how it ends: {err}");
    assert!(err.contains("Join") && err.contains("127.0.0.1:30001"), "{err}");
    assert!(err.contains("restored"), "the log since the restore: {err}");
    assert!(
        !err.contains("Starting minecraft server"),
        "not the first boot's: {err}"
    );
    assert!(!err.contains("Cancelled"), "{err}");
    assert!(t.engine.instances().is_empty(), "cleaned up after Ctrl-C");
    assert!(
        t.engine.seen_of("POST /v1/snapshots")[0].body["recipe"]
            .as_str()
            .unwrap()
            .contains("eula = true")
    );

    let ctx = on_a_terminal(&t);
    let h = stop_later(ctx.signal, 15, 300);
    let (code, out, _) = t.run_with(&ctx, &args(&["--json"]));
    h.join().unwrap();
    assert_eq!(code, 143, "SIGTERM isn't");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (&v["exit"], &v["error"]["code"]),
        (&json!(143), &json!("cancelled"))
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
    let (code, _, err) = t.run_with(&on_a_terminal(&t), &PAPER);
    assert_eq!(code, 11, "{err}");
    assert!(err.contains("The server stopped (crashed)"), "{err}");
}

#[cfg(unix)]
mod command {
    use super::*;

    #[test]
    fn a_command_gets_each_extra_port() {
        let t = TestEnv::new();
        let recipe = recipe_with_ports(&t);
        let mut ctx = t.ctx();
        // An outer run's: one this run sets anew, one it doesn't have.
        ctx.env.set("PROPEL_PORT_8110", "1");
        ctx.env.set("PROPEL_PORT_9000", "1");
        let script = "echo $PROPEL_PORT_8110 $PROPEL_PORT_8200 ${PROPEL_PORT_9000-unset}";
        let (code, out, err) = t.run_with(&ctx, &["run", "--recipe", &recipe, "--", "/bin/sh", "-c", script]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "30002 30003 unset\n");
    }

    #[test]
    fn a_command_gets_the_server_and_its_exit_code_is_ours() {
        let t = TestEnv::new();
        let script = "echo $PROPEL_SERVER_HOST $PROPEL_SERVER_PORT $PROPEL_SERVER_ADDR $PROPEL_API_ENDPOINT; \
                      echo ${PROPEL_INSTANCE_ID%%-*} $PROPEL_API_TOKEN_FILE; echo oops >&2; exit 3";
        let (code, out, err) = t.run(&args(&["--exec", "list", "--", "/bin/sh", "-c", script]));
        assert_eq!(code, 3, "{err}");
        let lines: Vec<&str> = out.lines().collect();
        assert!(err.contains("ran list"), "the --exec's answer: {err}");
        assert_eq!(
            lines[0],
            format!("127.0.0.1 30001 127.0.0.1:30001 {}", t.engine.url())
        );
        assert_eq!(lines[1], format!("i {}", t.token_file.display()));
        assert!(err.contains("oops"));
        assert!(t.engine.instances().is_empty());

        // The line that a check matched is asked for.
        let check = [
            "--exec", "list", "--expect", "ran", "--", "/bin/sh", "-c", "echo hi",
        ];
        let (_, out, _) = t.run(&args(&check));
        assert!(out.ends_with("ran list\nhi\n"), "{out}");

        // --json: the summary goes to stderr, stdout is the command's.
        let (code, out, err) = t.run(&args(&[
            "--json",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            "echo hi; printf nonl >&2",
        ]));
        assert_eq!(code, 0);
        assert_eq!(out, "hi\n");
        assert!(err.contains("nonl\n"), "{err}");
        let summary = err.lines().last().unwrap();
        let v: Value = serde_json::from_str(summary).unwrap();
        assert_eq!(v["command"]["exit"], 0);
        assert_eq!(v["command"]["argv"][0], "/bin/sh");
        // When it can't run, too: the last line, and the only object.
        let (code, out, err) = t.run(&args(&["--json", "--", "/nonexistent/tool"]));
        assert_eq!((code, out.as_str()), (127, ""));
        let v: Value = serde_json::from_str(err.lines().last().unwrap()).unwrap();
        assert_eq!(v["exit"], 127);
        assert!(v["error"]["message"].as_str().unwrap().contains("Can't run"));
        assert_eq!(err.lines().filter(|l| l.starts_with('{')).count(), 1, "{err}");

        // The host it was told of is the command's as well.
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_API_TOKEN", crate::testkit::TOKEN);
        let url = t.engine.url();
        let host = args(&["--host", &url, "--", "/bin/sh", "-c", "echo $PROPEL_HOST"]);
        let (code, out, err) = t.run_with(&ctx, &host);
        assert_eq!((code, out), (0, format!("{url}\n")), "{err}");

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
        let t0 = Instant::now();
        let (code, _, err) = t.run_with(&ctx, &args(&["--", "/bin/sh", "-c", "sleep 20"]));
        h.join().unwrap();
        assert_eq!(code, 143, "{err}");
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert!(t.engine.instances().is_empty());
    }
}

#[test]
fn a_stop_signal_outranks_what_it_caused() {
    use super::outcome;
    use crate::error::Error;
    let t = TestEnv::new();
    let ctx = t.ctx();
    let (r, failed) = outcome(&ctx, Ok(3));
    assert_eq!((r.unwrap(), failed), (3, true));
    let (r, failed) = outcome(&ctx, Err(Error::unreachable("x")));
    assert!(r.is_err() && failed);
    ctx.signal.store(2, Ordering::SeqCst);
    // A command that exited 2 on Ctrl-C, or a connect the Ctrl-C broke: stopped, not failed.
    let (r, failed) = outcome(&ctx, Ok(2));
    assert_eq!((r.unwrap_err().exit_code(), failed), (130, false));
    let (r, failed) = outcome(&ctx, Err(Error::unreachable("x")));
    assert_eq!((r.unwrap_err().code.as_str(), failed), ("cancelled", false));
    let (r, _) = outcome(&ctx, Ok(0));
    assert_eq!(r.unwrap(), 0, "a run that passed passed");
}

#[test]
fn keep_on_fail_never_keeps_a_stopped_run() {
    let t = TestEnv::new();
    let ctx = on_a_terminal(&t);
    let h = stop_later(ctx.signal, 15, 300);
    let (code, _, err) = t.run_with(&ctx, &args(&["--keep-on-fail"]));
    h.join().unwrap();
    assert_eq!(code, 143, "{err}");
    assert!(t.engine.instances().is_empty(), "a stop removes it: {err}");
}

#[test]
fn exit_codes_of_a_command() {
    use super::exit_code;
    assert_eq!(exit_code(0), 0);
    assert_eq!(exit_code(3), 3);
    assert_eq!(exit_code(256), 1, "a Windows 256 is no pass");
    assert_eq!(exit_code(0xC000_0100_u32 as i32), 1);
    assert_eq!(exit_code(0xC000_013A_u32 as i32), 130);
    assert_eq!(exit_code(-1), 255);
}

#[test]
fn a_command_inherits_no_stale_propel_variables() {
    let t = TestEnv::new();
    let ctx = t.ctx();
    let client = crate::client::Client::open(&ctx, &mut |_| {}).unwrap();
    // An outer run's ports: this one has none of them, or another number for it.
    let mut outer = crate::ctx::Env::default();
    outer.set("PROPEL_PORT_8110", "1");
    outer.set("PROPEL_PORT_8200", "2");
    let env = super::command_env(&outer, &client, &crate::api::Instance::default());
    for k in [
        "PROPEL_SERVER_HOST",
        "PROPEL_SERVER_PORT",
        "PROPEL_SERVER_ADDR",
        "PROPEL_JSON",
        "PROPEL_QUIET",
        "PROPEL_VERBOSE",
        "PROPEL_PORT_8110",
        "PROPEL_PORT_8200",
    ] {
        assert!(env.contains(&(k.to_owned(), None)), "{k} is removed");
    }
}

/// A recipe with two extra ports.
fn recipe_with_ports(t: &TestEnv) -> String {
    let p = t.path("propel.toml");
    std::fs::write(
        &p,
        "[server]\ntype = \"paper@1.21.4\"\neula = true\n[network]\nports = [8110, 8200]\n",
    )
    .unwrap();
    p.display().to_string()
}

#[test]
fn a_file_of_the_command_line_takes_the_recipes_place() {
    let t = TestEnv::new();
    let recipe = t.path("propel.toml");
    let files = "[[files]]\nsrc = \"gone.yml\"\ndest = \"bukkit.yml\"\n";
    std::fs::write(
        &recipe,
        format!("[server]\ntype = \"paper@1.21.4\"\neula = true\n{files}"),
    )
    .unwrap();
    std::fs::write(t.path("mine.yml"), "a: 1\n").unwrap();
    let file = format!("bukkit.yml={}", t.path("mine.yml").display());
    let recipe = recipe.display().to_string();
    let (code, _, err) = t.run(&["run", "--recipe", &recipe, "--file", &file, "--exec", "list"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("--file replaces the recipe's bukkit.yml"), "{err}");
}

#[test]
fn extra_ports_are_shown() {
    let t = TestEnv::new();
    let recipe = recipe_with_ports(&t);
    let shown = |err: &str| {
        assert!(err.contains("Join  127.0.0.1:30001"), "{err}");
        assert!(err.contains("Port 8110  127.0.0.1:30002"), "{err}");
        assert!(err.contains("Port 8200  127.0.0.1:30003"), "{err}");
    };
    let (code, out, err) = t.run(&["start", "--recipe", &recipe, "--name", "web"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "web 127.0.0.1:30001\n", "stdout stays as it was");
    shown(&err);
    let (code, out, _) = t.run(&["start", "--recipe", &recipe, "--json"]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["instance"]["ports"],
        json!({"8110": "127.0.0.1:30002", "8200": "127.0.0.1:30003"})
    );
    // `run` shows them too, with a check as well.
    let (code, _, err) = t.run(&["run", "--recipe", &recipe, "--exec", "list"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Port 8110  127.0.0.1:30002") && !err.contains("Join"),
        "{err}"
    );
    // One that follows the log is stopped once it has.
    let ctx = on_a_terminal(&t);
    let h = t.stop_once_said(&ctx, 2, FOLLOWING);
    let (code, _, err) = t.run_with(&ctx, &["run", "--recipe", &recipe]);
    h.join().unwrap();
    assert_eq!(code, 0, "{err}");
    shown(&err);
}

#[test]
fn a_windows_command_is_found_through_pathext() {
    use super::program;
    use crate::ctx::Os;
    let t = TestEnv::new();
    let bin = t.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("npm.cmd"), "@echo off").unwrap();
    let mut ctx = t.ctx();
    ctx.os = Os::Windows;
    ctx.env.set("PATH", bin.to_str().unwrap());
    ctx.env.set("PATHEXT", ".EXE;.CMD");
    assert_eq!(program(&ctx, "npm"), bin.join("npm.cmd"));
    assert_eq!(
        program(&ctx, "npm.cmd"),
        std::path::PathBuf::from("npm.cmd"),
        "as given"
    );
    assert_eq!(
        program(&ctx, "gradlew"),
        std::path::PathBuf::from("gradlew"),
        "not found: as given"
    );
    ctx.env.remove("PATH");
    assert_eq!(program(&ctx, "npm"), std::path::PathBuf::from("npm"));
    ctx.os = Os::Linux;
    assert_eq!(program(&ctx, "npm"), std::path::PathBuf::from("npm"));
}

#[test]
fn a_server_that_vanishes_is_a_crash() {
    let t = TestEnv::new();
    t.engine.script(
        "GET /v1/instances/",
        Reply::status(404, "not_found", "no instance"),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 11, "{err}");
    assert!(err.contains("The server is gone"), "{err}");
}

#[test]
fn an_offline_snapshot_suggests_bake_on_a_plugin_failure() {
    let t = TestEnv::new();
    let jar = t.jar("p/A.jar", "name: A\nmain: a.A\nversion: 1\n");
    t.engine.set_boot_log(
        "[12:00:01 ERROR]: Error occurred while enabling A v1 (Is it up to date?)\n[12:00:02 INFO]: Done (2.0s)!\n",
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--plugin", jar.to_str().unwrap()]));
    assert_eq!(code, 12, "{err}");
    assert!(
        !err.contains("pass --bake"),
        "nothing says it is the network: {err}"
    );
    t.engine.set_boot_log(
        "[12:00:01 ERROR]: Error occurred while enabling A v1 (Is it up to date?)\njava.net.UnknownHostException: repo.example.org\n[12:00:01 ERROR]: Failed to request yggdrasil public key\n[12:00:02 INFO]: Done (2.0s)!\n",
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "--plugin", jar.to_str().unwrap()]));
    assert_eq!(code, 12, "{err}");
    assert!(err.contains("pass --bake"), "{err}");
    assert!(!err.contains("yggdrasil"), "{err}");
    let (code, _, err) = t.run(&args(&[
        "--exec",
        "list",
        "--plugin",
        jar.to_str().unwrap(),
        "--bake",
    ]));
    assert_eq!(code, 12);
    assert!(!err.contains("pass --bake"), "the bake ran: {err}");
}

#[test]
fn a_plain_server_is_built_once_for_run_and_start() {
    let t = TestEnv::new();
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(!err.contains("without a player"), "{err}");
    let (code, _, err) = t.run(&["start", "paper@1.21.4", "--eula"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("cache hit"), "{err}");
    // One with a plugin is built for what runs on it, and says so, once.
    let jar = t.jar("p/A.jar", "name: A\nmain: a.A\nversion: 1\n");
    let run = args(&["--exec", "list", "--plugin", jar.to_str().unwrap()]);
    let (_, _, err) = t.run(&run);
    assert!(err.contains("Built without a player joining"), "{err}");
    let (_, _, err) = t.run(&run);
    assert!(
        err.contains("cache hit") && !err.contains("without a player"),
        "{err}"
    );
    // So does the one that `start` builds, before it does; the next one is there.
    let start = [
        "start",
        "paper@1.21.4",
        "--eula",
        "--plugin",
        jar.to_str().unwrap(),
    ];
    let why = "Building again, now with a player joining, so that your first join is quick\n";
    let (code, _, err) = t.run(&start);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.find(why).unwrap() < err.find("Building paper").unwrap(),
        "{err}"
    );
    let (_, _, err) = t.run(&start);
    assert!(err.contains("cache hit") && !err.contains(why), "{err}");
    // Nothing to say about a first build, nor about one that is thrown away.
    let u = TestEnv::new();
    let (_, _, err) = u.run(&start);
    assert!(!err.contains(why), "{err}");
    let mut thrown = start.to_vec();
    thrown.push("--no-cache");
    assert!(!u.run(&thrown).2.contains(why));
}

#[test]
fn a_rebuild_and_a_slow_restore_say_why() {
    let t = TestEnv::new();
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    let build = || {
        Reply::stream(&[
            r#"{"event":"progress","phase":"resolve","msg":"building again: the snapshot \"box-x\" expired"}"#,
            r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#,
        ])
    };
    let spawned = |warm: f64| {
        Reply::json(
            201,
            &json!({"id": "i-1", "name": "b", "snapshot": "snp_0000000000000001", "state": "ready",
                "timings_ms": {"api_to_ready": 2300.0, "warm": warm}}),
        )
    };
    t.engine.script("POST /v1/snapshots", build());
    t.engine.script("GET /v1/instances/i-1/logs", Reply::stream(&[]));
    t.engine.script_once("POST /v1/instances$", spawned(1900.0));
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(err.to_lowercase().matches("building again: ").count(), 1, "{err}");
    let (_, _, all) = t.run(&args(&["--exec", "list", "-v"]));
    assert_eq!(all.to_lowercase().matches("building again: ").count(), 1, "{all}");
    assert!(
        err.contains("2.3s restore (its memory was read back from disk)"),
        "{err}"
    );
    // On a terminal, where the spinner's line goes, it stays as a line.
    let mut ctx = t.ctx();
    ctx.stderr_tty = true;
    t.engine.script_once("POST /v1/instances$", spawned(3.0));
    let (_, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert!(
        err.contains("Building again: the snapshot \"box-x\" expired"),
        "{err}"
    );
    assert!(!err.contains("read back"), "{err}");
}

#[test]
fn a_wait_for_pages_is_told_in_mib() {
    let e = crate::error::Error::new("capacity_exhausted", "x")
        .with_details(json!({"unit": "pages", "need": 1465, "available": 866}));
    assert_eq!(
        super::waiting_for(&e),
        "waiting for room: needs 2930 MiB, 1732 MiB available"
    );
}

#[test]
fn a_recipe_keeps_its_own_max_age() {
    let t = TestEnv::new();
    let r = t.path("r/propel.toml");
    std::fs::create_dir_all(r.parent().unwrap()).unwrap();
    std::fs::write(
        &r,
        "[server]\ntype = \"paper@1.21.4\"\neula = true\n[snapshot]\nmax_age = \"7d\"\n",
    )
    .unwrap();
    let (code, _, err) = t.run(&["run", "--recipe", r.to_str().unwrap(), "--exec", "list"]);
    assert_eq!(code, 0, "{err}");
    let build = &t.engine.seen_of("POST /v1/snapshots")[0].body;
    assert!(build.get("max_age_s").is_none(), "{build}");
}

/// A build refused for room, as a runtime without `snapshots.wait_capacity` streams it.
fn no_room(retry_after_s: u64) -> Reply {
    no_room_of(retry_after_s, 1280)
}

fn no_room_of(retry_after_s: u64, available: u64) -> Reply {
    let e = json!({"event": "error", "error": {"code": "capacity_exhausted",
        "message": format!("capacity exhausted: memory: needs 4624 MiB, {available} MiB available"),
        "retryable": true,
        "details": {"resource": "memory", "unit": "MiB", "need": 4624, "available": available,
                    "retry_after_s": retry_after_s}}});
    Reply::stream(&[
        r#"{"event":"progress","phase":"resolve","msg":"resolving the recipe"}"#,
        &e.to_string(),
    ])
}

/// What a script's log is for: what was done, and how long it took.
#[test]
fn a_log_has_the_runtimes_own_words_only_with_v() {
    let t = TestEnv::new();
    let jar = t.jar("p/A.jar", "name: A\nmain: a.A\nversion: 1\n");
    let jar = jar.to_str().unwrap();
    let (code, _, err) = t.run(&args(&["--exec", "list", "--plugin", jar, "--no-cache"]));
    assert_eq!(code, 0, "{err}");
    for own in [
        "resolve: ",
        "bake: ",
        "boot: ",
        "commit: ",
        "Preparing",
        "A.jar\n",
    ] {
        assert!(!err.contains(&format!("  {own}")), "{own}: {err}");
    }
    let marks = [
        "Uploaded ",
        "Building paper@1.21.4",
        "Ready \u{b7} built in ",
        "> list",
    ];
    let at: Vec<usize> = marks.iter().map(|m| err.find(m).expect(m)).collect();
    assert!(at.is_sorted(), "{err}");
    let (_, _, err) = t.run(&args(&["--exec", "list", "--plugin", jar, "--no-cache", "-v"]));
    assert!(err.contains("boot: booting the snapshot VM"), "{err}");
}

/// An error's `details` with the log `tail`, as the runtime makes them: the server's lines are in it, and once
/// more on their own.
fn log_details(tail: &[impl AsRef<str>]) -> Value {
    let tail: Vec<&str> = tail.iter().map(AsRef::as_ref).collect();
    let servers: Vec<_> = tail.iter().filter_map(|l| l.strip_prefix("paper: ")).collect();
    let mut details = json!({ "log_tail": tail });
    if !servers.is_empty() {
        details["server_log"] = json!(servers);
    }
    details
}

/// A server that ends while it starts: its last words, and the VM's only if there are no others.
#[test]
fn the_vms_lines_of_a_failed_boot_are_for_v() {
    let t = TestEnv::new();
    let fail = |tail: &[&str]| {
        Reply::stream(&[&json!({"event": "error", "error": {"code": "boot_failed",
            "message": "the server ran out of memory", "retryable": false,
            "details": log_details(tail)}})
        .to_string()])
    };
    let vm = [
        "fc: vcpu: IO write @ 0xcf8:0x4 failed",
        "serial: reboot: Restarting system",
    ];
    let server = [
        "paper: [propel-renew] random generators are renewed after a restore",
        "paper: [12:00:01 INFO]: Remapping server...",
        "paper: java.lang.OutOfMemoryError: Java heap space",
        "paper: \tat net.minecraft.Blocks.<clinit>(Blocks.java:7297)",
        "paper: \t... 6 more",
    ];
    t.engine
        .script("POST /v1/snapshots", fail(&[&vm[..], &server].concat()));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 11, "{err}");
    let want = "ran out of memory\n  [12:00:01 INFO]: Remapping server...\n  \
                java.lang.OutOfMemoryError: Java heap space\n\n";
    assert!(err.ends_with(want), "{err}");
    let (_, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert!(vm.iter().chain(&server).all(|l| err.contains(l)), "{err}");
    let (_, out, _) = t.run(&args(&["--exec", "list", "--json"]));
    assert!(out.contains("0xcf8"), "all of it: {out}");
    // Only the last ones of many.
    let many: Vec<String> = (0..40)
        .map(|i| format!("paper: [12:00:01 INFO]: line {i}."))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    t.engine.script("POST /v1/snapshots", fail(&many));
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(
        err.contains("line 25.") && err.contains("line 39.") && !err.contains("line 24."),
        "{err}"
    );
    t.engine.script("POST /v1/snapshots", fail(&vm));
    let (_, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(vm.iter().all(|l| err.contains(l)), "all there is: {err}");
}

/// The runtime knows of `memory_mib` alone, which who says `--mem` has nowhere.
#[test]
fn too_little_memory_is_a_matter_of_mem_without_a_recipe() {
    let t = TestEnv::new();
    let said = "set a larger `memory_mib` under [vm] in propel.toml";
    let failed = json!({"event": "error", "error": {"code": "boot_failed", "retryable": false,
        "message": format!("boot failed: the server ran out of memory: it has 512 MiB; {said}"),
        "details": {"lacked_memory": true}}});
    t.engine
        .script("POST /v1/snapshots", Reply::stream(&[&failed.to_string()]));
    let recipe = t.path("propel.toml");
    let toml = "[server]\ntype = \"paper@1.21.4\"\neula = true\n";
    std::fs::write(&recipe, toml).unwrap();
    let recipe = recipe.display().to_string();
    let than = "Give the server more than 512 MiB with --mem";
    let more = "Give the server more memory with --mem";
    let with = |flags: &[&str]| t.run(&[&["run", "--exec", "list"], flags].concat()).2;
    let plain = ["paper@1.21.4", "--eula"];
    assert!(with(&[&plain[..], &["--mem", "512M"]].concat()).ends_with(&format!("{said}\n  {than}\n\n")));
    assert!(with(&plain).ends_with(&format!("{said}\n  {more}\n\n")));
    assert!(with(&["--recipe", &recipe, "--mem", "512M"]).contains(than));
    assert!(!with(&["--recipe", &recipe]).contains("--mem"), "it is theirs");
    // Whatever its words are.
    let failed =
        json!({"event": "error", "error": {"code": "boot_failed", "retryable": false, "message": said}});
    t.engine
        .script("POST /v1/snapshots", Reply::stream(&[&failed.to_string()]));
    assert!(!with(&plain).contains("--mem"), "another reason");

    // Hardly any left once it is up: no failure yet. The same as a reason to build the server as a whole.
    let t = TestEnv::new();
    let short = json!({"event": "progress", "phase": "prep", "msg": format!("short of memory: only 9 of its 512 MiB are left; {said}")});
    let result = json!({"event": "result", "snapshot": {"id": "snp_0000000000000001", "eligible": true,
        "layering": {"used": false, "reason": "base_not_made", "lacked_memory": true,
            "detail": format!("there is no snapshot without Shop: no memory; {said}")}}});
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[&short.to_string(), &result.to_string()]),
    );
    let (_, _, err) = t.run(&args(&["--exec", "list", "--mem", "512M"]));
    let warning =
        format!("  ⚠  The server is short of memory: only 9 of its 512 MiB are left; {said}\n  {than}\n");
    assert!(err.contains(&warning), "{err}");
    assert!(
        err.contains(&format!(
            "Built as a whole: there is no snapshot without Shop: no memory; {said}\n  {than}\n"
        )),
        "{err}"
    );
}

#[test]
fn progress_shows_messages_never_keepalives() {
    let t = TestEnv::new();
    let (code, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("  boot: booting the snapshot VM\n"), "{err}");
    for bare in ["resolve", "bake", "boot", "warmup", "snapshot", "commit"] {
        assert!(!err.contains(&format!("  {bare}\n")), "a keepalive shown: {err}");
    }
    // Off a terminal, a line that repeats the one before is dropped.
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[
            r#"{"event":"progress","phase":"settle","msg":"settling 3 s"}"#,
            r#"{"event":"progress","phase":"settle"}"#,
            r#"{"event":"progress","phase":"settle","msg":"settling 3 s"}"#,
            r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#,
        ]),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(err.matches("settle: settling 3 s").count(), 1, "{err}");
}

#[test]
fn a_keepalive_never_replaces_the_spinners_detail() {
    let t = TestEnv::new();
    let mut ctx = t.ctx();
    ctx.stderr_tty = true;
    let mut lines = vec![r#"{"event":"progress","phase":"settle","msg":"settling 3 s"}"#];
    lines.extend([r#"{"event":"progress","phase":"settle"}"#; 6]);
    lines.push(r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#);
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&lines).paced(Duration::from_millis(50)),
    );
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    let detail = |d: &str| format!("  \x1b[2m{d}\x1b[0m");
    assert!(err.contains(&detail("settle: settling 3 s")), "{err:?}");
    assert!(!err.contains(&detail("settle")), "{err:?}");
}

#[test]
fn a_build_waits_for_room_where_the_runtime_can() {
    let t = TestEnv::new();
    let mut f = crate::testkit::FEATURES.to_vec();
    f.push(crate::client::SNAPSHOT_WAIT);
    t.set_features(&f);
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "90s"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        t.engine.seen_of("POST /v1/snapshots")[0].body["wait_capacity_ms"],
        90_000
    );
    assert_eq!(
        t.engine.seen_of("POST /v1/instances")[0].body["wait_capacity_ms"],
        90_000,
        "the start waits afresh"
    );
    // 0: refused at once, so the field isn't sent.
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "0"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        t.engine.seen_of("POST /v1/snapshots")[1]
            .body
            .get("wait_capacity_ms")
            .is_none()
    );
    // The runtime's own refusal is its error, sent once: one it didn't wait for says nothing of a
    // wait.
    t.engine.script("POST /v1/snapshots", no_room(1));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(!err.contains("Waited"), "{err}");
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 3);
    // One that ended a wait says how long that was, not how long it could have been.
    let room =
        r#"{"event":"progress","phase":"boot","msg":"waiting for room: needs 2576 MiB, 1280 MiB available"}"#;
    let refused =
        r#"{"event":"error","error":{"code":"capacity_exhausted","message":"no room","retryable":true}}"#;
    let quiet = r#"{"event":"progress","phase":"boot"}"#;
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[room, quiet, refused]).paced(Duration::from_millis(600)),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("Waited 1.") && err.contains(" for room to build"),
        "{err}"
    );
}

#[test]
fn the_summary_keeps_the_wait_apart() {
    let t = TestEnv::new();
    let mut f = crate::testkit::FEATURES.to_vec();
    f.push(crate::client::SNAPSHOT_WAIT);
    t.set_features(&f);
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    let room =
        r#"{"event":"progress","phase":"boot","msg":"waiting for room: needs 2576 MiB, 1280 MiB available"}"#;
    let boot = r#"{"event":"progress","phase":"boot","msg":"booting the snapshot VM"}"#;
    let built = r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#;
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[room, boot, built]).paced(Duration::from_millis(1100)),
    );
    let spawned = json!({"id": "i-9", "name": "x", "state": "ready", "snapshot": "snp_0000000000000001",
        "timings_ms": {"api_to_ready": 93_800.0, "admit": 92_500.0, "queued": 92_000.0}});
    t.engine
        .script_once("POST /v1/instances", Reply::json(201, &spawned));
    t.engine.script("GET /v1/instances/i-9/logs", Reply::stream(&[]));
    let (code, _, err) = t.run(&["start", "paper@1.21.4", "--eula"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("waited 1m33s for room · built in 1."), "{err}");
    assert!(err.contains("· 1.8s restore"), "{err}");

    // An older runtime doesn't tell waiting from making room: no wait is claimed.
    let spawned = json!({"id": "i-9", "name": "x", "state": "ready", "snapshot": "snp_0000000000000001",
        "timings_ms": {"api_to_ready": 3_800.0, "admit": 3_500.0}});
    t.engine
        .script_once("POST /v1/instances", Reply::json(201, &spawned));
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#]),
    );
    let (code, _, err) = t.run(&["start", "paper@1.21.4", "--eula"]);
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("waited") && err.contains("· 3.8s restore"), "{err}");
}

/// Each of a build's VMs may wait, also when the build is sent again: what ran between two waits,
/// in a refused attempt too, is work.
#[test]
fn a_builds_waits_add_up_and_its_work_is_none_of_them() {
    let progress = |msg: &str| json!({"event": "progress", "phase": "boot", "msg": msg}).to_string();
    let room = progress("waiting for room: needs 2576 MiB, 1280 MiB available");
    let (bake, quiet) = (progress("baking"), r#"{"event":"progress","phase":"boot"}"#);
    let refused =
        r#"{"event":"error","error":{"code":"capacity_exhausted","message":"no room","retryable":true}}"#;
    let pace = Duration::from_millis(700);

    let t = TestEnv::new();
    let mut f = crate::testkit::FEATURES.to_vec();
    f.push(crate::client::SNAPSHOT_WAIT);
    t.set_features(&f);
    // Waits 0.7 s, bakes 0.7 s, waits 1.4 s.
    let lines = [&room, bake.as_str(), &room, quiet, refused];
    t.engine
        .script("POST /v1/snapshots", Reply::stream(&lines).paced(pace));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(err.contains("Waited 2."), "{err}");

    // An older runtime refuses the second VM after a 1.4 s bake.
    let t = TestEnv::new();
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    let built = r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#;
    let once = |r| t.engine.script_once("POST /v1/snapshots", r);
    once(Reply::stream(&[bake.as_str(), quiet, refused]).paced(pace));
    once(Reply::stream(&[bake.as_str(), built]));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("waited 1."), "{err}");
}

#[test]
fn a_build_stops_at_a_plugin_failure_unless_it_is_wanted() {
    let t = TestEnv::new();
    let sent = |a: &[&str]| {
        let n = t.engine.seen_of("POST /v1/snapshots").len();
        assert_eq!(t.run(&args(a)).0, 0);
        t.engine.seen_of("POST /v1/snapshots")[n].body["fail_on_log"].clone()
    };
    assert_eq!(sent(&["--exec", "list"]), json!(crate::logscan::fail_on_log()));
    assert_eq!(sent(&["--exec", "list", "--allow-plugin-errors"]), Value::Null);
    assert_eq!(sent(&["--exec", "list", "--keep-on-fail"]), Value::Null);
    t.set_features(&crate::testkit::features_without(crate::client::FAIL_ON_LOG));
    assert_eq!(
        sent(&["--exec", "list"]),
        Value::Null,
        "an older runtime refuses it"
    );

    // What it stopped at is shown from the failure on, without the runtime's prefixes.
    let mut tail = vec![
        "fc: Could not load 'x'".to_owned(),
        "paper: [12:00:01 ERROR]: Could not load 'plugins/Bad.jar' in folder 'plugins'".to_owned(),
        "paper: Caused by: java.lang.ClassNotFoundException: bad.Main".to_owned(),
    ];
    tail.extend((0..40).map(|i| format!("paper: [12:00:01 INFO]: line {i}")));
    let fail = |tail: &[String]| {
        Reply::stream(&[&json!({"event": "error", "error": {"code": "boot_failed",
            "message": "the server logged: …", "retryable": false, "details": log_details(tail)}})
        .to_string()])
    };
    t.engine.script("POST /v1/snapshots", fail(&tail));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 12, "{err}");
    assert!(err.contains("ClassNotFoundException: bad.Main"), "{err}");
    assert!(!err.contains("paper: ") && !err.contains("fc: "), "{err}");
    assert!(err.contains("line 12") && !err.contains("line 13"), "{err}");
    // A plugin's own words at INFO are no plugin failure, whatever the build failed of.
    let info = ["paper: [12:00:01 INFO]: [Shop] Could not load 'prices.yml', using defaults".to_owned()];
    t.engine.script("POST /v1/snapshots", fail(&info));
    assert_eq!(t.run(&args(&["--exec", "list"])).0, 11);
}

/// A box keeps being one on a checkpoint's snapshot of another name; someone else's server on a box
/// snapshot never is.
#[test]
fn a_box_is_told_by_its_owner() {
    let t = TestEnv::new();
    assert_eq!(t.run(&["start", "paper@1.21.4", "--eula", "--name", "one"]).0, 0);
    let i = t.engine.instances()[0].clone();
    assert_eq!(i["owner"], "box");
    t.engine.checkpoint(i["id"].as_str().unwrap(), "snp_mark", "mark");
    let (_, out, _) = t.run(&["ls"]);
    assert!(out.contains("one"), "{out}");
    assert_eq!(t.run(&["stop", "one"]).0, 0);
    assert!(t.engine.instances().is_empty());

    // An older runtime doesn't know the field.
    t.set_features(&crate::testkit::features_without(crate::client::OWNER));
    assert_eq!(t.run(&["start", "paper@1.21.4", "--eula", "--name", "two"]).0, 0);
    assert!(t.engine.instances()[0].get("owner").is_none());
    assert_eq!(t.run(&["stop", "two"]).0, 0);
}

#[test]
fn a_start_out_of_room_says_how_long_it_waited() {
    let t = TestEnv::new();
    let refused = |after| {
        let r = Reply::error(503, "capacity_exhausted", "no room", json!({"unit": "MiB"}));
        t.engine
            .script_once("POST /v1/instances", r.after(Duration::from_millis(after)));
    };
    refused(1200);
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "90s"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("Waited 1.") && err.contains(" for room to start the server"),
        "{err}"
    );
    // A busy store before that is another wait.
    for _ in 0..3 {
        t.engine.script_once("POST /v1/instances", Reply::store_busy());
    }
    refused(0);
    let mut ctx = t.ctx();
    ctx.poll = Duration::from_millis(400);
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list", "--wait-capacity", "90s"]));
    assert_eq!(code, 13, "{err}");
    assert!(!err.contains("Waited"), "{err}");
    refused(1200);
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "0"]));
    assert_eq!(code, 13, "{err}");
    assert!(!err.contains("Waited"), "{err}");
}

#[test]
fn a_build_refused_for_room_is_sent_again() {
    let t = TestEnv::new();
    t.engine.script_once("POST /v1/snapshots", no_room_of(0, 1280));
    t.engine.script_once("POST /v1/snapshots", no_room_of(0, 1312));
    let (code, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert_eq!(code, 0, "{err}");
    let builds = t.engine.seen_of("POST /v1/snapshots");
    assert_eq!(builds.len(), 3);
    assert!(
        builds.iter().all(|b| b.body.get("wait_capacity_ms").is_none()),
        "an older runtime doesn't know it"
    );
    assert_eq!(
        err.matches("waiting for room").count(),
        1,
        "one status line: {err}"
    );
    assert!(
        err.contains("waiting for room: needs 4624 MiB, 1280 MiB available"),
        "{err}"
    );
    assert_eq!(err.matches("resolve: resolving the recipe").count(), 1, "{err}");
    assert!(err.contains("boot: booting the snapshot VM"), "{err}");
}

#[test]
fn on_a_terminal_the_wait_shows_the_latest_numbers() {
    let t = TestEnv::new();
    let mut ctx = t.ctx();
    ctx.stderr_tty = true;
    t.engine.script_once("POST /v1/snapshots", no_room_of(1, 1280));
    t.engine.script_once("POST /v1/snapshots", no_room_of(1, 1312));
    // The resent build says what it said before: on a terminal it is still news.
    t.engine.script_once(
        "POST /v1/snapshots",
        Reply::stream(&[
            r#"{"event":"progress","phase":"resolve","msg":"resolving the recipe"}"#,
            r#"{"event":"result","snapshot":{"id":"snp_0000000000000001","eligible":true}}"#,
        ])
        .paced(Duration::from_millis(200)),
    );
    t.engine.add_snapshot("snp_0000000000000001", "box-x");
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    let detail = |d: &str| format!("  \x1b[2m{d}\x1b[0m");
    for n in [1280, 1312] {
        let w = format!("waiting for room: needs 4624 MiB, {n} MiB available");
        assert!(err.contains(&detail(&w)), "{err:?}");
    }
    let last = err.rfind(&detail("resolve: resolving the recipe")).unwrap();
    assert!(last > err.find("1312 MiB").unwrap(), "{err:?}");
}

#[test]
fn a_build_waits_only_until_the_deadline() {
    let t = TestEnv::new();
    t.engine.script("POST /v1/snapshots", no_room(1));
    let t0 = Instant::now();
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "1s"]));
    assert_eq!(code, 13, "{err}");
    assert!(t0.elapsed() >= Duration::from_secs(1));
    assert!(err.contains("Waited 1."), "{err}");
    // retry_after_s 1, cut to what is left: twice.
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 2);
    assert!(t.engine.seen_of("POST /v1/instances").is_empty());

    assert_eq!(err.matches("waiting for room").count(), 1, "a log says so: {err}");

    // 0: today's instant failure.
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "0"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        !err.contains("waiting for room") && !err.contains("Waited"),
        "{err}"
    );
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 3, "sent once");
    // A wait too long for the clock is no panic: it waits until stopped.
    let ctx = t.ctx();
    let h = stop_later(ctx.signal, 2, 100);
    let (code, _, err) = t.run_with(
        &ctx,
        &args(&["--exec", "list", "--wait-capacity", "18446744073709551615"]),
    );
    h.join().unwrap();
    assert_eq!(code, 130, "{err}");
}

#[test]
fn a_stop_signal_ends_the_wait_for_room() {
    let t = TestEnv::new();
    t.engine.script("POST /v1/snapshots", no_room(1));
    let ctx = t.ctx();
    let h = stop_later(ctx.signal, 2, 200);
    let t0 = Instant::now();
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list", "--wait-capacity", "30s"]));
    h.join().unwrap();
    assert_eq!(code, 130, "{err}");
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(t.engine.seen_of("POST /v1/instances").is_empty());
}

/// A box snapshot of `gib` GiB on disk, created on day `day` of November.
fn cached(t: &TestEnv, id: &str, name: &str, day: u32, gib: u64) {
    t.engine.add_snapshot(id, name);
    t.engine.edit_snapshot(
        id,
        &json!({"created_at": format!("2026-11-{day:02}T10:00:00Z"),
                // The 2 GiB of its memory are in RAM.
                "bytes": (2 + gib) << 30}),
    );
}

fn names(t: &TestEnv) -> Vec<String> {
    t.engine
        .snapshots()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn retention_removes_the_unusable_and_the_least_recently_used_beyond_the_budget() {
    let t = TestEnv::new();
    cached(&t, "snp_busy", "box-busy-1", 1, 4);
    cached(&t, "snp_old", "box-old-1", 2, 4);
    cached(&t, "snp_new", "box-new-1", 3, 4);
    cached(&t, "snp_dead", "box-dead-1", 4, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    cached(&t, "snp_mine", "mine", 1, 50);
    t.engine.edit_snapshot("snp_mine", &json!({"eligible": false}));
    t.engine.add_instance("ins_busy", "busy", "snp_busy");
    let mut ctx = t.ctx();
    ctx.env.set("PROPEL_BOX_CACHE_MAX", "9GiB");
    let (code, out, err) = t.run_with(&ctx, &args(&["--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    // busy 4 (in use) + old 4 + new 4 + this run's 1 = 13 GiB: the least recently used that may
    // go goes.
    let left = names(&t);
    assert_eq!(left.len(), 4, "{left:?}");
    assert!(left.contains(&"box-busy-1".into()) && left.contains(&"box-new-1".into()));
    assert!(left.contains(&"mine".into()), "never another tool's");
    assert!(!left.contains(&"box-old-1".into()) && !left.contains(&"box-dead-1".into()));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["pruned"],
        json!([{"id": "snp_dead", "name": "box-dead-1", "reason": "unusable", "disk_bytes": 1u64 << 30},
               {"id": "snp_old", "name": "box-old-1", "reason": "budget", "disk_bytes": 4u64 << 30}])
    );
    // Then the sweep, with the grace: the two removed snapshots' server images went too.
    let sweeps = t.engine.seen_of("POST /v1/snapshots/prune");
    let body = |dry: bool| crate::testkit::prune_body(dry, Some(crate::commands::cache::GRACE.as_secs()));
    assert_eq!(
        sweeps.iter().map(|r| r.body.clone()).collect::<Vec<_>>(),
        [body(true), body(false)],
        "a dry run first"
    );
    assert_eq!(v["swept_bytes"], 2 * crate::testkit::IMAGE_BYTES);
    assert!(
        !t.engine.seen().iter().any(|r| r.target.contains("force=true")),
        "never forced"
    );
    let listed = t.engine.seen_of("GET /v1/instances$");
    assert_eq!(
        listed.iter().map(|r| r.target.as_str()).collect::<Vec<_>>(),
        ["/v1/instances"],
        "one listing of instances, the live ones"
    );

    // Quiet when nothing goes, and no sweep; one line when something does.
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("box snapshot(s)"), "{err}");
    assert_eq!(t.engine.seen_of("POST /v1/snapshots/prune").len(), 2);
    cached(&t, "snp_more", "box-more-1", 2, 6);
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains(&format!(
            "Removed 1 box snapshot(s), 6.0 GiB of disk; the sweep freed {} of images and uploads",
            crate::units::human_bytes(crate::testkit::IMAGE_BYTES)
        )),
        "{err}"
    );
}

#[test]
fn retentions_sweep_keeps_young_uploads_and_never_runs_without_a_grace() {
    let t = TestEnv::new();
    let ctx = t.ctx();
    let c = client::Client::open(&ctx, &mut |_| {}).unwrap();
    // Two uploads no snapshot uses: one 11 minutes old, one just now (another run's, for a build
    // about to start).
    let mut digests = Vec::new();
    for (name, body) in [("old.jar", "old"), ("young.jar", "young")] {
        let f = t.path(name);
        std::fs::write(&f, body).unwrap();
        let (sha, n) = crate::inputs::sha256_file(&f).unwrap();
        c.put_blob(&sha, &f, n).unwrap();
        digests.push(sha);
    }
    t.engine.age_blob(&digests[0], Duration::from_secs(11 * 60));
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    let (code, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["swept_bytes"], crate::testkit::IMAGE_BYTES + 3, "{v}");
    assert!(!t.engine.has_blob(&digests[0]), "the old upload went");
    assert!(t.engine.has_blob(&digests[1]), "the young one stays");

    // A runtime without the grace: retention never sweeps (it would take the young upload).
    t.set_features(&features_without(client::PRUNE_GRACE));
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    let (code, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["pruned"][0]["id"], "snp_dead");
    assert_eq!(v["swept_bytes"], 0);
    assert_eq!(
        t.engine.seen_of("POST /v1/snapshots/prune").len(),
        2,
        "only the first run's"
    );
    assert!(t.engine.has_blob(&digests[1]));
}

#[test]
fn retentions_sweep_spares_other_tools_and_a_busy_store() {
    let t = TestEnv::new();
    let dead = |t: &TestEnv| {
        cached(t, "snp_dead", "box-dead-1", 2, 1);
        t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    };
    // The sweep would take another tool's broken snapshot: skipped, with a warning.
    dead(&t);
    t.engine.script_once(
        "POST /v1/snapshots/prune",
        Reply::json(
            200,
            &json!({"removed": ["snp_9"], "freed_bytes": 5, "dry_run": true,
                    "details": [{"what": "snp_9", "reason": "invalid", "bytes": 5}]}),
        ),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Removed 1 box snapshot(s), 1.0 GiB of disk"),
        "{err}"
    );
    assert!(!err.contains("the sweep freed"), "{err}");
    assert!(err.contains("1 snapshot(s) Propel Box didn't make"), "{err}");
    assert_eq!(
        t.engine.seen_of("POST /v1/snapshots/prune").len(),
        1,
        "only the dry run"
    );
    // The store stays busy: quietly left to the next sweep.
    dead(&t);
    t.engine.script("POST /v1/snapshots/prune", Reply::store_busy());
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Removed 1 box snapshot(s)") && !err.contains("Couldn't tidy"),
        "{err}"
    );
    assert!(
        t.engine.seen_of("POST /v1/snapshots/prune").len() > 1,
        "it tried (the wait itself: client tests)"
    );
    // Another failure: what went, then why the tidying stopped.
    dead(&t);
    t.engine.script(
        "POST /v1/snapshots/prune",
        Reply::status(500, "internal", "disk on fire"),
    );
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Removed 1 box snapshot(s)")
            && err.contains("Couldn't tidy the box snapshots: disk on fire"),
        "{err}"
    );
}

#[test]
fn retention_keeps_the_snapshot_it_used_and_can_be_turned_off() {
    let t = TestEnv::new();
    cached(&t, "snp_a", "box-a-1", 1, 2);
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    let mut ctx = t.ctx();
    ctx.env.set("PROPEL_BOX_CACHE_MAX", "0");
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(names(&t).len(), 2, "no budget, but an unusable one still goes");
    // 1 MiB: everything is over it, but this run's own snapshot stays.
    ctx.env.set("PROPEL_BOX_CACHE_MAX", "1");
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(names(&t).len(), 1);
    assert!(names(&t)[0].starts_with("box-paper-1.21.4-"));
    // start too (another recipe: a new snapshot). The run's, built just now, stays.
    cached(&t, "snp_b", "box-b-1", 1, 2);
    let before = names(&t)[0].clone();
    let start = [
        "start",
        "paper@1.21.4",
        "--eula",
        "--name",
        "s",
        "--prop",
        "motd=x",
    ];
    let (code, _, err) = t.run_with(&ctx, &start);
    assert_eq!(code, 0, "{err}");
    let left = names(&t);
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.contains(&before) && !left.contains(&"box-b-1".into()));
}

#[test]
fn retention_never_takes_a_snapshot_built_or_used_just_now() {
    let t = TestEnv::new();
    let mut ctx = t.ctx();
    ctx.env.set("PROPEL_BOX_CACHE_MAX", "1");
    // Another run's snapshot, built a minute ago, and one restored from a minute ago.
    let recent = crate::units::rfc3339(std::time::SystemTime::now() - Duration::from_secs(60));
    cached(&t, "snp_fresh", "box-fresh-1", 1, 2);
    t.engine
        .edit_snapshot("snp_fresh", &json!({"created_at": recent}));
    cached(&t, "snp_used", "box-used-1", 1, 2);
    t.engine
        .edit_snapshot("snp_used", &json!({"last_restored_at": recent}));
    cached(&t, "snp_old", "box-old-1", 1, 2);
    let (code, _, err) = t.run_with(&ctx, &args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    let left = names(&t);
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(!left.contains(&"box-old-1".into()));
}

#[test]
fn retention_never_fails_a_run_nor_follows_a_stop() {
    let t = TestEnv::new();
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    cached(&t, "snp_dead2", "box-dead-2", 1, 1);
    t.engine.edit_snapshot("snp_dead2", &json!({"eligible": false}));
    t.engine.script(
        "DELETE /v1/snapshots/snp_dead2",
        Reply::status(500, "internal", "disk on fire"),
    );
    let (code, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["pruned"][0]["id"], "snp_dead", "what went before it failed");
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Removed 1 box snapshot(s), 1.0 GiB of disk")
            && err.contains("Couldn't tidy the box snapshots: disk on fire"),
        "what went, then why it stopped: {err}"
    );

    let t = TestEnv::new();
    cached(&t, "snp_dead", "box-dead-1", 2, 1);
    t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
    let ctx = on_a_terminal(&t);
    let h = t.stop_once_said(&ctx, 2, FOLLOWING);
    let (code, _, _) = t.run_with(&ctx, &PAPER);
    h.join().unwrap();
    assert_eq!(code, 0);
    assert!(
        t.engine.seen_of("DELETE /v1/snapshots").is_empty(),
        "a stop exits at once"
    );

    let (code, _, err) = t.run_with(
        &{
            let mut c = t.ctx();
            c.env.set("PROPEL_BOX_CACHE_MAX", "lots");
            c
        },
        &args(&["--exec", "list"]),
    );
    assert_eq!(code, 14);
    assert!(err.contains("PROPEL_BOX_CACHE_MAX"), "{err}");
}

#[test]
fn a_stop_during_retention_ends_it_silently() {
    for start in [false, true] {
        let t = TestEnv::new();
        cached(&t, "snp_dead", "box-dead-1", 2, 1);
        t.engine.edit_snapshot("snp_dead", &json!({"eligible": false}));
        // The removal hangs; Ctrl-C comes meanwhile.
        t.engine.script(
            "DELETE /v1/snapshots/snp_dead",
            Reply::stream(&["{}", "{}", "{}", "{}"]).paced(Duration::from_secs(1)),
        );
        let ctx = t.ctx();
        let flag = ctx.signal;
        let engine = t.engine.clone();
        let stopper = std::thread::spawn(move || {
            let t0 = Instant::now();
            while engine.seen_of("DELETE /v1/snapshots/snp_dead").is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            flag.store(2, Ordering::SeqCst);
        });
        let argv: Vec<&str> = if start {
            vec!["start", "paper@1.21.4", "--eula"]
        } else {
            args(&["--exec", "list"])
        };
        let t0 = Instant::now();
        let (code, _, err) = t.run_with(&ctx, &argv);
        stopper.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(2500), "at once");
        assert!(!err.contains("Couldn't tidy"), "{err}");
        if start {
            // Stopped before it said where its box is: the box goes.
            assert_eq!(code, 130, "{err}");
            assert_eq!(t.engine.seen_of("DELETE /v1/instances/").len(), 1);
            assert!(t.engine.instances().is_empty());
        } else {
            assert_eq!(code, 0, "the run itself passed: {err}");
        }
    }
}

#[test]
fn a_snapshot_removed_before_the_spawn_is_built_again_once() {
    let t = TestEnv::new();
    let jar = t.jar("p.jar", "name: P\nversion: 1\nmain: p.P\n");
    let jar = jar.to_str().unwrap();
    t.engine.lose_spawns(1);
    let (code, out, err) = t.run(&args(&["--plugin", jar, "--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    let builds = t.engine.seen_of("POST /v1/snapshots");
    assert_eq!(builds.len(), 2);
    assert_eq!(
        t.engine.seen_of("POST /v1/blobs").len(),
        2,
        "the sweep took the upload too: sent again"
    );
    let snaps = t.engine.snapshots();
    assert_eq!(snaps.len(), 1, "the first one is gone");
    let rebuilt = snaps[0]["id"].as_str().unwrap();
    let spawns = t.engine.seen_of("POST /v1/instances$");
    assert_eq!(spawns.len(), 2);
    assert_ne!(spawns[0].body["snapshot"], rebuilt, "a new build, a new id");
    assert_eq!(spawns[1].body["snapshot"], rebuilt);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["snapshot"]["id"], rebuilt);
    assert_eq!(v["snapshot"]["cached"], false);
    assert_eq!(v["instance"]["snapshot"], rebuilt);

    // Twice: a restore failure that says why.
    t.engine.lose_spawns(2);
    let (code, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 11, "{err}");
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 4);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "restore_failed");
    assert!(
        v["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("PROPEL_BOX_CACHE_MAX")
    );
    assert_eq!(
        v["snapshot"]["id"], v["error"]["details"]["id"],
        "the rebuilt one: {v}"
    );
    assert_ne!(v["snapshot"]["id"], rebuilt);
}

#[test]
fn an_upload_swept_before_the_build_is_sent_again_once() {
    let t = TestEnv::new();
    let jar = t.jar("p.jar", "name: P\nversion: 1\nmain: p.P\n");
    let jar = jar.to_str().unwrap();
    t.engine.lose_uploads(1);
    let (code, _, err) = t.run(&args(&["--plugin", jar, "--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("An upload was swept before the build used it"),
        "{err}"
    );
    assert_eq!(t.engine.seen_of("POST /v1/snapshots$").len(), 2);
    assert_eq!(t.engine.seen_of("POST /v1/blobs").len(), 2, "uploaded again");
    assert_eq!(t.engine.snapshots().len(), 1);

    // Twice: the runtime's refusal.
    t.engine.lose_uploads(2);
    let (code, _, err) = t.run(&args(&["--plugin", jar, "--exec", "list", "--no-cache"]));
    assert_eq!(code, 14, "{err}");
    assert!(err.contains("was not uploaded"), "{err}");
    assert_eq!(t.engine.seen_of("POST /v1/snapshots$").len(), 4);
}

#[test]
fn a_rebuild_refused_for_room_waits_too() {
    let t = TestEnv::new();
    t.engine.lose_spawns(1);
    t.engine.script_once("POST /v1/snapshots", Reply::pass());
    t.engine.script_once("POST /v1/snapshots", no_room(0));
    let (code, _, err) = t.run(&args(&["--exec", "list", "--wait-capacity", "5s"]));
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("building it again"), "{err}");
    let builds = t.engine.seen_of("POST /v1/snapshots");
    assert_eq!(builds.len(), 3, "built, refused, built again");
    assert!(builds.iter().all(|b| b.body.get("wait_capacity_ms").is_none()));
    let spawns = t.engine.seen_of("POST /v1/instances$");
    assert_eq!(spawns[1].body["snapshot"], t.engine.snapshots()[0]["id"]);
}

#[test]
fn a_busy_store_is_waited_for_at_every_step() {
    let t = TestEnv::new();
    let jar = t.jar("plugins/Hello.jar", "name: Hello\nmain: a.B\nversion: 1\n");
    let p = jar.display().to_string();
    // A newer runtime's blob check says so without a body.
    t.engine.script_once("HEAD /v1/blobs", Reply::store_busy());
    t.engine.script_once("POST /v1/blobs", Reply::store_busy());
    t.engine.script_once("POST /v1/snapshots", Reply::store_busy());
    t.engine.script_once("POST /v1/instances", Reply::store_busy());
    let (code, _, err) = t.run(&args(&["--plugin", &p, "--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(t.engine.seen_of("POST /v1/blobs").len(), 2);
    assert_eq!(
        t.engine.seen_of("HEAD /v1/blobs").len(),
        3,
        "sent again, then checked once more after the upload"
    );
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), 2);
    assert_eq!(t.engine.seen_of("POST /v1/instances$").len(), 2);
    // Busy for good: the runtime's refusal, in propel terms.
    t.engine.script("POST /v1/instances", Reply::store_busy());
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("snapshot store is busy") && !err.contains("propel-engine"),
        "{err}"
    );
}

#[test]
fn retention_spares_what_may_come_back_and_a_busy_store() {
    let t = TestEnv::new();
    cached(&t, "snp_host", "box-host-1", 1, 1);
    cached(&t, "snp_vmm", "box-vmm-1", 2, 1);
    let reason =
        |f: &str, k: &str| json!({"eligible": false, "ineligible_reasons": [{"field": f, "kind": k}]});
    t.engine
        .edit_snapshot("snp_host", &reason("host", "host_unknown"));
    t.engine
        .edit_snapshot("snp_vmm", &reason("fingerprint.vmm.name", "mismatch"));
    cached(&t, "snp_old", "box-old-1", 3, 1);
    cached(&t, "snp_older", "box-older-1", 2, 1);
    t.engine
        .edit_snapshot("snp_old", &reason("expires_at", "expired"));
    t.engine
        .edit_snapshot("snp_older", &reason("expires_at", "expired"));
    // The store stays busy: the first removal gives up after a while, and the rest wait for the
    // next run.
    t.engine.script("DELETE /v1/snapshots/", Reply::store_busy());
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0, "{err}");
    assert!(
        !err.contains("box snapshot(s)") && !err.contains("Couldn't tidy"),
        "{err}"
    );
    let tried: Vec<_> = t
        .engine
        .seen_of("DELETE /v1/snapshots/")
        .iter()
        .map(|r| r.target.clone())
        .collect();
    assert!(tried.iter().all(|r| r == "/v1/snapshots/snp_old"), "{tried:?}");
    assert!(tried.len() > 1, "it waited for the store");
    t.engine.script(
        "DELETE /v1/snapshots/",
        Reply::json(200, &json!({"removed": [], "freed_bytes": 0})),
    );
    let (code, _, _) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 0);
    let targets: Vec<_> = t
        .engine
        .seen_of("DELETE /v1/snapshots/")
        .iter()
        .skip(tried.len())
        .map(|r| r.target.clone())
        .collect();
    assert_eq!(
        targets,
        ["/v1/snapshots/snp_old", "/v1/snapshots/snp_older"],
        "never host_unknown or the other backend's"
    );
}

#[test]
fn retention_skips_a_runtime_that_is_down() {
    let t = TestEnv::new();
    t.engine
        .script("POST /v1/instances", Reply::raw(200, "{}").without_api());
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert_eq!(code, 13, "{err}");
    assert!(t.engine.seen_of("GET /v1/snapshots").is_empty(), "no tidying");
    // A runtime only missing a feature is up: retention runs.
    t.set_features(&features_without(client::META.feature));
    let (code, _, _) = t.run(&args(&["--meta", "{}", "--exec", "list"]));
    assert_eq!(code, 13);
    assert_eq!(t.engine.seen_of("GET /v1/snapshots").len(), 1);
}

#[test]
fn how_a_new_snapshot_got_its_plugins() {
    let t = TestEnv::new();
    let layered = json!({"used": true, "base": "snp_01", "late": ["Shop"], "problems": ["Shop is late", "so"], "next_late": ["Bank"]});
    t.engine.set_layering(layered.clone());
    let only = "Only Shop was loaded anew, into a snapshot of the rest";
    let differs =
        "Noticed while loading, and maybe not so in a server built as a whole (--no-layers): Shop is late";
    let (code, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert_eq!(code, 0, "{err}");
    let next = "Propel prepares for more changes of Bank in the background";
    assert!(
        err.contains(only) && err.contains(next) && err.contains(&format!("{differs} (and 1 more: -v)")),
        "{err}"
    );
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["snapshot"]["layering"], layered, "as the runtime has it");
    // From the cache there is nothing to say of it.
    let (_, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    assert!(
        err.contains("cache hit") && ![only, next, differs].iter().any(|l| err.contains(l)),
        "{err}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["snapshot"]["layering"],
        layered
    );

    let fresh = |more: &[&str]| {
        t.run(&[&args(&["--exec", "list", "--no-cache"])[..], more].concat())
            .2
    };
    let working =
        json!({"used": true, "late": ["Shop"], "problems": ["Nobody waited for Shop"], "unwaited": ["Shop"]});
    t.engine.set_layering(working);
    let wait = "(--no-layers): Nobody waited for Shop\n  With --no-cache the build waits for Shop\n";
    assert!(fresh(&[]).contains(wait));
    // More than its first line only with -v, and a sentence once.
    t.engine.set_layering(
        json!({"used": false, "reason": "needs_start", "detail": "Shop: it starts early\nin 2 ways"}),
    );
    let err = fresh(&["-v"]);
    assert_eq!(err.matches("Shop: it starts early").count(), 1, "{err}");
    assert!(!err.contains("--mem"), "nothing lacked memory: {err}");
    assert!(err.contains("in 2 ways") && !fresh(&[]).contains("in 2 ways"));
    t.engine
        .set_layering(json!({"used": false, "reason": "needs_bake", "detail": "asks for a start"}));
    assert!(fresh(&[]).contains("Built as a whole: asks for a start"));
    assert!(!fresh(&["--bake"]).contains("Built as a whole"));
    // Why it starts twice was said already.
    let jar = t.jar(
        "p/Libs.jar",
        "name: L\nmain: a.B\nversion: 1\nlibraries: [a:b:1]\n",
    );
    let err = fresh(&["--plugin", jar.to_str().unwrap()]);
    assert!(
        err.contains("starts twice") && !err.contains("Built as a whole"),
        "{err}"
    );
    // The recipe asks for it.
    let recipe = t.path("propel.toml");
    let toml = "[server]\ntype = \"paper@1.21.4\"\neula = true\n[snapshot]\nbake = ";
    let from = |bake: &str| {
        std::fs::write(&recipe, format!("{toml}{bake}\n")).unwrap();
        t.run(&["run", "--recipe", &recipe.display().to_string(), "--exec", "list"])
            .2
    };
    assert!(!from("true").contains("Built as a whole"));
    assert!(from("false").contains("Built as a whole"));
}

#[test]
fn a_server_that_no_player_could_join_is_a_warning_each_time() {
    let t = TestEnv::new();
    let said = json!({"problem": "the runtime's own", "reason": "failed", "detail": "Members only"});
    t.engine.set_warmup_join(said.clone());
    let warning = "  ⚠  Propel couldn't log a player in before the snapshot, so the first player on each server \
                   from it waits some seconds longer: \"Members only\"\n  If that is fine, set `warmup_join = \
                   false` under [snapshot] in the recipe\n";
    // Built, then from the cache, also where hardly anything is said.
    for more in [&["--json"][..], &["--json"], &["-q"], &["--json", "-q"]] {
        let (code, out, err) = t.run(&[&args(&["--exec", "list"])[..], more].concat());
        assert_eq!(code, 0, "{err}");
        assert_eq!(err.matches(warning).count(), 1, "{more:?}: {err}");
        assert!(!err.contains("runtime's own"), "{err}");
        if more.contains(&"--json") {
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["snapshot"]["warmup_join"], said, "as the runtime has it");
        }
    }
    let (_, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--json"]);
    assert!(err.contains(warning), "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["snapshot"]["warmup_join"], said);

    // Nothing of an older runtime, nor where all is well.
    let t = TestEnv::new();
    let (_, out, err) = t.run(&args(&["--exec", "list", "--json"]));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(v["snapshot"].get("warmup_join").is_none(), "{out}");
    assert!(!err.contains('⚠'), "{err}");
    t.engine.set_warmup_join(json!({"required": true}));
    let (_, _, err) = t.run(&args(&["--exec", "list", "--no-cache"]));
    assert!(!err.contains('⚠'), "{err}");
}

#[test]
fn what_the_answer_says_of_the_plugins_is_no_progress() {
    let t = TestEnv::new();
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[
            r#"{"event":"progress","phase":"resolve","msg":"whole build: there is no base"}"#,
            r#"{"event":"progress","phase":"boot","msg":"late plugins: Shop is late"}"#,
            r#"{"event":"progress","phase":"boot","msg":"booting"}"#,
            r#"{"event":"result","snapshot":{"id":"snp_1","eligible":true}}"#,
        ]),
    );
    let (_, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert!(
        err.contains("boot: booting") && !["no base", "is late"].iter().any(|m| err.contains(m)),
        "{err}"
    );
    // Without a snapshot no answer has it: -v says it then, once.
    t.engine.script(
        "POST /v1/snapshots",
        Reply::stream(&[
            r#"{"event":"progress","phase":"boot","msg":"whole build: Shop didn't load: boom"}"#,
            r#"{"event":"error","error":{"code":"boot_failed","message":"it didn't start","retryable":false}}"#,
        ]),
    );
    let why = "whole build: Shop didn't load: boom";
    let (code, _, err) = t.run(&args(&["--exec", "list"]));
    assert!(code == 11 && !err.contains(why), "{err}");
    let (code, _, err) = t.run(&args(&["--exec", "list", "-v"]));
    assert!(code == 11 && err.matches(why).count() == 1, "{err}");
}

#[test]
fn no_layers_is_the_same_server_built_as_a_whole() {
    let t = TestEnv::new();
    let (code, out, err) = t.run(&["start", "paper@1.21.4", "--eula", "--no-layers", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(
        v["snapshot"].get("layering").is_none(),
        "none of the runtime's: {out}"
    );
    let (_, _, err) = t.run(&["start", "paper@1.21.4", "--eula"]);
    assert!(err.contains("cache hit"), "whoever asks next has it, too: {err}");
    let posts = t.engine.seen_of("POST /v1/snapshots");
    let layers = |i: usize| {
        let recipe: toml::Table = posts[i].body["recipe"].as_str().unwrap().parse().unwrap();
        recipe.get("snapshot").and_then(|s| s.get("layers")?.as_bool())
    };
    assert_eq!((layers(0), layers(1)), (Some(false), None));

    // A runtime that can't: 13, before anything is built.
    t.set_features(&features_without(client::LAYERS.feature));
    let (code, _, err) = t.run(&["start", "paper@1.21.4", "--eula", "--no-layers"]);
    assert_eq!(code, 13, "{err}");
    assert!(
        err.contains("can't take --no-layers") && err.contains("propel update"),
        "{err}"
    );
    assert_eq!(t.engine.seen_of("POST /v1/snapshots").len(), posts.len());
    // On gVisor every server is built so. An older runtime doesn't know the key, so it isn't sent.
    t.set_backend("gvisor");
    let (code, _, err) = t.run(&["start", "paper@1.21.4", "--eula", "--no-layers"]);
    assert_eq!(code, 0, "{err}");
    let posts = t.engine.seen_of("POST /v1/snapshots");
    let sent = posts.last().unwrap().body["recipe"].as_str().unwrap();
    assert!(!sent.contains("layers"), "{sent}");
}
