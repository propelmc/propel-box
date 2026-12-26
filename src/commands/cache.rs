//! The box cache: `propel box ls`, `propel box prune`, and retention after each run.
//!
//! Propel Box's snapshots are the runtime's snapshots named `box-…` (`recipe.rs`); each expires a
//! day after it was built (`max_age_s` 86400; using it doesn't extend that). Nothing here touches
//! another tool's snapshot, removes one a live box restores from, or forces a removal.
//!
//! **Dead** ([`Snapshot::dead`]): one that can never be restored here again (expired, its memory
//! or an image lost, built for this host's old kernel or CPU, a broken listing). One ineligible
//! only for now (the host's fingerprint unknown, the other backend's, a newer Propel's) is never
//! removed as dead; only `--all`, `--max-age`, `NAME…` and retention's budget take it.
//!
//! **`ls`** prints the boxes (exited ones too) and the box snapshots on stdout, each snapshot's
//! disk ([`Snapshot::disk_bytes`]: its own files, not the hot tier's RAM nor the server images it
//! shares) and status: `in use`, `ready`, `not here` (may come back) or `unusable` (dead). What
//! else runs takes room too, so a line on stderr counts it (`others` in `--json`): Propel Box shows
//! other tools' servers, but touches none ([`others`]).
//!
//! **`prune`** removes box snapshots (`DELETE /v1/snapshots/{id}`):
//!
//! - by default the dead ones;
//! - `--max-age DUR`: also those created longer ago than that;
//! - `--keep N`: also all but the N newest usable ones of each server (`box-<server>-<tag>`,
//!   so a rebuild loop keeps its latest N and a server matrix keeps N of each);
//! - `--all`: every one;
//! - `NAME…`: just those (by name or id), refusing one that isn't a box snapshot or is in use
//!   before removing any. A saved server ([`crate::saved`]) goes only like this, and it asks, as that
//!   can't be made again.
//!
//! One that can't be removed doesn't keep the others: the error says how many are left, and under
//! `--json` its `details` have what went and what didn't (`removed`, `failed`).
//!
//! A busy store is waited for once ([`Client::remove_snapshot`]): after that the rest are kept
//! (`store busy`) and the sweep is skipped. Otherwise, except after `NAME…`, the sweep (below)
//! runs with no grace, its requests waiting for a busy store too: someone asked for the disk back
//! now. (A box starting meanwhile may lose an upload to it;
//! its build then uploads it again, `commands::run`.)
//!
//! **Retention** ([`retain`]) runs after every `run` and `start`. It removes the dead box
//! snapshots, then others, least recently used first, while all of them take more disk than the
//! budget (`PROPEL_BOX_CACHE_MAX`, default 10 GiB, `0` off). Neither ever takes the snapshot that
//! run used or one in use (a live instance restores from it); the budget never takes one created
//! or used within [`GRACE`] (or whose time doesn't parse): another run may be about to restore
//! it. Last used is the snapshot's `last_restored_at` (when an instance restored from it last came
//! up), else its `created_at` (never restored, or a runtime that predates the field). Ages are on
//! the runtime's clock (its answer's `Date`). A store busy for
//! [`StoreWait::retention`](crate::client::StoreWait) (5 s) leaves the rest to the next run.
//! Once it removed something, a runtime with `snapshots.prune_grace` sweeps with a [`GRACE`]
//! grace, so the budget bounds the disk their server images and uploads took too; an older one
//! never sweeps after a run (without a grace it would drop another run's uploads for a build not
//! yet started). Nothing removed, nothing to sweep: a store lock for nothing is spared the other
//! runs. A sweep skipped (the store busy) leaves those files to the next one (a later run's that
//! removes something, or `prune`), which frees everything unreferenced.
//!
//! **The sweep** (`POST /v1/snapshots/prune`, `sweep`): the runtime removes what nothing
//! references any more (server images, uploaded blobs, leftovers), keeping every usable snapshot
//! (`api::PruneRequest`), and on a runtime with `snapshots.prune_grace` what changed within the
//! grace (a younger upload may be for a build about to start). Unless a dry run shows it would
//! also remove a snapshot Propel Box didn't make (it takes other tools' broken or lost ones):
//! skipped with a warning.
//!
//! **One measure:** the budget, `ls` and every removal count [`Snapshot::disk_bytes`]. What the
//! sweep frees besides is counted apart: `swept_bytes` in `prune --json` (`freed_bytes` is both)
//! and `run --json`, and in the one status line.

use super::{Failures, Out, is_box, is_dev_server, snapshot};
use crate::api::{Instance, Snapshot};
use crate::cli::PruneArgs;
use crate::client::{Client, PRUNE_GRACE, Removal};
use crate::ctx::Ctx;
use crate::error::{Error, Result, code, exit};
use crate::saved::{Over, Saved, Store};
use crate::ui::Ui;
use crate::units;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NANOS: i128 = 1_000_000_000;

/// Nanoseconds since the epoch of an RFC 3339 time (`2026-12-18T10:00:00.123Z`; a fraction and
/// an offset allowed), the engine's `created_at`.
pub fn nanos(s: &str) -> Option<i128> {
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
    let (time, frac) = time.split_once('.').unwrap_or((time, ""));
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac = frac
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0i128, |n, b| n * 10 + i128::from(b - b'0'));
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
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss - offset;
    Some(i128::from(secs) * NANOS + frac)
}

/// Nanoseconds since the epoch of an HTTP date (`Fri, 18 Dec 2026 10:00:00 GMT`, IMF-fixdate),
/// the runtime's `Date`.
fn http_date(s: &str) -> Option<i128> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let [_, day, month, year, time, "GMT"] = s.split_whitespace().collect::<Vec<_>>()[..] else {
        return None;
    };
    let m = MONTHS.iter().position(|x| *x == month)? + 1;
    nanos(&format!("{year}-{m:02}-{day}T{time}Z"))
}

/// Now on this host's clock, as [`nanos`] counts.
fn host_now() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX))
}

/// When `s` was created, if its time parses.
fn created(s: &Snapshot) -> Option<i128> {
    s.created_at.as_deref().and_then(nanos)
}

/// When `s` was last used, as the runtime's own eviction orders it: when an instance restored
/// from it last came up (`last_restored_at`), else when it was built. `None` when that time
/// doesn't parse.
fn last_used(s: &Snapshot) -> Option<i128> {
    s.last_restored_at
        .as_deref()
        .or(s.created_at.as_deref())
        .and_then(nanos)
}

/// How long ago `then` was, in whole seconds (none before it).
fn age(then: i128, now: i128) -> Duration {
    Duration::from_secs(u64::try_from((now - then) / NANOS).unwrap_or(0))
}

/// `3h`, `2d`: how long ago `t` was.
pub fn ago(t: Option<&str>, now: i128) -> String {
    match t.and_then(nanos) {
        Some(then) => units::human_age(age(then, now)),
        None => "?".into(),
    }
}

