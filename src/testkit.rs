//! A fake Propel runtime for tests (feature `testkit`): the engine's HTTP `/v1` routes Propel
//! Box uses, served on loopback TCP (and a Unix socket), with the engine's strictness (unknown
//! request fields refused, `Propel-Api: 1` on every answer, a bearer token checked), plus a
//! scripted [`Runner`] standing in for `propel-engine connect --json`. [`TestEnv`] wires both
//! into a [`Ctx`] whose stdout and stderr are buffers, so `run` is tested in-process.
//!
//! Routes behave like the engine's (`docs/api-v1.md`) as far as Propel Box can tell: a build
//! with the same name is a cache hit (a new one is created now, and like those a test adds takes
//! 1 GiB of disk and 2 GiB of RAM), its stream sends each phase with a `msg` and then a
//! keepalive (the phase again without one), `wait_capacity_ms` is a build field only a runtime
//! with `snapshots.wait_capacity` ([`TestEnv::set_features`]) knows, a snapshot a live instance
//! restores from isn't removed without `force`, a spawn appends its snapshot's first-boot log
//! (set with [`FakeEngine::set_boot_log`]) to the instance's log and opens the recipe's
//! `network.ports` (25565 is on 30001, those from 30002 on), `exec` answers from
//! [`FakeEngine::on_exec`] and matches `expect` (its shell shape really runs `argv`, within the
//! guest's limits, in a directory standing for the server's: [`FakeEngine::server_dir`]; refused
//! for an instance with `debug_exec: false`), a killed instance is gone, exited instances are
//! listed only with `all=true`. Any route can be
//! overridden with [`FakeEngine::script`] (every time) or [`FakeEngine::script_once`] (a
//! [`Reply::pass`] lets one request through to the route; a scripted `HEAD` answer goes without
//! its body, as the engine's does), [`FakeEngine::lose_spawns`] plays another run's prune
//! removing a snapshot (and the uploads) just before a spawn, and [`FakeEngine::lose_uploads`] one
//! sweeping the uploads just before a build (which then refuses them: `blob sha256:… was not
//! uploaded`). Every answer has a `Date` from [`FakeEngine::set_clock`] (this host's clock by
//! default), and only a live (`ready`, `starting`) instance holds its snapshot.
//!
//! **Last use and the sweep:** a spawn or reset records `last_restored_at` on its snapshot. A
//! removed snapshot leaves its server image ([`IMAGE_BYTES`], as old as the snapshot) for the
//! sweep (`POST /v1/snapshots/prune`), which frees those and the uploads no snapshot was built
//! from, but those changed (uploaded, checked with `HEAD`) within its grace: `grace_s`, a field
//! only a runtime with `snapshots.prune_grace` knows (else refused), 600 s by default there,
//! none without it. A dry run reports the same and frees nothing.

use crate::api::{SHELL_ARG, SHELL_CAPTURE, SHELL_LINE, strip_ansi};
use crate::ctx::{Cmd, Ctx, Env, Os, Output, Runner};
use crate::units::{civil, rfc3339};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The fake runtime's API token.
pub const TOKEN: &str = "test-token-0123456789";

/// The fake runtime's features unless a test says otherwise.
pub const FEATURES: [&str; 9] = [
    "blobs",
    "guest.renew_entropy",
    crate::client::SNAPSHOT_CLOCK.feature,
    crate::client::LAYERS.feature,
    "instances.metadata",
    crate::client::OWNER,
    "plugins.resolve",
    crate::client::FAIL_ON_LOG,
    crate::client::PRUNE_GRACE,
];

/// The server image a removed snapshot leaves for the sweep.
pub const IMAGE_BYTES: u64 = 512 << 20;

/// [`FEATURES`] without `feature`.
pub fn features_without(feature: &str) -> Vec<&'static str> {
    FEATURES.into_iter().filter(|f| *f != feature).collect()
}

/// `connect --json`'s answer.
pub fn connect_json(endpoint: &str, token_file: Option<&str>, running: bool) -> String {
    connect_json_with(endpoint, token_file, running, "firecracker", &FEATURES)
}

/// `connect --json`'s answer, with `backend` and `features`.
pub fn connect_json_with(
    endpoint: &str,
    token_file: Option<&str>,
    running: bool,
    backend: &str,
    features: &[&str],
) -> String {
    json!({
        "api": 1,
        "running": running,
        "endpoint": endpoint,
        "token_file": token_file,
        "engine": {"version": "0.2.0", "build_id": "test"},
        "backend": backend,
        "features": features,
    })
    .to_string()
}

/// A canned answer.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: &'static str,
    pub api: Option<String>,
    /// Sent until the connection closes, without `Content-Length`.
    pub to_eof: bool,
    /// A stream's lines go out this far apart (zero: at once).
    pub pace: Duration,
    /// The answer takes this long to come.
    pub after: Duration,
    /// More headers.
    pub headers: Vec<(String, String)>,
}

impl Reply {
    pub fn raw(status: u16, body: &str) -> Reply {
        Reply {
            status,
            body: body.as_bytes().to_vec(),
            content_type: "application/json",
            api: Some("1".into()),
            to_eof: false,
            pace: Duration::ZERO,
            after: Duration::ZERO,
            headers: Vec::new(),
        }
    }

    pub fn json(status: u16, v: &Value) -> Reply {
        Reply::raw(status, &v.to_string())
    }

    /// An engine error.
    pub fn status(status: u16, code: &str, message: &str) -> Reply {
        Reply::error(status, code, message, Value::Null)
    }

    pub fn error(status: u16, code: &str, message: &str, details: Value) -> Reply {
        let mut e = json!({"code": code, "message": message, "retryable": false});
        if !details.is_null() {
            e["details"] = details;
        }
        Reply::json(status, &json!({ "error": e }))
    }

    /// Not an answer: the request goes on to the fake's own route (a [`FakeEngine::script_once`]
    /// that lets one through before the next one).
    pub fn pass() -> Reply {
        Reply::raw(0, "")
    }

    /// The engine's refusal while its snapshot store is busy (another build, `rm`, `prune` or
    /// `warm` holds its lock).
    pub fn store_busy() -> Reply {
        Reply::error(
            409,
            "in_use",
            "store \"/var/lib/propel\" is in use by a running `propel-engine snapshots rm`/`prune`/`warm`",
            json!({"kind": "store", "id": "/var/lib/propel", "dependents": ["a running `propel-engine snapshots rm`"]}),
        )
    }

    /// NDJSON lines.
    pub fn stream(lines: &[&str]) -> Reply {
        let mut body = lines.join("\n");
        body.push('\n');
        Reply {
            status: 200,
            body: body.into_bytes(),
            content_type: "application/x-ndjson",
            api: Some("1".into()),
            to_eof: true,
            pace: Duration::ZERO,
            after: Duration::ZERO,
            headers: Vec::new(),
        }
    }

    /// The same answer with header `k: v`.
    pub fn header(mut self, k: &str, v: &str) -> Reply {
        self.headers.push((k.to_owned(), v.to_owned()));
        self
    }

    /// The same stream, a line every `d` (a client that leaves ends it).
    pub fn paced(mut self, d: Duration) -> Reply {
        self.pace = d;
        self
    }

    /// The same answer, `d` later.
    pub fn after(mut self, d: Duration) -> Reply {
        self.after = d;
        self
    }

    pub fn without_api(mut self) -> Reply {
        self.api = None;
        self
    }

    pub fn api(mut self, v: &str) -> Reply {
        self.api = Some(v.into());
        self
    }
}

/// A request the fake runtime saw.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub body: Value,
}

/// See [`FakeEngine::stop_at`].
struct Stop {
    part: String,
    signal: &'static AtomicI32,
    number: i32,
    after: Duration,
}

