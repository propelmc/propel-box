//! A running box, by name or id: `exec`, `reset`, `logs`, `stop`. Each refuses an instance
//! Propel Box didn't start ([`super::find_box`]).
//!
//! - `exec <box> "<cmd>" [--expect RE] [--timeout DUR]`: one console line; the matched line on
//!   stdout (exit 10 when nothing matched).
//! - `reset <box>`: back to its snapshot (`POST …/reset`): a fresh server under the same name.
//! - `logs <box> [--follow] [--tail N]`: the log since the box was restored, on stdout.
//! - `stop <box>` / `stop --all`: kill it (and remove a `--no-cache` box's snapshot).

use super::{Out, find_box, instance_json, is_box};
use crate::api::strip_ansi;
use crate::cli::{ExecArgs, LogsArgs, Step, StopArgs, TargetArgs};
use crate::error::{Error, Result, exit};
use crate::units;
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
    let v = super::run::exec_step(out, &client, &inst.id, &step, &mut ui)?;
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
    let new = r?;
    if out.json {
        out.json_out(&instance_json(&new));
    } else {
        let took = new
            .timings_ms
            .api_to_ready
            .map(|ms| std::time::Duration::from_secs_f64(ms / 1000.0));
        ui.success(&format!("Reset {}", new.handle()), took);
        ui.end_view();
    }
    Ok(exit::PASS)
}

/// `propel box logs`.
pub fn logs(out: &Out<'_>, a: &LogsArgs) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let inst = find_box(&client, &a.target)?;
    let color = out.ctx.stdout_color();
    let show = |text: &str| out.line(&if color { text.to_owned() } else { strip_ansi(text) });
    let mut from = inst.log_offset;
    if let Some(n) = a.tail {
        let (text, next) = client.log_text(&inst.id, from)?;
        let lines: Vec<&str> = text.lines().collect();
        for l in &lines[lines.len().saturating_sub(n)..] {
            show(l);
        }
        from = next;
        if !a.follow {
            return Ok(exit::PASS);
        }
    }
    loop {
        client.logs(&inst.id, from, a.follow, &mut |ev| {
            show(ev.text.trim_end_matches(['\n', '\r']));
            from = Some(ev.next);
            Ok(true)
        })?;
        if !a.follow {
            return Ok(exit::PASS);
        }
        if let Some(sig) = out.ctx.stopped() {
            return Err(Error::cancelled(sig));
        }
        if !matches!(client.instance(&inst.id).map(|i| i.state), Ok(s) if s == "ready" || s == "starting") {
            return Ok(exit::PASS);
        }
        std::thread::sleep(out.ctx.poll);
    }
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
    let mut first_err = None;
    for i in &targets {
        // One that won't stop doesn't keep the others running.
        if let Err(e) = client.kill(&i.id) {
            ui.warning(&format!("Couldn't stop {}: {}", i.handle(), e.message));
            first_err.get_or_insert(e);
            continue;
        }
        // A --no-cache box's snapshot goes with it.
        if i.snapshot_name
            .as_deref()
            .is_some_and(|n| n.starts_with("box-tmp-"))
        {
            let _ = client.remove_snapshot(&i.snapshot, true);
        }
        ui.success(&format!("Stopped {}", i.handle()), None);
        stopped.push(json!({ "id": i.id, "name": i.name }));
    }
    if targets.is_empty() {
        ui.status("No boxes are running");
    }
    if out.json {
        out.json_out(&json!({ "stopped": stopped }));
    }
    ui.end_view();
    first_err.map_or(Ok(exit::PASS), Err)
}

#[cfg(test)]
mod tests {
    use crate::testkit::TestEnv;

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
        let (code, out, _) = t.run(&["exec", "b1", "list", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["matched"], serde_json::Value::Null);
        assert_eq!(t.run(&["exec", "other", "list"]).0, 14);
        assert_eq!(t.run(&["exec", "b1", "list", "--expect", "("]).0, 14);
        assert_eq!(t.run(&["exec", "b1", "list", "--timeout", "x"]).0, 14);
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
        assert_eq!(left, ["other"], "only boxes stop");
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
        let (_, out, _) = t.run(&["logs", "b1", "--tail", "2"]);
        assert_eq!(out, "two\nthree\n");
    }

    #[test]
    fn a_followed_log_stops_on_a_signal() {
        let t = TestEnv::new();
        with_box(&t);
        let ctx = t.ctx();
        let flag = ctx.signal;
        let h = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            flag.store(2, std::sync::atomic::Ordering::SeqCst);
        });
        let (code, out, _) = t.run_with(&ctx, &["logs", "b1", "--follow", "--tail", "1"]);
        h.join().unwrap();
        assert_eq!(code, 130);
        assert_eq!(out, "three\n");
    }
}
