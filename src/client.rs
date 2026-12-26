//! The engine's HTTP `/v1` API, as Propel Box uses it (`docs/api-v1.md`): only existing routes.
//!
//! - **Reconnects once:** a refused or reset connection (nothing sent) or a `401` asks the engine
//!   CLI where the runtime answers again ([`crate::engine::locate`]) and retries; a runtime named
//!   by `PROPEL_HOST` + `PROPEL_API_TOKEN` is retried as it is.
//! - **Every answer carries `Propel-Api: 1`:** one without it is something else on that port
//!   (`daemon_unreachable`); another version is `version_mismatch`.
//! - **Errors are the engine's** (`{"error": {...}}`), put in `propel` terms with a hint for their
//!   code ([`crate::engine::from_engine`], [`crate::engine::remedy`]).
//! - **Features gate what isn't everywhere** ([`Client::require`], [`Client::has`]): each [`Need`]
//!   (local inputs, `--meta`, `--replay-random`, `--snapshot-clock`, `--no-layers`; [`FLAG_NEEDS`]
//!   those only a flag needs, for `--doctor`), and `snapshots.wait_capacity` for a build that waits for room
//!   itself. They come from `connect --json`, else `GET /v1/health`.
//! - **A build's keepalives are not progress:** the engine repeats the latest phase without `msg`
//!   every 2 s; [`Client::build`] passes on only events with a `msg`.
//! - **`Retry-After`** of a `503` lands in the error's `details.retry_after_s` when the body
//!   doesn't carry it, so a caller that waits reads one place.
//! - **A busy store is waited for:** a request the runtime's store lock refuses gets `409 in_use`
//!   (`details.kind: "store"`, [`Error::store_busy`]). A request that shares it (a build, an
//!   upload, a blob check, a spawn, a reset) is refused while a snapshot removal or sweep holds
//!   it: at once by an older runtime, after waiting up to [`RUNTIME_STORE_WAIT`] itself by a
//!   newer one (whose blob check, a `HEAD`, is refused without a body: its `409` is the store).
//!   A removal or sweep takes it alone and is refused at once while anything shares it. All of
//!   them are sent again, a poll after the refusal and then twice as long each time (at most
//!   [`STORE_RETRY_MAX`]), for up to [`StoreWait::request`] (retention's:
//!   [`StoreWait::retention`]; `Ctx` carries both, so tests wait less). A refused one changed
//!   nothing the request is about, so that's safe; a build's second try queues for room only as
//!   long as its first left; an upload asks `Expect: 100-continue` ([`crate::http`]), so a
//!   refused one isn't sent whole. Each sharing request allows more silence than
//!   [`RUNTIME_STORE_WAIT`] (checked when built; the calm and brisk paces send none of them). A
//!   stop signal ends the wait.
//! - **The runtime's clock:** [`Client::snapshots_dated`] also returns the listing's `Date`, the
//!   clock the snapshots' `created_at` was written on, for their ages.
//! - A stop signal closes the connection, which cancels a build or spawn on the engine's side.
//!   Cleanup's requests are [`Client::calm`] (a stop no longer cuts them short, none silent over
//!   [`CalmWait`]); retention's [`Client::brisk`] (a stop does, none silent over [`BRISK_IDLE`]).

use crate::api::{
    self, BuildEvent, ExecRequest, ExecResponse, Instance, LogEvent, Removed, ShellExecRequest,
    ShellExecResponse, Snapshot,
};
use crate::ctx::Ctx;
use crate::engine::{self, Located};
use crate::error::{Error, Result, code};
use crate::http::{self, Body, Failure, RUNTIME_STORE_WAIT, Request, Response, Waiter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

/// A runtime feature something needs, and what to call that something in messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Need {
    pub feature: &'static str,
    pub what: &'static str,
    pub gvisor: Gvisor,
}

/// What a [`Need`] is on gVisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gvisor {
    /// As elsewhere.
    Same,
    /// No such runtime has it, however new.
    Never,
    /// None has it, as all there is as it asks for anyway.
    Needless,
}

impl Need {
    /// Whether updating a runtime on `backend` can bring it.
    pub fn possible_on(&self, backend: Option<&str>) -> bool {
        self.gvisor == Gvisor::Same || backend != Some("gvisor")
    }

    /// Whether there is nothing to need on `backend`.
    pub fn needless_on(&self, backend: Option<&str>) -> bool {
        self.gvisor == Gvisor::Needless && backend == Some("gvisor")
    }
}

/// Local plugins, files and worlds (`/v1/blobs`).
pub const LOCAL_INPUTS: Need = Need {
    feature: "blobs",
    what: "local plugins, files or worlds",
    gvisor: Gvisor::Same,
};
/// `--meta`.
pub const META: Need = Need {
    feature: "instances.metadata",
    what: "--meta",
    gvisor: Gvisor::Same,
};
/// `--replay-random`: `inject_entropy: false` keeps the snapshot's random state only where a
/// restore would renew it.
pub const REPLAY_RANDOM: Need = Need {
    feature: "guest.renew_entropy",
    what: "--replay-random",
    gvisor: Gvisor::Same,
};
/// `--snapshot-clock`: `clock_from: "snapshot"`.
pub const SNAPSHOT_CLOCK: Need = Need {
    feature: "instances.clock_from",
    what: "--snapshot-clock",
    gvisor: Gvisor::Never,
};
/// `--no-layers`: `snapshot.layers` in a recipe, and `layering` in a snapshot.
pub const LAYERS: Need = Need {
    feature: "snapshots.layers",
    what: "--no-layers",
    gvisor: Gvisor::Needless,
};
/// What only a flag needs (`--doctor` warns about each one missing that an update can bring).
pub const FLAG_NEEDS: [Need; 4] = [META, REPLAY_RANDOM, SNAPSHOT_CLOCK, LAYERS];
/// A build that waits for room itself (`CreateSnapshotRequest.wait_capacity_ms`).
pub const SNAPSHOT_WAIT: &str = "snapshots.wait_capacity";
/// `owner` on `POST /v1/instances` ([`crate::api::CreateInstanceRequest::owner`]).
pub const OWNER: &str = "instances.owner";
/// `fail_on_log` on `POST /v1/snapshots` ([`crate::api::CreateSnapshotRequest::fail_on_log`]).
pub const FAIL_ON_LOG: &str = "snapshots.fail_on_log";
/// A sweep that keeps what changed within a grace (`PruneRequest.grace_s`), so it may run beside
/// other work.
pub const PRUNE_GRACE: &str = "snapshots.prune_grace";

