//! The engine's HTTP `/v1` objects Propel Box sends and reads (`docs/api-v1.md`; the engine's
//! `propel-proto` `api.rs` is the source of truth).
//!
//! **Requests are exact.** The engine rejects unknown fields in every request object
//! (`deny_unknown_fields`), so each request here has only fields the engine has, named as it names
//! them, and leaves out what it doesn't set (an absent field is the engine's default).
//! `testkit.rs`'s fake engine refuses unknown fields the same way.
//!
//! **Responses are lenient.** Only the fields Propel Box reads are typed; each has a default, and
//! anything else is ignored, so a newer engine's additions never break it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// `POST /v1/snapshots` (`CreateSnapshotRequest`). The recipe goes as `propel.toml` text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreateSnapshotRequest {
    pub recipe: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `"disk"` or `"memory"`.
    pub store: &'static str,
    pub force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_age_s: Option<u64>,
    /// The base recipe's `propel.lock` text, which pins its remote inputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// The base recipe's path, for the engine's messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inputs: Option<UploadedInputs>,
    /// How long the build may queue for room (absent or `0`: refused at once with
    /// `capacity_exhausted`). Only a runtime with `snapshots.wait_capacity` knows the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_capacity_ms: Option<u64>,
    /// Regexes: the build fails at the first log line of the server one matches. Only a runtime
    /// with `snapshots.fail_on_log` knows the field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fail_on_log: Vec<String>,
}

/// `POST /v1/plugins/resolve`: plugins from elsewhere, as jars in the store.
#[derive(Debug, Serialize)]
pub struct ResolvePluginsRequest<'a> {
    pub server_type: &'a str,
    pub plugins: &'a [serde_json::Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<&'a str>,
}

/// Its answer, in the request's order.
#[derive(Debug, Deserialize)]
pub struct ResolvedPlugins {
    pub plugins: Vec<ResolvedPlugin>,
}

#[derive(Debug, Deserialize)]
pub struct ResolvedPlugin {
    pub sha256: String,
}

/// A recipe's local inputs, uploaded as blobs (`UploadedInputs`): array indexes (as JSON object
/// keys) to digests (bare hex).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UploadedInputs {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<u32, Vec<UploadedFile>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<u32, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub world: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mods: BTreeMap<u32, Vec<UploadedFile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_jar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forwarding_secret: Option<String>,
}

impl UploadedInputs {
    pub fn is_empty(&self) -> bool {
        *self == UploadedInputs::default()
    }
}

/// One jar of a `path` plugin (`UploadedFile`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UploadedFile {
    pub name: String,
    pub sha256: String,
}

/// `POST /v1/instances` (`CreateInstanceRequest`): the fields Propel Box sets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreateInstanceRequest {
    pub snapshot: String,
    pub name: String,
    pub wait_capacity_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// `false`: the restore keeps the snapshot's random state (`--replay-random`). Absent: the
    /// runtime renews it (on one with `guest.renew_entropy`, the kernel's and the JVM's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_entropy: Option<bool>,
    /// `"snapshot"`: the server's clock goes on from the snapshot's time (`--snapshot-clock`).
    /// Absent: from the host's. Only a runtime with `instances.clock_from` knows the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_from: Option<&'static str>,
    /// Whose it is ([`crate::commands::OWNER`]). Only a runtime with `instances.owner` knows the
    /// field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<&'static str>,
}

/// `POST /v1/instances/{id}/exec` (`ExecRequest`), a console line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecRequest {
    pub line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    pub timeout_ms: u64,
}

/// The other shape of `POST /v1/instances/{id}/exec`: a program run in the guest, in the server
/// directory, with no input. A snapshot built with `debug_exec = false` refuses it
/// (`env_unsupported`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellExecRequest {
    /// Always `true`: what tells the shapes apart.
    pub shell: bool,
    pub argv: Vec<String>,
    /// The program is killed once this is up (`timeout`).
    pub timeout_ms: u64,
}

/// `POST /v1/snapshots/prune` (`PruneRequest`) as Propel Box sends it: keep every expired and
/// stale snapshot (they may be someone else's), so the engine sweeps only what nothing uses
/// (unreferenced blobs and images, leftovers, broken snapshots). `expired`/`stale: false` say the
/// same to a daemon older than `keep_*`. A `dry_run` first shows whether that would touch a
/// snapshot that isn't Propel Box's (`commands::cache`). `grace_s` keeps unreferenced files
/// changed that recently; only a runtime with `snapshots.prune_grace` knows the field (an older
/// one refuses it), so it is sent only to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneRequest {
    pub keep_expired: bool,
    pub keep_stale: bool,
    pub expired: bool,
    pub stale: bool,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_s: Option<u64>,
}

