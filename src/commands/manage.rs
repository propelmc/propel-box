//! A running box, by name or id: `exec`, `reset`, `logs`, `stop`. Each refuses an instance
//! Propel Box didn't start ([`super::find_box`]).
//!
//! - `exec <box> "<cmd>" [--expect RE] [--timeout DUR]`: one console line; its answer on stdout, with
//!   `--expect` the line that matched (exit 10 when none did, 12 when the command threw).
//! - `reset <box>`: back to its snapshot (`POST …/reset`): a fresh server under the same name. The runtime
//!   moves its players along where it can; how many it couldn't, and why, is a line, and `cut_off` in `--json`.
//! - `logs <box> [--follow] [--tail N] [--boot]`: the log since the box was restored (`--boot`:
//!   since the server's first boot, when the snapshot was built), on stdout; `--json` prints it
//!   once as `{box, lines, next}` (`next`: the offset to read on from), so not with `--follow`.
//!   Notes on stderr: that nothing was logged since the restore, where the first boot's log is
//!   (`--follow` says it before it waits),
//!   and which of the first boot's errors mean nothing ([`crate::logscan::EXPECTED`]). Ctrl-C ends
//!   `--follow` with 0.
//! - `stop <box>` / `stop --all`: kill it (and remove a `--no-cache` box's snapshot). When one won't
//!   stop, the others still do; the error says how many didn't, and `--json` has both in its
//!   `details` (`stopped`, `failed`).

use super::{Failures, Out, find_box, instance_json, is_box};
use crate::api::{Instance, strip_ansi};
use crate::cli::{ExecArgs, LogsArgs, Step, StopArgs, TargetArgs};
use crate::client::Client;
use crate::error::{Error, Result, code, exit};
use crate::{logscan, units};
use serde_json::json;

/// `propel box exec`.
pub fn exec(out: &Out<'_>, a: &ExecArgs) -> Result<u8> {
    let step = Step::new(
        &a.line,
        a.expect.as_deref(),
        a.timeout.as_deref().map(units::parse_duration).transpose()?,
    )?;
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &a.target)?;
    let v = super::run::exec_step(out, &client, &inst.id, &step, &mut ui, false)?;
    if out.json {
        out.json_out(&v);
    }
    Ok(exit::PASS)
}

/// `propel box reset`.
pub fn reset(out: &Out<'_>, a: &TargetArgs) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &a.target)?;
    let sp = ui.spin(&format!("Resetting {}", inst.handle()));
    let r = client.reset(&inst.id);
    sp.finish();
    let new = r.map_err(super::not_up)?;
    if out.json {
        let mut v = instance_json(&new);
        v["cut_off"] = json!(new.cut_off);
        out.json_out(&v);
    } else {
        let took = new
            .timings_ms
            .api_to_ready
            .map(|ms| std::time::Duration::from_secs_f64(ms / 1000.0));
        ui.success(&format!("Reset {}", new.handle()), took);
        if let Some(c) = &new.cut_off {
            let who = if c.players == 1 {
                "1 player was".to_owned()
            } else {
                format!("{} players were", c.players)
            };
            ui.status(&format!("{who} cut off, and can join again: {}", c.why));
        }
        ui.end_view();
    }
    Ok(exit::PASS)
}