/// Plugins from elsewhere as jars ([`Client::published`]).
pub const RESOLVE: &str = "plugins.resolve";

/// The biggest plugin jar read whole.
const JAR_LIMIT: u64 = 512 << 20;
/// The biggest JSON answer read whole.
const JSON_LIMIT: u64 = 64 << 20;

/// The longest a cleanup request's answer may stay silent; [`Ctx`] carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalmWait {
    pub silent: Duration,
    /// Within [`Client::calmly`], once a second stop signal came.
    pub hurried: Duration,
}

impl CalmWait {
    /// The real waits.
    pub const REAL: CalmWait = CalmWait {
        silent: Duration::from_secs(30),
        hurried: Duration::from_secs(2),
    };
}

/// The longest a retention request's answer may stay silent.
const BRISK_IDLE: Duration = Duration::from_secs(10);

/// The least silence a build's answer is allowed (more while it waits for room).
const BUILD_IDLE: Duration = Duration::from_secs(60);

/// The least silence a spawn's answer is allowed (more while it waits for room).
const SPAWN_IDLE: Duration = Duration::from_secs(300);

// A request that shares the store outlasts the runtime's own wait for it.
const _: () = assert!(
    BUILD_IDLE.as_secs() > RUNTIME_STORE_WAIT.as_secs()
        && SPAWN_IDLE.as_secs() > RUNTIME_STORE_WAIT.as_secs()
        && http::DEFAULT_IDLE.as_secs() > RUNTIME_STORE_WAIT.as_secs()
);

/// How long requests wait for a busy store ([`Error::store_busy`]); [`Ctx`] carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreWait {
    /// Every request but retention's.
    pub request: Duration,
    /// Retention's removals and sweep, before it leaves the rest to the next run.
    pub retention: Duration,
}

impl StoreWait {
    /// The real waits.
    pub const REAL: StoreWait = StoreWait {
        request: Duration::from_secs(60),
        retention: Duration::from_secs(5),
    };
}

/// The longest pause before a request refused for a busy store is sent again.
const STORE_RETRY_MAX: Duration = Duration::from_secs(5);

/// What [`Client::remove_snapshot`] did with a snapshot: classified once, for callers to `match`.
#[derive(Debug, Clone, PartialEq)]
pub enum Removal {
    Removed,
    /// Gone already.
    Gone,
    /// An instance restores from it (`in_use` of the snapshot).
    InUse(Error),
    /// The store stayed busy for the whole wait ([`Error::store_busy`]).
    StoreBusy(Error),
}

/// How requests wait, from [`Client::calm`] or [`Client::brisk`] on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pace {
    Normal,
    /// Cleanup: a stop signal doesn't cut a request short; none is silent over [`CalmWait::silent`].
    Calm,
    /// As `Calm`, but after a second signal none is silent over [`CalmWait::hurried`].
    Firm,
    /// Retention: a stop does; none is silent over [`BRISK_IDLE`].
    Brisk,
}

impl Pace {
    /// Whether a stop signal cuts a request (or a wait) short.
    fn heeds_stop(self) -> bool {
        !matches!(self, Pace::Calm | Pace::Firm)
    }

    /// The longest any answer may stay silent.
    fn idle_cap(self, calm: CalmWait) -> Option<Duration> {
        match self {
            Pace::Normal => None,
            Pace::Calm | Pace::Firm => Some(calm.silent),
            Pace::Brisk => Some(BRISK_IDLE),
        }
    }
}

/// What the runtime says it is.
#[derive(Debug, Clone)]
struct Runtime {
    backend: Option<String>,
    features: Vec<String>,
}

pub struct Client<'c> {
    ctx: &'c Ctx,
    located: RefCell<Located>,
    /// What it last said of itself.
    runtime: RefCell<Option<Runtime>>,
    relocated: RefCell<bool>,
    pace: std::cell::Cell<Pace>,
}

/// The signal flag of a client that cleans up: never set, so a stop doesn't cut cleanup short.
static NEVER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

