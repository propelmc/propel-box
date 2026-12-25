//! `propel box --doctor [--json]`: what `propel doctor` asks a module (`doctor: true` in
//! `module.json`), with 10 s for all of it.
//!
//! The answer is `{"checks": [{id, title, status, summary, fix?, detail?}]}`, `status` one of
//! `pass`, `warn`, `fail`, `skip`; the exit code is 1 when a check failed. It never wakes a
//! sleeping runtime (`connect --no-start --json`): a runtime that sleeps is fine, and the checks
//! that need it are skipped.

use super::Out;
use crate::client::Client;
use crate::engine::{self, Located};
use crate::error::Result;
use crate::ui::{FAIL, OK, WARN};
use serde::Serialize;

/// How long the health request may wait: with `connect --no-start`'s 7 s, under `propel doctor`'s 10.
const HEALTH_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub title: &'static str,
    pub status: &'static str,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn check(id: &'static str, title: &'static str, status: &'static str, summary: impl Into<String>) -> Check {
    Check {
        id,
        title,
        status,
        summary: summary.into(),
        fix: None,
        detail: None,
    }
}

/// A fix for a doctor's reader: never "run 'propel doctor'" (they just did).
fn fix(hint: Option<String>) -> Option<String> {
    hint.filter(|h| h != engine::DOCTOR)
}

/// Runs the checks.
pub fn checks(out: &Out<'_>) -> Vec<Check> {
    let ctx = out.ctx;
    let mut v = Vec::new();

    // Where the runtime is. A `PROPEL_HOST` goes through `connect --no-start` too when there is
    // an engine to ask (it passes `PROPEL_HOST` on): a socket-activated daemon would wake for the
    // health request.
    let located: Option<Located> = match engine::direct(ctx) {
        Err(e) => {
            let mut c = check("box.runtime", "Propel runtime", "fail", e.message);
            c.fix = fix(e.hint);
            v.push(c);
            None
        }
        Ok(Some(l)) if engine::program(ctx).is_none() => {
            v.push(check(
                "box.runtime",
                "Propel runtime",
                "pass",
                format!("{} (PROPEL_HOST)", l.endpoint),
            ));
            Some(l)
        }
        Ok(_) => match engine::connect(ctx, true, &mut |_| {}) {
            Err(e) => {
                let mut c = check("box.runtime", "Propel runtime", "fail", e.message);
                c.fix = fix(e.hint).or_else(|| Some(engine::UPDATE.to_owned()));
                v.push(c);
                None
            }
            Ok(c) if !c.running => {
                v.push(check(
                    "box.runtime",
                    "Propel runtime",
                    "pass",
                    "Asleep: it starts when a box needs it",
                ));
                None
            }
            Ok(c) => {
                let version = c.engine.as_ref().map_or("?", |e| e.version.as_str()).to_owned();
                let backend = c.backend.clone().unwrap_or_else(|| "?".into());
                let summary = format!("{version} ({backend}) at {}", c.endpoint);
                match engine::located(ctx, c) {
                    Err(e) => {
                        let mut c = check("box.runtime", "Propel runtime", "fail", e.message);
                        c.fix = fix(e.hint);
                        v.push(c);
                        None
                    }
                    Ok(l) => {
                        v.push(check("box.runtime", "Propel runtime", "pass", summary));
                        // A refused connection or a `401` must not `connect` without `--no-start`.
                        Some(Located { direct: true, ..l })
                    }
                }
            }
        },
    };

    // What it answers, and can do.
    match located {
        None => {
            v.push(check(
                "box.api",
                "Runtime API",
                "skip",
                "The runtime isn't running",
            ));
            v.push(check(
                "box.features",
                "Runtime features",
                "skip",
                "The runtime isn't running",
            ));
        }
        Some(l) => {
            let client = Client::with(ctx, l);
            match client.health(HEALTH_WAIT) {
                Err(e) => {
                    let mut c = check("box.api", "Runtime API", "fail", e.message);
                    c.fix = fix(e.hint);
                    v.push(c);
                    v.push(check(
                        "box.features",
                        "Runtime features",
                        "skip",
                        "The API doesn't answer",
                    ));
                }
                Ok(h) => {
                    v.push(check(
                        "box.api",
                        "Runtime API",
                        "pass",
                        format!("API {} answers", h.api),
                    ));
                    let f = h.features;
                    let has = |x: &str| f.iter().any(|y| y == x);
                    // What an update can bring, and what this backend never has.
                    let (lacking, never): (Vec<_>, Vec<_>) = crate::client::FLAG_NEEDS
                        .iter()
                        .filter(|n| !has(n.feature) && !n.needless_on(h.backend.as_deref()))
                        .partition(|n| n.possible_on(h.backend.as_deref()));
                    let inputs = crate::client::LOCAL_INPUTS;
                    let c = if !has(inputs.feature) {
                        let mut c = check(
                            "box.features",
                            "Runtime features",
                            "fail",
                            format!("This runtime can't take {}", inputs.what),
                        );
                        c.fix = Some(engine::UPDATE.to_owned());
                        c
                    } else if !lacking.is_empty() {
                        let mut c = check(
                            "box.features",
                            "Runtime features",
                            "warn",
                            format!("This runtime can't take {}", any_of(&lacking)),
                        );
                        c.fix = Some(engine::UPDATE.to_owned());
                        c
                    } else {
                        check(
                            "box.features",
                            "Runtime features",
                            "pass",
                            if never.is_empty() {
                                "Everything Propel Box uses".to_owned()
                            } else {
                                format!(
                                    "Everything Propel Box uses, but {} (not possible on gVisor)",
                                    any_of(&never)
                                )
                            },
                        )
                    };
                    v.push(c);
                }
            }
        }
    }

    // Scratch for packed worlds.
    let probe = ctx
        .temp
        .join(format!(".propel-box-doctor-{}", std::process::id()));
    let c = match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            check(
                "box.scratch",
                "Scratch space",
                "pass",
                ctx.temp.display().to_string(),
            )
        }
        Err(e) => {
            let mut c = check(
                "box.scratch",
                "Scratch space",
                "fail",
                format!("{} isn't writable: {e}", ctx.temp.display()),
            );
            c.fix = Some("Set TMPDIR (TEMP on Windows) to a writable directory".to_owned());
            c
        }
    };
    v.push(c);
    v
}