/// `{"server": {type, version, build}}` of a snapshot's `guest`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct GuestServer {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: String,
    /// The runtime says 0 where a server has none: Fabric, and a jar of one's own.
    #[serde(deserialize_with = "some_build")]
    pub build: Option<u64>,
    pub loader: Option<String>,
}

fn some_build<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<u64>::deserialize(d)?.filter(|b| *b > 0))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Guest {
    pub server: GuestServer,
}

/// What a snapshot's servers have (the sizes Propel Box reads of its `fingerprint`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Fingerprint {
    pub memory_mib: u64,
    pub vcpus: u32,
}

/// A Snapshot (the manifest's fields flattened, plus the API's view).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub id: String,
    pub name: Option<String>,
    pub state: Option<String>,
    pub created_at: Option<String>,
    /// When an instance restored from it last came up (a spawn or reset once ready); absent when
    /// none has, and on runtimes older than the field.
    pub last_restored_at: Option<String>,
    pub expires_at: Option<String>,
    pub max_age_s: Option<u64>,
    pub guest: Guest,
    pub fingerprint: Fingerprint,
    pub eligible: bool,
    pub ineligible_reasons: Vec<IneligibleReason>,
    pub cached: bool,
    /// Its directory plus its hot file, which is RAM (hugetlbfs or tmpfs), not disk.
    pub bytes: Option<u64>,
    /// `present`, `missing` (evicted) or `none`.
    pub hot_state: Option<String>,
    pub artifacts: Artifacts,
    /// A `broken` listing's reason.
    pub error: Option<String>,
    /// How its plugins got into it, for `--json` as it is. Absent without any, and from an older runtime.
    pub layering: Option<Value>,
    /// What there is to say of the player that joined before it was made, for `--json` as it is. Mostly
    /// absent, and always from an older runtime.
    pub warmup_join: Option<Value>,
}

impl Snapshot {
    /// What people call it: its name, else its id.
    pub fn handle(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// What it runs, as a recipe names it: `paper@26.3#273`, `fabric@26.3+0.20.1`.
    pub fn server(&self) -> String {
        let g = &self.guest.server;
        let mut s = g.kind.clone();
        if !g.version.is_empty() {
            s.push_str(&format!("@{}", g.version));
        }
        if let Some(b) = g.build {
            s.push_str(&format!("#{b}"));
        }
        if let Some(l) = &g.loader {
            s.push_str(&format!("+{l}"));
        }
        s
    }

    /// Whether a box can restore from it: `ready` (or a listing without a state) and eligible.
    pub fn usable(&self) -> bool {
        self.eligible && self.state.as_deref().is_none_or(|s| s == "ready")
    }

    /// Whether it can never be restored on this host again ("dead"): ineligible, and either a
    /// broken listing (no reasons), a reason that ends it whatever else is wrong
    /// ([`IneligibleReason::fatal`]), or every reason one that never comes back
    /// ([`IneligibleReason::permanent`]). One that may come back
    /// stays: the host's fingerprint unknown for now (`host_unknown`), built for the other backend
    /// or another object store, a durable volume that moved on, for a newer Propel
    /// (`unsupported`), or for a reason this build doesn't know.
    pub fn dead(&self) -> bool {
        let r = &self.ineligible_reasons;
        !self.eligible
            && (r.is_empty()
                || r.iter().any(IneligibleReason::fatal)
                || r.iter().all(IneligibleReason::permanent))
    }

    /// The disk its removal frees, as `propel` counts it too. `bytes` also has the copy of its memory
    /// that waits in RAM (on a Mac that is a file on the disk). Images aren't counted: snapshots of one
    /// recipe share them, and only the runtime's sweep frees them.
    pub fn disk_bytes(&self) -> u64 {
        let mem = &self.artifacts.mem;
        let in_ram = self.hot_state.as_deref() == Some("present")
            && mem.tiers.hot.as_ref().is_none_or(|h| h.kind != "disk");
        self.bytes
            .unwrap_or(0)
            .saturating_sub(if in_ram { mem.bytes } else { 0 })
    }
}

/// A snapshot's `artifacts` (the sizes Propel Box reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Artifacts {
    pub mem: MemArtifact,
}