impl<'c> Client<'c> {
    /// Finds the runtime (starting it when it sleeps); `progress` gets the engine CLI's lines.
    pub fn open(ctx: &'c Ctx, progress: &mut dyn FnMut(&str)) -> Result<Client<'c>> {
        let located = engine::locate(ctx, progress)?;
        Ok(Client::with(ctx, located))
    }

    pub fn with(ctx: &'c Ctx, located: Located) -> Client<'c> {
        let runtime = located.connect.as_ref().map(|c| Runtime {
            backend: c.backend.clone(),
            features: c.features.clone(),
        });
        Client {
            ctx,
            located: RefCell::new(located),
            runtime: RefCell::new(runtime),
            relocated: RefCell::new(false),
            pace: std::cell::Cell::new(Pace::Normal),
        }
    }

    pub fn located(&self) -> Located {
        self.located.borrow().clone()
    }

    fn waiter(&self) -> Waiter {
        Waiter {
            signal: match self.pace.get() {
                Pace::Calm => &NEVER,
                _ => self.ctx.signal,
            },
            firm: (self.pace.get() == Pace::Firm).then_some(self.ctx.calm_wait.hurried),
            poll: self.ctx.poll,
        }
    }

    /// From now on a stop signal no longer cuts requests short: for the cleanup after one.
    pub fn calm(&self) {
        self.pace.set(Pace::Calm);
    }

    /// Does `f`, which leaves a box in order, and goes on as before: a stop signal doesn't cut its requests
    /// short. After a second one each is still sent, as the runtime carries it out without us, too, but its
    /// answer waited for only briefly ([`CalmWait::hurried`]).
    pub fn calmly<T>(&self, f: impl FnOnce() -> T) -> T {
        let was = self.pace.replace(Pace::Firm);
        let done = f();
        self.pace.set(was);
        done
    }

    /// From now on a stop signal cuts requests short again, and none may stay silent longer than
    /// [`BRISK_IDLE`]: for retention, which neither a stop nor a hung runtime may hold up.
    pub fn brisk(&self) {
        self.pace.set(Pace::Brisk);
    }

    /// What the runtime can do.
    pub fn features(&self) -> Result<Vec<String>> {
        Ok(self.runtime()?.features)
    }

    fn runtime(&self) -> Result<Runtime> {
        if let Some(r) = self.runtime.borrow().as_ref() {
            return Ok(r.clone());
        }
        // It may be starting.
        let h = self.health(Duration::from_secs(60))?;
        Ok(Runtime {
            backend: h.backend,
            features: h.features,
        })
    }

    /// Whether the runtime has `feature`.
    pub fn has(&self, feature: &str) -> Result<bool> {
        Ok(self.features()?.iter().any(|f| f == feature))
    }

    /// Whether the runtime has what `need` names, `false` where that isn't needed. Else fails.
    pub fn takes(&self, need: Need) -> Result<bool> {
        if need.needless_on(self.runtime()?.backend.as_deref()) {
            return Ok(false);
        }
        self.require(need).map(|()| true)
    }

    /// Fails unless the runtime has what `need` names.
    pub fn require(&self, need: Need) -> Result<()> {
        let Need { feature, what, .. } = need;
        if self.has(feature)? {
            return Ok(());
        }
        if !need.possible_on(self.runtime()?.backend.as_deref()) {
            return Err(Error::new(
                code::ENV_UNSUPPORTED,
                format!("{what} isn't possible on gVisor, which this Propel runtime uses"),
            )
            .with_hint(format!("Run it without {what}"))
            .with_details(serde_json::json!({ "feature": feature })));
        }
        Err(Error::new(
            code::VERSION_MISMATCH,
            format!("This Propel runtime can't take {what} (it lacks '{feature}')"),
        )
        .with_hint(engine::UPDATE)
        .with_details(serde_json::json!({ "feature": feature })))
    }

    /// Sends `req`: an answer with `Propel-Api: 1` whose status is below 400, else the error.
    /// Once calm (cleaning up), no answer may stay silent longer than [`CalmWait::silent`]: a stop
    /// signal no longer cuts it short, so a hung runtime mustn't hold the exit for minutes. Once
    /// brisk, [`BRISK_IDLE`].
    pub fn send(&self, req: &Request<'_>) -> Result<Response> {
        let capped;
        let req = match self.pace.get().idle_cap(self.ctx.calm_wait) {
            Some(c) if req.idle > c => {
                capped = req.clone().idle(c);
                &capped
            }
            _ => req,
        };
        let mut retried = false;
        loop {
            let (endpoint, token) = {
                let l = self.located.borrow();
                (l.endpoint.clone(), l.token.clone())
            };
            let token = token.read()?;
            let answer = http::send(&endpoint, token.as_deref(), req, self.waiter());
            let retry = match &answer {
                Err(Failure::Connect(_)) => true,
                Ok(r) => r.status == 401,
                Err(_) => false,
            };
            if retry && !retried && self.relocate()? {
                retried = true;
                continue;
            }
            let r = answer.map_err(|f| self.failure(f))?;
            return self.check(r, req.method);
        }
    }

    /// Asks the engine CLI again where the runtime answers. `false`: nothing to ask.
    fn relocate(&self) -> Result<bool> {
        if self.located.borrow().direct || *self.relocated.borrow() {
            return Ok(false);
        }
        *self.relocated.borrow_mut() = true;
        let l = engine::locate(self.ctx, &mut |_| {})?;
        if let Some(c) = &l.connect {
            *self.runtime.borrow_mut() = Some(Runtime {
                backend: c.backend.clone(),
                features: c.features.clone(),
            });
        }
        *self.located.borrow_mut() = l;
        Ok(true)
    }

    fn failure(&self, f: Failure) -> Error {
        let at = self.located.borrow().endpoint.to_string();
        match f {
            Failure::Stopped(_) => Error::cancelled(self.ctx.stopped().unwrap_or(crate::signals::SIGINT)),
            Failure::Connect(e) => {
                Error::unreachable(format!("The Propel runtime doesn't answer at {at}: {e}"))
                    .with_hint(engine::DOCTOR)
            }
            Failure::Idle(d) => Error::unreachable(format!(
                "The Propel runtime at {at} stopped answering ({}s without a word)",
                d.as_secs()
            ))
            .with_hint(engine::DOCTOR),
            Failure::Io(e) => {
                Error::unreachable(format!("The Propel runtime's answer at {at} broke off: {e}"))
                    .with_hint(engine::DOCTOR)
            }
        }
    }

    fn check(&self, r: Response, method: &str) -> Result<Response> {
        match r.header("Propel-Api").map(str::trim) {
            Some("1") => {}
            None => {
                let at = self.located.borrow().endpoint.to_string();
                return Err(Error::unreachable(format!(
                    "What answers at {at} isn't the Propel runtime (HTTP {} without Propel-Api)",
                    r.status
                ))
                .with_hint(engine::DOCTOR));
            }
            Some(v) => return Err(engine::api_mismatch(v)),
        }
        if r.status < 400 {
            return Ok(r);
        }
        let status = r.status;
        let retry_after = if status == 503 {
            r.header("Retry-After").and_then(|v| v.trim().parse::<u64>().ok())
        } else {
            None
        };
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        let mut e = match serde_json::from_slice::<api::ErrorBody>(&body) {
            Ok(b) => engine::from_engine(b.error),
            // A `HEAD` refusal has no body; its `409` is the store held past its wait.
            Err(_) if status == 409 && method == "HEAD" => engine::store_busy(),
            Err(_) => Error::new(
                match status {
                    401 => code::UNAUTHORIZED,
                    404 => code::NOT_FOUND,
                    _ => code::INTERNAL,
                },
                format!("The Propel runtime answered HTTP {status}"),
            ),
        };
        if let Some(s) = retry_after
            && e.details.get("retry_after_s").is_none()
        {
            if !e.details.is_object() {
                *e.details = serde_json::json!({});
            }
            e.details["retry_after_s"] = s.into();
        }
        Err(engine::remedy(e, self.ctx.os))
    }

    /// A JSON request and its JSON answer.
    pub fn json<T: DeserializeOwned>(
        &self,
        method: &str,
        target: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let bytes = body
            .map(|b| serde_json::to_vec(b).map_err(|e| Error::internal(format!("encode request: {e}"))))
            .transpose()?;
        let mut req = Request::new(method, target);
        if let Some(b) = &bytes {
            req = req
                .body(Body::Bytes(b))
                .header("Content-Type", "application/json");
        }
        self.decode(self.send(&req)?, method, target)
    }

    /// Answer `r` to `method target`, as JSON.
    fn decode<T: DeserializeOwned>(&self, r: Response, method: &str, target: &str) -> Result<T> {
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        serde_json::from_slice(&body).map_err(|e| {
            Error::internal(format!(
                "The Propel runtime's answer to {method} {target} isn't understood: {e}"
            ))
            .with_hint(engine::UPDATE)
        })
    }

    /// `GET /v1/health`, silent for at most `wait`.
    pub fn health(&self, wait: Duration) -> Result<api::Health> {
        let r = self.send(&Request::new("GET", "/v1/health").idle(wait))?;
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        let h: api::Health = serde_json::from_slice(&body).map_err(|e| {
            Error::internal(format!("The Propel runtime's health isn't understood: {e}"))
                .with_hint(engine::UPDATE)
        })?;
        *self.runtime.borrow_mut() = Some(Runtime {
            backend: h.backend.clone(),
            features: h.features.clone(),
        });
        Ok(h)
    }

    /// Whether the blob `sha256` (bare hex) is stored, waiting for a busy store. A runtime with
    /// [`PRUNE_GRACE`] renews the blob's grace: a sweep keeps it for that long from now.
    pub fn has_blob(&self, sha256: &str) -> Result<bool> {
        let req = Request::new("HEAD", format!("/v1/blobs/sha256:{sha256}"));
        self.store_waiting(self.ctx.store_wait.request, || match self.send(&req) {
            Ok(_) => Ok(true),
            Err(e) if e.code == code::NOT_FOUND => Ok(false),
            Err(e) => Err(e),
        })
    }

    /// Sends `attempt` again while the store is busy ([`Error::store_busy`]), a poll after the
    /// refusal and then twice as long each time (at most [`STORE_RETRY_MAX`]: each try of a
    /// removal or build cancels the runtime's pre-warm), until `wait` is up: then its refusal. A
    /// stop signal ends the wait (`cancelled`), except once calm, which waits at most
    /// [`CalmWait::silent`] instead.
    fn store_waiting<T>(&self, wait: Duration, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let heeds_stop = self.pace.get().heeds_stop();
        let wait = if heeds_stop {
            wait
        } else {
            wait.min(self.ctx.calm_wait.silent)
        };
        let deadline = std::time::Instant::now().checked_add(wait);
        let mut step = self.ctx.poll;
        loop {
            match attempt() {
                Err(e) if e.store_busy() => {
                    let left = deadline.map_or(Duration::MAX, |d| {
                        d.saturating_duration_since(std::time::Instant::now())
                    });
                    if left.is_zero() {
                        return Err(e);
                    }
                    if heeds_stop {
                        self.ctx.pause(step.min(left))?;
                    } else {
                        // Cleaning up after a stop: the signal is set, and mustn't end this.
                        std::thread::sleep(step.min(left));
                    }
                    step = (step * 2).min(STORE_RETRY_MAX);
                }
                r => return r,
            }
        }
    }

    /// Uploads `path` (`len` bytes, hashing to `sha256`), waiting for a busy store.
    pub fn put_blob(&self, sha256: &str, path: &Path, len: u64) -> Result<()> {
        let req = Request::new("POST", "/v1/blobs")
            .header("Propel-Sha256", format!("sha256:{sha256}"))
            .body(Body::File(path, len));
        self.store_waiting(self.ctx.store_wait.request, || {
            let r = self.send(&req)?;
            r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
            Ok(())
        })
    }

    /// The jars of plugins that the runtime fetches, in their order.
    pub fn published(&self, req: &api::ResolvePluginsRequest<'_>) -> Result<Vec<Vec<u8>>> {
        let body = serde_json::to_vec(req).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let target = "/v1/plugins/resolve";
        let post = Request::new("POST", target)
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&body))
            // It says nothing while it downloads.
            .idle(BUILD_IDLE);
        let found: api::ResolvedPlugins = self.decode(self.send(&post)?, "POST", target)?;
        let jar = |p: &api::ResolvedPlugin| {
            let r = self.send(&Request::new("GET", format!("/v1/blobs/{}", p.sha256)))?;
            r.bytes(JAR_LIMIT).map_err(|f| self.failure(f))
        };
        found.plugins.iter().map(jar).collect()
    }