/// How long ago `s` was built, by this host's clock.
pub fn age_here(s: &Snapshot) -> String {
    ago(s.created_at.as_deref(), host_now())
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

/// Snapshots, newest first (the engine's order: `created_at`, then id; one whose time doesn't
/// parse counts as newest), the instances the runtime lists, and
/// the runtime's clock when it listed them: the clock their times were written on, so a VM's or
/// another host's drift doesn't age them (this host's when the answer has no `Date`).
struct Cache {
    snaps: Vec<Snapshot>,
    instances: Vec<Instance>,
    now: i128,
}

impl Cache {
    fn new(mut snaps: Vec<Snapshot>, instances: Vec<Instance>, date: Option<&str>) -> Cache {
        snaps.sort_by_cached_key(|s| std::cmp::Reverse((created(s).unwrap_or(i128::MAX), s.id.clone())));
        let now = date.and_then(http_date).unwrap_or_else(host_now);
        Cache {
            snaps,
            instances,
            now,
        }
    }

    /// Every snapshot, or only the box ones, and the instances (`exited`: those too, else the
    /// runtime's default listing, which holds every live one).
    fn list(client: &Client<'_>, boxes_only: bool, exited: bool) -> Result<Cache> {
        let instances = client.instances(exited)?;
        let (mut snaps, date) = client.snapshots_dated()?;
        if boxes_only {
            snaps.retain(is_box_snapshot);
        }
        Ok(Cache::new(snaps, instances, date.as_deref()))
    }

    /// The memory of `i`'s snapshot, and so its own, if that is known.
    fn memory_mib(&self, i: &Instance) -> Option<u64> {
        let snap = self.snaps.iter().find(|s| s.id == i.snapshot)?;
        Some(snap.fingerprint.memory_mib).filter(|mib| *mib > 0)
    }

    /// The box snapshots and the instances, exited ones left out: only a live one holds a
    /// snapshot.
    fn of_boxes(client: &Client<'_>) -> Result<Cache> {
        Cache::list(client, true, false)
    }

    /// The live instance restoring from `s`, if any: the runtime refuses to remove it then.
    fn user(&self, s: &Snapshot) -> Option<&Instance> {
        self.instances.iter().find(|i| i.snapshot == s.id && i.is_live())
    }

    /// `ls`'s STATUS of `s`.
    fn status(&self, s: &Snapshot) -> &'static str {
        if self.user(s).is_some() {
            "in use"
        } else if s.usable() {
            "ready"
        } else if s.dead() {
            "unusable"
        } else {
            "not here"
        }
    }
}

/// The lines that say which servers run besides the boxes, as they take the same room, and what
/// ends them.
fn others(cache: &Cache, others: &[&Instance]) -> Vec<String> {
    let (dev, rest): (Vec<&Instance>, Vec<&Instance>) = others.iter().partition(|i| is_dev_server(i));
    let line = |servers: &[&Instance], whose: &str, more: &str| {
        let n = servers.len();
        let s = if n == 1 { "" } else { "s" };
        let mib: u64 = servers.iter().filter_map(|i| cache.memory_mib(i)).sum();
        let memory = if mib == 0 {
            String::new()
        } else {
            format!(" ({})", units::human_bytes(mib << 20))
        };
        (n > 0).then(|| format!("Also running: {n} server{s} of {whose}{memory}{more}"))
    };
    let names: Vec<&str> = rest.iter().map(|i| i.handle()).collect();
    [
        line(
            &dev,
            "'propel dev'",
            ". 'propel dev stop' in the project's folder ends it",
        ),
        line(
            &rest,
            "other tools",
            &format!(
                ": {}. Each is stopped by the tool that started it",
                names.join(", ")
            ),
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// `propel box ls`.
pub fn ls(out: &Out<'_>) -> Result<u8> {
    let mut ui = out.ui();
    let client = out.connect(&mut ui)?;
    // Exited boxes too: they are listed. And every snapshot, as one has its servers' memory.
    let cache = Cache::list(&client, false, true)?;
    let now = cache.now;
    let (boxes, mut rest): (Vec<&Instance>, Vec<&Instance>) = cache.instances.iter().partition(|i| is_box(i));
    rest.retain(|i| i.is_live());
    let snaps: Vec<&Snapshot> = cache.snaps.iter().filter(|s| is_box_snapshot(s)).collect();
    let saved = Store::of(out.ctx)?.list()?;
    if out.json {
        out.json_out(&json!({
            "instances": boxes.iter().map(|i| super::instance_json(i)).collect::<Vec<_>>(),
            "saved": saved,
            "others": rest.iter().map(|i| json!({
                "id": i.id, "name": i.name, "owner": i.owner, "memory_mib": cache.memory_mib(i),
            })).collect::<Vec<_>>(),
            "snapshots": snaps.iter().map(|s| json!({
                "id": s.id, "name": s.name, "server": s.server(), "bytes": s.bytes,
                "disk_bytes": s.disk_bytes(), "created_at": s.created_at,
                "last_restored_at": s.last_restored_at, "expires_at": s.expires_at,
                "eligible": s.eligible, "dead": s.dead(), "in_use": cache.user(s).is_some(),
            })).collect::<Vec<_>>(),
        }));
        return Ok(exit::PASS);
    }
    if boxes.is_empty() {
        ui.status("No boxes are running");
    } else {
        let mut rows = vec![
            ["BOX", "ADDRESS", "STATE", "SNAPSHOT", "UP"]
                .map(String::from)
                .to_vec(),
        ];
        for i in &boxes {
            rows.push(vec![
                i.handle().to_owned(),
                i.address().unwrap_or("-").to_owned(),
                i.state.clone(),
                i.snapshot_name.clone().unwrap_or_default(),
                ago(i.created_at.as_deref(), now),
            ]);
        }
        // Most boxes have no extra ports: a column only when one does.
        if boxes.iter().any(|i| !i.extra_ports().is_empty()) {
            rows[0].push("PORTS".into());
            for (row, i) in rows[1..].iter_mut().zip(&boxes) {
                let ports: Vec<String> = i
                    .extra_ports()
                    .into_iter()
                    .map(|(guest, addr)| format!("{guest}={addr}"))
                    .collect();
                row.push(ports.join(" "));
            }
        }
        for l in table(&rows) {
            out.line(&l);
        }
    }
    for l in others(&cache, &rest) {
        ui.status(&l);
    }
    if !saved.is_empty() {
        if !boxes.is_empty() {
            out.line("");
        }
        let mut rows = vec![
            ["SAVED", "SERVER", "SIZE", "AGE", "FROM"]
                .map(String::from)
                .to_vec(),
        ];
        rows.extend(saved.iter().map(|s| {
            let size = units::human_bytes(s.bytes);
            vec![
                s.name.clone(),
                s.server.clone(),
                size,
                snapshot::age(s),
                s.from.clone(),
            ]
        }));
        for l in table(&rows) {
            out.line(&l);
        }
    }
    if snaps.is_empty() {
        ui.status("No box snapshots are cached");
    } else {
        if !boxes.is_empty() || !saved.is_empty() {
            out.line("");
        }
        let mut rows = vec![
            ["SNAPSHOT", "SERVER", "DISK", "AGE", "STATUS"]
                .map(String::from)
                .to_vec(),
        ];
        for s in &snaps {
            rows.push(vec![
                s.handle().to_owned(),
                s.server(),
                units::human_bytes(s.disk_bytes()),
                ago(s.created_at.as_deref(), now),
                cache.status(s).to_owned(),
            ]);
        }
        for l in table(&rows) {
            out.line(&l);
        }
    }
    Ok(exit::PASS)
}

/// The default disk budget of box snapshots.
pub const CACHE_MAX: u64 = 10 << 30;

/// How recently created or used a snapshot the budget never takes (another run may be about to
/// restore it), and retention's sweep keeps what changed (another run's uploads for a build
/// about to start).
pub const GRACE: Duration = Duration::from_secs(10 * 60);

/// Why a snapshot was removed: `prune --json`'s and the run summary's `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// It can never be restored again ([`Snapshot::dead`]).
    Unusable,
    /// Retention's disk budget.
    Budget,
    /// `prune NAME…`.
    Named,
    /// `prune --all`.
    All,
    /// `prune --max-age`.
    MaxAge,
    /// `prune --keep`.
    Keep,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::Unusable => "unusable",
            Reason::Budget => "budget",
            Reason::Named => "named",
            Reason::All => "all",
            Reason::MaxAge => "max_age",
            Reason::Keep => "keep",
        }
    }
}

