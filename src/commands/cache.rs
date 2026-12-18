//! The box cache: `propel box ls` and `propel box prune`.
//!
//! Propel Box's snapshots are the runtime's snapshots named `box-…` (`recipe.rs`); each expires a
//! day after it was built (`max_age_s` 86400; using it doesn't extend that). `ls` lists them and
//! the boxes, exited ones too (on stdout: it's what was asked for). `prune` removes box
//! snapshots, never one a live instance restores from and never anyone else's:
//!
//! - by default the ones that can't be restored any more (expired, or ineligible on this host for
//!   good: [`Snapshot::dead`]);
//! - `--max-age DUR`: also those created longer ago than that;
//! - `--keep N`: also all but the N newest usable ones of each server (`box-<server>-<tag>`,
//!   so a rebuild loop keeps its latest N and a server matrix keeps N of each);
//! - `--all`: every one;
//! - `NAME…`: just those (by name or id), refusing one that isn't a box snapshot or that a live
//!   box restores from, before removing any; no sweep follows.
//!
//! Each goes by `DELETE /v1/snapshots/{id}`, never forced. Then the runtime sweeps what nothing
//! references any more (images, uploaded blobs), keeping every usable snapshot
//! (`api::PruneRequest`), but only when a dry run of it removes no snapshot Propel Box didn't make
//! (the sweep also takes other tools' broken, invalid or lost ones): otherwise it is skipped with
//! a warning. The sweep also drops blobs uploaded for a build that hasn't started yet, so prune
//! when no box is starting.
//!
//! **Retention** ([`retain`]) runs after every `run` and `start`: it removes the box snapshots
//! that can't be restored any more, then the oldest ones while the rest take more disk than the
//! budget (`PROPEL_BOX_CACHE_MAX`, default 10 GiB, `0` off; [`Snapshot::disk_bytes`]: disk, not
//! the hot tier's RAM). Never the snapshot that run used, never one a live box restores from (and
//! a removal the runtime refuses just stays; a store busy for 5 s leaves the rest to the next
//! run), and never the sweep: another run may have uploaded blobs for a build it hasn't started
//! yet.
//!
//! "Can't be restored any more" is [`Snapshot::dead`], for retention and `prune` alike: one only
//! ineligible for now (the host's fingerprint unknown, the other backend's) stays. `ls` shows each
//! snapshot's disk, the measure the budget counts, and "in use" by the runtime's live instances.