/// `artifacts.mem`: the guest's memory (`bytes`) and where it is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MemArtifact {
    pub bytes: u64,
    pub tiers: MemTiers,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MemTiers {
    /// The copy that servers start from.
    pub hot: Option<HotTier>,
}

/// `artifacts.mem.tiers.hot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct HotTier {
    /// `disk` on a Mac, else some kind of RAM.
    pub kind: String,
}

/// Why a snapshot isn't restorable here (`docs/api-v1.md` "IneligibleReason").
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct IneligibleReason {
    pub field: String,
    pub kind: String,
}

impl IneligibleReason {
    /// A reason that ends a snapshot whatever else is wrong with it: expired, or its memory lost.
    pub fn fatal(&self) -> bool {
        matches!(self.kind.as_str(), "expired" | "memory_lost")
    }

    /// A reason that never goes away on this host (the engine's `eligibility.rs`): not `ready`
    /// (`invalid`), expired, its memory or a drive image lost or resized, or built for another
    /// kernel, CPU, VMM build or runtime assets. A `mismatch` that can come back isn't: the
    /// other backend (`fingerprint.vmm.name`, gVisor or Firecracker), an object store this
    /// daemon may be given (`artifacts.mem.tiers.remote.store`), a durable volume's generation
    /// (`fingerprint.disk_generation`: the same mismatch for a volume that moved on for good and
    /// one only leased for now, so it can't be told; box snapshots are never durable). Nor is `host_unknown`,
    /// `unsupported` (a newer Propel restores it) or a kind this build doesn't know.
    pub fn permanent(&self) -> bool {
        match self.kind.as_str() {
            "not_ready" | "expired" | "memory_lost" | "image_missing" | "image_size_mismatch" => true,
            "mismatch" => !matches!(
                self.field.as_str(),
                "fingerprint.vmm.name" | "artifacts.mem.tiers.remote.store" | "fingerprint.disk_generation"
            ),
            _ => false,
        }
    }
}

/// One line of a streamed build (`BuildEvent`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BuildEvent {
    Progress {
        phase: String,
        #[serde(default)]
        msg: Option<String>,
    },
    Result {
        snapshot: Box<Snapshot>,
    },
    Error {
        error: ErrorObject,
    },
}

/// The engine's error object.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ErrorObject {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub details: Value,
}

/// `{"error": {...}}`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorObject,
}

/// The guest port every server listens on for players.
const GAME_PORT: u16 = 25565;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Port {
    pub guest: u16,
    pub proto: String,
    pub role: Option<String>,
    pub host: Option<String>,
    pub direct: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Timings {
    pub api_to_ready: Option<f64>,
    /// Of that, how long it only waited for room (an older runtime doesn't say).
    pub queued: Option<f64>,
    /// Of that, how long it read the snapshot's memory back from disk first: what kept it in RAM
    /// was given up, for another server's memory or by a restart of the runtime.
    pub warm: Option<f64>,
    pub load_to_slp: Option<f64>,
}

/// An Instance.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Instance {
    pub id: String,
    pub name: Option<String>,
    pub snapshot: String,
    pub snapshot_name: Option<String>,
    /// Who started it, as they said ([`CreateInstanceRequest::owner`]).
    pub owner: Option<String>,
    pub state: String,
    pub ports: Vec<Port>,
    pub timings_ms: Timings,
    pub created_at: Option<String>,
    pub log_offset: Option<u64>,
    pub error: Option<ErrorObject>,
    /// Of a reset's answer: the players who couldn't stay.
    pub cut_off: Option<CutOff>,
}

/// Players whose connection a reset ended, as nothing could move them to the new server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CutOff {
    pub players: u32,
    pub why: String,
}

impl Instance {
    /// Whether its server is (or is about to be) up: `ready` or `starting`.
    pub fn is_live(&self) -> bool {
        matches!(self.state.as_str(), "ready" | "starting")
    }

    /// The game port's address for clients: its `host` (`127.0.0.1:<port>`). Never `direct`, the
    /// guest itself, which at most the runtime's own host reaches (on Windows that is WSL).
    pub fn address(&self) -> Option<&str> {
        self.game_port()?.host.as_deref()
    }

    /// The game port: the one with that role, else 25565, else the first.
    fn game_port(&self) -> Option<&Port> {
        self.ports
            .iter()
            .find(|p| p.role.as_deref() == Some("game"))
            .or_else(|| self.ports.iter().find(|p| p.guest == GAME_PORT))
            .or_else(|| self.ports.first())
    }