/// Why a snapshot a pass meant to remove was kept: `prune --json`'s `why`.
const IN_USE: &str = "in use";
const STORE_BUSY: &str = "store busy";
const GONE: &str = "gone already";

/// What retention removes of `cache`'s snapshots, and why: the dead ones, then, least recently
/// used first (then by id), others while the rest take more than `budget` disk bytes (`0`: no
/// budget). Never `used` nor one in use; for the budget, never one created or used within
/// [`GRACE`] (on the runtime's clock) nor one of unknown age.
fn doomed<'a>(cache: &'a Cache, budget: u64, used: Option<&str>) -> Vec<(&'a Snapshot, Reason)> {
    let keep = |s: &Snapshot| used == Some(s.id.as_str()) || cache.user(s).is_some();
    let (dead, rest): (Vec<_>, Vec<_>) = cache.snaps.iter().partition(|s| s.dead() && !keep(s));
    let mut out: Vec<_> = dead.into_iter().map(|s| (s, Reason::Unusable)).collect();
    if budget == 0 {
        return out;
    }
    let mut total: u64 = rest.iter().map(|s| s.disk_bytes()).sum();
    let mut victims: Vec<(&Snapshot, i128)> = rest
        .into_iter()
        .filter(|s| !keep(s))
        .filter_map(|s| Some((s, last_used(s)?)))
        .filter(|(_, t)| age(*t, cache.now) >= GRACE)
        .collect();
    victims.sort_by(|(a, ta), (b, tb)| ta.cmp(tb).then_with(|| a.id.cmp(&b.id)));
    for (s, _) in victims {
        if total <= budget {
            break;
        }
        total -= s.disk_bytes();
        out.push((s, Reason::Budget));
    }
    out
}

/// What a removal pass did: `{id, name, reason, disk_bytes}` per removed snapshot, `{id, name,
/// why?}` per kept one, the removed ones' disk ([`Snapshot::disk_bytes`]), what the sweep freed
/// besides, and what to warn about.
#[derive(Debug, Default)]
pub struct Tally {
    pub removed: Vec<Value>,
    pub kept: Vec<Value>,
    pub disk_bytes: u64,
    pub swept_bytes: u64,
    pub warnings: Vec<String>,
}

impl Tally {
    fn removed(&mut self, s: &Snapshot, reason: Reason) {
        self.disk_bytes += s.disk_bytes();
        self.removed.push(
            json!({ "id": s.id, "name": s.name, "reason": reason.as_str(), "disk_bytes": s.disk_bytes() }),
        );
    }

    fn removed_saved(&mut self, s: &Saved) {
        self.disk_bytes += s.bytes;
        self.removed.push(json!({
            "name": s.name, "saved": true, "reason": Reason::Named.as_str(), "disk_bytes": s.bytes,
        }));
    }

    /// `Removed N box snapshot(s), X of disk[; the sweep freed Y of images and uploads]`.
    pub fn line(&self) -> String {
        let sweep = if self.swept_bytes > 0 {
            format!(
                "; the sweep freed {} of images and uploads",
                units::human_bytes(self.swept_bytes)
            )
        } else {
            String::new()
        };
        format!(
            "Removed {} box snapshot(s), {} of disk{sweep}",
            self.removed.len(),
            units::human_bytes(self.disk_bytes)
        )
    }

    fn kept(&mut self, s: &Snapshot, why: Option<&str>) {
        let mut v = json!({ "id": s.id, "name": s.name });
        if let Some(w) = why {
            v["why"] = json!(w);
        }
        self.kept.push(v);
    }

    /// `prune --json`'s object.
    fn json(&self) -> Value {
        json!({
            "removed": self.removed, "kept": self.kept,
            "freed_bytes": self.disk_bytes + self.swept_bytes, "swept_bytes": self.swept_bytes,
            "warnings": self.warnings,
        })
    }

    /// `prune`'s output: its object, or the warnings and a line for people.
    fn report(&self, out: &Out<'_>, ui: &mut Ui) {
        if out.json {
            out.json_out(&self.json());
            return;
        }
        for w in &self.warnings {
            ui.warning(w);
        }
        ui.status(&format!("{}; {} kept", self.line(), self.kept.len()));
        ui.end_view();
    }

    /// The error of a `prune` that couldn't remove everything it was to.
    fn failures(&self, out: &Out<'_>, ui: &mut Ui, failed: Failures) -> Result<()> {
        let what = "box snapshots weren't removed";
        match failed.into_error(ui, self.removed.len(), what, json!({})) {
            Some(e) => Err(self.cut_short(out, ui, e)),
            None => Ok(()),
        }
    }

    /// `prune` ended by `e` partway: what went still says so, in the error's `details` where only one
    /// object may be printed.
    fn cut_short(&self, out: &Out<'_>, ui: &mut Ui, e: Error) -> Error {
        if out.json {
            return e.add_details(self.json());
        }
        self.report(out, ui);
        e
    }
}

/// Retention (module doc) after a run that used snapshot `used`. What it removed and swept, and
/// the error that stopped it, if one did (a stop signal is `cancelled`): it never fails a run.
pub fn retain(client: &Client<'_>, ctx: &Ctx, budget: u64, used: Option<&str>) -> (Tally, Option<Error>) {
    let mut tally = Tally::default();
    let error = retain_into(client, ctx, budget, used, &mut tally).err();
    (tally, error)
}

/// [`retain`]'s removals, then its sweep, into `tally`.
fn retain_into(
    client: &Client<'_>,
    ctx: &Ctx,
    budget: u64,
    used: Option<&str>,
    tally: &mut Tally,
) -> Result<()> {
    let wait = ctx.store_wait.retention;
    let cache = Cache::of_boxes(client)?;
    for (s, reason) in doomed(&cache, budget, used) {
        ctx.check_stopped()?;
        match client.remove_snapshot_within(&s.id, false, wait)? {
            Removal::Removed => tally.removed(s, reason),
            // The next run carries on, its sweep too.
            Removal::StoreBusy(_) => return Ok(()),
            Removal::Gone | Removal::InUse(_) => {}
        }
    }
    if tally.removed.is_empty() {
        return Ok(());
    }
    ctx.check_stopped()?;
    match sweep(client, &cache, GRACE, wait, tally) {
        // A later sweep frees it.
        Err(e) if e.store_busy() => Ok(()),
        r => r,
    }
}