use super::{Out, is_box};
use crate::api::{Instance, Snapshot};
use crate::cli::PruneArgs;
use crate::client::{Client, Removal, STORE_WAIT};
use crate::ctx::Ctx;
use crate::error::{Error, Result, code, exit};
use crate::ui::Ui;
use crate::units;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds since the epoch of an RFC 3339 UTC time (`2026-12-18T10:00:00Z`, fractions and a
/// `+00:00` offset allowed).
pub fn epoch(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once(['T', 't', ' '])?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (time, offset) = if let Some(t) = time.strip_suffix(['Z', 'z']) {
        (t, 0)
    } else {
        let at = time.rfind(['+', '-'])?;
        let (t, o) = time.split_at(at);
        let sign = if o.starts_with('-') { -1 } else { 1 };
        let (oh, om) = o[1..].split_once(':')?;
        (
            t,
            sign * (oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60),
        )
    };
    let time = time.split('.').next()?;
    let mut t = time.splitn(3, ':').map(|p| p.parse::<i64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss - offset)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `3h`, `2d`: how long ago `t` was.
fn ago(t: Option<&str>, now: i64) -> String {
    match t.and_then(epoch) {
        Some(e) => units::human_duration(Duration::from_secs(u64::try_from(now - e).unwrap_or(0))),
        None => "?".into(),
    }
}

fn server(s: &Snapshot) -> String {
    let g = &s.guest.server;
    match g.build {
        Some(b) => format!("{} {}#{b}", g.kind, g.version),
        None => format!("{} {}", g.kind, g.version).trim().to_owned(),
    }
}

fn is_box_snapshot(s: &Snapshot) -> bool {
    s.name.as_deref().is_some_and(crate::recipe::is_box_name)
}

/// Left-aligned columns.
fn table(rows: &[Vec<String>]) -> Vec<String> {
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    rows.iter()
        .map(|r| {
            r.iter()
                .zip(&widths)
                .map(|(v, w)| format!("{v:<w$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// `propel box ls`.
pub fn ls(out: &Out<'_>) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let instances: Vec<_> = client.instances(true)?.into_iter().filter(is_box).collect();
    let (snapshots, live) = box_snapshots(&client)?;
    let in_use = |s: &Snapshot| user_of(s, &live).is_some();
    if out.json {
        out.json_out(&json!({
            "instances": instances.iter().map(super::instance_json).collect::<Vec<_>>(),
            "snapshots": snapshots.iter().map(|s| json!({
                "id": s.id, "name": s.name, "server": server(s), "bytes": s.bytes,
                "disk_bytes": s.disk_bytes(), "created_at": s.created_at, "expires_at": s.expires_at,
                "eligible": s.eligible, "in_use": in_use(s),
            })).collect::<Vec<_>>(),
        }));
        return Ok(exit::PASS);
    }
    let now = now();
    if instances.is_empty() {
        ui.status("No boxes are running");
    } else {
        let mut rows = vec![
            ["BOX", "ADDRESS", "STATE", "SNAPSHOT", "UP"]
                .map(String::from)
                .to_vec(),
        ];
        for i in &instances {
            rows.push(vec![
                i.handle().to_owned(),
                i.address().unwrap_or("-").to_owned(),
                i.state.clone(),
                i.snapshot_name.clone().unwrap_or_default(),
                ago(i.created_at.as_deref(), now),
            ]);
        }
        for l in table(&rows) {
            out.line(&l);
        }
    }
    if snapshots.is_empty() {
        ui.status("No box snapshots are cached");
    } else {
        if !instances.is_empty() {
            out.line("");
        }
        let mut rows = vec![
            ["SNAPSHOT", "SERVER", "DISK", "AGE", "STATUS"]
                .map(String::from)
                .to_vec(),
        ];
        for s in &snapshots {
            let status = if in_use(s) {
                "in use"
            } else if s.usable() {
                "ready"
            } else {
                "unusable"
            };
            rows.push(vec![
                s.name.clone().unwrap_or_else(|| s.id.clone()),
                server(s),
                units::human_bytes(s.disk_bytes()),
                ago(s.created_at.as_deref(), now),
                status.to_owned(),
            ]);
        }
        for l in table(&rows) {
            out.line(&l);
        }
    }
    Ok(exit::PASS)
}

/// The box snapshots, newest first, and the live instances (the runtime's own `?all=false`).
fn box_snapshots(client: &Client<'_>) -> Result<(Vec<Snapshot>, Vec<Instance>)> {
    let live = client.instances(false)?;
    let mut snaps: Vec<Snapshot> = client.snapshots()?.into_iter().filter(is_box_snapshot).collect();
    snaps.sort_by_key(|s| std::cmp::Reverse(s.created_at.as_deref().and_then(epoch).unwrap_or(0)));
    Ok((snaps, live))
}

/// The live instance restoring from `s`, if any: the runtime refuses to remove it then.
fn user_of<'i>(s: &Snapshot, live: &'i [Instance]) -> Option<&'i Instance> {
    live.iter().find(|i| i.snapshot == s.id)
}

/// Removes `s` (never forced), waiting up to `wait` for a busy store: freed bytes, or why it
/// stays (gone already, in use, the store still busy) with the error behind that.
fn remove(client: &Client<'_>, s: &Snapshot, wait: Duration) -> Result<std::result::Result<u64, Error>> {
    match client.remove_snapshot(&s.id, false, wait) {
        Ok(Removal::Removed(freed)) => Ok(Ok(freed)),
        Ok(Removal::Gone) => Ok(Err(Error::not_found("gone already"))),
        Err(e) if e.code == code::IN_USE => Ok(Err(e)),
        Err(e) => Err(e),
    }
}

/// The default disk budget of box snapshots.
pub const CACHE_MAX: u64 = 10 << 30;

/// How long retention waits for a busy store before leaving the rest to the next run: 25 polls
/// (5 s).
fn retain_wait(ctx: &Ctx) -> Duration {
    ctx.poll * 25
}

/// What retention removes of `snaps` (newest first), and why: the dead ones, then, oldest first,
/// others while the rest take more than `budget` disk bytes (`0`: no budget). Never one `keep`
/// says.
fn doomed(
    snaps: &[Snapshot],
    budget: u64,
    keep: impl Fn(&Snapshot) -> bool,
) -> Vec<(&Snapshot, &'static str)> {
    let (dead, rest): (Vec<_>, Vec<_>) = snaps.iter().partition(|s| s.dead() && !keep(s));
    let mut out: Vec<_> = dead.into_iter().map(|s| (s, "unusable")).collect();
    if budget == 0 {
        return out;
    }
    let mut total: u64 = rest.iter().map(|s| s.disk_bytes()).sum();
    for s in rest.into_iter().rev() {
        if total <= budget {
            break;
        }
        if !keep(s) {
            total -= s.disk_bytes();
            out.push((s, "budget"));
        }
    }
    out
}

/// What retention removed: `{id, name, reason}` each, and their disk.
#[derive(Debug, Default)]
pub struct Retained {
    pub removed: Vec<Value>,
    pub disk_bytes: u64,
}

/// Retention (module doc). `used`: the snapshot this run restored. Stops at a stop signal, and
/// at a store still busy after [`retain_wait`] (the next run carries on).
pub fn retain(client: &Client<'_>, ctx: &Ctx, budget: u64, used: Option<&str>) -> Result<Retained> {
    let (snaps, live) = box_snapshots(client)?;
    let keep = |s: &Snapshot| used == Some(s.id.as_str()) || user_of(s, &live).is_some();
    let mut done = Retained::default();
    for (s, reason) in doomed(&snaps, budget, keep) {
        if ctx.stopped().is_some() {
            break;
        }
        match remove(client, s, retain_wait(ctx))? {
            Ok(_) => {
                done.disk_bytes += s.disk_bytes();
                done.removed
                    .push(json!({ "id": s.id, "name": s.name, "reason": reason }));
            }
            Err(e) if e.kind() == Some("store") => break,
            Err(_) => {}
        }
    }
    Ok(done)
}

/// `prune`'s output: `{removed, kept, freed_bytes, warnings}`, or a line for people.
fn report(out: &Out<'_>, ui: &mut Ui, removed: &[Value], kept: &[Value], freed: u64, warnings: &[String]) {
    if out.json {
        out.json_out(
            &json!({ "removed": removed, "kept": kept, "freed_bytes": freed, "warnings": warnings }),
        );
        return;
    }
    for w in warnings {
        ui.warning(w);
    }
    ui.status(&format!(
        "Removed {} box snapshot(s), freed {}; {} kept",
        removed.len(),
        units::human_bytes(freed),
        kept.len()
    ));
    ui.end_view();
}

/// `propel box prune NAME…`: every box snapshot by those names (or ids), all checked before any
/// goes.
fn prune_named(out: &Out<'_>, names: &[String]) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let all = client.snapshots()?;
    let live = client.instances(false)?;
    let mut targets: Vec<&Snapshot> = Vec::new();
    for n in names {
        let found: Vec<&Snapshot> = all
            .iter()
            .filter(|s| s.id == *n || s.name.as_deref() == Some(n))
            .collect();
        if found.is_empty() {
            return Err(Error::not_found(format!("No snapshot is called {n:?}"))
                .with_hint("'propel box ls' lists them"));
        }
        for s in found {
            if !is_box_snapshot(s) {
                return Err(Error::invalid(format!("{n:?} isn't a Propel Box snapshot"))
                    .with_hint("Propel Box only removes the snapshots it built ('propel box ls')"));
            }
            if let Some(i) = user_of(s, &live) {
                return Err(
                    Error::new(code::IN_USE, format!("{n:?} is in use by {}", i.handle()))
                        .with_hint(format!("'propel box stop {}' first", i.handle())),
                );
            }
            if !targets.iter().any(|t| t.id == s.id) {
                targets.push(s);
            }
        }
    }
    let (mut removed, mut kept, mut freed) = (Vec::new(), Vec::new(), 0);
    for s in targets {
        let name = s.name.clone().unwrap_or_default();
        match remove(&client, s, STORE_WAIT)? {
            Ok(bytes) => {
                freed += bytes;
                ui.success(&format!("Removed {name}"), None);
                removed.push(json!({ "id": s.id, "name": name, "reason": "named" }));
            }
            Err(e) if e.code == code::NOT_FOUND => {
                kept.push(json!({ "id": s.id, "name": name, "why": e.message }));
            }
            Err(e) => return Err(e),
        }
    }
    report(out, &mut ui, &removed, &kept, freed, &[]);
    Ok(exit::PASS)
}

/// The server a box snapshot is of: its name without the trailing `-<tag>`.
fn server_of(name: &str) -> String {
    name.rsplit_once('-').map_or(name, |(s, _)| s).to_owned()
}

/// `propel box prune`.
pub fn prune(out: &Out<'_>, a: &PruneArgs) -> Result<u8> {
    if !a.names.is_empty() {
        return prune_named(out, &a.names);
    }
    let max_age = a.max_age.as_deref().map(units::parse_duration).transpose()?;
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    let (snaps, live) = box_snapshots(&client)?;
    let ours: Vec<String> = snaps.iter().map(|s| s.id.clone()).collect();
    let now = now();
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    let mut freed = 0u64;
    // Usable snapshots kept so far, per server.
    let mut newest: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for s in &snaps {
        let age = s.created_at.as_deref().and_then(epoch).map(|c| now - c);
        let reason = if a.all {
            Some("all")
        } else if s.dead() {
            Some("unusable")
        } else if max_age
            .is_some_and(|m| age.is_some_and(|age| age > i64::try_from(m.as_secs()).unwrap_or(i64::MAX)))
        {
            Some("max_age")
        } else if let Some(k) = a.keep.filter(|_| s.usable()) {
            let n = newest
                .entry(server_of(s.name.as_deref().unwrap_or("")))
                .or_default();
            *n += 1;
            (*n > k).then_some("keep")
        } else {
            None
        };
        let name = s.name.clone().unwrap_or_default();
        let Some(r) = reason else {
            kept.push(json!({ "id": s.id, "name": name }));
            continue;
        };
        if user_of(s, &live).is_some() {
            kept.push(json!({ "id": s.id, "name": name, "why": "in use" }));
            continue;
        }
        match remove(&client, s, STORE_WAIT)? {
            Ok(bytes) => {
                freed += bytes;
                ui.success(&format!("Removed {name}"), None);
                removed.push(json!({ "id": s.id, "name": name, "reason": r }));
            }
            Err(e) => kept.push(json!({ "id": s.id, "name": name, "why": e.message })),
        }
    }
    let mut warnings = Vec::new();
    match client.sweep(true) {
        Ok(plan) => {
            // A report entry naming a snapshot (not a store path) that isn't ours.
            let foreign = plan["details"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["what"].as_str())
                .filter(|w| !w.contains('/') && !ours.iter().any(|o| o == w))
                .count();
            if foreign > 0 {
                warnings.push(format!(
                    "Skipped the runtime's sweep: it would also remove {foreign} snapshot(s) Propel Box didn't make"
                ));
            } else {
                match client.sweep(false) {
                    Ok(v) => freed += v["freed_bytes"].as_u64().unwrap_or(0),
                    Err(e) => warnings.push(format!("The runtime's own sweep didn't run: {}", e.message)),
                }
            }
        }
        Err(e) => warnings.push(format!("The runtime's own sweep didn't run: {}", e.message)),
    }
    report(out, &mut ui, &removed, &kept, freed, &warnings);
    Ok(exit::PASS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Reply, TestEnv};
    use serde_json::Value;

    #[test]
    fn parses_times() {
        assert_eq!(epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch("2026-12-18T10:00:00Z"), Some(1_797_588_000));
        assert_eq!(epoch("2026-12-18T10:00:00.123456Z"), Some(1_797_588_000));
        assert_eq!(epoch("2026-12-18T12:00:00+02:00"), Some(1_797_588_000));
        assert_eq!(epoch("2026-12-18T08:30:00-01:30"), Some(1_797_588_000));
        assert_eq!(epoch("2000-02-29T00:00:00Z"), Some(951_782_400));
        for bad in [
            "",
            "2026-12-18",
            "2026-13-01T00:00:00Z",
            "2026-12-18T10:00Z",
            "x-1-1T0:0:0Z",
            "2026-12-18T10:00:00",
        ] {
            assert_eq!(epoch(bad), None, "{bad}");
        }
        assert_eq!(ago(None, 0), "?");
        assert_eq!(
            ago(Some("1970-01-01T00:00:00Z"), 90),
            units::human_duration(Duration::from_secs(90))
        );
    }

    #[test]
    fn ls_lists_boxes_only() {
        let t = TestEnv::new();
        let (code, out, err) = t.run(&["ls"]);
        assert_eq!(code, 0);
        assert_eq!(out, "");
        assert!(err.contains("No boxes are running") && err.contains("No box snapshots"));
        t.engine.add_snapshot("snp_1", "box-paper-1");
        t.engine.add_snapshot("snp_2", "box-paper-2");
        t.engine.add_snapshot("snp_3", "mine");
        t.engine.add_instance("i-1", "b1", "snp_1");
        t.engine.add_instance("i-3", "other", "snp_3");
        let (code, out, _) = t.run(&["ls"]);
        assert_eq!(code, 0);
        assert!(out.starts_with("BOX "), "{out}");
        assert!(out.contains("b1") && out.contains("127.0.0.1:30001"));
        assert!(out.contains("box-paper-1") && out.contains("in use") && out.contains("ready"));
        assert!(out.contains("paper 1.21.4#100"));
        assert!(!out.contains("mine") && !out.contains("other"));
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["instances"].as_array().unwrap().len(), 1);
        assert_eq!(v["snapshots"].as_array().unwrap().len(), 2);
        assert_eq!(v["snapshots"][0]["in_use"], true);
    }

    #[test]
    fn prune_removes_only_box_snapshots_not_in_use() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.add_snapshot("snp_3", "mine");
        t.engine.add_instance("i-1", "b1", "snp_1");
        // Nothing unusable: nothing goes.
        let (code, out, _) = t.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["removed"].as_array().unwrap().is_empty());
        let sweep = t.engine.seen_of("POST /v1/snapshots/prune");
        let body = |dry: bool| json!({"keep_expired": true, "keep_stale": true, "expired": false, "stale": false, "dry_run": dry});
        assert_eq!(sweep[0].body, body(true), "a dry run first");
        assert_eq!(sweep[1].body, body(false));
        // --keep 0 would leave none; in use stays.
        let (code, _, err) = t.run(&["prune", "--all"]);
        assert_eq!(code, 0);
        assert!(err.contains("Removed box-b"), "{err}");
        let left: Vec<_> = t.engine.snapshots().iter().map(|s| s["id"].clone()).collect();
        assert_eq!(left, ["snp_1", "snp_3"]);
    }

    #[test]
    fn prune_by_age_count_and_state() {
        let t = TestEnv::new();
        for (id, name) in [("snp_1", "box-a"), ("snp_2", "box-b"), ("snp_3", "box-c")] {
            t.engine.add_snapshot(id, name);
        }
        let mut snaps = t.engine.snapshots();
        snaps[0]["created_at"] = json!("2026-01-02T00:00:00Z");
        snaps[1]["created_at"] = json!("2026-01-01T00:00:00Z");
        snaps[2]["created_at"] = json!("2025-12-01T00:00:00Z");
        snaps[2]["eligible"] = json!(false);
        t.engine
            .script("GET /v1/snapshots", Reply::json(200, &Value::Array(snaps)));
        let (code, out, _) = t.run(&["prune", "--keep", "1", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        let reasons: Vec<_> = v["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["reason"].clone())
            .collect();
        assert_eq!(reasons, ["keep", "unusable"]);
        let (_, out, _) = t.run(&["prune", "--max-age", "1s", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        // Already removed (the script still lists them): not found, kept.
        assert_eq!(v["removed"].as_array().unwrap().len(), 1);
        assert_eq!(v["removed"][0]["reason"], "max_age");
        assert_eq!(t.run(&["prune", "--max-age", "soon"]).0, 14);
    }

    #[test]
    fn keep_counts_usable_snapshots_of_each_server() {
        let t = TestEnv::new();
        for (id, name) in [
            ("snp_1", "box-paper-1.21.4-aaaa0001"),
            ("snp_2", "box-paper-1.21.4-aaaa0002"),
            ("snp_3", "box-paper-1.21.4-aaaa0003"),
            ("snp_4", "box-purpur-26.2-bbbb0001"),
        ] {
            t.engine.add_snapshot(id, name);
        }
        let mut snaps = t.engine.snapshots();
        for (i, at) in ["04", "03", "02", "01"].iter().enumerate() {
            snaps[i]["created_at"] = json!(format!("2026-01-{at}T00:00:00Z"));
        }
        // The newest paper one can't be restored: it doesn't count towards --keep.
        snaps[0]["eligible"] = json!(false);
        t.engine
            .script("GET /v1/snapshots", Reply::json(200, &Value::Array(snaps)));
        let (code, out, _) = t.run(&["prune", "--keep", "1", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        let removed: Vec<_> = v["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["id"].as_str().unwrap(), r["reason"].as_str().unwrap()))
            .collect();
        assert_eq!(removed, [("snp_1", "unusable"), ("snp_3", "keep")]);
    }

    #[test]
    fn prune_removes_named_box_snapshots_only() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.add_snapshot("snp_3", "mine");
        t.engine.add_snapshot("snp_4", "box-c");
        t.engine.add_instance("i-1", "b1", "snp_1");
        let left = |t: &TestEnv| t.engine.snapshots().len();
        let (code, _, err) = t.run(&["prune", "box-b", "box-a"]);
        assert_eq!(code, 13, "{err}");
        assert!(
            err.contains("\"box-a\" is in use by b1") && err.contains("propel box stop b1"),
            "{err}"
        );
        assert_eq!(left(&t), 4, "nothing goes when one can't");
        let (code, _, err) = t.run(&["prune", "box-b", "mine"]);
        assert_eq!(code, 14);
        assert!(err.contains("isn't a Propel Box snapshot"), "{err}");
        let (code, _, err) = t.run(&["prune", "box-nope"]);
        assert_eq!(code, 14);
        assert!(err.contains("No snapshot is called"), "{err}");
        assert_eq!(left(&t), 4);

        let (code, out, _) = t.run(&["prune", "box-b", "snp_2", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["removed"],
            json!([{"id": "snp_2", "name": "box-b", "reason": "named"}])
        );
        assert_eq!(v["freed_bytes"], 1000);
        assert!(
            t.engine.seen_of("POST /v1/snapshots/prune").is_empty(),
            "no sweep"
        );
        // Gone meanwhile is fine; another refusal isn't.
        t.engine.script_once(
            "DELETE /v1/snapshots/snp_4",
            Reply::status(404, "not_found", "gone"),
        );
        let (code, out, err) = t.run(&["prune", "box-c", "--json"]);
        assert_eq!(code, 0, "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["kept"][0]["why"], "gone already");
        t.engine
            .script("DELETE /v1/snapshots/snp_4", Reply::status(409, "in_use", "busy"));
        assert_eq!(t.run(&["prune", "box-c"]).0, 13);
    }

    #[test]
    fn prune_named_takes_every_snapshot_of_that_name() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.add_snapshot("snp_2", "box-a");
        t.engine.add_snapshot("snp_3", "box-b");
        let (code, _, err) = t.run(&["prune", "box-a"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(t.engine.snapshots().len(), 1);
        assert!(err.contains("Removed 2 box snapshot(s)"), "{err}");
        t.engine.add_snapshot("snp_4", "box-b");
        t.engine.add_instance("i-1", "b1", "snp_4");
        assert_eq!(t.run(&["prune", "box-b"]).0, 13, "the newer one is in use");
        assert_eq!(t.engine.snapshots().len(), 2);
    }

    #[test]
    fn ls_shows_disk_not_ram() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        let (_, out, _) = t.run(&["ls"]);
        assert!(out.contains("DISK") && out.contains("1.0 GiB"), "{out}");
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["snapshots"][0]["disk_bytes"], 1u64 << 30);
        assert_eq!(v["snapshots"][0]["bytes"], 3u64 << 30);
    }

    #[test]
    fn the_default_budget_is_the_documented_one() {
        let readme = include_str!("../../README.md");
        assert!(readme.contains(&format!("more than {} GiB of disk", CACHE_MAX >> 30)));
    }

    #[test]
    fn retention_picks_the_unusable_then_the_oldest_over_budget() {
        let snap = |id: &str, day: u32, gib: u64, usable: bool| {
            serde_json::from_value::<Snapshot>(json!({"id": id, "eligible": usable,
                "created_at": format!("2026-12-{day:02}T00:00:00Z"),
                "artifacts": {"mem": {"tiers": {"disk": {"bytes": gib << 30}}}}}))
            .unwrap()
        };
        // Newest first, as box_snapshots sorts them.
        let snaps = [
            snap("e", 5, 1, true),
            snap("d", 4, 3, false),
            snap("c", 3, 4, true),
            snap("b", 2, 4, true),
            snap("a", 1, 4, true),
        ];
        let ids = |budget: u64, keep: &[&str]| -> Vec<(String, &'static str)> {
            doomed(&snaps, budget << 30, |s| keep.contains(&s.id.as_str()))
                .into_iter()
                .map(|(s, r)| (s.id.clone(), r))
                .collect()
        };
        let o = |v: &[(&str, &'static str)]| v.iter().map(|(i, r)| ((*i).to_owned(), *r)).collect::<Vec<_>>();
        assert_eq!(ids(0, &[]), o(&[("d", "unusable")]));
        assert_eq!(ids(100, &[]), o(&[("d", "unusable")]));
        assert_eq!(ids(9, &[]), o(&[("d", "unusable"), ("a", "budget")]));
        assert_eq!(ids(9, &["a", "d"]), o(&[("b", "budget"), ("c", "budget")]));
        assert_eq!(
            ids(1, &["e"]),
            o(&[
                ("d", "unusable"),
                ("a", "budget"),
                ("b", "budget"),
                ("c", "budget")
            ])
        );
    }

    #[test]
    fn the_sweep_is_skipped_when_it_would_touch_another_snapshot() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.script(
            "POST /v1/snapshots/prune",
            Reply::json(
                200,
                &json!({"removed": ["snp_9", "images/x"], "freed_bytes": 5, "dry_run": true,
                        "details": [{"what": "snp_9", "reason": "invalid", "bytes": 1},
                                    {"what": "images/x", "reason": "unreferenced", "bytes": 4}]}),
            ),
        );
        let (code, out, _) = t.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(
            v["warnings"][0]
                .as_str()
                .unwrap()
                .contains("1 snapshot(s) Propel Box didn't make")
        );
        assert_eq!(
            t.engine.seen_of("POST /v1/snapshots/prune").len(),
            1,
            "only the dry run"
        );
    }

    #[test]
    fn prune_reports_a_failed_sweep_and_stops_on_errors() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.script(
            "POST /v1/snapshots/prune",
            Reply::status(409, "in_use", "the store is busy"),
        );
        let (code, _, err) = t.run(&["prune"]);
        assert_eq!(code, 0);
        assert!(err.contains("sweep didn't run"));
        t.engine.script(
            "DELETE /v1/snapshots",
            Reply::status(500, "internal", "disk on fire"),
        );
        let (code, _, err) = t.run(&["prune", "--all"]);
        assert_eq!(code, 1);
        assert!(err.contains("disk on fire"));
        t.engine
            .script("DELETE /v1/snapshots", Reply::status(409, "in_use", "busy"));
        let (code, out, _) = t.run(&["prune", "--all", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"why\":\"busy\""));
    }
}