/// `propel box logs`.
pub fn logs(out: &Out<'_>, a: &LogsArgs) -> Result<u8> {
    if out.json && a.follow {
        return Err(Error::invalid("--json prints the log once: it can't --follow"));
    }
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &a.target)?;
    let from = if a.boot { Some(0) } else { inst.log_offset };
    let color = out.ctx.stdout_color();
    let show = |text: &str| out.line(&if color { text.to_owned() } else { strip_ansi(text) });
    let (text, mut next) = client.log_text(&inst.id, from)?;
    let lines: Vec<&str> = text.lines().collect();
    let last = &lines[lines.len().saturating_sub(a.tail.unwrap_or(usize::MAX))..];
    if out.json {
        let last: Vec<String> = last.iter().map(|l| strip_ansi(l)).collect();
        out.json_out(&json!({ "box": inst.handle(), "lines": last, "next": next.unwrap_or(0) }));
        return Ok(exit::PASS);
    }
    for l in last {
        show(l);
    }
    if lines.is_empty() && !a.boot {
        ui.status("Nothing logged since the box started from its snapshot");
        ui.status(&format!(
            "'propel box logs {} --boot' shows the server's first boot",
            inst.handle()
        ));
        ui.end_view();
    } else if a.boot && logscan::has_expected(&last.join("\n")) {
        ui.status(
            "Errors about the yggdrasil public key and Paper's version, and the warnings about \
             root and offline mode, are expected: the snapshot is built offline, in a VM of its own",
        );
        ui.end_view();
    }
    if !a.follow {
        return Ok(exit::PASS);
    }
    let mut follow = || loop {
        client.logs(&inst.id, next, true, &mut |ev| {
            show(ev.text.trim_end_matches(['\n', '\r']));
            next = Some(ev.next);
            Ok(true)
        })?;
        out.ctx.check_stopped()?;
        match client.instance(&inst.id) {
            Ok(i) if i.is_live() => {}
            // A stop that cut the check short is still a stop.
            Err(e) if e.code == code::CANCELLED => return Err(e),
            _ => return Ok(exit::PASS),
        }
        std::thread::sleep(out.ctx.poll);
    };
    super::followed(follow())
}

/// Kills the box `i`. A `--no-cache` one's snapshot goes with it.
pub fn end(client: &Client<'_>, i: &Instance) -> Result<()> {
    client.kill(&i.id)?;
    if i.snapshot_name.as_deref().is_some_and(crate::recipe::is_tmp_name) {
        let _ = client.remove_snapshot(&i.snapshot, true);
    }
    Ok(())
}

/// `propel box stop`.
pub fn stop(out: &Out<'_>, a: &StopArgs) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let targets = match &a.target {
        Some(t) => vec![find_box(&client, t)?],
        None => client.instances(true)?.into_iter().filter(is_box).collect(),
    };
    let mut stopped = Vec::new();
    let mut failed = Failures::default();
    for i in &targets {
        let killed = failed.fatal().map_or_else(|| end(&client, i), |e| Err(e.clone()));
        if let Err(e) = killed {
            let what = format!("Couldn't stop {}", i.handle());
            failed.add(&what, &i.id, i.name.as_deref(), e);
            continue;
        }
        ui.success(&format!("Stopped {}", i.handle()), None);
        stopped.push(json!({ "id": i.id, "name": i.name }));
    }
    if targets.is_empty() {
        ui.status("No boxes are running");
    }
    let done = json!({ "stopped": stopped });
    let failed = failed.into_error(&mut ui, stopped.len(), "boxes didn't stop", done.clone());
    ui.end_view();
    if let Some(e) = failed {
        return Err(e);
    }
    if out.json {
        out.json_out(&done);
    }
    Ok(exit::PASS)
}

#[cfg(test)]
mod tests {
    use crate::testkit::{Reply, TestEnv};
    use serde_json::json;

    fn with_box(t: &TestEnv) {
        t.engine.add_snapshot("snp_1", "box-paper-1");
        t.engine.add_snapshot("snp_2", "box-tmp-paper-2");
        t.engine.add_snapshot("snp_3", "mine");
        t.engine.add_instance("i-1", "b1", "snp_1");
        t.engine.add_instance("i-2", "b2", "snp_2");
        t.engine.add_instance("i-3", "other", "snp_3");
        t.engine.append_log("i-1", "\x1b[32mone\x1b[0m\ntwo\nthree\n");
    }