#[derive(Default)]
struct State {
    features: Vec<String>,
    /// `layering` of the snapshots it builds.
    layering: Option<Value>,
    /// `warmup_join` of the snapshots it builds.
    warmup_join: Option<Value>,
    backend: &'static str,
    scripts: Vec<(String, Reply, bool)>,
    /// Each blob and when it last changed (an upload, a `HEAD`), on the runtime's clock.
    blobs: BTreeMap<String, (Vec<u8>, std::time::SystemTime)>,
    blob_posts: usize,
    /// What it can fetch from elsewhere, by how a request names it.
    published: BTreeMap<String, Vec<u8>>,
    /// The blobs each snapshot was built from.
    refs: BTreeMap<String, Vec<String>>,
    /// Server images of removed snapshots: path, bytes, when they were made.
    orphans: Vec<(String, u64, std::time::SystemTime)>,
    lose_uploads: usize,
    snapshots: Vec<Value>,
    /// The extra ports (`network.ports`) of each snapshot built here.
    ports: BTreeMap<String, Vec<u16>>,
    instances: Vec<Value>,
    logs: BTreeMap<String, String>,
    seen: Vec<Seen>,
    boot_log: String,
    exec: BTreeMap<String, Vec<String>>,
    refused_line: String,
    next: u32,
    spawn_delay: Duration,
    shell_delay: Duration,
    stops: Vec<Stop>,
    lose_spawns: usize,
    clock: Option<std::time::SystemTime>,
    /// Where each instance's stand-in for its guest is ([`guest_dir`]).
    guests: PathBuf,
    /// Before the guest's `PATH`.
    guest_path: String,
}

impl State {
    /// Now on the runtime's clock.
    fn now(&self) -> std::time::SystemTime {
        self.clock.unwrap_or_else(std::time::SystemTime::now)
    }

    fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// The fake runtime.
#[derive(Clone)]
pub struct FakeEngine {
    port: u16,
    state: Arc<Mutex<State>>,
    /// Holds [`State::guests`]; gone with the last clone.
    guests: Arc<tempfile::TempDir>,
    #[cfg(unix)]
    socket: Option<PathBuf>,
}

impl FakeEngine {
    pub fn start() -> FakeEngine {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        let guests = Arc::new(tempfile::tempdir().expect("tempdir"));
        let state = Arc::new(Mutex::new(State {
            guests: guests.path().to_path_buf(),
            features: FEATURES.map(String::from).to_vec(),
            layering: None,
            backend: "firecracker",
            boot_log: "[12:00:00 INFO]: Starting minecraft server\n[12:00:02 INFO]: Done (2.0s)! For help, type \"help\"\n".into(),
            ..State::default()
        }));
        let st = state.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { continue };
                let st = st.clone();
                std::thread::spawn(move || {
                    let r = s.try_clone().expect("clone");
                    serve(&st, BufReader::new(r), s, true);
                });
            }
        });
        FakeEngine {
            port,
            state,
            guests,
            #[cfg(unix)]
            socket: None,
        }
    }

    /// Also serve on a Unix socket at `path` (no token).
    #[cfg(unix)]
    pub fn serve_unix(&mut self, path: &std::path::Path) {
        let l = std::os::unix::net::UnixListener::bind(path).expect("bind unix");
        let st = self.state.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { continue };
                let st = st.clone();
                std::thread::spawn(move || {
                    let r = s.try_clone().expect("clone");
                    serve(&st, BufReader::new(r), s, false);
                });
            }
        });
        self.socket = Some(path.to_path_buf());
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Answers requests starting with `key` (`"POST /v1/snapshots"`; ending in `$`: exactly that
    /// path, any query) with `reply`, every time.
    pub fn script(&self, key: &str, reply: Reply) {
        let mut s = self.st();
        s.scripts.retain(|(k, _, _)| k != key);
        s.scripts.push((key.to_owned(), reply, false));
    }

    /// The same, once.
    pub fn script_once(&self, key: &str, reply: Reply) {
        self.st().scripts.push((key.to_owned(), reply, true));
    }

    pub fn set_features(&self, f: &[&str]) {
        self.st().features = f.iter().map(|s| (*s).to_owned()).collect();
    }

    /// How the plugins get into the snapshots it builds from now on.
    pub fn set_layering(&self, layering: Value) {
        self.st().layering = Some(layering);
    }

    /// What there is to say of the player that joins the servers it builds from now on.
    pub fn set_warmup_join(&self, said: Value) {
        self.st().warmup_join = Some(said);
    }

    /// Its backend and features.
    fn says(&self) -> (&'static str, Vec<String>) {
        let s = self.st();
        (s.backend, s.features.clone())
    }

    /// `firecracker` unless a test says otherwise.
    pub fn set_backend(&self, b: &'static str) {
        self.st().backend = b;
    }

    /// The log a snapshot's first boot left (every spawned instance's log starts with it).
    pub fn set_boot_log(&self, text: &str) {
        self.st().boot_log = text.to_owned();
    }

    /// What the console prints for `line`.
    pub fn on_exec(&self, line: &str, output: &[&str]) {
        self.st()
            .exec
            .insert(line.to_owned(), output.iter().map(|s| (*s).to_owned()).collect());
    }

    /// Has the box refuse the console line `line`.
    pub fn refuse_line(&self, line: &str) {
        self.st().refused_line = line.to_owned();
    }

    pub fn set_spawn_delay(&self, d: Duration) {
        self.st().spawn_delay = d;
    }

    /// Once, as an `exec` with `part` in it arrives: the signal `number` comes, and the box gets the request
    /// `after` that. As with the engine, it does so too if whoever sent it has gone meanwhile, and the
    /// requests that come later don't wait for it.
    pub fn stop_at(&self, part: &str, signal: &'static AtomicI32, number: i32, after: Duration) {
        self.st().stops.push(Stop {
            part: part.to_owned(),
            signal,
            number,
            after,
        });
    }

    /// Has each program run in a guest take `d` longer.
    pub fn set_shell_delay(&self, d: Duration) {
        self.st().shell_delay = d;
    }

    pub fn append_log(&self, id: &str, text: &str) {
        self.st().logs.entry(id.to_owned()).or_default().push_str(text);
    }

    pub fn add_snapshot(&self, id: &str, name: &str) {
        self.st().snapshots.push(snapshot(id, name, "paper", "1.21.4"));
    }

    /// Merges `patch` into snapshot `id` (`created_at`, `eligible`, `artifacts.mem.tiers…`):
    /// objects field by field, anything else replaced.
    pub fn edit_snapshot(&self, id: &str, patch: &Value) {
        let mut s = self.st();
        merge(find(&mut s.snapshots, id).expect("a snapshot"), patch);
    }

    /// Merges `patch` into instance `id` (`state`, `created_at`, …).
    pub fn edit_instance(&self, id: &str, patch: &Value) {
        let mut s = self.st();
        merge(find(&mut s.instances, id).expect("an instance"), patch);
    }

    /// The next `n` spawns find their snapshot removed by another run's `prune` just before: it
    /// is gone, its sweep took every upload, and the spawn is `not_found`.
    pub fn lose_spawns(&self, n: usize) {
        self.st().lose_spawns = n;
    }

    /// The next `n` builds find every upload swept by another run's prune just before.
    pub fn lose_uploads(&self, n: usize) {
        self.st().lose_uploads = n;
    }

    /// The plugin that a recipe calls `entry` is this `jar`.
    pub fn publish(&self, entry: &Value, jar: Vec<u8>) {
        self.st().published.insert(entry.to_string(), jar);
    }

    /// Whether blob `sha256` (bare hex) is stored.
    pub fn has_blob(&self, sha256: &str) -> bool {
        self.st().blobs.contains_key(sha256)
    }

    /// Makes blob `sha256`'s last change `ago` before now on the runtime's clock.
    pub fn age_blob(&self, sha256: &str, ago: Duration) {
        let mut s = self.st();
        let at = s.now() - ago;
        s.blobs.get_mut(sha256).expect("a blob").1 = at;
    }

    /// Sets the runtime's clock (every answer's `Date`; this host's by default).
    pub fn set_clock(&self, t: std::time::SystemTime) {
        self.st().clock = Some(t);
    }

    pub fn add_instance(&self, id: &str, name: &str, snapshot: &str) {
        let mut s = self.st();
        let snap_name = s
            .snapshots
            .iter()
            .find(|x| x["id"] == snapshot)
            .and_then(|x| x["name"].as_str())
            .unwrap_or(name)
            .to_owned();
        s.instances
            .push(instance(id, Some(name), snapshot, &snap_name, 0));
    }

    /// Opens guest port `guest` of instance `id` at `host`.
    pub fn open_port(&self, id: &str, guest: u16, host: &str) {
        let mut s = self.st();
        let i = find(&mut s.instances, id).expect("an instance");
        let ports = i["ports"].as_array_mut().expect("ports");
        ports.push(json!({"guest": guest, "proto": "tcp", "role": null, "host": host}));
    }

    /// The directory standing for `/srv/server` of instance `id`, where a shell-shaped `exec`
    /// really runs (on a host with the tools: Unix).
    pub fn server_dir(&self, id: &str) -> PathBuf {
        guest_dir(self.guests.path(), id).join("server")
    }

    /// Programs in `dir` come before the guest's own.
    pub fn set_guest_path(&self, dir: &std::path::Path) {
        self.st().guest_path = format!("{}:", dir.display());
    }

    /// The one standing for its `/tmp`.
    pub fn guest_tmp(&self, id: &str) -> PathBuf {
        guest_dir(self.guests.path(), id).join("tmp")
    }

    /// Moves instance `id` onto a new snapshot `snapshot` named `name`, as a checkpoint does.
    pub fn checkpoint(&self, id: &str, snapshot: &str, name: &str) {
        self.add_snapshot(snapshot, name);
        let mut s = self.st();
        for i in s.instances.iter_mut().filter(|i| i["id"] == id) {
            i["snapshot"] = json!(snapshot);
            i["snapshot_name"] = json!(name);
        }
    }

    pub fn snapshots(&self) -> Vec<Value> {
        self.st().snapshots.clone()
    }

    pub fn instances(&self) -> Vec<Value> {
        self.st().instances.clone()
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.st().seen.clone()
    }

    /// The requests whose `METHOD target` starts with `key` (ending in `$`: exactly that path,
    /// any query, as [`FakeEngine::script`] reads it).
    pub fn seen_of(&self, key: &str) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| key_matches(key, &s.method, &s.target))
            .collect()
    }

    pub fn blob_posts(&self) -> usize {
        self.st().blob_posts
    }
}