    /// Builds a snapshot (or finds it cached), streaming each phase's messages to `progress`
    /// (`phase`, `msg`); keepalives (a phase without `msg`) are not passed on. Waits for room only
    /// as long as `body.wait_capacity_ms` says (a runtime with [`SNAPSHOT_WAIT`]), all tries
    /// together, and for a busy store up to [`StoreWait::request`].
    pub fn build(
        &self,
        body: &api::CreateSnapshotRequest,
        progress: &mut dyn FnMut(&str, &str),
    ) -> Result<Snapshot> {
        // The runtime queues for room before it takes the store: a refusal can come after that.
        let room = body
            .wait_capacity_ms
            .and_then(|ms| std::time::Instant::now().checked_add(Duration::from_millis(ms)));
        let mut first = true;
        self.store_waiting(self.ctx.store_wait.request, || {
            match room.filter(|_| !std::mem::take(&mut first)) {
                None => self.build_once(body, progress),
                Some(until) => {
                    let left = until.saturating_duration_since(std::time::Instant::now());
                    let again = api::CreateSnapshotRequest {
                        wait_capacity_ms: Some(crate::units::millis(left)),
                        ..body.clone()
                    };
                    self.build_once(&again, progress)
                }
            }
        })
    }

    fn build_once(
        &self,
        body: &api::CreateSnapshotRequest,
        progress: &mut dyn FnMut(&str, &str),
    ) -> Result<Snapshot> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let req = Request::new("POST", "/v1/snapshots")
            .header("Accept", "application/x-ndjson")
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            // A runtime that queues the build may stay quiet while it waits.
            .idle(BUILD_IDLE.saturating_add(Duration::from_millis(body.wait_capacity_ms.unwrap_or(0))));
        let mut r = self.send(&req)?;
        if !r
            .header("Content-Type")
            .is_some_and(|t| t.starts_with("application/x-ndjson"))
        {
            // An engine that answers whole (a cached snapshot, an older engine).
            let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
            return serde_json::from_slice(&body).map_err(|e| {
                Error::internal(format!("The Propel runtime's snapshot isn't understood: {e}"))
            });
        }
        while let Some(line) = r.line().map_err(|f| self.failure(f))? {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<BuildEvent>(&line) {
                Ok(BuildEvent::Progress { phase, msg }) => {
                    if let Some(m) = msg.as_deref().filter(|m| !m.trim().is_empty()) {
                        progress(&phase, m);
                    }
                }
                Ok(BuildEvent::Result { snapshot }) => return Ok(*snapshot),
                Ok(BuildEvent::Error { error }) => {
                    return Err(engine::remedy(engine::from_engine(error), self.ctx.os));
                }
                Err(e) => {
                    // An event a newer engine sends is skipped; one of ours we can't read is not.
                    let kind = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| v["event"].as_str().map(str::to_owned));
                    if matches!(kind.as_deref(), Some("progress" | "result" | "error")) {
                        return Err(Error::internal(format!(
                            "The Propel runtime's build {} isn't understood: {e}",
                            kind.unwrap_or_default()
                        ))
                        .with_hint(engine::UPDATE));
                    }
                }
            }
        }
        Err(
            Error::unreachable("The Propel runtime ended the build without a result")
                .with_hint(engine::DOCTOR),
        )
    }

    pub fn snapshots(&self) -> Result<Vec<Snapshot>> {
        Ok(self.snapshots_dated()?.0)
    }

    /// The snapshots, and the runtime's clock when it listed them (its answer's `Date`, which
    /// HTTP/1.1 servers send; `None` without one): the clock their `created_at` was read on.
    pub fn snapshots_dated(&self) -> Result<(Vec<Snapshot>, Option<String>)> {
        let r = self.send(&Request::new("GET", "/v1/snapshots"))?;
        let date = r.header("Date").map(str::to_owned);
        Ok((self.decode(r, "GET", "/v1/snapshots")?, date))
    }

    /// `DELETE /v1/snapshots/{id}` once (`force`: also while instances restore from it).
    pub fn delete_snapshot(&self, id: &str, force: bool) -> Result<Removed> {
        let q = if force { "?force=true" } else { "" };
        self.json("DELETE", &format!("/v1/snapshots/{}{q}", seg(id)), None::<&()>)
    }

    /// Removes snapshot `id`, waiting up to [`StoreWait::request`] for a busy store.
    pub fn remove_snapshot(&self, id: &str, force: bool) -> Result<Removal> {
        self.remove_snapshot_within(id, force, self.ctx.store_wait.request)
    }

    /// Removes snapshot `id`, waiting up to `wait` for a busy store (retention's
    /// [`StoreWait::retention`]). Gone already, in use or the store still busy is a [`Removal`];
    /// anything else an error.
    pub fn remove_snapshot_within(&self, id: &str, force: bool, wait: Duration) -> Result<Removal> {
        match self.store_waiting(wait, || self.delete_snapshot(id, force)) {
            Ok(_) => Ok(Removal::Removed),
            Err(e) if e.code == code::NOT_FOUND => Ok(Removal::Gone),
            Err(e) if e.store_busy() => Ok(Removal::StoreBusy(e)),
            Err(e) if e.code == code::IN_USE => Ok(Removal::InUse(e)),
            Err(e) => Err(e),
        }
    }

    /// Sweeps store files nothing references; every snapshot that is usable stays. `dry_run`:
    /// only what it would remove (the prune report). `grace`: keep what changed that recently
    /// (only for a runtime with [`PRUNE_GRACE`]; an older one has none). Waits up to `wait` for
    /// a busy store.
    pub fn sweep(&self, dry_run: bool, grace: Option<Duration>, wait: Duration) -> Result<serde_json::Value> {
        let body = api::PruneRequest {
            keep_expired: true,
            keep_stale: true,
            expired: false,
            stale: false,
            dry_run,
            grace_s: grace.map(|g| g.as_secs()),
        };
        self.store_waiting(wait, || self.json("POST", "/v1/snapshots/prune", Some(&body)))
    }

    /// Restores an instance, waiting for a busy store; `asked`: when the request was last sent,
    /// since each one waits for room afresh.
    pub fn spawn(
        &self,
        body: &api::CreateInstanceRequest,
        asked: &mut std::time::Instant,
    ) -> Result<Instance> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let req = Request::new("POST", "/v1/instances")
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            .idle(Duration::from_millis(body.wait_capacity_ms) + SPAWN_IDLE);
        self.store_waiting(self.ctx.store_wait.request, || {
            *asked = std::time::Instant::now();
            let r = self.send(&req)?;
            let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
            serde_json::from_slice(&body)
                .map_err(|e| Error::internal(format!("The Propel runtime's instance isn't understood: {e}")))
        })
    }

    /// The instances; `all`: exited ones (`failed`, `crashed`) too.
    pub fn instances(&self, all: bool) -> Result<Vec<Instance>> {
        let q = if all { "?all=true" } else { "" };
        self.json("GET", &format!("/v1/instances{q}"), None::<&()>)
    }

    pub fn instance(&self, id: &str) -> Result<Instance> {
        self.json("GET", &format!("/v1/instances/{}", seg(id)), None::<&()>)
    }

    /// Kills instance `id`; one already gone is fine.
    pub fn kill(&self, id: &str) -> Result<()> {
        let _: serde_json::Value = self.json(
            "DELETE",
            &format!("/v1/instances/{}?ignore_missing=true", seg(id)),
            None::<&()>,
        )?;
        Ok(())
    }

    /// Restores instance `id` afresh, waiting for a busy store.
    pub fn reset(&self, id: &str) -> Result<Instance> {
        #[derive(Serialize)]
        struct Reset {}
        self.store_waiting(self.ctx.store_wait.request, || {
            self.json(
                "POST",
                &format!("/v1/instances/{}/reset", seg(id)),
                Some(&Reset {}),
            )
        })
    }

    pub fn exec(&self, id: &str, body: &ExecRequest) -> Result<ExecResponse> {
        self.exec_as(id, body, body.timeout_ms)
    }

    /// Runs a program in the guest to its end.
    pub fn shell(&self, id: &str, body: &ShellExecRequest) -> Result<ShellExecResponse> {
        self.exec_as(id, body, body.timeout_ms)
    }

    /// Either shape of `POST …/exec`, which may stay silent for its `timeout_ms` and a while.
    fn exec_as<T: DeserializeOwned>(&self, id: &str, body: &impl Serialize, timeout_ms: u64) -> Result<T> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let wait = Duration::from_millis(timeout_ms);
        let req = Request::new("POST", format!("/v1/instances/{}/exec", seg(id)))
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            .idle(wait + Duration::from_secs(30));
        let r = self.send(&req)?;
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        serde_json::from_slice(&body).map_err(|e| {
            Error::internal(format!(
                "The Propel runtime's answer to a command isn't understood: {e}"
            ))
        })
    }

    /// The log from byte `from` (default: this instance's restore), followed or to its end; each
    /// event goes to `each`, which returns `false` to stop.
    pub fn logs(
        &self,
        id: &str,
        from: Option<u64>,
        follow: bool,
        each: &mut dyn FnMut(LogEvent) -> Result<bool>,
    ) -> Result<()> {
        let mut q = Vec::new();
        if let Some(f) = from {
            q.push(format!("from={f}"));
        }
        if follow {
            q.push("follow=true".to_owned());
        }
        let q = if q.is_empty() {
            String::new()
        } else {
            format!("?{}", q.join("&"))
        };
        let req =
            Request::new("GET", format!("/v1/instances/{}/logs{q}", seg(id))).idle(Duration::from_secs(60));
        let mut r = self.send(&req)?;
        while let Some(line) = r.line().map_err(|f| self.failure(f))? {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<LogEvent>(&line)
                && !each(ev)?
            {
                return Ok(());
            }
        }
        Ok(())
    }

    /// The log from `from` as text, a line break after each line (an event's `text` has none),
    /// and the offset after its last line (`from` when there was none).
    pub fn log_text(&self, id: &str, from: Option<u64>) -> Result<(String, Option<u64>)> {
        let mut text = String::new();
        let mut next = from;
        self.logs(id, from, false, &mut |ev| {
            text.push_str(ev.text.trim_end_matches(['\n', '\r']));
            text.push('\n');
            next = Some(ev.next);
            Ok(true)
        })?;
        Ok((text, next))
    }
}