    /// The other ports the recipe opened (`network.ports`: a web map, a debugger): each guest port
    /// with its address on this machine, by guest port. One without an address isn't reachable
    /// from here, and left out.
    pub fn extra_ports(&self) -> BTreeMap<u16, &str> {
        let game = self.game_port().map(|p| p.guest);
        self.ports
            .iter()
            .filter(|p| Some(p.guest) != game)
            .filter_map(|p| Some((p.guest, p.host.as_deref()?)))
            .collect()
    }

    /// What people call it: its name, else its id.
    pub fn handle(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// `POST /v1/instances/{id}/exec`'s console answer (`ExecResponse`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ExecResponse {
    pub matched: bool,
    pub lines: Vec<String>,
    /// Where the log goes on after `lines`.
    pub offset_to: Option<u64>,
}

/// `POST /v1/instances/{id}/exec`'s answer to a program (`ShellExecResponse`). Each stream is cut
/// after [`SHELL_CAPTURE`] bytes, and read as UTF-8 whatever it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ShellExecResponse {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// What the runtime keeps of each stream of a program run in the guest.
pub const SHELL_CAPTURE: usize = 256 << 10;

/// The longest argument Linux takes (`MAX_ARG_STRLEN`, its NUL included).
pub const SHELL_ARG: usize = 128 << 10;

/// The longest line of the runtime's channel into the guest, which carries `argv` as JSON.
pub const SHELL_LINE: usize = 1 << 20;

/// One line of `GET /v1/instances/{id}/logs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LogEvent {
    pub offset: u64,
    pub next: u64,
    pub text: String,
}

/// `DELETE /v1/snapshots/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Removed {
    pub removed: Vec<String>,
    pub freed_bytes: u64,
}

/// `GET /v1/health` (the fields Propel Box reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Health {
    pub version: String,
    pub api: u32,
    pub backend: Option<String>,
    pub features: Vec<String>,
}