/// `patch` merged into `v`: objects field by field, anything else replaced.
fn merge(v: &mut Value, patch: &Value) {
    match (v, patch) {
        (Value::Object(o), Value::Object(p)) => {
            for (k, pv) in p {
                merge(o.entry(k.clone()).or_insert(Value::Null), pv);
            }
        }
        (v, p) => *v = p.clone(),
    }
}

/// The time that a string of [`rfc3339`] (or any the engine writes) names.
pub fn parse_rfc3339(s: &str) -> Option<std::time::SystemTime> {
    let n = u64::try_from(crate::commands::cache::nanos(s)?).ok()?;
    Some(std::time::UNIX_EPOCH + Duration::from_nanos(n))
}

/// The body Propel Box's sweep sends (`dry_run`, `grace_s` when one is sent).
pub fn prune_body(dry_run: bool, grace_s: Option<u64>) -> Value {
    let mut v = json!({"keep_expired": true, "keep_stale": true, "expired": false,
                       "stale": false, "dry_run": dry_run});
    if let Some(g) = grace_s {
        v["grace_s"] = json!(g);
    }
    v
}

/// `t` as an HTTP server sends its `Date` (IMF-fixdate: `Fri, 18 Dec 2026 10:00:00 GMT`).
pub fn http_date(t: std::time::SystemTime) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, m, day, wd, sod) = civil(t);
    format!(
        "{}, {day:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        DAYS[usize::try_from(wd).unwrap_or(0)],
        MONTHS[usize::try_from(m - 1).unwrap_or(0)],
        sod / 3600,
        sod % 3600 / 60,
        sod % 60,
    )
}

fn snapshot(id: &str, name: &str, kind: &str, version: &str) -> Value {
    // As the engine says that there is none.
    let build = if kind == "fabric" { 0 } else { 100 };
    json!({
        "id": id, "name": name, "state": "ready", "eligible": true, "cached": false,
        "created_at": "2026-12-01T10:00:00Z", "expires_at": "2099-01-01T00:00:00Z",
        "max_age_s": 86400, "bytes": (2u64 << 30) + (1 << 30), "hot_state": "present",
        "artifacts": {"vmstate": {"bytes": 0},
                      "mem": {"bytes": 2u64 << 30, "tiers": {"disk": {"bytes": 1u64 << 30}}}},
        "guest": {"server": {"type": kind, "version": version, "build": build}},
        "fingerprint": {"memory_mib": 2048, "vcpus": 4},
        "stats": {"boot_to_ready_ms": 2000.0},
    })
}

fn instance(id: &str, name: Option<&str>, snap: &str, snap_name: &str, log_offset: u64) -> Value {
    json!({
        "id": id, "name": name, "snapshot": snap, "snapshot_name": snap_name, "state": "ready",
        "ports": [{"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:30001"}],
        "timings_ms": {"api_to_ready": 95.5},
        "created_at": rfc3339(std::time::SystemTime::now()), "log_offset": log_offset,
    })
}

/// Refuses keys outside `allowed`, as `deny_unknown_fields` does.
fn strict(body: &Value, allowed: &[&str]) -> Option<Reply> {
    let o = body.as_object()?;
    o.keys().find(|k| !allowed.contains(&k.as_str())).map(|k| {
        Reply::status(
            400,
            "invalid_argument",
            &format!("unknown field `{k}`, expected one of {}", allowed.join(", ")),
        )
    })
}

fn find<'a>(list: &'a mut [Value], key: &str) -> Option<&'a mut Value> {
    list.iter_mut().find(|v| v["id"] == key || v["name"] == key)
}

/// `POST /v1/plugins/resolve`.
fn resolve(s: &mut State, req: &Value) -> Reply {
    use sha2::Digest;
    let mut out = Vec::new();
    for p in req["plugins"].as_array().into_iter().flatten() {
        let Some(jar) = s.published.get(&p.to_string()).cloned() else {
            return Reply::status(422, "recipe_invalid", &format!("no such project or version: {p}"));
        };
        let sha = hex::encode(sha2::Sha256::digest(&jar));
        out.push(json!({"filename": "p.jar", "sha256": format!("sha256:{sha}"), "bytes": jar.len()}));
        let now = s.now();
        s.blobs.insert(sha, (jar, now));
    }
    Reply::json(200, &json!({ "plugins": out }))
}

fn not_found(kind: &str, id: &str) -> Reply {
    Reply::error(
        404,
        "not_found",
        &format!("{kind} {id} not found"),
        json!({"kind": kind, "id": id}),
    )
}