    #[test]
    fn exec_prints_the_match() {
        let t = TestEnv::new();
        with_box(&t);
        t.engine
            .on_exec("list", &["There are 0 of a max of 20 players online:"]);
        let (code, out, _) = t.run(&[
            "exec",
            "b1",
            "list",
            "--expect",
            "players online",
            "--timeout",
            "5s",
        ]);
        assert_eq!(code, 0);
        assert_eq!(out, "There are 0 of a max of 20 players online:\n");
        let ex = t.engine.seen_of("POST /v1/instances/i-1/exec");
        assert_eq!(
            ex[0].body,
            serde_json::json!({"line": "list", "expect": "players online", "timeout_ms": 5000})
        );
        let (code, _, err) = t.run(&["exec", "b1", "list", "--expect", "nobody"]);
        assert_eq!(code, 10);
        assert!(err.contains("nothing matching"), "{err}");
        assert!(err.contains("players online:"), "the lines it printed: {err}");
        let (code, out, err) = t.run(&["exec", "b1", "list"]);
        assert_eq!(
            (code, out.as_str()),
            (0, "There are 0 of a max of 20 players online:\n"),
            "its answer is what was asked for"
        );
        assert!(!err.contains("players online"), "{err}");
        let (code, out, _) = t.run(&["exec", "b1", "list", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["matched"], serde_json::Value::Null);
        assert_eq!(t.run(&["exec", "other", "list"]).0, 14);
        assert_eq!(t.run(&["exec", "b1", "list", "--expect", "("]).0, 14);
        assert_eq!(t.run(&["exec", "b1", "list", "--timeout", "x"]).0, 14);
    }

    const THROWN: &[&str] = &[
        "[12:00:01 INFO]: loading",
        "\x1b[31m[12:00:01 ERROR]: Command exception: /shop load",
        "java.lang.IllegalStateException: no shop",
        "\tat shop.Shop.load(Shop.java:18) ~[Shop.jar:?]",
        "\tat java.base/java.lang.Thread.run(Thread.java:1474) ~[?:?]\x1b[0m",
    ];

    #[test]
    fn a_command_that_threw_fails_with_its_answer_printed() {
        let t = TestEnv::new();
        with_box(&t);
        t.engine.on_exec("shop load", THROWN);
        let said = "\"shop load\" threw java.lang.IllegalStateException: no shop";
        let (code, out, err) = t.run(&["exec", "b1", "shop load"]);
        assert_eq!(code, 12);
        assert_eq!(out.lines().count(), 5, "all of it: {out}");
        assert!(err.contains(said), "{err}");
        assert!(!err.contains("Shop.java:18"), "that was printed: {err}");

        let (code, out, err) = t.run(&["exec", "b1", "shop load", "--json"]);
        assert_eq!((code, out.as_str()), (12, ""));
        let v: serde_json::Value = serde_json::from_str(err.lines().last().unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "command_failed");
        assert_eq!(v["error"]["message"], said);
        assert_eq!(v["error"]["retryable"], false);
        let details = &v["error"]["details"];
        assert_eq!(details["exception"], "java.lang.IllegalStateException: no shop");
        assert_eq!(details["line"], "shop load");
        assert_eq!(details["lines"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn an_expected_line_counts_only_before_the_exception() {
        let t = TestEnv::new();
        with_box(&t);
        t.engine.on_exec("shop load", THROWN);
        let run = |expect: &str| t.run(&["exec", "b1", "shop load", "--expect", expect]);
        assert_eq!(run("loading").0, 0);
        // In what the server says of the exception, in its message, among its frames, and nowhere.
        for expect in ["exception: /shop", "ERROR", "no shop$", "Shop", "Thread", "sold"] {
            let (code, out, err) = run(expect);
            assert_eq!((code, out.as_str()), (12, ""), "{expect}: {err}");
            assert!(
                err.contains("threw java.lang.IllegalStateException: no shop"),
                "{err}"
            );
            assert!(err.contains("Shop.java:18"), "where it was: {err}");
            assert!(!err.contains("Thread.java"), "{err}");
        }
    }

    #[test]
    fn an_expected_warning_without_an_exception_is_what_was_asked_for() {
        let t = TestEnv::new();
        with_box(&t);
        let next = "[12:00:01 ERROR]: Command exception: /shop load\n\tat shop.Shop.load(Shop.java:18)";
        t.engine
            .on_exec("shop load", &["[12:00:01 WARN]: 2 shops are empty", next]);
        t.engine
            .on_exec("shop list", &["[12:00:01 WARN]: 2 shops are empty"]);
        for line in ["shop load", "shop list"] {
            let (code, out, err) = t.run(&["exec", "b1", line, "--expect", "are empty"]);
            assert_eq!(
                (code, out.as_str()),
                (0, "[12:00:01 WARN]: 2 shops are empty\n"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_reset_that_takes_too_long_is_no_failed_check() {
        let t = TestEnv::new();
        with_box(&t);
        let late = Reply::status(408, "timeout", "the clock step took too long");
        t.engine.script("POST /v1/instances/i-1/reset", late);
        let (code, _, err) = t.run(&["reset", "b1"]);
        assert_eq!(code, 11, "{err}");
        assert!(err.contains("didn't come up in time"), "{err}");
    }

    #[test]
    fn a_reset_says_whom_it_cut_off() {
        let t = TestEnv::new();
        with_box(&t);
        let reset = |cut_off: serde_json::Value| {
            let answer = json!({"id": "i-9", "name": "b1", "state": "ready", "cut_off": cut_off});
            t.engine
                .script("POST /v1/instances/i-1/reset", Reply::json(200, &answer));
            let (code, _, err) = t.run(&["reset", "b1"]);
            assert_eq!(code, 0, "{err}");
            let (_, out, _) = t.run(&["reset", "b1", "--json"]);
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["cut_off"], cut_off);
            err
        };
        let why = "this server software has no `transfer` command";
        let one = reset(json!({"players": 1, "why": why}));
        let said = format!("\n  1 player was cut off, and can join again: {why}\n");
        assert!(one.contains(&said), "{one}");
        let two = reset(json!({"players": 2, "why": why}));
        assert!(two.contains("  2 players were cut off, and can"), "{two}");
        assert!(!reset(json!(null)).contains("cut off"));
    }

    #[test]
    fn boxes_that_do_not_stop_are_named() {
        let t = TestEnv::new();
        with_box(&t);
        // Those that won't stop: the others do, and one object says all of it.
        let stuck = |message: &str| Reply::status(500, "internal", message);
        t.engine.add_instance("i-4", "b4", "snp_1");
        t.engine.add_instance("i-5", "b5", "snp_1");
        t.engine.script("DELETE /v1/instances/i-4", stuck("stuck"));
        t.engine.script("DELETE /v1/instances/i-5", stuck("busy"));
        let (code, out, err) = t.run(&["stop", "--all", "--json"]);
        assert_eq!((code, out.as_str()), (1, ""));
        let v: serde_json::Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["message"], "2 of 4 boxes didn't stop");
        let details = &v["error"]["details"];
        assert_eq!(details["stopped"].as_array().unwrap().len(), 2);
        let failed: Vec<_> = details["failed"].as_array().unwrap().iter().collect();
        assert_eq!(
            (&failed[0]["id"], &failed[0]["name"]),
            (&json!("i-4"), &json!("b4"))
        );
        assert_eq!(failed[1]["error"]["message"], "busy");
        with_box(&t);
        let (_, _, err) = t.run(&["stop", "--all"]);
        assert!(
            err.contains("Couldn't stop b4: stuck")
                && err.contains("Couldn't stop b5: busy")
                && err.contains("✗  2 of 4 boxes didn't stop"),
            "{err}"
        );
        let (_, _, err) = t.run(&["stop", "b4"]);
        assert!(err.contains("✗  Couldn't stop b4: stuck"), "{err}");
        assert_eq!(err.matches("b4").count(), 1, "said once: {err}");
    }

    #[test]
    fn reset_and_stop() {
        let t = TestEnv::new();
        with_box(&t);
        let (code, _, err) = t.run(&["reset", "b1"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Reset b1"));
        let (code, out, _) = t.run(&["reset", "b1", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"name\":\"b1\""));
        assert_eq!(t.run(&["reset", "nope"]).0, 14);

        let (code, out, _) = t.run(&["stop", "b2", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"name\":\"b2\""));
        assert!(
            !t.engine.snapshots().iter().any(|s| s["id"] == "snp_2"),
            "a --no-cache box's snapshot goes"
        );
        let (code, _, err) = t.run(&["stop", "--all"]);
        assert_eq!(code, 0);
        assert!(err.contains("Stopped b1"));
        let left: Vec<_> = t.engine.instances().iter().map(|i| i["name"].clone()).collect();
        assert!(left.iter().all(|n| n == "other"), "only boxes stop: {left:?}");
        let (_, _, err) = t.run(&["stop", "--all"]);
        assert!(err.contains("No boxes are running"));
    }

    #[test]
    fn logs() {
        let t = TestEnv::new();
        with_box(&t);
        let (code, out, _) = t.run(&["logs", "b1"]);
        assert_eq!(code, 0);
        assert_eq!(out, "one\ntwo\nthree\n");
        let (_, out, err) = t.run(&["logs", "b1", "--tail", "2"]);
        assert_eq!(out, "two\nthree\n");
        assert!(!err.contains("Nothing logged"), "{err}");
    }

    #[test]
    fn logs_point_to_the_first_boot_and_say_what_is_expected() {
        let t = TestEnv::new();
        with_box(&t);
        for args in [&["logs", "b2"][..], &["logs", "b2", "--tail", "5"]] {
            let (code, out, err) = t.run(args);
            assert_eq!((code, out.as_str()), (0, ""));
            assert!(err.contains("Nothing logged since"), "{err}");
            assert!(err.contains("'propel box logs b2 --boot'"), "{err}");
        }
        let (_, _, err) = t.run(&["logs", "b2", "--quiet"]);
        assert_eq!(err, "");
        t.engine
            .append_log("i-2", "[1 ERROR]: Failed to request yggdrasil public key\n");
        for args in [
            &["logs", "b2", "--boot"][..],
            &["logs", "b2", "--boot", "--tail", "5"],
        ] {
            let (_, out, err) = t.run(args);
            assert!(out.contains("yggdrasil"), "the log itself is whole: {out}");
            assert!(err.contains("are expected"), "{err}");
        }
        let (_, _, err) = t.run(&["logs", "b1", "--boot"]);
        assert!(!err.contains("are expected"), "{err}");
    }

    #[test]
    fn logs_from_the_first_boot_and_as_json() {
        let t = TestEnv::new();
        with_box(&t);
        // A restored box: its log starts with the first boot's, which `logs` leaves out.
        t.engine.add_snapshot("snp_9", "box-paper-9");
        t.engine.script(
            "GET /v1/instances/b9$",
            Reply::json(
                200,
                &json!({"id": "i-9", "name": "b9", "snapshot": "snp_9",
                "snapshot_name": "box-paper-9", "state": "ready", "log_offset": 5}),
            ),
        );
        t.engine.script(
            "GET /v1/instances/i-9/logs",
            Reply::stream(&[
                r#"{"offset":0,"next":5,"text":"boot"}"#,
                r#"{"offset":5,"next":14,"text":"\u001b[32mrestored\u001b[0m"}"#,
            ]),
        );
        let (code, out, _) = t.run(&["logs", "b9", "--boot", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v, json!({"box": "b9", "lines": ["boot", "restored"], "next": 14}));
        assert_eq!(t.engine.seen_of("GET /v1/instances/i-9/logs?from=0").len(), 1);
        let (_, out, _) = t.run(&["logs", "b9", "--json", "--tail", "1"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["lines"], json!(["restored"]));
        assert_eq!(t.engine.seen_of("GET /v1/instances/i-9/logs?from=5").len(), 1);

        let (code, out, _) = t.run(&["logs", "b1", "--boot"]);
        assert_eq!(code, 0);
        assert_eq!(out, "one\ntwo\nthree\n");
        let (code, _, err) = t.run(&["logs", "b1", "--json", "--follow"]);
        assert_eq!(code, 14);
        assert!(err.contains("can't --follow"), "{err}");
    }

    #[test]
    fn a_followed_log_stops_on_a_signal() {
        let t = TestEnv::new();
        with_box(&t);
        let ctx = t.ctx();
        let h = t.stop_once_said(&ctx, 2, "three");
        let (code, out, _) = t.run_with(&ctx, &["logs", "b1", "--follow", "--tail", "1"]);
        h.join().unwrap();
        assert_eq!(code, 0, "Ctrl-C is how it ends");
        assert_eq!(out, "three\n");
        // Nothing to print yet: said before it waits. A SIGTERM isn't its normal end.
        let ctx = t.ctx();
        let h = t.stop_once_said(&ctx, 15, "Nothing logged since");
        let (code, _, err) = t.run_with(&ctx, &["logs", "b2", "--follow"]);
        h.join().unwrap();
        assert_eq!(code, 143);
        assert!(err.contains("Nothing logged since"), "{err}");
    }
}