/// `text` without ANSI escape sequences (log lines keep them; `exec` strips them), as the runtime
/// strips them before it matches a line: CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC \`),
/// charset designations (`ESC ( B`) and other two-byte escapes.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// Captured daemon output, verbatim from `docs/api-v1.md` ("Captured" examples of a KVM
    /// integration run): the source of truth for these shapes.
    #[test]
    fn parses_real_instance_response_shape() {
        let i: Instance = serde_json::from_str(&fixture("instance.json")).unwrap();
        assert_eq!(i.id, "ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG");
        assert_eq!(i.state, "ready");
        assert_eq!(i.address(), Some("127.0.0.1:25600"));
        assert_eq!(i.log_offset, Some(15764));
        assert_eq!(i.timings_ms.api_to_ready, Some(154.960803));
        assert_eq!(i.handle(), "ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG");
        let crashed: Instance = serde_json::from_str(&fixture("instance-crashed.json")).unwrap();
        assert_eq!(crashed.state, "crashed");
        assert_eq!(crashed.error.unwrap().code, "guest_crashed");
        assert_eq!(crashed.ports.len(), 2);
    }

    #[test]
    fn parses_real_snapshot_response_shape() {
        let s: Snapshot = serde_json::from_str(&fixture("snapshot.json")).unwrap();
        assert_eq!(s.id, "snp_01M9FRCN4W4823QYAN6T0J7J6E");
        assert_eq!(s.name.as_deref(), Some("lp-demo"));
        assert_eq!(s.guest.server.kind, "paper");
        assert_eq!(s.guest.server.version, "26.3");
        assert_eq!(s.guest.server.build, Some(273));
        assert!(s.eligible);
        assert!(!s.cached);
        assert_eq!(s.max_age_s, Some(604_800));
        assert_eq!(s.bytes, Some(2_147_530_954));
        assert_eq!(
            s.disk_bytes(),
            47_306,
            "its directory, not the hot file, while the disk tier is pending"
        );
        assert!(!s.dead());
        assert_eq!(s.last_restored_at, None, "never restored from");
        let used: Snapshot = serde_json::from_value(serde_json::json!({
            "id": "snp_1", "last_restored_at": "2026-12-18T10:00:00.000000001Z"
        }))
        .unwrap();
        assert_eq!(
            used.last_restored_at.as_deref(),
            Some("2026-12-18T10:00:00.000000001Z")
        );
    }

    #[test]
    fn disk_bytes_leave_out_ram() {
        let bytes = |hot_state: &str, kind: &str| {
            let v = serde_json::json!({"id": "a", "bytes": 2700, "hot_state": hot_state, "artifacts":
                {"mem": {"bytes": 2000, "tiers": {"hot": {"kind": kind}, "disk": {"bytes": 600}}}}});
            serde_json::from_value::<Snapshot>(v).unwrap().disk_bytes()
        };
        assert_eq!(bytes("present", "hugetlbfs"), 700);
        assert_eq!(bytes("present", "disk"), 2700, "a Mac's is on the disk");
        assert_eq!(bytes("missing", "hugetlbfs"), 2700, "not in `bytes`");
        let bare: Snapshot = serde_json::from_value(serde_json::json!({"id": "c"})).unwrap();
        assert_eq!(bare.disk_bytes(), 0);
    }

    #[test]
    fn dead_is_for_good() {
        let snap = |eligible: bool, reasons: serde_json::Value| {
            serde_json::from_value::<Snapshot>(serde_json::json!({"id": "a", "state": "ready",
                "eligible": eligible, "ineligible_reasons": reasons}))
            .unwrap()
        };
        let r = |field: &str, kind: &str| serde_json::json!({"field": field, "kind": kind});
        let dead = |reasons: &[serde_json::Value]| snap(false, serde_json::json!(reasons)).dead();
        assert!(!snap(true, serde_json::json!([])).dead());
        assert!(dead(&[]), "a broken listing");
        for gone in [
            r("state", "not_ready"),
            r("expires_at", "expired"),
            r("artifacts.mem.tiers", "memory_lost"),
            r("artifacts.images[0].path", "image_missing"),
            r("artifacts.images[1].path", "image_size_mismatch"),
            r("fingerprint.host_kernel.release", "mismatch"),
            r("fingerprint.cpu_fingerprint", "mismatch"),
            r("fingerprint.vmm.version", "mismatch"),
        ] {
            assert!(dead(std::slice::from_ref(&gone)), "{gone}");
        }
        for back in [
            r("host", "host_unknown"),
            r("fingerprint.vmm.name", "mismatch"),
            r("artifacts.mem.tiers.remote.store", "mismatch"),
            r("fingerprint.disk_generation", "mismatch"),
            r("fingerprint.disk_mode", "unsupported"),
            r("state", "unsupported"),
            r("somewhere", "a_kind_from_a_newer_engine"),
        ] {
            assert!(!dead(std::slice::from_ref(&back)), "{back}");
            assert!(
                !dead(&[r("fingerprint.arch", "mismatch"), back.clone()]),
                "one reason that may come back keeps it: {back}"
            );
        }
        // Expired or its memory lost: gone whatever else is wrong.
        assert!(dead(&[
            r("expires_at", "expired"),
            r("fingerprint.vmm.name", "mismatch")
        ]));
        assert!(dead(&[
            r("host", "host_unknown"),
            r("artifacts.mem.tiers", "memory_lost")
        ]));
        // A state the engine doesn't know is `unsupported`, not a shortcut to dead.
        let mut newer = snap(false, serde_json::json!([r("state", "unsupported")]));
        newer.state = Some("sealed".into());
        assert!(!newer.dead());
    }

    #[test]
    fn parses_real_error_and_health_shapes() {
        let e: ErrorBody = serde_json::from_str(&fixture("capacity-exhausted.json")).unwrap();
        assert_eq!(e.error.code, "capacity_exhausted");
        assert!(e.error.retryable);
        assert_eq!(e.error.details["retry_after_s"], 1);
        let h: Health = serde_json::from_str(&fixture("health.json")).unwrap();
        assert_eq!((h.api, h.backend.as_deref()), (1, Some("firecracker")));
        assert!(h.features.is_empty(), "the captured daemon predates features");
    }

    #[test]
    fn parses_build_stream_events() {
        let lines = [
            r#"{"event":"progress","phase":"resolve","msg":"resolving the recipe"}"#,
            r#"{"event":"progress","phase":"settle"}"#,
            r#"{"event":"result","snapshot":{"id":"snp_1","name":"box-x","eligible":true,"ineligible_reasons":[],"cached":true}}"#,
            r#"{"event":"error","error":{"code":"boot_failed","message":"no","retryable":false,"details":{"log_tail":["a"]}}}"#,
        ];
        let ev: Vec<BuildEvent> = lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(
            ev[0],
            BuildEvent::Progress {
                phase: "resolve".into(),
                msg: Some("resolving the recipe".into())
            }
        );
        assert!(matches!(&ev[1], BuildEvent::Progress { msg: None, .. }));
        assert!(matches!(&ev[2], BuildEvent::Result { snapshot } if snapshot.cached));
        assert!(matches!(&ev[3], BuildEvent::Error { error } if error.code == "boot_failed"));
    }

    #[test]
    fn requests_serialize_as_the_engine_reads_them() {
        let mut inputs = UploadedInputs::default();
        assert!(inputs.is_empty());
        inputs.plugins.insert(
            2,
            vec![UploadedFile {
                name: "A.jar".into(),
                sha256: "ab".into(),
            }],
        );
        inputs.world = Some("cd".into());
        let r = CreateSnapshotRequest {
            recipe: "[server]\n".into(),
            name: Some("box-x".into()),
            store: "memory",
            force: true,
            max_age_s: Some(86_400),
            lock: None,
            origin: None,
            inputs: Some(inputs),
            wait_capacity_ms: None,
            fail_on_log: Vec::new(),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"recipe": "[server]\n", "name": "box-x", "store": "memory", "force": true,
                "max_age_s": 86400, "inputs": {"plugins": {"2": [{"name": "A.jar", "sha256": "ab"}]}, "world": "cd"}})
        );
        let w = CreateSnapshotRequest {
            wait_capacity_ms: Some(5000),
            inputs: None,
            ..r
        };
        assert_eq!(serde_json::to_value(&w).unwrap()["wait_capacity_ms"], 5000);
        let i = CreateInstanceRequest {
            snapshot: "snp_1".into(),
            name: "b".into(),
            wait_capacity_ms: 60_000,
            metadata: None,
            inject_entropy: None,
            clock_from: None,
            owner: None,
        };
        assert_eq!(
            serde_json::to_value(&i).unwrap(),
            serde_json::json!({"snapshot": "snp_1", "name": "b", "wait_capacity_ms": 60000})
        );
        let replay = CreateInstanceRequest {
            inject_entropy: Some(false),
            ..i
        };
        assert_eq!(serde_json::to_value(&replay).unwrap()["inject_entropy"], false);
        let e = ExecRequest {
            line: "list".into(),
            expect: None,
            timeout_ms: 5,
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"line": "list", "timeout_ms": 5})
        );
        let e = ShellExecRequest {
            shell: true,
            argv: vec!["ls".into(), "/srv".into()],
            timeout_ms: 3000,
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"shell": true, "argv": ["ls", "/srv"], "timeout_ms": 3000})
        );
    }

    #[test]
    fn instance_addresses() {
        let mut i = Instance::default();
        assert_eq!(i.address(), None);
        i.ports.push(Port {
            guest: 8123,
            direct: Some("10.201.0.2:8123".into()),
            ..Port::default()
        });
        assert_eq!(i.address(), None, "direct is never handed out");
        i.ports[0].host = Some("127.0.0.1:25601".into());
        assert_eq!(i.address(), Some("127.0.0.1:25601"));
        i.name = Some("n".into());
        assert_eq!(i.handle(), "n");
    }

    #[test]
    fn extra_ports_are_all_but_the_game_port() {
        let port = |guest, role: Option<&str>, host: Option<&str>| Port {
            guest,
            role: role.map(Into::into),
            host: host.map(Into::into),
            ..Port::default()
        };
        let with = |ports: Vec<Port>| Instance {
            ports,
            ..Instance::default()
        };
        let i = with(vec![
            port(8200, None, Some("127.0.0.1:25602")),
            port(25565, Some("game"), Some("127.0.0.1:25600")),
            port(8110, None, Some("127.0.0.1:25601")),
            port(9000, None, None),
        ]);
        assert_eq!(i.address(), Some("127.0.0.1:25600"));
        let extra: Vec<_> = i.extra_ports().into_iter().collect();
        assert_eq!(extra, [(8110, "127.0.0.1:25601"), (8200, "127.0.0.1:25602")]);
        // Without roles, 25565 is the game's.
        let i = with(vec![
            port(8110, None, Some("127.0.0.1:25601")),
            port(25565, None, Some("127.0.0.1:25600")),
        ]);
        assert_eq!(i.address(), Some("127.0.0.1:25600"));
        assert_eq!(i.extra_ports().len(), 1);
        assert!(with(vec![]).extra_ports().is_empty());
    }

    #[test]
    fn strips_ansi() {
        assert_eq!(strip_ansi("\x1b[33m[INFO]\x1b[0m hi"), "[INFO] hi");
        assert_eq!(strip_ansi("a\x1b7b"), "ab");
        assert_eq!(strip_ansi("end\x1b"), "end");
        assert_eq!(strip_ansi("plain"), "plain");
    }
}