fn serve(state: &Arc<Mutex<State>>, mut r: impl BufRead, mut w: impl Write, tcp: bool) {
    let mut line = String::new();
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut len = 0usize;
    let mut auth = None;
    let mut sha = None;
    let mut expect = false;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap_or((&h, ""));
        let v = v.trim().to_owned();
        match k.to_ascii_lowercase().as_str() {
            "content-length" => len = v.parse().unwrap_or(0),
            "authorization" => auth = Some(v),
            "propel-sha256" => sha = Some(v),
            "expect" => expect = v.eq_ignore_ascii_case("100-continue"),
            _ => {}
        }
    }
    let authorized = !tcp || auth.as_deref() == Some(&format!("Bearer {TOKEN}"));
    // Like the engine (hyper): an upload (`Expect: 100-continue`) refused before its body is read
    // (a scripted refusal: a busy store) is answered at once, its body unread.
    let unauthorized = || Reply::status(401, "unauthorized", "missing or wrong API token");
    let early = match (expect, authorized) {
        (true, false) => Some(unauthorized()),
        (true, true) => refusal(state, &method, &target),
        (false, _) => None,
    };
    let reply = match early {
        Some(reply) => reply,
        None => {
            if expect
                && w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                    .and_then(|()| w.flush())
                    .is_err()
            {
                return;
            }
            let mut body = vec![0u8; len];
            if r.read_exact(&mut body).is_err() {
                return;
            }
            if authorized {
                if target.ends_with("/exec") {
                    held_up(state, &String::from_utf8_lossy(&body));
                }
                route(state, &method, &target, &body, sha.as_deref())
            } else {
                unauthorized()
            }
        }
    };
    let reason = match reply.status {
        200 => "OK",
        201 => "Created",
        _ => "X",
    };
    let clock = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .now();
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nDate: {}\r\nConnection: close\r\n",
        reply.status,
        reply.content_type,
        http_date(clock)
    );
    if let Some(a) = &reply.api {
        head.push_str(&format!("Propel-Api: {a}\r\n"));
    }
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !reply.to_eof {
        head.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
    }
    head.push_str("\r\n");
    std::thread::sleep(reply.after);
    let _ = w.write_all(head.as_bytes());
    if method != "HEAD" {
        if reply.pace.is_zero() {
            let _ = w.write_all(&reply.body);
        } else {
            for l in reply.body.split_inclusive(|b| *b == b'\n') {
                if w.write_all(l).and_then(|()| w.flush()).is_err() {
                    return;
                }
                std::thread::sleep(reply.pace);
            }
        }
    }
    let _ = w.flush();
}

/// Whether script key `key` covers `method target` (`$`: exactly that path, any query).
fn key_matches(key: &str, method: &str, target: &str) -> bool {
    match key.strip_suffix('$') {
        Some(exact) => format!("{method} {}", target.split('?').next().unwrap_or("")) == exact,
        None => format!("{method} {target}").starts_with(key),
    }
}

/// The scripted answer to `method target`, if its first matching script is one `take` wants (a
/// once script is used up; a [`Reply::pass`] is used up and answers nothing).
fn scripted(s: &mut State, method: &str, target: &str, take: impl Fn(&Reply) -> bool) -> Option<Reply> {
    let i = s
        .scripts
        .iter()
        .position(|(k, _, _)| key_matches(k, method, target))?;
    let (_, reply, once) = s.scripts[i].clone();
    if !take(&reply) {
        return None;
    }
    if once {
        s.scripts.remove(i);
    }
    (reply.status != 0).then_some(reply)
}

/// A scripted refusal (status 400 or more) of `method target`, answered before its body is read.
fn refusal(st: &Arc<Mutex<State>>, method: &str, target: &str) -> Option<Reply> {
    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let reply = scripted(&mut s, method, target, |r| r.status >= 400)?;
    s.seen.push(Seen {
        method: method.to_owned(),
        target: target.to_owned(),
        body: Value::Null,
    });
    Some(reply)
}