/// The box snapshots called `names`, if all of them may go.
fn named<'a>(cache: &'a Cache, names: &[String]) -> Result<Vec<&'a Snapshot>> {
    let mut targets: Vec<&Snapshot> = Vec::new();
    for n in names {
        let found: Vec<&Snapshot> = cache
            .snaps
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
            if let Some(i) = cache.user(s) {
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
    Ok(targets)
}

/// `propel box prune NAME…`: every saved server and box snapshot by those names (or ids), all checked
/// and asked for before any goes.
fn prune_named(out: &Out<'_>, names: &[String], yes: bool) -> Result<u8> {
    let mut ui = out.ui();
    let store = Store::of(out.ctx).ok();
    let mut saved: Vec<Saved> = Vec::new();
    let mut names = names.to_vec();
    names.retain(|n| match store.as_ref().and_then(|s| s.find(n)) {
        Some(s) if saved.contains(&s) => false,
        Some(s) => {
            saved.push(s);
            false
        }
        None => true,
    });
    // A saved server is just files here.
    let client = if names.is_empty() {
        None
    } else {
        Some(out.connect(&mut ui)?)
    };
    let cache = client
        .as_ref()
        .map(|c| Cache::list(c, false, false))
        .transpose()?;
    let targets = match &cache {
        Some(cache) => named(cache, &names)?,
        None => Vec::new(),
    };
    // What the question is about, and nothing that comes in its place meanwhile.
    let over = |s: &Saved| match &store {
        Some(store) if !yes => Over::Only(store.mark(&s.name)),
        _ => Over::Any,
    };
    let over: Vec<Over> = saved.iter().map(over).collect();
    let said: Vec<String> = saved
        .iter()
        .map(|s| format!("{} ({})", s.name, snapshot::about(s)))
        .collect();
    if !said.is_empty() {
        let question = format!("Remove {}? It can't be made again.", said.join(" and "));
        out.confirm(&question, yes)?;
    }
    let mut tally = Tally::default();
    let mut failed = Failures::default();
    for (s, over) in saved.iter().zip(&over) {
        match store.as_ref().map_or(Ok(()), |store| store.remove(&s.name, over)) {
            Ok(()) => {
                let size = if s.damaged {
                    String::new()
                } else {
                    format!(" ({})", units::human_bytes(s.bytes))
                };
                ui.success(&format!("Removed {}{size}", s.name), None);
                tally.removed_saved(s);
            }
            Err(e) => failed.add(&format!("Couldn't remove {}", s.name), &s.name, Some(&s.name), e),
        }
    }
    if let Some(client) = &client {
        for s in targets {
            let r = failed
                .fatal()
                .map_or_else(|| client.remove_snapshot(&s.id, false), |e| Err(e.clone()));
            match r {
                Ok(Removal::Removed) => {
                    ui.success(&format!("Removed {}", s.handle()), None);
                    tally.removed(s, Reason::Named);
                }
                Ok(Removal::Gone) => tally.kept(s, Some(GONE)),
                Ok(Removal::InUse(e) | Removal::StoreBusy(e)) | Err(e) => not_removed(&mut failed, s, e),
            }
        }
    }
    tally.failures(out, &mut ui, failed)?;
    if client.is_some() || out.json {
        tally.report(out, &mut ui);
    }
    Ok(exit::PASS)
}

fn not_removed(failed: &mut Failures, s: &Snapshot, e: Error) {
    let what = format!("Couldn't remove {}", s.handle());
    failed.add(&what, &s.id, s.name.as_deref(), e);
}

/// The server a box snapshot is of: its name without the trailing `-<tag>`.
fn server_of(name: &str) -> String {
    name.rsplit_once('-').map_or(name, |(s, _)| s).to_owned()
}

/// `propel box prune`.
pub fn prune(out: &Out<'_>, a: &PruneArgs) -> Result<u8> {
    if !a.names.is_empty() {
        return prune_named(out, &a.names, a.yes);
    }
    let max_age = a.max_age.as_deref().map(units::parse_duration).transpose()?;
    let mut ui = out.ui();
    let store = Store::of(out.ctx).ok();
    let left = store.as_ref().map_or(0, Store::tidy);
    if left > 0 {
        ui.status(&format!("Removed what {left} interrupted snapshot(s) left"));
    }
    if a.all {
        for s in store.iter().filter_map(|s| s.list().ok()).flatten() {
            ui.status(&format!(
                "Kept the saved server {}: 'propel box prune {}' removes it",
                s.name, s.name
            ));
        }
    }
    let client = out.connect(&mut ui)?;
    let cache = Cache::of_boxes(&client)?;
    let mut tally = Tally::default();
    let mut failed = Failures::default();
    // The store stayed busy once: the rest are kept, and the sweep skipped.
    let mut busy = false;
    // Usable snapshots kept so far, per server.
    let mut newest: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for s in &cache.snaps {
        let old = |m: Duration| created(s).is_some_and(|c| age(c, cache.now) > m);
        let reason = if a.all {
            Some(Reason::All)
        } else if s.dead() {
            Some(Reason::Unusable)
        } else if max_age.is_some_and(old) {
            Some(Reason::MaxAge)
        } else if let Some(k) = a.keep.filter(|_| s.usable()) {
            let n = newest
                .entry(server_of(s.name.as_deref().unwrap_or("")))
                .or_default();
            *n += 1;
            (*n > k).then_some(Reason::Keep)
        } else {
            None
        };
        let Some(r) = reason else {
            tally.kept(s, None);
            continue;
        };
        if busy {
            tally.kept(s, Some(STORE_BUSY));
            continue;
        }
        if cache.user(s).is_some() {
            tally.kept(s, Some(IN_USE));
            continue;
        }
        let removal = failed
            .fatal()
            .map_or_else(|| client.remove_snapshot(&s.id, false), |e| Err(e.clone()));
        match removal {
            Ok(Removal::Removed) => {
                ui.success(&format!("Removed {}", s.handle()), None);
                tally.removed(s, r);
            }
            Ok(Removal::Gone) => tally.kept(s, Some(GONE)),
            Ok(Removal::InUse(_)) => tally.kept(s, Some(IN_USE)),
            Ok(Removal::StoreBusy(_)) => {
                busy = true;
                tally.kept(s, Some(STORE_BUSY));
            }
            Err(e) => not_removed(&mut failed, s, e),
        }
    }
    tally.failures(out, &mut ui, failed)?;
    // With no grace: asked for, the disk comes back now.
    if busy {
        tally.warnings.push(SWEEP_BUSY.to_owned());
    } else if let Err(e) = sweep(
        &client,
        &cache,
        Duration::ZERO,
        out.ctx.store_wait.request,
        &mut tally,
    ) {
        if e.code == code::CANCELLED {
            return Err(tally.cut_short(out, &mut ui, e));
        }
        tally.warnings.push(if e.store_busy() {
            SWEEP_BUSY.to_owned()
        } else {
            format!("The runtime's own sweep didn't run: {}", e.message)
        });
    }
    tally.report(out, &mut ui);
    Ok(exit::PASS)
}

/// Why `prune` didn't sweep: the store stayed busy, before it or during it.
const SWEEP_BUSY: &str = "Skipped the runtime's sweep: its snapshot store stayed busy";

/// The runtime's sweep, keeping what changed within `grace`, unless a dry run of it would remove
/// a snapshot that isn't a box one `cache` listed (then a warning in `tally`); what it freed goes
/// in `tally`. Each request waits up to `wait` for a busy store. A runtime without
/// [`PRUNE_GRACE`] can't keep anything: it is swept only when `grace` is zero (never a sweep
/// with less grace than asked for: it would drop another run's uploads for a build about to
/// start).
fn sweep(
    client: &Client<'_>,
    cache: &Cache,
    grace: Duration,
    wait: Duration,
    tally: &mut Tally,
) -> Result<()> {
    let grace = if client.has(PRUNE_GRACE)? {
        Some(grace)
    } else if grace.is_zero() {
        None
    } else {
        return Ok(());
    };
    let plan = client.sweep(true, grace, wait)?;
    // A report entry naming a snapshot that isn't ours: neither a store path nor a store file (a
    // leftover at the store's root has no `/` either). A reason this build doesn't know counts
    // as a snapshot: better a skipped sweep than another tool's snapshot gone.
    let foreign = plan["details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| {
            !matches!(
                d["reason"].as_str(),
                Some("leftover" | "unreferenced" | "orphan_hot")
            )
        })
        .filter_map(|d| d["what"].as_str())
        .filter(|w| !w.contains('/') && !cache.snaps.iter().any(|s| s.id == *w))
        .count();
    if foreign > 0 {
        tally.warnings.push(format!(
            "Skipped the runtime's sweep: it would also remove {foreign} snapshot(s) Propel Box didn't make"
        ));
        return Ok(());
    }
    let done = client.sweep(false, grace, wait)?;
    tally.swept_bytes = done["freed_bytes"].as_u64().unwrap_or(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Reply, TestEnv};
    use serde_json::Value;

    const SEC: i128 = NANOS;

    #[test]
    fn parses_times() {
        let at = |s: &str| nanos(s).map(|n| n / SEC);
        assert_eq!(at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(at("2026-12-18T10:00:00Z"), Some(1_797_588_000));
        assert_eq!(at("2026-12-18T12:00:00+02:00"), Some(1_797_588_000));
        assert_eq!(at("2026-12-18T08:30:00-01:30"), Some(1_797_588_000));
        assert_eq!(at("2000-02-29T00:00:00Z"), Some(951_782_400));
        assert_eq!(
            nanos("2026-12-18T10:00:00.123456Z"),
            Some(1_797_588_000 * SEC + 123_456_000),
            "the full time, not whole seconds"
        );
        assert_eq!(
            nanos("1970-01-01T00:00:00.0000000019Z"),
            Some(1),
            "nanoseconds at most"
        );
        for bad in [
            "",
            "2026-12-18",
            "2026-13-01T00:00:00Z",
            "2026-12-18T10:00Z",
            "x-1-1T0:0:0Z",
            "2026-12-18T10:00:00",
            "2026-12-18T10:00:00.5xZ",
        ] {
            assert_eq!(nanos(bad), None, "{bad}");
        }
        assert_eq!(ago(None, 0), "?");
        assert_eq!(
            ago(Some("1970-01-01T00:00:00Z"), 90 * SEC),
            units::human_duration(Duration::from_secs(90))
        );
        assert_eq!(age(10 * SEC, 0), Duration::ZERO, "none before it");

        let date = |s: &str| http_date(s).map(|n| n / SEC);
        assert_eq!(date("Fri, 18 Dec 2026 10:00:00 GMT"), Some(1_797_588_000));
        assert_eq!(date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        for bad in [
            "",
            "Fri, 18 Dec 2026 10:00:00",
            "Fri, 18 Foo 2026 10:00:00 GMT",
            "Fri, 18 Dec 2026 10:00:00 UTC",
            "2026-12-18T10:00:00Z",
        ] {
            assert_eq!(http_date(bad), None, "{bad}");
        }
        // What the fake runtime (and so the engine's hyper) sends.
        for secs in [0, 951_782_400, 1_797_588_000, 1_797_588_000 + 86_399] {
            let t = UNIX_EPOCH + Duration::from_secs(secs);
            let sent = crate::testkit::http_date(t);
            assert_eq!(date(&sent), Some(i128::from(secs)), "{sent}");
        }
        assert_eq!(
            crate::testkit::http_date(UNIX_EPOCH + Duration::from_secs(1_797_588_000)),
            "Fri, 18 Dec 2026 10:00:00 GMT"
        );
    }

    #[test]
    fn ages_are_on_the_runtimes_clock() {
        let t = TestEnv::new();
        let at = |s: &str| UNIX_EPOCH + Duration::from_secs(u64::try_from(nanos(s).unwrap() / SEC).unwrap());
        // Its snapshots were made at 10:00 on its clock; this host's is weeks ahead.
        t.engine.add_snapshot("snp_1", "box-a-1");
        t.engine.add_snapshot("snp_2", "box-a-2");
        t.engine
            .edit_snapshot("snp_2", &json!({"created_at": "2026-12-01T09:58:00Z"}));
        t.engine.set_clock(at("2026-12-01T10:05:00Z"));
        let (_, out, _) = t.run(&["ls"]);
        assert!(out.contains("5m00s") && out.contains("7m00s"), "{out}");
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        // Over a 1-byte budget, but within the grace period on the runtime's clock: kept.
        let (tally, error) = retain(&c, &ctx, 1, None);
        assert!(error.is_none() && tally.removed.is_empty(), "{:?}", tally.removed);
        assert_eq!(t.engine.snapshots().len(), 2);
        // Its clock moves on past the grace period: the least recently used goes.
        t.engine.set_clock(at("2026-12-01T10:10:00Z"));
        let (tally, _) = retain(&c, &ctx, 1 << 30, None);
        assert_eq!(tally.removed.len(), 1);
        assert_eq!(tally.removed[0]["name"], "box-a-2");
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
        let (code, out, err) = t.run(&["ls"]);
        assert_eq!(code, 0);
        assert!(
            err.contains("Also running: 1 server of other tools (2.0 GiB): other. Each is stopped by the tool that started it\n"),
            "{err}"
        );
        assert!(out.starts_with("BOX "), "{out}");
        assert!(out.contains("b1") && out.contains("127.0.0.1:30001"));
        assert!(out.contains("box-paper-1") && out.contains("in use") && out.contains("ready"));
        assert!(out.contains("paper@1.21.4#100"));
        assert!(!out.contains("mine") && !out.contains("other"));
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["instances"].as_array().unwrap().len(), 1);
        assert_eq!(v["snapshots"].as_array().unwrap().len(), 2);
        let in_use: Vec<_> = v["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].clone(), s["in_use"].clone()))
            .collect();
        assert!(in_use.contains(&(json!("snp_1"), json!(true))), "{in_use:?}");
        // When it was last restored from, as the runtime says (absent: never, or an older one).
        t.engine
            .edit_snapshot("snp_2", &json!({"last_restored_at": "2026-12-02T10:00:00Z"}));
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        let last: Vec<_> = v["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["last_restored_at"].clone())
            .collect();
        assert!(
            last.contains(&json!("2026-12-02T10:00:00Z")) && last.contains(&Value::Null),
            "{last:?}"
        );
    }

    #[test]
    fn ls_says_what_else_takes_room() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "dev-abc");
        t.engine
            .edit_snapshot("snp_1", &json!({"fingerprint": {"memory_mib": 1536}}));
        t.engine.add_instance("i-1", "dev-0123456789ab", "snp_1");
        let (_, out, err) = t.run(&["ls"]);
        assert_eq!(out, "");
        assert!(
            err.contains(
                "Also running: 1 server of 'propel dev' (1.5 GiB). 'propel dev stop' in the project's folder ends it"
            ),
            "{err}"
        );
        // Another of the session kind, one of a snapshot that is gone, and one that isn't live.
        t.engine.add_instance("i-2", "my-plugin", "snp_1");
        t.engine.edit_instance("i-2", &json!({"owner": "dev"}));
        t.engine.add_instance("i-3", "lobby", "snp_gone");
        t.engine.add_instance("i-4", "over", "snp_1");
        t.engine.edit_instance("i-4", &json!({"state": "crashed"}));
        let (_, _, err) = t.run(&["ls"]);
        assert!(
            err.contains("Also running: 2 servers of 'propel dev' (3.0 GiB)"),
            "{err}"
        );
        assert!(
            err.contains("Also running: 1 server of other tools: lobby. "),
            "{err}"
        );
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        let others = v["others"].as_array().unwrap();
        assert_eq!(others.len(), 3, "{others:?}");
        assert_eq!(
            others[1],
            json!({"id": "i-2", "name": "my-plugin", "owner": "dev", "memory_mib": 1536})
        );
        assert_eq!(others[2]["memory_mib"], Value::Null, "not known, not 0");
        t.engine
            .edit_snapshot("snp_1", &json!({"fingerprint": {"memory_mib": 0}}));
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["others"][0]["memory_mib"], Value::Null, "nor here");
    }

    #[test]
    fn ls_has_a_ports_column_when_a_box_has_some() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-paper-1");
        t.engine.add_instance("i-1", "b1", "snp_1");
        t.engine.add_instance("i-2", "b2", "snp_1");
        let (_, out, _) = t.run(&["ls"]);
        assert!(!out.contains("PORTS"), "{out}");
        t.engine.open_port("i-1", 8200, "127.0.0.1:25602");
        t.engine.open_port("i-1", 8110, "127.0.0.1:25601");
        let (_, out, _) = t.run(&["ls"]);
        assert!(out.lines().next().unwrap().ends_with("PORTS"), "{out}");
        let row = |name: &str| out.lines().find(|l| l.starts_with(name)).unwrap().to_owned();
        assert!(
            row("b1").ends_with("8110=127.0.0.1:25601 8200=127.0.0.1:25602"),
            "{out}"
        );
        assert!(!row("b2").contains("8110"), "{out}");
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["instances"][0]["ports"]["8110"], "127.0.0.1:25601");
        assert_eq!(v["instances"][1]["ports"], json!({}));
    }

    #[test]
    fn ls_says_ready_not_here_or_unusable() {
        let t = TestEnv::new();
        let reason =
            |f: &str, k: &str| json!({"eligible": false, "ineligible_reasons": [{"field": f, "kind": k}]});
        for (id, name, day) in [
            ("snp_1", "box-a", 1),
            ("snp_2", "box-b", 2),
            ("snp_3", "box-c", 3),
        ] {
            t.engine.add_snapshot(id, name);
            t.engine
                .edit_snapshot(id, &json!({"created_at": format!("2026-12-0{day}T00:00:00Z")}));
        }
        t.engine.edit_snapshot("snp_2", &reason("host", "host_unknown"));
        t.engine.edit_snapshot("snp_3", &reason("expires_at", "expired"));
        // An exited box doesn't make its snapshot "in use".
        t.engine.add_instance("i-1", "b1", "snp_1");
        t.engine.edit_instance("i-1", &json!({"state": "crashed"}));
        let (_, out, _) = t.run(&["ls"]);
        let status = |name: &str| {
            out.lines()
                .find(|l| l.starts_with(name))
                .unwrap()
                .rsplit("  ")
                .next()
                .unwrap()
                .to_owned()
        };
        assert_eq!(status("box-a"), "ready", "{out}");
        assert_eq!(status("box-b"), "not here");
        assert_eq!(status("box-c"), "unusable");
        assert!(out.contains("crashed"), "exited boxes are listed: {out}");
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        let dead: Vec<_> = v["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap().to_owned(),
                    s["dead"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            dead,
            [
                ("box-c".into(), true),
                ("box-b".into(), false),
                ("box-a".into(), false)
            ],
            "newest first"
        );
        assert_eq!(
            t.engine.seen_of("GET /v1/instances").len(),
            2,
            "one listing per ls"
        );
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
        // Asked for: no grace, the disk comes back now.
        let body = |dry: bool| crate::testkit::prune_body(dry, Some(0));
        assert_eq!(sweep[0].body, body(true), "a dry run first");
        assert_eq!(sweep[1].body, body(false));
        // --keep 0 would leave none; in use stays.
        let (code, _, err) = t.run(&["prune", "--all"]);
        assert_eq!(code, 0);
        assert!(err.contains("Removed box-b"), "{err}");
        assert!(
            err.contains(
                &format!(
                    "Removed 1 box snapshot(s), 1.0 GiB of disk; the sweep freed {} of images and uploads; 1 kept",
                    units::human_bytes(crate::testkit::IMAGE_BYTES)
                )
            ),
            "its server image went too: {err}"
        );
        let left: Vec<_> = t.engine.snapshots().iter().map(|s| s["id"].clone()).collect();
        assert_eq!(left, ["snp_1", "snp_3"]);
    }

    #[test]
    fn prune_sends_no_grace_to_a_runtime_without_one() {
        let t = TestEnv::new();
        t.set_features(&crate::testkit::features_without(PRUNE_GRACE));
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.edit_snapshot("snp_1", &json!({"eligible": false}));
        let (code, out, err) = t.run(&["prune", "--json"]);
        assert_eq!(code, 0, "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["swept_bytes"], crate::testkit::IMAGE_BYTES, "{v}");
        assert!(v["warnings"].as_array().unwrap().is_empty(), "{v}");
        for sent in t.engine.seen_of("POST /v1/snapshots/prune") {
            assert!(sent.body.get("grace_s").is_none(), "{:?}", sent.body);
        }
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
        // Already removed (the script still lists them): gone, kept.
        assert_eq!(v["removed"].as_array().unwrap().len(), 1);
        assert_eq!(v["removed"][0]["reason"], "max_age");
        assert_eq!(v["kept"][0]["why"], "gone already");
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
            json!([{"id": "snp_2", "name": "box-b", "reason": "named", "disk_bytes": 1u64 << 30}])
        );
        assert_eq!(v["freed_bytes"], 1u64 << 30, "its disk, as ls shows it");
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
    fn prune_named_reports_what_went_before_a_refusal() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.add_snapshot("snp_3", "box-c");
        t.engine.script("DELETE /v1/snapshots/snp_2", Reply::store_busy());
        let (code, out, err) = t.run(&["prune", "box-a", "box-b", "box-c", "--json"]);
        assert_eq!((code, out.as_str()), (13, ""), "{err}");
        // One object: the error, with what went.
        let v: Value = serde_json::from_str(&err).unwrap();
        let details = &v["error"]["details"];
        assert_eq!(details["removed"].as_array().unwrap().len(), 1);
        assert_eq!(details["removed"][0]["name"], "box-a");
        assert_eq!(details["kind"], "store", "and its own details");
        assert_eq!(v["error"]["message"], "2 of 3 box snapshots weren't removed");
        let failed: Vec<_> = details["failed"].as_array().unwrap().iter().collect();
        assert_eq!(
            (&failed[0]["name"], &failed[1]["name"]),
            (&json!("box-b"), &json!("box-c"))
        );
        assert_eq!(failed[0]["error"]["details"]["kind"], "store");
        let left: Vec<_> = t.engine.snapshots().iter().map(|s| s["id"].clone()).collect();
        assert_eq!(left, ["snp_2", "snp_3"], "nothing more is asked of a busy store");
        let (code, _, err) = t.run(&["prune", "box-c", "box-b"]);
        assert_eq!(code, 13);
        assert!(
            err.contains("Removed box-c") && err.contains("Removed 1 box snapshot(s)"),
            "{err}"
        );
    }

    #[test]
    fn one_that_can_not_be_removed_does_not_keep_the_others() {
        for args in [&["prune", "box-a", "box-b", "box-c"][..], &["prune", "--all"]] {
            let t = TestEnv::new();
            for (id, name) in [("snp_1", "box-a"), ("snp_2", "box-b"), ("snp_3", "box-c")] {
                t.engine.add_snapshot(id, name);
            }
            let broken = Reply::status(500, "internal", "broken");
            t.engine.script("DELETE /v1/snapshots/snp_2", broken);
            let (code, _, err) = t.run(args);
            assert_eq!(code, 1, "{err}");
            assert!(
                err.contains("Couldn't remove box-b: broken")
                    && err.contains("✗  1 of 3 box snapshots weren't removed"),
                "{err}"
            );
            let left: Vec<_> = t.engine.snapshots().iter().map(|s| s["id"].clone()).collect();
            assert_eq!(left, ["snp_2"]);
        }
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
        let agents = include_str!("../../AGENTS.md");
        let grace = format!("in the last {} minutes", GRACE.as_secs() / 60);
        assert!(readme.contains(&grace) && agents.contains(&grace));
    }

    /// The runtime's clock in these tests: 2026-12-18T10:00:00Z.
    const DATE: Option<&str> = Some("Fri, 18 Dec 2026 10:00:00 GMT");

    /// The time `mins` minutes before [`DATE`], as the runtime writes it.
    fn mins_before(mins: i64) -> String {
        crate::units::rfc3339(
            UNIX_EPOCH + Duration::from_secs(u64::try_from(1_797_588_000 - mins * 60).unwrap()),
        )
    }

    /// A snapshot of `gib` GiB of disk created `mins` minutes before [`DATE`].
    fn snap(id: &str, mins: i64, gib: u64, usable: bool) -> Snapshot {
        let at = mins_before(mins);
        serde_json::from_value(json!({"id": id, "eligible": usable, "created_at": at,
            "bytes": gib << 30}))
        .unwrap()
    }

    fn doomed_ids(cache: &Cache, budget: u64, used: Option<&str>) -> Vec<(String, &'static str)> {
        doomed(cache, budget << 30, used)
            .into_iter()
            .map(|(s, r)| (s.id.clone(), r.as_str()))
            .collect()
    }

    fn o(v: &[(&str, &'static str)]) -> Vec<(String, &'static str)> {
        v.iter().map(|(i, r)| ((*i).to_owned(), *r)).collect()
    }

    #[test]
    fn retention_picks_the_unusable_then_the_oldest_over_budget() {
        let cache = Cache::new(
            vec![
                snap("a", 5000, 4, true),
                snap("e", 1000, 1, true),
                snap("d", 2000, 3, false),
                snap("c", 3000, 4, true),
                snap("b", 4000, 4, true),
            ],
            Vec::new(),
            DATE,
        );
        let ids: Vec<_> = cache.snaps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["e", "d", "c", "b", "a"], "newest first");
        assert_eq!(doomed_ids(&cache, 0, None), o(&[("d", "unusable")]));
        assert_eq!(doomed_ids(&cache, 100, None), o(&[("d", "unusable")]));
        assert_eq!(
            doomed_ids(&cache, 9, None),
            o(&[("d", "unusable"), ("a", "budget")])
        );
        assert_eq!(
            doomed_ids(&cache, 1, Some("e")),
            o(&[
                ("d", "unusable"),
                ("a", "budget"),
                ("b", "budget"),
                ("c", "budget")
            ])
        );
        // The one this run used stays, dead or not.
        assert_eq!(
            doomed_ids(&cache, 9, Some("d")),
            o(&[("a", "budget"), ("b", "budget")])
        );
    }

    /// [`snap`], last restored `mins` minutes before [`DATE`].
    fn restored(mut s: Snapshot, mins: i64) -> Snapshot {
        s.last_restored_at = Some(mins_before(mins));
        s
    }

    #[test]
    fn retention_evicts_the_least_recently_used_after_a_grace_period() {
        let live: Instance =
            serde_json::from_value(json!({"id": "i-2", "snapshot": "live", "state": "ready"})).unwrap();
        let exited: Instance =
            serde_json::from_value(json!({"id": "i-3", "snapshot": "old", "state": "crashed"})).unwrap();
        let mut unknown = snap("u", 0, 2, true);
        unknown.created_at = Some("yesterday".into());
        let mut garbled = restored(snap("g", 900, 2, true), 900);
        garbled.last_restored_at = Some("soon".into());
        let cache = Cache::new(
            vec![
                snap("old", 600, 2, true),
                // Built before "old", but restored after it was built: used more recently.
                restored(snap("older", 900, 2, true), 30),
                snap("fresh", 5, 2, true),
                snap("live", 1000, 2, true),
                snap("tie-b", 800, 2, true),
                snap("tie-a", 800, 2, true),
                unknown,
                garbled,
            ],
            vec![live, exited],
            DATE,
        );
        let at = |id: &str| cache.snaps.iter().find(|s| s.id == id).unwrap();
        assert_eq!(last_used(at("u")), None);
        assert_eq!(
            last_used(at("g")),
            None,
            "a restore time that doesn't parse: unknown"
        );
        assert_eq!(
            last_used(at("older")),
            last_used(&restored(snap("x", 0, 0, true), 30))
        );
        // 16 GiB over a 1 GiB budget: everything that may go goes, least recently used first, ties
        // by id; never the fresh one, the live one's or one of unknown age. An exited instance
        // holds nothing.
        assert_eq!(
            doomed_ids(&cache, 1, None),
            o(&[
                ("tie-a", "budget"),
                ("tie-b", "budget"),
                ("old", "budget"),
                ("older", "budget")
            ])
        );
        assert_eq!(
            doomed_ids(&cache, 13, None),
            o(&[("tie-a", "budget"), ("tie-b", "budget")])
        );
        // Inside the grace period: built long ago, restored 9 minutes ago.
        let cache = Cache::new(vec![restored(snap("a", 600, 4, true), 9)], Vec::new(), DATE);
        assert!(doomed_ids(&cache, 1, None).is_empty());
        // A runtime that predates `last_restored_at`: when it was built.
        let cache = Cache::new(vec![snap("a", 11, 4, true)], Vec::new(), DATE);
        assert_eq!(doomed_ids(&cache, 1, None), o(&[("a", "budget")]));
        // The dead go whatever their age.
        let cache = Cache::new(vec![snap("a", 1, 4, false)], Vec::new(), DATE);
        assert_eq!(doomed_ids(&cache, 0, None), o(&[("a", "unusable")]));
    }

    #[test]
    fn retention_stops_at_a_busy_store_and_reports_what_went() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        for (id, name) in [("snp_1", "box-a"), ("snp_2", "box-b"), ("snp_3", "box-c")] {
            t.engine.add_snapshot(id, name);
            t.engine.edit_snapshot(id, &json!({"eligible": false}));
        }
        t.engine
            .edit_snapshot("snp_1", &json!({"created_at": "2026-11-03T00:00:00Z"}));
        t.engine
            .edit_snapshot("snp_2", &json!({"created_at": "2026-11-02T00:00:00Z"}));
        t.engine
            .edit_snapshot("snp_3", &json!({"created_at": "2026-11-01T00:00:00Z"}));
        let busy = Reply::store_busy();
        t.engine.script("DELETE /v1/snapshots/snp_2", busy);
        let t0 = std::time::Instant::now();
        let (tally, error) = retain(&c, &ctx, 0, None);
        assert!(error.is_none());
        assert_eq!(tally.removed.len(), 1, "{:?}", tally.removed);
        assert_eq!(tally.removed[0]["id"], "snp_1");
        assert_eq!(tally.disk_bytes, 1 << 30);
        assert!(t0.elapsed() >= ctx.store_wait.retention, "it waited");
        assert_eq!(
            t.engine.seen_of("DELETE /v1/snapshots/snp_3").len(),
            0,
            "the rest wait for the next run"
        );

        // An error partway: what went, then the error.
        t.engine.script(
            "DELETE /v1/snapshots/snp_2",
            Reply::status(500, "internal", "disk on fire"),
        );
        t.engine
            .edit_snapshot("snp_3", &json!({"created_at": "2026-11-04T00:00:00Z"}));
        let (tally, error) = retain(&c, &ctx, 0, None);
        assert_eq!(tally.removed.len(), 1);
        assert_eq!(tally.removed[0]["id"], "snp_3");
        assert_eq!(error.unwrap().message, "disk on fire");
        // A stop: cancelled, nothing removed.
        ctx.signal.store(2, std::sync::atomic::Ordering::SeqCst);
        let (tally, error) = retain(&c, &ctx, 0, None);
        assert!(tally.removed.is_empty());
        assert_eq!(error.unwrap().code, "cancelled");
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
        // A leftover at the store's root (no `/`) is a file, not a snapshot.
        let u = TestEnv::new();
        u.engine.script_once(
            "POST /v1/snapshots/prune",
            Reply::json(
                200,
                &json!({"removed": ["tmp.x1"], "freed_bytes": 3, "dry_run": true,
                        "details": [{"what": "tmp.x1", "reason": "leftover", "bytes": 3}]}),
            ),
        );
        let (code, out, _) = u.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["warnings"].as_array().unwrap().is_empty(), "{v}");
        assert_eq!(u.engine.seen_of("POST /v1/snapshots/prune").len(), 2);
    }

    #[test]
    fn a_stop_during_prunes_sweep_is_a_stop() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.edit_snapshot("snp_1", &json!({"eligible": false}));
        t.engine.script("POST /v1/snapshots/prune", Reply::store_busy());
        let mut ctx = t.ctx();
        // Waiting for the store far longer than the stop takes to come.
        ctx.store_wait.request = Duration::from_secs(30);
        let flag = ctx.signal;
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(2, std::sync::atomic::Ordering::SeqCst);
        });
        let (code, out, err) = t.run_with(&ctx, &["prune", "--json"]);
        h.join().unwrap();
        assert_eq!((code, out.as_str()), (130, ""));
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(
            v["error"]["details"]["removed"][0]["id"], "snp_1",
            "what went is still said"
        );
    }

    #[test]
    fn the_sweeps_own_bytes_are_counted_apart() {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.edit_snapshot("snp_1", &json!({"eligible": false}));
        t.engine.script(
            "POST /v1/snapshots/prune",
            Reply::json(200, &json!({"removed": ["images/x"], "freed_bytes": 5 << 20})),
        );
        let (code, out, _) = t.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["swept_bytes"], 5 << 20);
        assert_eq!(v["freed_bytes"], (1u64 << 30) + (5 << 20));
        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.edit_snapshot("snp_2", &json!({"eligible": false}));
        let (_, _, err) = t.run(&["prune"]);
        assert!(
            err.contains("Removed 1 box snapshot(s), 1.0 GiB of disk; the sweep freed 5.0 MiB of images and uploads; 0 kept"),
            "{err}"
        );
    }

    #[test]
    fn prune_waits_for_a_busy_store_once() {
        let t = TestEnv::new();
        for (id, name, day) in [
            ("snp_1", "box-a", 3),
            ("snp_2", "box-b", 2),
            ("snp_3", "box-c", 1),
        ] {
            t.engine.add_snapshot(id, name);
            t.engine
                .edit_snapshot(id, &json!({"created_at": format!("2026-11-0{day}T00:00:00Z")}));
        }
        t.engine.script("DELETE /v1/snapshots/snp_1", Reply::store_busy());
        let (code, out, _) = t.run(&["prune", "--all", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        let whys: Vec<_> = v["kept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["why"].clone())
            .collect();
        assert_eq!(whys, ["store busy", "store busy", "store busy"]);
        assert!(v["warnings"][0].as_str().unwrap().contains("store stayed busy"));
        assert!(
            t.engine.seen_of("DELETE /v1/snapshots/snp_2").is_empty(),
            "waited once"
        );
        assert!(
            t.engine.seen_of("POST /v1/snapshots/prune").is_empty(),
            "no sweep"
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
        // A busy store, waited for: said as when the removals found it busy.
        t.engine.script("POST /v1/snapshots/prune", Reply::store_busy());
        let (code, out, _) = t.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["warnings"], json!([SWEEP_BUSY]));
        let u = TestEnv::new();
        u.engine.script_once("POST /v1/snapshots/prune", Reply::pass());
        u.engine
            .script_once("POST /v1/snapshots/prune", Reply::status(500, "internal", "no"));
        let (code, out, _) = u.run(&["prune", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("sweep didn't run: no"), "the real one failed: {out}");
        t.engine.add_snapshot("snp_0", "box-z");
        t.engine
            .edit_snapshot("snp_0", &json!({"created_at": "2026-12-02T00:00:00Z"}));
        t.engine.script(
            "DELETE /v1/snapshots/snp_1",
            Reply::status(500, "internal", "disk on fire"),
        );
        let (code, out, err) = t.run(&["prune", "--all", "--json"]);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("disk on fire"));
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(
            v["error"]["details"]["removed"][0]["id"], "snp_0",
            "what went is still said"
        );
        t.engine
            .script("DELETE /v1/snapshots/snp_1", Reply::status(409, "in_use", "busy"));
        let (code, out, _) = t.run(&["prune", "--all", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"why\":\"in use\""), "{out}");
    }
}
