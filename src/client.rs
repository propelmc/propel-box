//! The engine's HTTP `/v1` API, as Propel Box uses it (`docs/api-v1.md`): only existing routes.
//!
//! - **Reconnects once:** a refused or reset connection (nothing sent) or a `401` asks the engine
//!   CLI where the runtime answers again ([`crate::engine::locate`]) and retries; a runtime named
//!   by `PROPEL_HOST` + `PROPEL_API_TOKEN` is retried as it is.
//! - **Every answer carries `Propel-Api: 1`:** one without it is something else on that port
//!   (`daemon_unreachable`); another version is `version_mismatch`.
//! - **Errors are the engine's** (`{"error": {...}}`), put in `propel` terms with a hint for their
//!   code ([`crate::engine::from_engine`], [`crate::engine::remedy`]).
//! - **Features gate what isn't everywhere** ([`Client::require`]): `blobs` for local inputs,
//!   `instances.metadata` for `--meta`. They come from `connect --json`, else `GET /v1/health`.
//! - A stop signal closes the connection, which cancels a build or spawn on the engine's side.

use crate::api::{self, BuildEvent, ExecRequest, ExecResponse, Instance, LogEvent, Removed, Snapshot};
use crate::ctx::Ctx;
use crate::engine::{self, Located};
use crate::error::{Error, Result, code};
use crate::http::{self, Body, Failure, Request, Response, Waiter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

/// The biggest JSON answer read whole.
const JSON_LIMIT: u64 = 64 << 20;

/// The longest a cleanup request's answer may stay silent.
const CALM_IDLE: Duration = Duration::from_secs(30);

/// How long a snapshot's removal waits for a busy store.
const STORE_WAIT: Duration = Duration::from_secs(60);

pub struct Client<'c> {
    ctx: &'c Ctx,
    located: RefCell<Located>,
    features: RefCell<Option<Vec<String>>>,
    relocated: RefCell<bool>,
    calm: std::cell::Cell<bool>,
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
        let features = located.connect.as_ref().map(|c| c.features.clone());
        Client {
            ctx,
            located: RefCell::new(located),
            features: RefCell::new(features),
            relocated: RefCell::new(false),
            calm: std::cell::Cell::new(false),
        }
    }

    pub fn located(&self) -> Located {
        self.located.borrow().clone()
    }

    fn waiter(&self) -> Waiter {
        Waiter {
            signal: if self.calm.get() { &NEVER } else { self.ctx.signal },
            poll: self.ctx.poll,
        }
    }

    /// From now on a stop signal no longer cuts requests short: for the cleanup after one.
    pub fn calm(&self) {
        self.calm.set(true);
    }

    /// What the runtime can do.
    pub fn features(&self) -> Result<Vec<String>> {
        if let Some(f) = self.features.borrow().as_ref() {
            return Ok(f.clone());
        }
        Ok(self.health(Duration::from_secs(60))?.features)
    }

    /// Fails unless the runtime has `feature`, which `what` needs.
    pub fn require(&self, feature: &str, what: &str) -> Result<()> {
        if self.features()?.iter().any(|f| f == feature) {
            return Ok(());
        }
        Err(Error::new(
            code::VERSION_MISMATCH,
            format!("This Propel runtime can't take {what} (it lacks '{feature}')"),
        )
        .with_hint(engine::UPDATE)
        .with_details(serde_json::json!({ "feature": feature })))
    }

    /// Sends `req`: an answer with `Propel-Api: 1` whose status is below 400, else the error.
    /// Once calm (cleaning up), no answer may stay silent longer than [`CALM_IDLE`]: a stop
    /// signal no longer cuts it short, so a hung runtime mustn't hold the exit for minutes.
    pub fn send(&self, req: &Request<'_>) -> Result<Response> {
        let calm;
        let req = if self.calm.get() && req.idle > CALM_IDLE {
            calm = req.clone().idle(CALM_IDLE);
            &calm
        } else {
            req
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
            return self.check(r);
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
            *self.features.borrow_mut() = Some(c.features.clone());
        }
        *self.located.borrow_mut() = l;
        Ok(true)
    }

    fn failure(&self, f: Failure) -> Error {
        let at = self.located.borrow().endpoint.to_string();
        match f {
            Failure::Stopped(_) => Error::cancelled(self.ctx.stopped().unwrap_or(2)),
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

    fn check(&self, r: Response) -> Result<Response> {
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
            Some(v) => {
                return Err(Error::new(
                    code::VERSION_MISMATCH,
                    format!(
                        "The Propel runtime speaks API {v}, and Propel Box API {}",
                        engine::API
                    ),
                )
                .with_hint(engine::UPDATE));
            }
        }
        if r.status < 400 {
            return Ok(r);
        }
        let status = r.status;
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        let e = match serde_json::from_slice::<api::ErrorBody>(&body) {
            Ok(b) => engine::from_engine(b.error),
            Err(_) => Error::new(
                match status {
                    401 => code::UNAUTHORIZED,
                    404 => code::NOT_FOUND,
                    _ => code::INTERNAL,
                },
                format!("The Propel runtime answered HTTP {status}"),
            ),
        };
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
        let r = self.send(&req)?;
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
        *self.features.borrow_mut() = Some(h.features.clone());
        Ok(h)
    }

    /// Whether the blob `sha256` (bare hex) is stored.
    pub fn has_blob(&self, sha256: &str) -> Result<bool> {
        match self.send(&Request::new("HEAD", format!("/v1/blobs/sha256:{sha256}"))) {
            Ok(_) => Ok(true),
            Err(e) if e.code == code::NOT_FOUND => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Uploads `path` (`len` bytes, hashing to `sha256`).
    pub fn put_blob(&self, sha256: &str, path: &Path, len: u64) -> Result<()> {
        let req = Request::new("POST", "/v1/blobs")
            .header("Propel-Sha256", format!("sha256:{sha256}"))
            .body(Body::File(path, len));
        let r = self.send(&req)?;
        r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        Ok(())
    }

    /// Builds a snapshot (or finds it cached), streaming its phases to `progress`.
    pub fn build(
        &self,
        body: &api::CreateSnapshotRequest,
        progress: &mut dyn FnMut(&str, Option<&str>),
    ) -> Result<Snapshot> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let req = Request::new("POST", "/v1/snapshots")
            .header("Accept", "application/x-ndjson")
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            .idle(Duration::from_secs(60));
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
                Ok(BuildEvent::Progress { phase, msg }) => progress(&phase, msg.as_deref()),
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
        self.json("GET", "/v1/snapshots", None::<&()>)
    }

    /// Removes snapshot `id` (`force`: also while instances restore from it).
    pub fn delete_snapshot(&self, id: &str, force: bool) -> Result<Removed> {
        let q = if force { "?force=true" } else { "" };
        self.json("DELETE", &format!("/v1/snapshots/{}{q}", seg(id)), None::<&()>)
    }

    /// Removes snapshot `id` (one already gone is fine), waiting up to [`STORE_WAIT`] while the
    /// store is busy: a build or spawn holds its lock shared, which a removal needs alone
    /// (`409 in_use`, `details.kind: "store"`), and parallel runs are almost always busy.
    pub fn remove_snapshot(&self, id: &str, force: bool) -> Result<()> {
        let deadline = std::time::Instant::now() + STORE_WAIT;
        loop {
            match self.delete_snapshot(id, force) {
                Ok(_) => return Ok(()),
                Err(e) if e.code == code::NOT_FOUND => return Ok(()),
                Err(e)
                    if e.code == code::IN_USE
                        && e.details.get("kind").and_then(|k| k.as_str()) == Some("store")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(self.ctx.poll.max(Duration::from_millis(20)) * 10);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Sweeps store files nothing references; every snapshot that is usable stays. `dry_run`:
    /// only what it would remove (the prune report).
    pub fn sweep(&self, dry_run: bool) -> Result<serde_json::Value> {
        self.json(
            "POST",
            "/v1/snapshots/prune",
            Some(&api::PruneRequest {
                keep_expired: true,
                keep_stale: true,
                expired: false,
                stale: false,
                dry_run,
            }),
        )
    }

    pub fn spawn(&self, body: &api::CreateInstanceRequest) -> Result<Instance> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let req = Request::new("POST", "/v1/instances")
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            .idle(Duration::from_millis(body.wait_capacity_ms) + Duration::from_secs(300));
        let r = self.send(&req)?;
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        serde_json::from_slice(&body)
            .map_err(|e| Error::internal(format!("The Propel runtime's instance isn't understood: {e}")))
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

    pub fn reset(&self, id: &str) -> Result<Instance> {
        #[derive(Serialize)]
        struct Reset {}
        self.json(
            "POST",
            &format!("/v1/instances/{}/reset", seg(id)),
            Some(&Reset {}),
        )
    }

    pub fn exec(&self, id: &str, body: &ExecRequest) -> Result<ExecResponse> {
        let bytes = serde_json::to_vec(body).map_err(|e| Error::internal(format!("encode request: {e}")))?;
        let wait = Duration::from_millis(body.timeout_ms);
        let req = Request::new("POST", format!("/v1/instances/{}/exec", seg(id)))
            .header("Content-Type", "application/json")
            .body(Body::Bytes(&bytes))
            .idle(wait + Duration::from_secs(30));
        let r = self.send(&req)?;
        let body = r.bytes(JSON_LIMIT).map_err(|f| self.failure(f))?;
        serde_json::from_slice(&body).map_err(|e| {
            Error::internal(format!(
                "The Propel runtime's console answer isn't understood: {e}"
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

    /// The whole log text from `from`, without following.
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

    pub fn put_metadata(&self, id: &str, meta: &serde_json::Value) -> Result<()> {
        let _: serde_json::Value =
            self.json("PUT", &format!("/v1/instances/{}/metadata", seg(id)), Some(meta))?;
        Ok(())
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
        c.require("blobs", "local files").unwrap();
        t.engine.set_features(&[]);
        let mut d = t.ctx();
        d.env.set("PROPEL_HOST", &t.engine.url());
        d.env.set("PROPEL_API_TOKEN", crate::testkit::TOKEN);
        let c = Client::open(&d, &mut |_| {}).unwrap();
        let e = c.require("instances.metadata", "--meta").unwrap_err();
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
        };
        let mut phases = Vec::new();
        let s = c.build(&req, &mut |p, _| phases.push(p.to_owned())).unwrap();
        assert_eq!(s.name.as_deref(), Some("box-x"));
        assert!(phases.contains(&"boot".to_owned()));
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
        c.put_metadata("i-1", &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(c.reset("i-1").unwrap().state, "ready");
        c.kill("i-1").unwrap();
        c.kill("i-1").unwrap();
        assert_eq!(c.instance("i-1").unwrap_err().code, "not_found");
        assert!(c.sweep(true).unwrap().is_object());
        assert_eq!(c.delete_snapshot("nope", true).unwrap_err().code, "not_found");
    }

    #[test]
    fn a_busy_store_is_waited_for() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        t.engine.add_snapshot("snp_1", "box-a");
        let busy = || {
            Reply::error(
                409,
                "in_use",
                "store in use",
                serde_json::json!({"kind": "store", "id": "x", "dependents": ["build"]}),
            )
        };
        t.engine.script_once("DELETE /v1/snapshots/snp_1", busy());
        t.engine.script_once("DELETE /v1/snapshots/snp_1", busy());
        c.remove_snapshot("snp_1", false).unwrap();
        assert!(t.engine.snapshots().is_empty());
        assert_eq!(t.engine.seen_of("DELETE /v1/snapshots/snp_1").len(), 3);
        c.remove_snapshot("snp_1", false).unwrap();

        t.engine.add_snapshot("snp_2", "box-b");
        t.engine.script_once(
            "DELETE /v1/snapshots/snp_2",
            Reply::error(
                409,
                "in_use",
                "used",
                serde_json::json!({"kind": "snapshot", "id": "snp_2", "dependents": ["ins_1"]}),
            ),
        );
        assert_eq!(c.remove_snapshot("snp_2", false).unwrap_err().code, "in_use");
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