/// [`FakeEngine::stop_at`] for the `exec` with this body.
fn held_up(st: &Arc<Mutex<State>>, body: &str) {
    let stop = {
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = s.stops.iter().position(|x| body.contains(&x.part));
        at.map(|i| s.stops.remove(i))
    };
    if let Some(s) = stop {
        s.signal.store(s.number, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(s.after);
    }
}

/// The answer to one request.
fn route(st: &Arc<Mutex<State>>, method: &str, target: &str, body: &[u8], sha: Option<&str>) -> Reply {
    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    s.seen.push(Seen {
        method: method.to_owned(),
        target: target.to_owned(),
        body: if target.starts_with("/v1/blobs") {
            Value::Null
        } else {
            parsed.clone()
        },
    });
    if let Some(reply) = scripted(&mut s, method, target, |_| true) {
        return reply;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let q = |k: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
            .map(str::to_owned)
    };
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, segs.as_slice()) {
        ("GET", ["v1", "health"]) => Reply::json(
            200,
            &json!({"version": "0.2.0", "api": 1, "backend": s.backend, "features": s.features}),
        ),
        ("HEAD", ["v1", "blobs", d]) => {
            let d = d.trim_start_matches("sha256:");
            let now = s.now();
            if d.len() != 64 {
                Reply::raw(400, "")
            } else if let Some(b) = s.blobs.get_mut(d) {
                // Like the engine's: renews its grace.
                b.1 = now;
                Reply::raw(200, "")
            } else {
                Reply::raw(404, "")
            }
        }
        ("GET", ["v1", "blobs", d]) => match s.blobs.get(d.trim_start_matches("sha256:")) {
            Some((bytes, _)) => Reply {
                body: bytes.clone(),
                ..Reply::raw(200, "")
            },
            None => not_found("blob", d),
        },
        ("POST", ["v1", "plugins", "resolve"]) => resolve(&mut s, &parsed),
        ("POST", ["v1", "blobs"]) => {
            use sha2::Digest;
            let want = sha.unwrap_or("").trim_start_matches("sha256:").to_owned();
            let got = hex::encode(sha2::Sha256::digest(body));
            if want != got {
                Reply::status(400, "invalid_argument", "the body doesn't hash to Propel-Sha256")
            } else {
                s.blob_posts += 1;
                let now = s.now();
                s.blobs.insert(got.clone(), (body.to_vec(), now));
                Reply::json(201, &json!({"sha256": got, "bytes": body.len()}))
            }
        }
        ("POST", ["v1", "snapshots", "prune"]) => prune(&mut s, &parsed),
        ("POST", ["v1", "snapshots"]) => build(&mut s, &parsed),
        ("GET", ["v1", "snapshots"]) => Reply::json(200, &Value::Array(s.snapshots.clone())),
        ("DELETE", ["v1", "snapshots", id]) => {
            let force = q("force").as_deref() == Some("true");
            match s
                .snapshots
                .iter()
                .position(|x| x["id"] == *id || x["name"] == *id)
            {
                None => not_found("snapshot", id),
                Some(i) => {
                    let sid = s.snapshots[i]["id"].clone();
                    // Like the engine: only live instances hold a snapshot, never exited ones.
                    let users: Vec<Value> = s
                        .instances
                        .iter()
                        .filter(|x| {
                            x["snapshot"] == sid && matches!(x["state"].as_str(), Some("ready" | "starting"))
                        })
                        .map(|x| x["id"].clone())
                        .collect();
                    if !force && !users.is_empty() {
                        Reply::error(
                            409,
                            "in_use",
                            "live instances restore from it",
                            json!({"kind": "snapshot", "id": sid, "dependents": users}),
                        )
                    } else {
                        let gone = s.snapshots.remove(i);
                        let made = gone["created_at"]
                            .as_str()
                            .and_then(parse_rfc3339)
                            .unwrap_or(std::time::UNIX_EPOCH);
                        let id = gone["id"].as_str().unwrap_or_default();
                        s.refs.remove(id);
                        s.orphans.push((format!("images/{id}.ext4"), IMAGE_BYTES, made));
                        Reply::json(200, &json!({"removed": [sid], "freed_bytes": 1000}))
                    }
                }
            }
        }
        ("POST", ["v1", "instances"]) => {
            let delay = s.spawn_delay;
            if !delay.is_zero() {
                drop(s);
                std::thread::sleep(delay);
                s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            spawn(&mut s, &parsed)
        }
        // Like the engine's: exited ones (`failed`, `crashed`) only with `all=true`.
        ("GET", ["v1", "instances"]) => {
            let all = q("all").as_deref() == Some("true");
            let listed = s
                .instances
                .iter()
                .filter(|x| all || !matches!(x["state"].as_str(), Some("failed" | "crashed")))
                .cloned()
                .collect();
            Reply::json(200, &Value::Array(listed))
        }
        ("GET", ["v1", "instances", id]) => match find(&mut s.instances, id) {
            Some(v) => Reply::json(200, v),
            None => not_found("instance", id),
        },
        ("DELETE", ["v1", "instances", id]) => {
            match s
                .instances
                .iter()
                .position(|x| x["id"] == *id || x["name"] == *id)
            {
                Some(i) => {
                    let v = s.instances.remove(i);
                    Reply::json(200, &json!({"id": v["id"], "state": "gone"}))
                }
                None if q("ignore_missing").as_deref() == Some("true") => {
                    Reply::json(200, &json!({"id": id, "state": "gone"}))
                }
                None => not_found("instance", id),
            }
        }
        ("POST", ["v1", "instances", id, "reset"]) => {
            if let Some(r) = strict(&parsed, &["timeout_ms"]) {
                return r;
            }
            s.next += 1;
            let new = format!("i-{}", s.next);
            match s
                .instances
                .iter()
                .position(|x| x["id"] == *id || x["name"] == *id)
            {
                None => not_found("instance", id),
                Some(i) => {
                    let old = s.instances.remove(i);
                    let log = s
                        .logs
                        .get(old["id"].as_str().unwrap_or(""))
                        .cloned()
                        .unwrap_or_default();
                    let mut v = instance(
                        &new,
                        old["name"].as_str(),
                        old["snapshot"].as_str().unwrap_or(""),
                        old["snapshot_name"].as_str().unwrap_or(""),
                        log.len() as u64,
                    );
                    v["ports"] = old["ports"].clone();
                    s.logs.insert(new.clone(), log);
                    s.instances.push(v.clone());
                    restored(&mut s, old["snapshot"].as_str().unwrap_or(""));
                    Reply::json(200, &v)
                }
            }
        }
        ("PUT", ["v1", "instances", id, "metadata"]) => match find(&mut s.instances, id) {
            Some(_) => Reply::json(200, &json!({"version": 1})),
            None => not_found("instance", id),
        },
        ("POST", ["v1", "instances", id, "exec"]) if parsed.get("shell").is_some() => {
            match shell_command(&mut s, id, &parsed, body.len()) {
                Ok(c) => {
                    let delay = s.shell_delay;
                    drop(s);
                    std::thread::sleep(delay);
                    run_shell(c)
                }
                Err(r) => *r,
            }
        }
        ("POST", ["v1", "instances", id, "exec"]) => exec(&mut s, id, &parsed),
        ("GET", ["v1", "instances", id, "logs"]) => {
            let Some(inst) = find(&mut s.instances, id).cloned() else {
                return not_found("instance", id);
            };
            let iid = inst["id"].as_str().unwrap_or("").to_owned();
            let text = s.logs.get(&iid).cloned().unwrap_or_default();
            let from = q("from")
                .and_then(|f| f.parse::<usize>().ok())
                .unwrap_or_else(|| inst["log_offset"].as_u64().unwrap_or(0) as usize)
                .min(text.len());
            let follow = q("follow").as_deref() == Some("true");
            drop(s);
            let mut lines = Vec::new();
            let mut off = from;
            // Like the engine: `text` without its line break, `next` past it.
            for l in text[from..].split_inclusive('\n') {
                let t = l.trim_end_matches('\n').trim_end_matches('\r');
                lines.push(json!({"offset": off, "next": off + l.len(), "text": t}).to_string());
                off += l.len();
            }
            if follow {
                // A keepalive, as the engine sends after 10 s of quiet.
                lines.push(String::new());
            }
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            Reply::stream(&refs)
        }
        _ => Reply::status(404, "not_found", &format!("no route {method} {path}")),
    }
}

fn build(s: &mut State, req: &Value) -> Reply {
    let mut fields = vec![
        "recipe",
        "name",
        "store",
        "force",
        "max_age_s",
        "locked",
        "lock",
        "origin",
        "inputs",
    ];
    if s.has(crate::client::SNAPSHOT_WAIT) {
        fields.push("wait_capacity_ms");
    }
    if s.has(crate::client::FAIL_ON_LOG) {
        fields.push("fail_on_log");
    }
    if let Some(r) = strict(req, &fields) {
        return r;
    }
    if s.lose_uploads > 0 {
        s.lose_uploads -= 1;
        s.blobs.clear();
    }
    let mut digests = Vec::new();
    if let Some(inputs) = req.get("inputs") {
        if let Some(r) = strict(
            inputs,
            &[
                "plugins",
                "files",
                "world",
                "mods",
                "server_jar",
                "forwarding_secret",
            ],
        ) {
            return r;
        }
        for k in ["plugins", "mods"] {
            for list in inputs
                .get(k)
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|o| o.values())
            {
                for f in list.as_array().into_iter().flatten() {
                    if let Some(r) = strict(f, &["name", "sha256"]) {
                        return r;
                    }
                    digests.push(f["sha256"].as_str().unwrap_or("").to_owned());
                }
            }
        }
        for d in inputs
            .get("files")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|o| o.values())
        {
            digests.push(d.as_str().unwrap_or("").to_owned());
        }
        for k in ["world", "server_jar", "forwarding_secret"] {
            if let Some(d) = inputs.get(k).and_then(Value::as_str) {
                digests.push(d.to_owned());
            }
        }
        if let Some(d) = digests.iter().find(|d| !s.blobs.contains_key(*d)) {
            return Reply::status(
                400,
                "invalid_argument",
                &format!("blob sha256:{d} was not uploaded (POST /v1/blobs first)"),
            );
        }
    }
    let recipe: toml::Table = match req["recipe"].as_str().unwrap_or("").parse() {
        Ok(t) => t,
        Err(e) => return Reply::status(422, "recipe_invalid", &format!("invalid recipe: {e}")),
    };
    if recipe.contains_key("dev") {
        // As it does with every key that it doesn't know.
        return Reply::status(422, "recipe_invalid", "invalid recipe: unknown field `dev`");
    }
    let ty = recipe
        .get("server")
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("paper")
        .to_owned();
    let (kind, version) = ty.split_once('@').unwrap_or((&ty, ""));
    let own_jar = recipe
        .get("server")
        .is_some_and(|s| s.get("jar").or(s.get("url")).is_some());
    let ports: Vec<u16> = recipe
        .get("network")
        .and_then(|n| n.get("ports")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| u16::try_from(p.as_integer()?).ok())
        .collect();
    let name = req["name"].as_str().unwrap_or("unnamed").to_owned();
    let force = req["force"].as_bool().unwrap_or(false);
    // Each phase's message, then a keepalive: the phase again without one.
    let mut lines = Vec::new();
    let mut phase = |phase: &str, msg: &str| {
        lines.push(json!({"event": "progress", "phase": phase, "msg": msg}).to_string());
        lines.push(json!({"event": "progress", "phase": phase}).to_string());
    };
    phase("resolve", "resolving the recipe");
    if !force && let Some(found) = s.snapshots.iter().find(|x| x["name"] == name.as_str()) {
        let mut v = found.clone();
        v["cached"] = json!(true);
        phase("commit", v["id"].as_str().unwrap_or(""));
        lines.push(json!({"event": "result", "snapshot": v}).to_string());
    } else {
        s.next += 1;
        let id = format!("snp_{:016x}", s.next);
        let mut v = snapshot(&id, &name, kind, version.split(['#', '+']).next().unwrap_or(""));
        v["created_at"] = json!(rfc3339(s.now()));
        if own_jar {
            v["guest"]["server"]["build"] = json!(0);
        }
        if let Some(l) = &s.layering {
            v["layering"] = l.clone();
        }
        if let Some(j) = &s.warmup_join {
            v["warmup_join"] = j.clone();
        }
        s.snapshots.push(v.clone());
        s.refs.insert(id.clone(), digests);
        s.ports.insert(id.clone(), ports);
        phase("bake", "baking the server image");
        phase("boot", "booting the snapshot VM");
        phase("warmup", "warmup join");
        phase("snapshot", "pause + snapshot/create");
        phase("commit", &id);
        lines.push(json!({"event": "result", "snapshot": v}).to_string());
    }
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    Reply::stream(&refs)
}