/// `propel box --doctor`.
pub fn run(out: &Out<'_>) -> Result<u8> {
    let v = checks(out);
    let failed = v.iter().any(|c| c.status == "fail");
    if out.json {
        out.json_out(&serde_json::json!({ "checks": v }));
    } else {
        // The rows go to stdout (what was asked for): colored when it is a terminal.
        let style = crate::ui::Style {
            color: out.ctx.stdout_color(),
        };
        for c in &v {
            let glyph = match c.status {
                "pass" => style.green(OK),
                "warn" => style.yellow(WARN),
                "fail" => style.red(FAIL),
                _ => style.dim("-"),
            };
            out.line(&format!("  {glyph}  {}  {}", c.title, style.dim(&c.summary)));
            if let Some(f) = &c.fix {
                out.line(&format!("     {}", style.dim(f)));
            }
        }
    }
    Ok(u8::from(failed))
}

/// `--a, --b or --c`.
fn any_of(needs: &[&crate::client::Need]) -> String {
    match needs {
        [] => String::new(),
        [one] => one.what.to_owned(),
        [most @ .., last] => {
            let most: Vec<&str> = most.iter().map(|n| n.what).collect();
            format!("{} or {}", most.join(", "), last.what)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testkit::{Reply, TestEnv, connect_json};
    use serde_json::Value;

    fn statuses(out: &str) -> Vec<(String, String)> {
        let v: Value = serde_json::from_str(out).unwrap();
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_str().unwrap().to_owned(),
                    c["status"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn all_pass_on_a_working_runtime() {
        let t = TestEnv::new();
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 0);
        let s = statuses(&out);
        assert!(s.iter().all(|(_, st)| st == "pass"), "{s:?}");
        assert_eq!(t.runner.calls()[0].args, ["connect", "--json", "--no-start"]);
        let (code, out, _) = t.run(&["--doctor"]);
        assert_eq!(code, 0);
        assert!(out.contains("Propel runtime") && out.contains("Scratch space"));
    }

    #[test]
    fn a_sleeping_runtime_is_fine() {
        let t = TestEnv::new();
        t.engine_cli(0, &connect_json("http://127.0.0.1:1", None, false), "");
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 0);
        let s = statuses(&out);
        assert_eq!(s[1].1, "skip");
        assert_eq!(s[2].1, "skip");
    }

    #[test]
    fn failures_have_fixes() {
        let t = TestEnv::new();
        t.engine_cli_fails();
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 1);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][0]["status"], "fail");
        assert!(v["checks"][0]["fix"].as_str().unwrap().contains("propel update"));
        let (_, out, _) = t.run(&["--doctor"]);
        assert!(out.contains("propel update"));

        let t = TestEnv::new();
        t.set_features(&["instances.metadata"]);
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 1);
        assert_eq!(statuses(&out)[2].1, "fail");
        t.engine.set_features(&["blobs"]);
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 0);
        assert_eq!(statuses(&out)[2].1, "warn");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["checks"][2]["summary"],
            "This runtime can't take --meta, --replay-random, --snapshot-clock or --no-layers"
        );
        t.engine.set_features(&["blobs", "instances.metadata"]);
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["checks"][2]["summary"],
            "This runtime can't take --replay-random, --snapshot-clock or --no-layers"
        );
        // What gVisor can't have is nothing an update mends.
        t.set_backend("gvisor");
        let (_, out, _) = t.run(&["--doctor", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["checks"][2]["summary"],
            "This runtime can't take --replay-random"
        );
        // Nor does anybody miss `--no-layers` there: every server is built as a whole.
        t.set_features(&["blobs", "instances.metadata", "guest.renew_entropy"]);
        let (_, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(statuses(&out)[2].1, "pass");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["checks"][2]["summary"],
            "Everything Propel Box uses, but --snapshot-clock (not possible on gVisor)"
        );

        t.engine
            .script("GET /v1/health", Reply::raw(200, "{}").without_api());
        let (code, out, _) = t.run(&["--doctor", "--json"]);
        assert_eq!(code, 1);
        assert_eq!(statuses(&out)[1], ("box.api".to_owned(), "fail".to_owned()));
    }

    #[test]
    fn direct_hosts_and_scratch() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_HOST", &t.engine.url());
        ctx.env.set("PROPEL_API_TOKEN", crate::testkit::TOKEN);
        ctx.temp = t.path("missing/dir");
        let (code, out, _) = t.run_with(&ctx, &["--doctor", "--json"]);
        assert_eq!(code, 1);
        let s = statuses(&out);
        assert_eq!(s[0].1, "pass");
        assert_eq!(s[3], ("box.scratch".to_owned(), "fail".to_owned()));
        ctx.env.set("PROPEL_HOST", "gopher://x");
        let (code, out, _) = t.run_with(&ctx, &["--doctor", "--json"]);
        assert_eq!(code, 1);
        assert_eq!(statuses(&out)[0].1, "fail");
    }
}