/// A path segment: ids and names are `[a-z0-9._-]`, so anything else is escaped.
fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Reply, TestEnv};

    #[test]
    fn segments_are_escaped() {
        assert_eq!(seg("box-a.b_c"), "box-a.b_c");
        assert_eq!(seg("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn reconnects_after_a_refused_connection_and_a_401() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        // First connect names a dead port; the second the fake engine.
        t.engine_cli(
            0,
            &crate::testkit::connect_json("http://127.0.0.1:1", None, true),
            "",
        );
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine_cli_default();
        assert!(c.snapshots().unwrap().is_empty());
        assert_eq!(t.runner.calls().len(), 2);
        // Once only.
        t.engine.script(
            "GET /v1/snapshots",
            Reply::status(401, "unauthorized", "bad token"),
        );
        let e = c.snapshots().unwrap_err();
        assert_eq!(e.code, "unauthorized");
        assert_eq!(e.hint.as_deref(), Some(engine::DOCTOR));
        assert_eq!(e.exit_code(), 13);
    }

    #[test]
    fn a_401_asks_connect_again() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.script_once(
            "GET /v1/snapshots",
            Reply::status(401, "unauthorized", "bad token"),
        );
        assert!(c.snapshots().unwrap().is_empty());
        assert_eq!(t.runner.calls().len(), 2);
    }

    #[test]
    fn a_direct_runtime_is_not_relocated() {
        let t = TestEnv::new();
        let mut ctx = t.ctx();
        ctx.env.set("PROPEL_HOST", "http://127.0.0.1:1");
        ctx.env.set("PROPEL_API_TOKEN", "tok");
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let e = c.snapshots().unwrap_err();
        assert_eq!(e.code, "daemon_unreachable");
        assert!(e.message.contains("doesn't answer"));
        assert!(t.runner.calls().is_empty());
    }

    #[test]
    fn refuses_answers_without_the_api_header() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine
            .script("GET /v1/snapshots", Reply::raw(200, "[]").without_api());
        assert!(
            c.snapshots()
                .unwrap_err()
                .message
                .contains("isn't the Propel runtime")
        );
        t.engine
            .script("GET /v1/snapshots", Reply::raw(200, "[]").api("2"));
        assert_eq!(c.snapshots().unwrap_err().code, "version_mismatch");
        t.engine.script("GET /v1/snapshots", Reply::raw(502, "oops"));
        assert!(c.snapshots().unwrap_err().message.contains("HTTP 502"));
        t.engine.script("GET /v1/snapshots", Reply::raw(404, ""));
        assert_eq!(c.snapshots().unwrap_err().code, "not_found");
        t.engine.script("GET /v1/snapshots", Reply::raw(200, "{"));
        assert!(c.snapshots().unwrap_err().message.contains("isn't understood"));
    }

    #[test]
    fn features_come_from_connect_or_health() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        c.require(LOCAL_INPUTS).unwrap();
        t.engine.set_features(&[]);
        let mut d = t.ctx();
        d.env.set("PROPEL_HOST", &t.engine.url());
        d.env.set("PROPEL_API_TOKEN", crate::testkit::TOKEN);
        let c = Client::open(&d, &mut |_| {}).unwrap();
        let e = c.require(META).unwrap_err();
        assert_eq!(e.code, "version_mismatch");
        assert!(e.message.contains("--meta"));
        assert_eq!(e.hint.as_deref(), Some(engine::UPDATE));
    }

    #[test]
    fn builds_stream_and_fail() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let req = api::CreateSnapshotRequest {
            recipe: "[server]\ntype = \"paper@1.21.4\"\neula = true\n".into(),
            name: Some("box-x".into()),
            store: "disk",
            force: false,
            max_age_s: Some(86400),
            lock: None,
            origin: None,
            inputs: None,
            wait_capacity_ms: None,
            fail_on_log: Vec::new(),
        };
        let mut events = Vec::new();
        let s = c
            .build(&req, &mut |p, m| events.push(format!("{p}: {m}")))
            .unwrap();
        assert_eq!(s.name.as_deref(), Some("box-x"));
        assert!(events.contains(&"boot: booting the snapshot VM".to_owned()));
        assert_eq!(events.len(), 6, "keepalives aren't passed on: {events:?}");
        t.engine.script(
            "POST /v1/snapshots",
            Reply::stream(&[
                r#"{"event":"progress","phase":"settle","msg":"settling 3 s"}"#,
                r#"{"event":"progress","phase":"settle"}"#,
                r#"{"event":"progress","phase":"settle","msg":" "}"#,
                r#"{"event":"result","snapshot":{"id":"snp_1"}}"#,
            ]),
        );
        let mut events = Vec::new();
        c.build(&req, &mut |p, m| events.push(format!("{p}: {m}")))
            .unwrap();
        assert_eq!(events, ["settle: settling 3 s"]);
        t.engine.script(
            "POST /v1/snapshots",
            Reply::stream(&[
                r#"{"event":"progress","phase":"resolve"}"#,
                "junk",
                r#"{"event":"later","x":1}"#,
                "",
            ]),
        );
        assert!(
            c.build(&req, &mut |_, _| {})
                .unwrap_err()
                .message
                .contains("without a result")
        );
        t.engine.script(
            "POST /v1/snapshots",
            Reply::stream(&[r#"{"event":"result","snapshot":7}"#]),
        );
        let e = c.build(&req, &mut |_, _| {}).unwrap_err();
        assert!(
            e.message.contains("build result isn't understood"),
            "{}",
            e.message
        );
        t.engine.script(
            "POST /v1/snapshots",
            Reply::stream(&[r#"{"event":"error","error":{"code":"capacity_exhausted","message":"no room","retryable":true}}"#]),
        );
        let e = c.build(&req, &mut |_, _| {}).unwrap_err();
        assert_eq!(e.code, "capacity_exhausted");
        assert!(e.hint.is_some());
        t.engine.script(
            "POST /v1/snapshots",
            Reply::json(200, &serde_json::json!({"id": "snp_1", "cached": true})),
        );
        assert!(c.build(&req, &mut |_, _| {}).unwrap().cached);
        t.engine.script("POST /v1/snapshots", Reply::raw(200, "{"));
        assert!(c.build(&req, &mut |_, _| {}).is_err());
    }

    #[test]
    fn blobs_logs_and_the_rest() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.jar");
        std::fs::write(&f, b"jar").unwrap();
        let sha = crate::inputs::sha256_file(&f).unwrap().0;
        assert!(!c.has_blob(&sha).unwrap());
        c.put_blob(&sha, &f, 3).unwrap();
        assert!(c.has_blob(&sha).unwrap());
        t.engine.script("HEAD /v1/blobs", Reply::raw(400, ""));
        assert!(c.has_blob(&sha).is_err());

        t.engine.add_instance("i-1", "box-x", "snp_1");
        t.engine.append_log("i-1", "line one\nline two\n");
        assert_eq!(
            c.log_text("i-1", Some(0)).unwrap(),
            ("line one\nline two\n".to_owned(), Some(18))
        );
        assert_eq!(c.log_text("i-1", Some(18)).unwrap(), (String::new(), Some(18)));
        let mut n = 0;
        c.logs("i-1", None, false, &mut |_| {
            n += 1;
            Ok(false)
        })
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(c.instance("i-1").unwrap().state, "ready");
        assert_eq!(c.instances(true).unwrap().len(), 1);
        assert_eq!(c.reset("i-1").unwrap().state, "ready");
        c.kill("i-1").unwrap();
        c.kill("i-1").unwrap();
        assert_eq!(c.instance("i-1").unwrap_err().code, "not_found");
        assert!(c.sweep(true, None, Duration::ZERO).unwrap().is_object());
        assert_eq!(c.delete_snapshot("nope", true).unwrap_err().code, "not_found");
    }

    #[test]
    fn retry_after_lands_in_the_details() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.script_once(
            "GET /v1/snapshots",
            Reply::status(503, "capacity_exhausted", "full").header("Retry-After", "7"),
        );
        let e = c.snapshots().unwrap_err();
        assert_eq!(e.details["retry_after_s"], 7);
        t.engine.script_once(
            "GET /v1/snapshots",
            Reply::error(
                503,
                "capacity_exhausted",
                "full",
                serde_json::json!({"retry_after_s": 2}),
            )
            .header("Retry-After", "9"),
        );
        assert_eq!(
            c.snapshots().unwrap_err().details["retry_after_s"],
            2,
            "the body's own"
        );
        t.engine.script_once(
            "GET /v1/snapshots",
            Reply::status(409, "in_use", "busy").header("Retry-After", "9"),
        );
        assert!(
            c.snapshots().unwrap_err().details.get("retry_after_s").is_none(),
            "503s only"
        );
        assert!(c.has("blobs").unwrap() && !c.has(SNAPSHOT_WAIT).unwrap());
    }

    #[test]
    fn a_busy_store_is_waited_for() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.add_snapshot("snp_1", "box-a");
        t.engine
            .script_once("DELETE /v1/snapshots/snp_1", Reply::store_busy());
        t.engine
            .script_once("DELETE /v1/snapshots/snp_1", Reply::store_busy());
        assert_eq!(c.remove_snapshot("snp_1", false).unwrap(), Removal::Removed);
        assert!(t.engine.snapshots().is_empty());
        assert_eq!(t.engine.seen_of("DELETE /v1/snapshots/snp_1").len(), 3);
        assert_eq!(c.remove_snapshot("snp_1", false).unwrap(), Removal::Gone);

        // Busy longer than the wait: the refusal, in propel terms.
        t.engine.add_snapshot("snp_3", "box-c");
        t.engine.script("DELETE /v1/snapshots/snp_3", Reply::store_busy());
        let Removal::StoreBusy(e) = c
            .remove_snapshot_within("snp_3", false, Duration::from_millis(30))
            .unwrap()
        else {
            panic!("store busy")
        };
        assert!(
            e.store_busy() && e.message.contains("snapshot store is busy"),
            "{e:?}"
        );
        assert!(!e.message.contains("propel-engine") && !e.message.contains("/var/lib/propel"));
        assert!(e.hint.is_some());
        // A stop ends the wait; once calm, not even a second one does (at most CalmWait::silent).
        ctx.signal
            .store(2 | crate::signals::AGAIN, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(c.remove_snapshot("snp_3", false).unwrap_err().code, "cancelled");
        t.engine
            .script_once("DELETE /v1/snapshots/snp_3", Reply::store_busy());
        t.engine.script(
            "DELETE /v1/snapshots/snp_3",
            Reply::json(200, &serde_json::json!({"removed": ["snp_3"], "freed_bytes": 1})),
        );
        c.calm();
        assert_eq!(c.remove_snapshot("snp_3", false).unwrap(), Removal::Removed);
        ctx.signal.store(0, std::sync::atomic::Ordering::SeqCst);

        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.add_instance("i-1", "b", "snp_2");
        let Removal::InUse(e) = c.remove_snapshot("snp_2", false).unwrap() else {
            panic!("in use")
        };
        assert_eq!(e.kind(), Some("snapshot"));
        t.engine.script(
            "DELETE /v1/snapshots/snp_2",
            Reply::status(500, "internal", "disk on fire"),
        );
        assert_eq!(c.remove_snapshot("snp_2", false).unwrap_err().code, "internal");
    }

    #[test]
    fn builds_uploads_and_spawns_wait_for_a_busy_store() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.jar");
        // Larger than the socket buffers: refused unread, not a broken pipe.
        std::fs::write(&f, vec![1u8; 16 << 20]).unwrap();
        let sha = crate::inputs::sha256_file(&f).unwrap().0;
        t.engine.script_once("POST /v1/blobs", Reply::store_busy());
        c.put_blob(&sha, &f, 16 << 20).unwrap();
        assert!(c.has_blob(&sha).unwrap());
        t.engine.script_once("POST /v1/snapshots", Reply::store_busy());
        let req = api::CreateSnapshotRequest {
            recipe: "[server]\ntype = \"paper@1.21.4\"\n".into(),
            name: Some("box-x".into()),
            store: "disk",
            force: false,
            max_age_s: None,
            lock: None,
            origin: None,
            inputs: None,
            wait_capacity_ms: None,
            fail_on_log: Vec::new(),
        };
        let s = c.build(&req, &mut |_, _| {}).unwrap();
        t.engine.script_once("POST /v1/instances", Reply::store_busy());
        let req = api::CreateInstanceRequest {
            snapshot: s.id.clone(),
            name: "b".into(),
            wait_capacity_ms: 0,
            metadata: None,
            inject_entropy: None,
            clock_from: None,
            owner: None,
        };
        let first = std::time::Instant::now();
        let mut asked = first;
        let i = c.spawn(&req, &mut asked).unwrap();
        assert!(asked - first >= c.ctx.poll, "asked again after a poll");
        assert_eq!(i.snapshot, s.id);
        t.engine
            .script_once(&format!("POST /v1/instances/{}/reset", i.id), Reply::store_busy());
        let again = c.reset(&i.id).unwrap();
        assert_eq!(again.snapshot, s.id);
        for route in [
            "POST /v1/blobs",
            "POST /v1/snapshots$",
            "POST /v1/instances$",
            "POST /v1/instances/",
        ] {
            assert_eq!(t.engine.seen_of(route).len(), 2, "{route}");
        }
    }

    #[test]
    fn a_bodiless_409_to_a_blob_check_is_a_busy_store() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let sha = "ab".repeat(32);
        // The engine's `HEAD` refusal while a prune holds the store past its wait: no body.
        t.engine.script_once("HEAD /v1/blobs", Reply::store_busy());
        assert!(!c.has_blob(&sha).unwrap(), "sent again, then absent");
        assert_eq!(t.engine.seen_of("HEAD /v1/blobs").len(), 2);
        t.engine.script("HEAD /v1/blobs", Reply::raw(409, ""));
        let e = c.has_blob(&sha).unwrap_err();
        assert!(
            e.store_busy() && e.message.contains("snapshot store is busy"),
            "{e:?}"
        );
        // Another bodiless refusal is still the runtime's HTTP status.
        t.engine.script("HEAD /v1/blobs", Reply::raw(400, ""));
        let e = c.has_blob(&sha).unwrap_err();
        assert_eq!(e.code, code::INTERNAL);
        assert!(e.message.contains("HTTP 400"), "{e:?}");
        // Only a `HEAD`'s: another route's bodiless 409 is something else answering.
        t.engine.script_once("GET /v1/snapshots", Reply::raw(409, ""));
        let e = c.snapshots().unwrap_err();
        assert!(!e.store_busy() && e.message.contains("HTTP 409"), "{e:?}");
    }

    #[test]
    fn a_sweep_sends_a_grace_only_when_given_and_waits_for_the_store() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine
            .script_once("POST /v1/snapshots/prune", Reply::store_busy());
        let r = c
            .sweep(false, Some(Duration::from_secs(600)), ctx.store_wait.request)
            .unwrap();
        assert_eq!(r["dry_run"], false);
        let sent = t.engine.seen_of("POST /v1/snapshots/prune");
        assert_eq!(sent.len(), 2, "sent again once the store was free");
        assert_eq!(sent[1].body, crate::testkit::prune_body(false, Some(600)));
        c.sweep(true, None, Duration::ZERO).unwrap();
        assert!(
            t.engine.seen_of("POST /v1/snapshots/prune")[2]
                .body
                .get("grace_s")
                .is_none(),
            "no grace: the field isn't sent"
        );
        // An older runtime refuses the field.
        t.set_features(&["blobs"]);
        let e = c.sweep(true, Some(Duration::ZERO), Duration::ZERO).unwrap_err();
        assert!(e.message.contains("unknown field `grace_s`"), "{e:?}");
    }

    #[test]
    fn a_build_sent_again_waits_for_room_only_what_is_left() {
        let t = TestEnv::new();
        t.set_features(&["blobs", SNAPSHOT_WAIT]);
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.script_once("POST /v1/snapshots", Reply::store_busy());
        t.engine.script_once("POST /v1/snapshots", Reply::store_busy());
        let req = api::CreateSnapshotRequest {
            recipe: "[server]\ntype = \"paper@1.21.4\"\n".into(),
            name: Some("box-x".into()),
            store: "disk",
            force: false,
            max_age_s: None,
            lock: None,
            origin: None,
            inputs: None,
            wait_capacity_ms: Some(60_000),
            fail_on_log: Vec::new(),
        };
        c.build(&req, &mut |_, _| {}).unwrap();
        let waits: Vec<u64> = t
            .engine
            .seen_of("POST /v1/snapshots")
            .iter()
            .map(|s| s.body["wait_capacity_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(waits.len(), 3);
        assert_eq!(waits[0], 60_000);
        assert!(
            waits[1] < 60_000 && waits[2] < waits[1],
            "the time already spent is off each retry: {waits:?}"
        );
    }

    #[test]
    fn a_stop_cancels_a_request() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        ctx.signal.store(15, std::sync::atomic::Ordering::SeqCst);
        let e = c.snapshots().unwrap_err();
        assert_eq!(e.exit_code(), 143);
        c.calm();
        assert!(c.snapshots().unwrap().is_empty());
        c.brisk();
        assert_eq!(c.snapshots().unwrap_err().code, "cancelled", "brisk heeds a stop");
    }

    #[test]
    fn idle_and_broken_answers() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        assert!(
            c.failure(Failure::Idle(Duration::from_secs(3)))
                .message
                .contains("3s")
        );
        assert!(
            c.failure(Failure::Io(std::io::Error::other("x")))
                .message
                .contains("broke off")
        );
    }
}