fn spawn(s: &mut State, req: &Value) -> Reply {
    let mut fields = vec![
        "snapshot",
        "name",
        "count",
        "clock_offset_ms",
        "wait",
        "timeout_ms",
        "wait_capacity_ms",
        "rebuild_stale",
        "replace",
        "inject_entropy",
        "auto_name",
        "volume",
        "wake",
        "metadata",
    ];
    if s.has(crate::client::OWNER) {
        fields.push("owner");
    }
    if s.has(crate::client::SNAPSHOT_CLOCK.feature) {
        fields.push("clock_from");
    }
    if let Some(r) = strict(req, &fields) {
        return r;
    }
    let snap = req["snapshot"].as_str().unwrap_or("");
    if s.lose_spawns > 0 {
        s.lose_spawns -= 1;
        let lost: Vec<String> = s
            .snapshots
            .iter()
            .filter(|x| x["id"] == snap || x["name"] == snap)
            .filter_map(|x| x["id"].as_str().map(str::to_owned))
            .collect();
        s.snapshots.retain(|x| x["id"] != snap && x["name"] != snap);
        s.blobs.clear();
        for id in &lost {
            s.refs.remove(id);
        }
    }
    let Some(found) = s
        .snapshots
        .iter()
        .find(|x| x["id"] == snap || x["name"] == snap)
        .cloned()
    else {
        return not_found("snapshot", snap);
    };
    let name = req["name"].as_str();
    if let Some(n) = name
        && s.instances.iter().any(|x| x["name"] == n)
    {
        return Reply::status(409, "name_conflict", &format!("an instance is already named {n}"));
    }
    s.next += 1;
    let id = format!("i-{}", s.next);
    let log = format!("{}[12:00:05 INFO]: restored\n", s.boot_log);
    let offset = s.boot_log.len() as u64;
    let mut v = instance(
        &id,
        name,
        found["id"].as_str().unwrap_or(""),
        found["name"].as_str().unwrap_or(""),
        offset,
    );
    if let Some(o) = req.get("owner") {
        v["owner"] = o.clone();
    }
    let extra = s.ports.get(found["id"].as_str().unwrap_or(""));
    for (k, guest) in extra.into_iter().flatten().enumerate() {
        let host = format!("127.0.0.1:{}", 30002 + k);
        if let Some(ports) = v["ports"].as_array_mut() {
            ports.push(json!({"guest": guest, "proto": "tcp", "role": null, "host": host}));
        }
    }
    s.logs.insert(id, log);
    s.instances.push(v.clone());
    restored(s, found["id"].as_str().unwrap_or(""));
    Reply::json(201, &v)
}

/// An instance restored from snapshot `id` came up: its `last_restored_at`.
fn restored(s: &mut State, id: &str) {
    let now = rfc3339(s.now());
    if let Some(snap) = find(&mut s.snapshots, id) {
        snap["last_restored_at"] = json!(now);
    }
}

/// `POST /v1/snapshots/prune` with every snapshot kept (as Propel Box sends it): the server images
/// of removed snapshots and the uploads no snapshot was built from, but what changed within the
/// grace.
fn prune(s: &mut State, req: &Value) -> Reply {
    let mut fields = vec![
        "expired",
        "stale",
        "keep_expired",
        "keep_stale",
        "keep_last",
        "dry_run",
        "verify",
        "remote",
    ];
    let graced = s.has(crate::client::PRUNE_GRACE);
    if graced {
        fields.push("grace_s");
    }
    if let Some(r) = strict(req, &fields) {
        return r;
    }
    let grace = Duration::from_secs(if graced {
        req["grace_s"].as_u64().unwrap_or(600)
    } else {
        0
    });
    let dry = req["dry_run"].as_bool().unwrap_or(false);
    let now = s.now();
    let old = |at: std::time::SystemTime| at + grace <= now;
    let used: Vec<&String> = s.refs.values().flatten().collect();
    let blobs: Vec<(String, u64)> = s
        .blobs
        .iter()
        .filter(|(d, (_, at))| !used.contains(d) && old(*at))
        .map(|(d, (b, _))| (d.clone(), b.len() as u64))
        .collect();
    let images: Vec<(String, u64)> = s
        .orphans
        .iter()
        .filter(|(_, _, at)| old(*at))
        .map(|(p, b, _)| (p.clone(), *b))
        .collect();
    let details: Vec<Value> = images
        .iter()
        .cloned()
        .chain(blobs.iter().map(|(d, b)| (format!("blobs/sha256/{d}"), *b)))
        .map(|(what, bytes)| json!({"what": what, "reason": "unreferenced", "bytes": bytes}))
        .collect();
    let freed: u64 = details.iter().filter_map(|d| d["bytes"].as_u64()).sum();
    if !dry {
        s.blobs.retain(|d, _| !blobs.iter().any(|(b, _)| b == d));
        s.orphans.retain(|(_, _, at)| !old(*at));
    }
    Reply::json(
        200,
        &json!({
            "removed": details.iter().map(|d| d["what"].clone()).collect::<Vec<_>>(),
            "freed_bytes": freed, "dry_run": dry, "details": details,
            "kept": s.snapshots.iter().map(|x| x["id"].clone()).collect::<Vec<_>>(),
            "warnings": [],
        }),
    )
}

fn exec(s: &mut State, id: &str, req: &Value) -> Reply {
    if let Some(r) = strict(req, &["line", "expect", "idle_ms", "timeout_ms"]) {
        return r;
    }
    let Some(inst) = find(&mut s.instances, id).cloned() else {
        return not_found("instance", id);
    };
    let line = req["line"].as_str().unwrap_or("");
    if !line.is_empty() && line == s.refused_line {
        return Reply::status(503, "instance_not_ready", "not now");
    }
    if line.is_empty() || line.chars().any(char::is_control) {
        return Reply::status(400, "invalid_argument", "line must be one console line");
    }
    let out = s
        .exec
        .get(line)
        .cloned()
        .unwrap_or_else(|| vec![format!("[12:00:10 INFO]: ran {line}")]);
    let iid = inst["id"].as_str().unwrap_or("").to_owned();
    let log = s.logs.entry(iid).or_default();
    let from = log.len();
    for l in &out {
        log.push_str(l);
        log.push('\n');
    }
    let to = log.len();
    match req.get("expect").and_then(Value::as_str) {
        Some(re) => {
            let r = regex::Regex::new(re).expect("test regex");
            // Like the engine: the lines up to the first match.
            if let Some(at) = out.iter().position(|l| r.is_match(&strip_ansi(l))) {
                let to = from + out[..=at].iter().map(|l| l.len() + 1).sum::<usize>();
                let out: Vec<String> = out[..=at].iter().map(|l| strip_ansi(l)).collect();
                Reply::json(
                    200,
                    &json!({"matched": true, "lines": out, "offset_from": from, "offset_to": to}),
                )
            } else {
                Reply::error(
                    422,
                    "expect_not_matched",
                    &format!("no line matched {re:?}"),
                    json!({"expect": re, "lines": out}),
                )
            }
        }
        None => Reply::json(
            200,
            &json!({"matched": false, "lines": out, "offset_from": from, "offset_to": to}),
        ),
    }
}

/// The command a shell-shaped `exec` runs: here, in the instance's stand-in for the guest
/// ([`FakeEngine::server_dir`]), with `/tmp/…` and `/run/…` arguments moved into its own.
fn shell_command(
    s: &mut State,
    id: &str,
    req: &Value,
    len: usize,
) -> Result<std::process::Command, Box<Reply>> {
    if let Some(r) = strict(req, &["shell", "argv", "timeout_ms"]) {
        return Err(r.into());
    }
    let Some(inst) = find(&mut s.instances, id).cloned() else {
        return Err(not_found("instance", id).into());
    };
    if inst["debug_exec"] == false {
        let why = "this image was built with debug_exec = false";
        return Err(Reply::status(501, "env_unsupported", why).into());
    }
    let bad = |m: &str| Err(Reply::status(400, "invalid_argument", m).into());
    let argv: Vec<&str> = req["argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if argv.is_empty() || req["shell"] != true {
        return bad("shell: true needs a non-empty argv");
    }
    if len > SHELL_LINE || argv.iter().any(|a| a.len() >= SHELL_ARG) {
        return bad("Argument list too long");
    }
    let guest = guest_dir(&s.guests, inst["id"].as_str().unwrap_or(""));
    let mut c = std::process::Command::new(argv[0]);
    c.args(argv[1..].iter().map(|a| {
        if a.starts_with("/tmp/") || a.starts_with("/run/") {
            format!("{}{a}", guest.display())
        } else {
            (*a).to_owned()
        }
    }));
    c.current_dir(guest.join("server"))
        .stdin(std::process::Stdio::null());
    c.env_clear()
        .env("PATH", format!("{}/usr/bin:/bin", s.guest_path))
        .env("LANG", "C.UTF-8");
    // A group of its own, as in the guest.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    // macOS's tar would add its own `._*` files.
    c.env("COPYFILE_DISABLE", "1");
    Ok(c)
}

/// Runs `c` to its end; each stream cut as the guest cuts it.
fn run_shell(mut c: std::process::Command) -> Reply {
    let o = match c.output() {
        Ok(o) => o,
        Err(e) => return Reply::status(400, "invalid_argument", &format!("spawn: {e}")),
    };
    let cut = |b: &[u8]| {
        let cap = SHELL_CAPTURE;
        let text = String::from_utf8_lossy(&b[..b.len().min(cap)]).into_owned();
        text + if b.len() > cap {
            "\n[propel: output truncated]\n"
        } else {
            ""
        }
    };
    Reply::json(
        200,
        &json!({"status": o.status.code().unwrap_or(-1), "stdout": cut(&o.stdout), "stderr": cut(&o.stderr)}),
    )
}

/// The stand-in for instance `id`'s guest under `guests`: `server/`, `tmp/` and `run/`, made when
/// missing.
fn guest_dir(guests: &std::path::Path, id: &str) -> PathBuf {
    let d = guests.join(id);
    for sub in ["server", "tmp", "run"] {
        std::fs::create_dir_all(d.join(sub)).expect("guest directory");
    }
    d
}

#[derive(Debug, Clone)]
enum CliReply {
    Out {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Timeout,
    Fail,
}

/// Plays `propel-engine connect --json`.
pub struct ScriptedRunner {
    reply: Mutex<CliReply>,
    calls: Mutex<Vec<Cmd>>,
}

impl ScriptedRunner {
    pub fn calls(&self) -> Vec<Cmd> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Runner for ScriptedRunner {
    fn run(&self, cmd: &Cmd, progress: &mut dyn FnMut(&str)) -> std::io::Result<Output> {
        if let Ok(mut c) = self.calls.lock() {
            c.push(cmd.clone());
        }
        let reply = self.reply.lock().map(|r| r.clone()).unwrap_or(CliReply::Fail);
        match reply {
            CliReply::Fail => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such file")),
            CliReply::Timeout => Ok(Output {
                timed_out: true,
                ..Output::default()
            }),
            CliReply::Out { code, stdout, stderr } => {
                for l in stderr.lines() {
                    progress(l);
                }
                Ok(Output {
                    code: Some(code),
                    stdout: stdout.into_bytes(),
                    stderr: stderr.into_bytes(),
                    timed_out: false,
                })
            }
        }
    }
}

/// A buffer sink.
pub type Buf = Arc<Mutex<Vec<u8>>>;

/// A fake runtime, a scripted engine CLI and captured output.
pub struct TestEnv {
    pub engine: FakeEngine,
    pub runner: Arc<ScriptedRunner>,
    pub dir: tempfile::TempDir,
    pub out: Buf,
    pub err: Buf,
    pub token_file: PathBuf,
}

impl Default for TestEnv {
    fn default() -> Self {
        TestEnv::new()
    }
}

impl TestEnv {
    pub fn new() -> TestEnv {
        let engine = FakeEngine::start();
        let dir = tempfile::tempdir().expect("tempdir");
        let token_file = dir.path().join("api-token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).expect("token");
        std::fs::create_dir_all(dir.path().join("tmp")).expect("tmp");
        let t = TestEnv {
            runner: Arc::new(ScriptedRunner {
                reply: Mutex::new(CliReply::Fail),
                calls: Mutex::new(Vec::new()),
            }),
            engine,
            dir,
            out: Arc::default(),
            err: Arc::default(),
            token_file,
        };
        t.engine_cli_default();
        t
    }

    /// `connect --json` answers as the runtime would: this fake runtime, running.
    pub fn engine_cli_default(&self) {
        let tf = self.token_file.display().to_string();
        let (backend, features) = self.engine.says();
        let f: Vec<&str> = features.iter().map(String::as_str).collect();
        let json = connect_json_with(&self.engine.url(), Some(&tf), true, backend, &f);
        self.engine_cli(0, &json, "");
    }

    /// The runtime's features, as `connect --json` and `GET /v1/health` say them.
    pub fn set_features(&self, f: &[&str]) {
        self.engine.set_features(f);
        self.engine_cli_default();
    }

    /// The runtime's backend, said in both places too.
    pub fn set_backend(&self, b: &'static str) {
        self.engine.set_backend(b);
        self.engine_cli_default();
    }

    pub fn engine_cli(&self, code: i32, stdout: &str, stderr: &str) {
        if let Ok(mut r) = self.runner.reply.lock() {
            *r = CliReply::Out {
                code,
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
            };
        }
    }

    pub fn engine_cli_timeout(&self) {
        if let Ok(mut r) = self.runner.reply.lock() {
            *r = CliReply::Timeout;
        }
    }

    pub fn engine_cli_fails(&self) {
        if let Ok(mut r) = self.runner.reply.lock() {
            *r = CliReply::Fail;
        }
    }

    /// A [`Ctx`] on this environment, with a signal flag of its own.
    pub fn ctx(&self) -> Ctx {
        let signal: &'static AtomicI32 = Box::leak(Box::new(AtomicI32::new(0)));
        Ctx {
            env: Env::from_pairs([
                ("PROPEL_ENGINE", "/opt/propel/bin/propel-engine".to_owned()),
                ("PROPEL_HOME", self.path("home").display().to_string()),
                ("PATH", String::new()),
            ]),
            dir: self.dir.path().join("work"),
            stdout: self.out.clone(),
            stderr: self.err.clone(),
            stdout_tty: false,
            stdin_tty: false,
            answer: || None,
            stderr_tty: false,
            os: Os::Linux,
            runner: self.runner.clone(),
            signal,
            inherit_stdio: false,
            poll: Duration::from_millis(10),
            store_wait: crate::client::StoreWait {
                request: Duration::from_millis(400),
                retention: Duration::from_millis(150),
            },
            calm_wait: crate::client::CalmWait {
                silent: Duration::from_secs(30),
                hurried: Duration::from_millis(300),
            },
            temp: self.dir.path().join("tmp"),
            version: "0.1.0".into(),
        }
    }

    /// Runs `propel-box <args>` on `ctx`: its exit code, stdout and stderr.
    pub fn run_with(&self, ctx: &Ctx, args: &[&str]) -> (u8, String, String) {
        self.out.lock().map(|mut b| b.clear()).ok();
        self.err.lock().map(|mut b| b.clear()).ok();
        let mut argv = vec!["propel-box".to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let code = crate::run(argv, ctx);
        let text =
            |b: &Buf| String::from_utf8_lossy(&b.lock().map(|b| b.clone()).unwrap_or_default()).into_owned();
        (code, text(&self.out), text(&self.err))
    }

    pub fn run(&self, args: &[&str]) -> (u8, String, String) {
        self.run_with(&self.ctx(), args)
    }

    /// Sends `sig` to the next run on `ctx` once it has printed `text`, however long that takes.
    pub fn stop_once_said(&self, ctx: &Ctx, sig: i32, text: &'static str) -> std::thread::JoinHandle<()> {
        let sinks = [self.out.clone(), self.err.clone()];
        for b in &sinks {
            b.lock().expect("a sink").clear(); // what the run before said
        }
        let signal = ctx.signal;
        std::thread::spawn(move || {
            let said = |b: &Buf| String::from_utf8_lossy(&b.lock().expect("a sink")).contains(text);
            let give_up = std::time::Instant::now() + Duration::from_secs(60);
            while !sinks.iter().any(said) && std::time::Instant::now() < give_up {
                std::thread::sleep(Duration::from_millis(5));
            }
            signal.store(sig, std::sync::atomic::Ordering::SeqCst);
        })
    }

    /// A file under the test directory.
    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// A plugin jar with `plugin_yml` as its descriptor.
    pub fn jar(&self, rel: &str, plugin_yml: &str) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).expect("jar"));
        z.start_file("plugin.yml", zip::write::SimpleFileOptions::default())
            .expect("entry");
        z.write_all(plugin_yml.as_bytes()).expect("write");
        z.finish().expect("finish");
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fake_refuses_unknown_fields_and_bad_tokens() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = crate::client::Client::open(&ctx, &mut |_| {}).unwrap();
        let e = c
            .json::<Value>(
                "POST",
                "/v1/instances",
                Some(&json!({"snapshot": "x", "bogus": 1})),
            )
            .unwrap_err();
        assert!(e.message.contains("unknown field `bogus`"));
        let e = c
            .json::<Value>(
                "POST",
                "/v1/snapshots",
                Some(
                    &json!({"recipe": "", "inputs": {"plugins": {"0": [{"name": "a.jar", "sha256": "00"}]}}}),
                ),
            )
            .unwrap_err();
        assert!(e.message.contains("was not uploaded"));
        std::fs::write(&t.token_file, "wrong").unwrap();
        assert_eq!(c.snapshots().unwrap_err().code, "unauthorized");
    }

    #[test]
    fn edits_merge_and_times_print_as_the_engine_writes_them() {
        let mut v = json!({"a": {"b": 1, "c": 2}, "d": [1]});
        merge(&mut v, &json!({"a": {"c": 3, "e": {"f": 4}}, "d": [2]}));
        assert_eq!(v, json!({"a": {"b": 1, "c": 3, "e": {"f": 4}}, "d": [2]}));
        let at = |s: u64, n: u32| rfc3339(std::time::UNIX_EPOCH + Duration::new(s, n));
        // Nanoseconds Windows can hold too (its clock counts in 100 ns).
        assert_eq!(at(1_797_588_000, 123_456_700), "2026-12-18T10:00:00.123456700Z");
        assert_eq!(at(951_782_400, 0), "2000-02-29T00:00:00.000000000Z");
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000000000Z");
        let now = std::time::SystemTime::now();
        let back = crate::commands::cache::nanos(&rfc3339(now)).unwrap();
        let want = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        assert_eq!(u128::try_from(back).unwrap(), want);

        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.add_instance("i-1", "b", "snp_1");
        t.engine.edit_instance("i-1", &json!({"state": "crashed"}));
        assert_eq!(t.engine.instances()[0]["state"], "crashed");
        t.engine
            .edit_snapshot("snp_1", &json!({"artifacts": {"vmstate": {"bytes": 7}}}));
        let snap = &t.engine.snapshots()[0];
        assert_eq!(snap["artifacts"]["vmstate"]["bytes"], 7);
        assert_eq!(snap["artifacts"]["mem"]["bytes"], 2u64 << 30, "the rest stays");
    }

    #[test]
    fn scripts_can_let_one_through_and_spawns_can_lose_their_snapshot() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = crate::client::Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine.script_once("GET /v1/snapshots", Reply::pass());
        t.engine
            .script_once("GET /v1/snapshots", Reply::status(500, "internal", "second"));
        assert_eq!(c.snapshots().unwrap().len(), 1);
        assert_eq!(c.snapshots().unwrap_err().message, "second");
        t.engine.lose_spawns(1);
        let spawn = |name: &str| {
            c.json::<Value>(
                "POST",
                "/v1/instances",
                Some(&json!({"snapshot": "snp_1", "name": name})),
            )
        };
        let e = spawn("a").unwrap_err();
        assert_eq!((e.code.as_str(), e.kind()), ("not_found", Some("snapshot")));
        assert!(t.engine.snapshots().is_empty());
    }

    #[test]
    fn restores_are_recorded_and_the_sweep_has_a_grace() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = crate::client::Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.add_snapshot("snp_1", "box-a");
        assert!(
            t.engine.snapshots()[0].get("last_restored_at").is_none(),
            "never restored"
        );
        let at = std::time::UNIX_EPOCH + Duration::from_secs(1_797_588_000);
        t.engine.set_clock(at);
        let i: Value = c
            .json(
                "POST",
                "/v1/instances",
                Some(&json!({"snapshot": "snp_1", "name": "a"})),
            )
            .unwrap();
        assert_eq!(t.engine.snapshots()[0]["last_restored_at"], rfc3339(at));
        let later = at + Duration::from_secs(60);
        t.engine.set_clock(later);
        c.reset(i["id"].as_str().unwrap()).unwrap();
        assert_eq!(t.engine.snapshots()[0]["last_restored_at"], rfc3339(later));

        // Removed: its image is left for the sweep, as old as the snapshot (2026-12-01).
        c.kill("a").unwrap();
        c.delete_snapshot("snp_1", false).unwrap();
        let prune = |body: Value| c.json::<Value>("POST", "/v1/snapshots/prune", Some(&body));
        let dry = prune(json!({"dry_run": true, "grace_s": 0})).unwrap();
        assert_eq!(dry["freed_bytes"], IMAGE_BYTES);
        assert_eq!(dry["details"][0]["what"], "images/snp_1.ext4");
        // An upload just now: kept by the default grace, not by none.
        let f = t.path("b");
        std::fs::write(&f, "b").unwrap();
        let (sha, n) = crate::inputs::sha256_file(&f).unwrap();
        c.put_blob(&sha, &f, n).unwrap();
        assert_eq!(prune(json!({})).unwrap()["freed_bytes"], IMAGE_BYTES);
        assert!(t.engine.has_blob(&sha));
        assert_eq!(prune(json!({"grace_s": 0})).unwrap()["freed_bytes"], 1);
        assert!(!t.engine.has_blob(&sha));
        // Without the feature: no grace, and the field refused.
        c.put_blob(&sha, &f, n).unwrap();
        t.engine.set_features(&["blobs"]);
        assert!(prune(json!({"grace_s": 600})).is_err());
        assert_eq!(prune(json!({})).unwrap()["freed_bytes"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn serves_a_unix_socket_without_a_token() {
        let mut t = TestEnv::new();
        let sock = t.path("propel.sock");
        t.engine.serve_unix(&sock);
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_HOST", &format!("unix:{}", sock.display()));
        let c = crate::client::Client::open(&ctx, &mut |_| {}).unwrap();
        assert!(c.snapshots().unwrap().is_empty());
        assert_eq!(c.features().unwrap().len(), FEATURES.len());
    }
}
