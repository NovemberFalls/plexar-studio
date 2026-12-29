//! Studio Remote gateway (protocol v1): routers, auth and the stream registry.
//! Port of `web/remote_gateway.py` (+ `web/slash_catalog.py`'s route and the
//! `/remote/v1/.../stream` WebSocket and `/.well-known/plexar` handler that live
//! in `server.py`).
//!
//! Two routers, deliberately different animals:
//!
//! * `admin_router` (`/api/remote`) is the DESKTOP's control surface: ordinary
//!   `/api` routes that keep the browser origin guard.
//! * `phone_router` (`/remote/v1`) is the PHONE's surface. It is exempt from the
//!   origin guard (`origin_guard::is_origin_exempt`) because a phone through a
//!   tunnel presents a non-loopback Host and no Origin; the device bearer token
//!   is the boundary there instead.
//!
//! Everything the gateway needs from the rest of the app beyond the PTY manager
//! (transcript reads, uploads, subagents, the framework) arrives through
//! [`Hooks`]. A hook that is `None` answers exactly what Python answers for an
//! absent backend callable (503 / 404 / an empty list), never a 500.

use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Path as UrlPath, Query, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use indexmap::IndexSet;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

use super::devices::{Device, DeviceStore, RedeemError};
use super::lan::{lan_settings, LanListener};
use super::messages::{self, FILES_MAX_BYTES, MAX_UPLOAD_FILES, MESSAGE_LIMIT_DEFAULT, SERVABLE_IMAGE_EXTENSIONS};
use super::util::{detail, error, iso_from_epoch, lock, machine_name, write_json_atomic};
use crate::injection::{paste_and_submit, wait_for_idle_simple};
use crate::launch::LaunchRequest;
use crate::pty_manager::{CreateError, PtyManager, TerminalSession};
use crate::routes::AppState;
use crate::terminal_history::{coalesce_chunks, REPLAY_FRAME_BYTES};

const LOG: &str = "studio.remote";
pub const PROTOCOL_VERSION: u64 = 1;

/// The only session fields a phone is given. No jsonl_path, no session ids, no spawn_token.
pub const SESSION_FIELDS: [&str; 19] = [
    "id", "name", "harness", "model", "live_model", "working_dir", "alive", "activity_state", "created_at", "updated_at", "preview", "branch", "effort", "usage", "parent_id", "origin", "pending",
    "machine", "ended",
];

/// Screen text a folder-trust prompt leaves behind (Claude Code's first-run question).
const TRUST_MARKERS: [&str; 2] = ["trust this folder", "do you trust the files"];

/// Why a session ended, or Null while it is alive (O2). Exit code from the PTY;
/// `folder_trust_prompt` when the last screen was the trust question.
pub fn ended_reason(s: &TerminalSession) -> Value {
    if s.is_alive() && s.pty.as_ref().is_none_or(|p| p.is_alive()) {
        return Value::Null;
    }
    let exit_code = s.pty.as_ref().and_then(|p| p.exit_code());
    let screen = lock(&s.screen).screen().contents().to_lowercase();
    let reason = if TRUST_MARKERS.iter().any(|m| screen.contains(m)) {
        "folder_trust_prompt"
    } else if exit_code.is_some_and(|c| c != 0) {
        "exit_code"
    } else {
        "exited"
    };
    json!({"reason": reason, "exit_code": exit_code})
}

/// Per-row fields of a folder listing. `entry_count`, `dirty` and `skipped` are
/// the desktop picker's affordances and are deliberately dropped.
pub const BROWSE_ENTRY_FIELDS: [&str; 5] = ["path", "name", "git", "branch", "session_count"];

const IDEMPOTENCY_MAX: usize = 256;

pub const PERMISSION_MODES: [(&str, &str); 4] =
    [("default", "Ask before edits"), ("acceptEdits", "Accept edits"), ("plan", "Plan only"), ("bypassPermissions", "Bypass permissions")];
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// Codex publishes no live model list, so this is static on both sides of the
/// app (here and in `modelCatalog.js`); `test_remote_codex_catalog_sync.py`
/// pins them together.
pub const CODEX_MODELS: [(&str, &str); 6] = [
    ("gpt-6-astra", "GPT-6 Astra"),
    ("gpt-5.6-sol", "GPT-5.6 Sol"),
    ("gpt-5.6-terra", "GPT-5.6 Terra"),
    ("gpt-5.6-luna", "GPT-5.6 Luna"),
    ("gpt-5.5", "GPT-5.5"),
    ("gpt-5.3-codex-spark", "Codex Spark"),
];
pub const CODEX_DEFAULT_MODEL: &str = "gpt-6-astra";

/// Static on both sides (here and `modelCatalog.ts`); the reasons are noted there.
pub const ANTIGRAVITY_MODELS: [(&str, &str); 7] = [
    ("antigravity-default", "Account default"),
    ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
    ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
    ("gemini-4-neon", "Gemini Neon"),
    ("gemini-4-carbon", "Gemini Carbon"),
    ("gemini-helium", "Gemini Helium"),
    ("gemini-4-hydrogen", "Gemini Hydrogen"),
];

pub const LOCATIONS_FILENAME: &str = "remote_locations.json";
pub const MAX_SAVED_LOCATIONS: usize = 200;
pub const RESIZE_COLS: (i64, i64) = (20, 500);
pub const RESIZE_ROWS: (i64, i64) = (5, 200);

pub const ORCH_STAGES: [&str; 7] = ["prompt", "build", "workers", "gate", "validate", "final", "ship"];
const ORCH_RUNS_POLL_SECONDS: u64 = 10;
const ORCH_EVENTS_POLL_SECONDS: u64 = 15;
const ORCH_EVENTS_MAX: usize = 50;
const ORCH_TEXT_MAX: usize = 160;

/// What Studio offers a paired phone once remote access is on.
pub const HANDSHAKE_CAPABILITIES: [&str; 12] = [
    "sessions", "terminal", "chat", "spawn", "upload", "files", "limits", "subagents", "answer", "approvals", "rename", "commands",
];
/// The product name the handshake answers with (matches `routes.rs`).
pub const HANDSHAKE_NAME: &str = "Plexar Studio Rust";

const PROBE_USER_AGENT: &str = "PlexarStudio-remote-probe/1";
const TUNNEL_NAME: &str = "plexar-studio";
const CLOUDFLARED_WIN_PATH: &str = r"C:\Program Files (x86)\cloudflared\cloudflared.exe";
const UPLOAD_BODY_LIMIT: usize = 1024 * 1024 * 1024;

// ---------------------------------------------------------------- hooks

type H0<T> = Option<Arc<dyn Fn() -> T + Send + Sync>>;
pub type MessagesClaudeFn = Arc<dyn Fn(&TerminalSession) -> Vec<Value> + Send + Sync>;
pub type MessagesAntigravityFn = Arc<dyn Fn(&TerminalSession, &[String]) -> Vec<Value> + Send + Sync>;
pub type TranscriptCodexFn = Arc<dyn Fn(&TerminalSession, Option<i64>, usize) -> Value + Send + Sync>;
pub type UsageLimitsFn = Arc<dyn Fn(bool) -> Value + Send + Sync>;
pub type SaveUploadFn = Arc<dyn Fn(&str, &[u8]) -> Result<String, String> + Send + Sync>;
pub type SubagentReportFn = Arc<dyn Fn(&str, &str) -> Option<Value> + Send + Sync>;
pub type LatestPreviewFn = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
/// Per-session enrichment supplied by Studio's usage trackers and native binders.
#[derive(Clone, Debug, Default)]
pub struct SessionEnrichment {
    pub usage: Value,
    pub live_model: Value,
    pub preview: Option<Value>,
    pub updated_at: Option<String>,
}

pub type SessionEnrichFn = Arc<dyn Fn(&TerminalSession) -> SessionEnrichment + Send + Sync>;
pub type AnswerApprovalFn = Arc<dyn Fn(String, bool) -> BoxFuture<'static, Result<Value, (u16, Value)>> + Send + Sync>;
/// The app's one shared spawn path (`server._create_terminal_from_body`):
/// `Err((status, body))` is an already-shaped refusal.
pub type SpawnSessionFn = Arc<dyn Fn(LaunchRequest) -> BoxFuture<'static, Result<Arc<TerminalSession>, (u16, Value)>> + Send + Sync>;

/// Everything beyond the PTY manager the gateway reads from the rest of the app.
/// All hooks are BLOCKING (the gateway runs them in `spawn_blocking`).
#[derive(Clone, Default)]
pub struct Hooks {
    /// `jsonl_watcher.read_all_messages` for a Claude session.
    pub messages_claude: Option<MessagesClaudeFn>,
    /// Native transcript messages for an Antigravity session.
    pub messages_antigravity: Option<MessagesAntigravityFn>,
    /// Combined subscription limits (`{anthropic, antigravity}`) for `/remote/v1/limits`.
    pub usage_limits: Option<UsageLimitsFn>,
    /// `codex_transcript.transcript_page(rollout, before, limit)` as the desktop route returns it.
    pub transcript_codex: Option<TranscriptCodexFn>,
    pub upload_dir: H0<PathBuf>,
    /// `server._save_one_upload`: `Err(msg)` is a per-file refusal.
    pub save_upload: Option<SaveUploadFn>,
    /// The desktop's `GET /api/models` body.
    pub anthropic_models: H0<Value>,
    /// Cached Plexar Harness models (`HarnessApi::list_models`, never probes).
    pub harness_models: H0<Value>,
    /// `usage_tracker.recent_workdirs(limit)`: `[{path, last_used}]`.
    pub recent_workdirs: Option<Arc<dyn Fn(usize) -> Vec<Value> + Send + Sync>>,
    pub subagents: H0<Value>,
    /// `Some(report)` for a known session+agent, else None.
    pub subagent_report: Option<SubagentReportFn>,
    /// Pending agent approvals (`adopt` / `self_refresh`).
    pub list_approvals: H0<Vec<Value>>,
    /// Answer a pending agent approval.
    pub answer_approval: Option<AnswerApprovalFn>,
    /// Per-session live usage/model/preview/updated_at enrichment.
    pub session_enrich: Option<SessionEnrichFn>,
    /// `framework_client.fetch_orch_runs(...)` envelope (`up`, `reason`, `runs`).
    pub orch_runs: H0<Value>,
    pub orch_events: Option<Arc<dyn Fn(Option<i64>) -> Value + Send + Sync>>,
    /// `jsonl_watcher.latest_preview(path)`.
    pub latest_preview: Option<LatestPreviewFn>,
    /// The new-session spend guardrail: `Some(body)` refuses with 409.
    pub new_session_guard: H0<Option<Value>>,
    /// When set, `POST /remote/v1/sessions` spawns through it (spend gate and
    /// post-spawn check included) instead of calling the manager directly.
    pub spawn_session: Option<SpawnSessionFn>,
}

// ---------------------------------------------------------------- registry

/// Open remote sockets, keyed by device, so a revoke can hang them up.
type SocketTable = HashMap<String, Vec<(u64, mpsc::UnboundedSender<u16>)>>;

#[derive(Default)]
pub struct StreamRegistry {
    next: AtomicU64,
    sockets: Mutex<SocketTable>,
}

impl StreamRegistry {
    pub fn register(&self, device_id: &str) -> (u64, mpsc::UnboundedReceiver<u16>) {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.sockets).entry(device_id.to_string()).or_default().push((id, tx));
        (id, rx)
    }

    pub fn unregister(&self, device_id: &str, id: u64) {
        let mut m = lock(&self.sockets);
        if let Some(v) = m.get_mut(device_id) {
            v.retain(|(i, _)| *i != id);
            if v.is_empty() {
                m.remove(device_id);
            }
        }
    }

    pub fn count(&self, device_id: &str) -> usize {
        lock(&self.sockets).get(device_id).map(Vec::len).unwrap_or(0)
    }

    /// Close every socket held by `device_id` with code 4401. A dead socket is
    /// the normal case and never strands the others.
    pub fn close_device(&self, device_id: &str) {
        let held = lock(&self.sockets).remove(device_id).unwrap_or_default();
        for (_, tx) in held {
            let _ = tx.send(4401);
        }
    }
}

// ---------------------------------------------------------------- gateway

/// The pluggable probe of the operator's public hostname (tests inject a fake).
pub type ProbeResult = (Option<u16>, HashMap<String, String>, String);
pub type ProbeFn = Arc<dyn Fn(String) -> BoxFuture<'static, ProbeResult> + Send + Sync>;

pub struct RemoteGateway {
    pub core: Arc<AppState>,
    pub terminals: Arc<PtyManager>,
    pub devices: Arc<DeviceStore>,
    pub registry: StreamRegistry,
    pub lan: Arc<LanListener>,
    hooks: Hooks,
    data_dir: PathBuf,
    home: PathBuf,
    seen: Mutex<IndexSet<(String, String)>>,
    origin_ids: Mutex<HashSet<String>>,
    probe: Mutex<ProbeFn>,
}

impl RemoteGateway {
    pub fn new(core: Arc<AppState>, terminals: Arc<PtyManager>, data_dir: &Path, hooks: Hooks) -> Arc<Self> {
        Arc::new(RemoteGateway {
            core,
            terminals,
            devices: Arc::new(DeviceStore::new(data_dir.join("remote_devices.json"))),
            registry: StreamRegistry::default(),
            lan: Arc::new(LanListener::new()),
            hooks,
            data_dir: data_dir.to_path_buf(),
            home: dirs::home_dir().unwrap_or_default(),
            seen: Mutex::new(IndexSet::new()),
            origin_ids: Mutex::new(HashSet::new()),
            probe: Mutex::new(Arc::new(|host| Box::pin(default_probe(host)))),
        })
    }

    /// Replace the probe of the operator's public hostname (tests).
    pub fn set_probe(&self, probe: ProbeFn) {
        *lock(&self.probe) = probe;
    }

    /// Builder for the home directory the slash catalogue reads (tests).
    pub fn with_home(mut self: Arc<Self>, home: PathBuf) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("with_home must be called before the gateway is shared").home = home;
        self
    }

    pub fn with_devices(mut self: Arc<Self>, devices: Arc<DeviceStore>) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("with_devices must be called before the gateway is shared").devices = devices;
        self
    }

    /// Terminal ids spawned through Studio Remote (the phone): the desktop's
    /// `/api/terminals` poll tags those `origin: "remote"` from this set.
    pub fn is_remote_origin(&self, id: &str) -> bool {
        lock(&self.origin_ids).contains(id)
    }

    pub fn remote_origin_ids(&self) -> Vec<String> {
        lock(&self.origin_ids).iter().cloned().collect()
    }

    // -- settings ---------------------------------------------------------------

    async fn settings(self: &Arc<Self>) -> Value {
        let core = self.core.clone();
        tokio::task::spawn_blocking(move || core.settings.read()).await.unwrap_or(Value::Null)
    }

    fn remote_block(settings: &Value) -> Option<&Map<String, Value>> {
        settings.get("remote").and_then(Value::as_object)
    }

    pub fn remote_enabled_in(settings: &Value) -> bool {
        Self::remote_block(settings).and_then(|r| r.get("enabled")).is_some_and(truthy)
    }

    /// True when settings say remote access is on. False on any read failure.
    pub async fn remote_enabled(self: &Arc<Self>) -> bool {
        Self::remote_enabled_in(&self.settings().await)
    }

    fn hostname_in(settings: &Value) -> String {
        Self::remote_block(settings).and_then(|r| r.get("hostname")).and_then(Value::as_str).map(|h| h.trim_end_matches('/').to_string()).unwrap_or_default()
    }

    fn access_required_in(settings: &Value) -> bool {
        Self::remote_block(settings).and_then(|r| r.get("access_required")).is_some_and(truthy)
    }

    fn app_port(&self) -> u16 {
        self.terminals.port
    }

    // -- auth -------------------------------------------------------------------

    /// The authenticated device, or the refusal. Order is load-bearing: when
    /// remote is disabled EVERY route answers 404 BEFORE any credential is
    /// examined, so a probe cannot learn whether a token is valid on a desktop
    /// that has remote turned off.
    pub async fn require_device(self: &Arc<Self>, headers: &HeaderMap) -> Result<Device, Response> {
        let token = bearer_token(headers);
        let (core, devices) = (self.core.clone(), self.devices.clone());
        let res = tokio::task::spawn_blocking(move || {
            if !Self::remote_enabled_in(&core.settings.read()) {
                return Err(404);
            }
            let Some(t) = token else { return Err(401) };
            devices.authenticate(&t).ok_or(401)
        })
        .await;
        match res {
            Ok(Ok(d)) => Ok(d),
            Ok(Err(404)) => Err(detail(404, "remote disabled")),
            _ => Err(detail(401, "unauthorized")),
        }
    }

    /// The same rules as `require_device`, as a value (a WebSocket handshake has
    /// no place for an HTTP error). None for either refusal.
    pub async fn authenticate_websocket(self: &Arc<Self>, headers: &HeaderMap) -> Option<Device> {
        self.require_device(headers).await.ok()
    }

    // -- blocking readers -----------------------------------------------------------

    /// The desktop's list records, with phone-made sessions tagged `origin: "remote"`.
    fn list_sessions_blocking(&self) -> Vec<Value> {
        let mut v = self.terminals.list_terminals();
        let ids = lock(&self.origin_ids);
        for t in v.iter_mut() {
            if t.get("id").and_then(Value::as_str).is_some_and(|id| ids.contains(id)) {
                t["origin"] = json!("remote");
            }
        }
        v
    }

    fn session_updated_at(entry: &Value, live: Option<&str>) -> Value {
        if let Some(path) = live.or_else(|| entry.get("jsonl_path").and_then(Value::as_str)).filter(|p| !p.is_empty()) {
            if let Ok(m) = std::fs::metadata(path).and_then(|m| m.modified()) {
                if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                    return json!(iso_from_epoch(d.as_secs_f64()));
                }
            }
        }
        entry.get("created_at").cloned().unwrap_or(Value::Null)
    }

    /// The effort a phone should show: the LIVE value, falling back to launch.
    fn session_effort(&self, entry: &Value) -> Value {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(s) = (!id.is_empty()).then(|| self.terminals.get_terminal(id)).flatten() {
            if let Some(e) = lock(&s.tracker).effort.clone().filter(|e| !e.is_empty()) {
                return json!(e);
            }
            let launch = lock(&s.meta).effort.clone();
            return if launch.is_empty() { Value::Null } else { json!(launch) };
        }
        entry.get("effort").and_then(Value::as_str).filter(|e| !e.is_empty()).map(|e| json!(e)).unwrap_or(Value::Null)
    }

    /// The 19-field phone view of a desktop record. BLOCKING.
    pub fn session_view(&self, entry: &Value) -> Value {
        let session = entry
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| self.terminals.get_terminal(id));
        // The pane's LIVE conversation (follows /resume, restart, fork); else the stored path.
        let live = session
            .as_ref()
            .and_then(|t| self.terminals.get_jsonl_path(t))
            .map(|p| p.to_string_lossy().into_owned());
        let enrich = session
            .as_ref()
            .and_then(|t| self.hooks.session_enrich.as_ref().map(|f| f(t)))
            .unwrap_or_default();
        let preview = enrich
            .preview
            .or_else(|| {
                live.as_deref()
                    .or_else(|| entry.get("jsonl_path").and_then(Value::as_str))
                    .filter(|p| !p.is_empty())
                    .and_then(|p| self.hooks.latest_preview.as_ref().and_then(|f| f(p)))
            })
            .unwrap_or(Value::Null);
        let updated_at = enrich
            .updated_at
            .map(Value::String)
            .unwrap_or_else(|| Self::session_updated_at(entry, live.as_deref()));
        let live_model = if !enrich.live_model.is_null() {
            enrich.live_model
        } else if let Some(m) = session.as_ref().and_then(|t| lock(&t.tracker).live_model.clone()).filter(|s| !s.is_empty()) {
            json!(m)
        } else {
            entry.get("live_model").cloned().unwrap_or(Value::Null)
        };
        let branch = entry
            .get("working_dir")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .and_then(|w| crate::terminal_routes::git_branch_from_head(Path::new(w)).1)
            .map(Value::from)
            .unwrap_or(Value::Null);
        let origin = if entry.get("origin").and_then(Value::as_str) == Some("remote") { "remote" } else { "desktop" };
        let mut out = Map::new();
        for key in SESSION_FIELDS {
            let v = match key {
                "live_model" => live_model.clone(),
                "updated_at" => updated_at.clone(),
                "preview" => preview.clone(),
                "branch" => branch.clone(),
                "effort" => self.session_effort(entry),
                "usage" => enrich.usage.clone(),
                "origin" => json!(origin),
                "pending" => session.as_ref().and_then(|t| t.pending()).unwrap_or(Value::Null),
                "machine" => json!(super::peers::local_machine_name()),
                "ended" => session.as_ref().map(|t| ended_reason(t)).unwrap_or(Value::Null),
                k => entry.get(k).cloned().unwrap_or(Value::Null),
            };
            out.insert(key.to_string(), v);
        }
        Value::Object(out)
    }

    fn remember_request(&self, device_id: &str, request_id: &str) -> bool {
        let key = (device_id.to_string(), request_id.to_string());
        let mut seen = lock(&self.seen);
        if seen.contains(&key) {
            seen.shift_remove(&key);
            seen.insert(key);
            return false;
        }
        seen.insert(key);
        while seen.len() > IDEMPOTENCY_MAX {
            seen.shift_remove_index(0);
        }
        true
    }

    fn locations_file(&self) -> PathBuf {
        self.data_dir.join(LOCATIONS_FILENAME)
    }

    /// The saved folders, or [] for any missing/unreadable/corrupt file.
    fn read_locations(&self) -> Vec<Value> {
        let Ok(raw) = std::fs::read_to_string(self.locations_file()) else { return Vec::new() };
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v.get("locations").and_then(Value::as_array).map(|a| a.iter().filter(|x| x.is_object()).cloned().collect()).unwrap_or_default(),
            Err(e) => {
                tracing::warn!(target: LOG, "Saved locations contain invalid JSON -- treating as empty: {e}");
                Vec::new()
            }
        }
    }

    fn serve_roots(&self, session: Option<&TerminalSession>) -> Vec<String> {
        let mut roots = Vec::new();
        if let Some(f) = &self.hooks.upload_dir {
            roots.push(messages::real(&f().to_string_lossy()));
        }
        match session {
            Some(s) => roots.push(messages::real(&s.working_dir)),
            None => {
                for s in self.terminals.all() {
                    roots.push(messages::real(&s.working_dir));
                }
            }
        }
        roots.into_iter().filter(|r| !r.is_empty()).collect()
    }

    /// True when `raw` appears verbatim (or after path normalization) as an image path
    /// in any live session's transcript: what lets /files serve a screenshot the CLI wrote
    /// to a temp dir (the path was named in the conversation the owner reads).
    fn transcript_references(&self, raw: &str) -> bool {
        let raw_real = messages::real(raw);
        let matches = |p: &str| p == raw || (!raw_real.is_empty() && messages::real(p) == raw_real);
        let block_refs = |msg: &Value| -> bool {
            let in_blocks = msg.get("blocks").and_then(Value::as_array).is_some_and(|bs| {
                bs.iter().any(|b| {
                    b.get("type").and_then(Value::as_str) == Some("image")
                        && b.get("path").and_then(Value::as_str).is_some_and(matches)
                })
            });
            if in_blocks {
                return true;
            }
            let texts: Vec<String> = msg
                .get("blocks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_string))
                .collect();
            messages::referenced_image_paths(&texts).iter().any(|p| matches(p))
        };
        for s in self.terminals.all() {
            match s.harness.as_str() {
                "claude-code" => {
                    if let Some(read) = &self.hooks.messages_claude {
                        for e in read(&s) {
                            if messages::referenced_image_paths(&messages::entry_strings(&e)).iter().any(|p| matches(p)) {
                                return true;
                            }
                        }
                    }
                }
                "antigravity" => {
                    if let Some(read) = &self.hooks.messages_antigravity {
                        for m in read(&s, &[]) {
                            if block_refs(&m) {
                                return true;
                            }
                        }
                    }
                }
                "codex" => {
                    if let Some(read) = &self.hooks.transcript_codex {
                        let data = read(&s, None, 200);
                        let texts: Vec<String> = data
                            .get("messages")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|r| r.get("text").and_then(Value::as_str).map(str::to_string))
                            .collect();
                        if messages::referenced_image_paths(&texts).iter().any(|p| matches(p)) {
                            return true;
                        }
                        for t in &texts {
                            if messages::extract_image_tags(t).1.iter().any(|p| matches(p)) {
                                return true;
                            }
                        }
                    }
                }
                _ => {
                    for m in messages::pty_messages(&s, &[]) {
                        if block_refs(&m) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `Authorization: Bearer <token>`; None for anything else.
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let t = token.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// This machine's primary IPv4, or 127.0.0.1. The UDP connect trick sends
/// NOTHING on the wire: it only makes the kernel pick the source address it
/// would route 8.8.8.8 through.
pub fn lan_ipv4() -> String {
    let sock = match std::net::UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return "127.0.0.1".into(),
    };
    if sock.connect("8.8.8.8:80").is_err() {
        return "127.0.0.1".into();
    }
    sock.local_addr().map(|a| a.ip().to_string()).ok().filter(|a| !a.is_empty() && a != "0.0.0.0").unwrap_or_else(|| "127.0.0.1".into())
}

/// The pairing QR payload, verbatim what the phone scans: `json.dumps` of
/// `{"v": 1, "url": ..., "code": ...[, "access": true]}` (Python separators).
pub fn qr_payload(url: &str, code: &str, access: bool) -> String {
    let s = |x: &str| serde_json::to_string(x).unwrap_or_default();
    format!("{{\"v\": 1, \"url\": {}, \"code\": {}{}}}", s(url), s(code), if access { ", \"access\": true" } else { "" })
}

// ---------------------------------------------------------------- routers

type Gw = State<Arc<RemoteGateway>>;

macro_rules! authed {
    ($gw:expr, $headers:expr) => {
        match $gw.require_device(&$headers).await {
            Ok(d) => d,
            Err(r) => return r,
        }
    };
}

/// One INFO line per gateway request (`studio.remote`): method, matched route
/// template (raw path without its query when unmatched), status, latency.
/// Never headers, bodies or query strings.
async fn request_log_mw(req: axum::extract::Request, next: middleware::Next) -> Response {
    let method = req.method().clone();
    let target = match req.extensions().get::<axum::extract::MatchedPath>() {
        Some(m) => m.as_str().to_string(),
        None => req.uri().path().to_string(),
    };
    let started = std::time::Instant::now();
    let resp = next.run(req).await;
    tracing::info!(target: LOG, "remote {method} {target} -> {} in {}ms", resp.status().as_u16(), started.elapsed().as_millis());
    resp
}

/// The phone's surface plus the stream WebSocket (origin-exempt, bearer-token).
pub fn router(gw: Arc<RemoteGateway>) -> Router {
    phone_router(gw.clone()).merge(admin_router(gw))
}

pub fn phone_router(gw: Arc<RemoteGateway>) -> Router {
    let http = Router::new()
        .route("/remote/v1/pair", post(pair))
        .route("/remote/v1/hello", get(hello))
        .route("/remote/v1/sessions", get(list_sessions).post(create_session))
        .route("/remote/v1/sessions/{terminal_id}", delete(close_session).patch(rename_session))
        .route("/remote/v1/sessions/{terminal_id}/command", post(send_command))
        .route("/remote/v1/sessions/{terminal_id}/input", post(send_input))
        .route("/remote/v1/sessions/{terminal_id}/read", get(read_session))
        .route("/remote/v1/sessions/{terminal_id}/interrupt", post(interrupt))
        .route("/remote/v1/sessions/{terminal_id}/answer", post(answer))
        .route("/remote/v1/approvals", get(list_approvals))
        .route("/remote/v1/approvals/{approval_id}", post(answer_approval))
        .route("/remote/v1/subagents", get(list_subagents))
        .route("/remote/v1/sessions/{terminal_id}/subagents/{agent_id}", get(subagent_report))
        .route("/remote/v1/sessions/{terminal_id}/resize", post(resize))
        .route("/remote/v1/workdirs", get(list_workdirs))
        .route("/remote/v1/browse", get(browse))
        .route("/remote/v1/orch/runs", get(orch_runs))
        .route("/remote/v1/orch/events", get(orch_events))
        .route("/remote/v1/catalog", get(catalog))
        .route("/remote/v1/limits", get(get_limits))
        .route("/remote/v1/sessions/{terminal_id}/messages", get(list_messages))
        .route("/remote/v1/sessions/{terminal_id}/upload", post(upload_to_session).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)))
        .route("/remote/v1/files", get(get_file))
        .route("/remote/v1/sessions/{terminal_id}/commands", get(list_commands))
        // Exempt paths pass straight through the guard layer; it is here so a
        // future non-exempt route added to this router is guarded by default.
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(gw.clone());
    // WebSocket: the device token authenticates it (no browser Origin rule).
    let ws = Router::new().route("/remote/v1/sessions/{terminal_id}/stream", get(ws_stream)).with_state(gw);
    http.merge(ws).route_layer(middleware::from_fn(request_log_mw))
}

pub fn admin_router(gw: Arc<RemoteGateway>) -> Router {
    Router::new()
        .route("/api/remote/pairings", post(create_pairing))
        .route("/api/remote/status", get(remote_status))
        .route("/api/remote/devices/{device_id}", delete(revoke_device))
        .route("/api/remote/locations", put(put_locations))
        .route("/api/remote/cloudflared-config", get(cloudflared_config))
        .route("/api/remote/cloudflared", get(cloudflared_status))
        .route("/api/remote/probe", post(probe_public_url))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .route_layer(middleware::from_fn(request_log_mw))
        .with_state(gw)
}

/// `GET /.well-known/plexar`: the estate-wide handshake, origin-EXEMPT,
/// unauthenticated, always 200 while the process is up. The routes in
/// `routes.rs` own the M1 stub of this path; replace that route with this
/// router (axum cannot merge two handlers for one path).
pub fn handshake_router(gw: Arc<RemoteGateway>) -> Router {
    Router::new().route("/.well-known/plexar", get(plexar_handshake)).route_layer(middleware::from_fn(request_log_mw)).with_state(gw)
}

/// The handshake body. Never raises: any failure is `authenticated: false`.
pub async fn handshake_body(gw: &Arc<RemoteGateway>, headers: &HeaderMap) -> Value {
    let enabled = gw.remote_enabled().await;
    let authenticated = if enabled {
        match bearer_token(headers) {
            Some(t) => {
                let devices = gw.devices.clone();
                tokio::task::spawn_blocking(move || devices.authenticate(&t).is_some()).await.unwrap_or(false)
            }
            None => false,
        }
    } else {
        false
    };
    json!({
        "plexar": 1,
        "product": "studio",
        "name": HANDSHAKE_NAME,
        "version": crate::routes::APP_VERSION,
        "authenticated": authenticated,
        "auth": "device-token",
        "capabilities": if enabled { json!(HANDSHAKE_CAPABILITIES) } else { json!([]) },
        "detail": {"remote_enabled": enabled},
    })
}

async fn plexar_handshake(State(gw): Gw, headers: HeaderMap) -> Response {
    Json(handshake_body(&gw, &headers).await).into_response()
}

// ---------------------------------------------------------------- helpers

fn read_json(body: &Bytes) -> Map<String, Value> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Response> {
    tokio::task::spawn_blocking(f).await.map_err(|e| error(500, &e.to_string()))
}

fn unprocessable(loc: &[&str], msg: &str) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": [{"loc": loc, "msg": msg, "type": "value_error"}]}))).into_response()
}

// ---------------------------------------------------------------- phone routes

async fn pair(State(gw): Gw, ConnectInfoOpt(client): ConnectInfoOpt, body: Bytes) -> Response {
    if !gw.remote_enabled().await {
        return error(404, "remote disabled");
    }
    let b = read_json(&body);
    let s = |k: &str| match b.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(x)) => x.clone(),
        Some(other) => other.to_string(),
    };
    let (code, name) = (s("code"), s("device_name"));
    let devices = gw.devices.clone();
    let res = tokio::task::spawn_blocking(move || devices.redeem_pairing(&code, &name)).await;
    match res {
        Ok(Ok((device_id, token))) => Json(json!({
            "device_id": device_id,
            "token": token,
            "protocol": PROTOCOL_VERSION,
            "app_version": crate::routes::APP_VERSION,
            "machine_name": machine_name(),
        }))
        .into_response(),
        Ok(Err(RedeemError::Pairing(e))) => {
            tracing::warn!(target: LOG, "Remote pairing attempt failed: {} (client {})", e.reason, client.as_deref().unwrap_or("unknown"));
            // Always the same body: unknown, expired, used and too-many-attempts are indistinguishable.
            error(400, &e.to_string())
        }
        Ok(Err(RedeemError::Io(e))) => {
            tracing::error!(target: LOG, "Pairing could not be stored: {e}");
            error(500, "could not store the pairing")
        }
        Err(e) => error(500, &e.to_string()),
    }
}

/// The caller's address when the server was started with connect info.
pub struct ConnectInfoOpt(pub Option<String>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ConnectInfoOpt {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut axum::http::request::Parts, _s: &S) -> Result<Self, Self::Rejection> {
        Ok(ConnectInfoOpt(parts.extensions.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip().to_string())))
    }
}

async fn hello(State(gw): Gw, headers: HeaderMap) -> Response {
    let device = authed!(gw, headers);
    let g = gw.clone();
    let count = match blocking(move || g.list_sessions_blocking().len()).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    Json(json!({
        "protocol": PROTOCOL_VERSION,
        "app_version": crate::routes::APP_VERSION,
        "device": {"id": device.id, "name": device.name},
        "session_count": count,
        "machine_name": machine_name(),
    }))
    .into_response()
}

async fn list_sessions(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let g = gw.clone();
    // Snapshot and per-session enrichment run off the loop (R-191).
    match blocking(move || g.list_sessions_blocking().iter().map(|e| g.session_view(e)).collect::<Vec<_>>()).await {
        Ok(views) => Json(json!({"sessions": views})).into_response(),
        Err(r) => r,
    }
}

async fn create_session(State(gw): Gw, headers: HeaderMap, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let b = read_json(&body);
    let mut req = LaunchRequest::default();
    let text = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_string);
    if let Some(v) = text("name") {
        req.name = v;
    }
    if let Some(v) = text("workdir") {
        req.workdir = v;
    }
    if let Some(v) = text("harness") {
        req.harness = v;
    }
    match text("model").filter(|m| !m.trim().is_empty()) {
        Some(v) => req.model = v,
        None => {
            req.model = match req.harness.as_str() {
                "codex" => CODEX_DEFAULT_MODEL.to_string(),
                "antigravity" => "antigravity-default".to_string(),
                "plexar-harness" | "shell" => String::new(),
                _ => "sonnet".to_string(),
            };
        }
    }
    if let Some(v) = text("resume_session_id") {
        req.resume_session_id = v;
    }
    if let Some(v) = b.get("continue").and_then(Value::as_bool) {
        req.continue_last = v;
    }
    match b.get("permission_mode") {
        None | Some(Value::Null) => {}
        Some(Value::String(m)) if PERMISSION_MODES.iter().any(|(id, _)| id == m) => req.permission_mode = m.clone(),
        Some(_) => return error(400, "unknown permission_mode"),
    }
    match b.get("effort") {
        None | Some(Value::Null) => {}
        Some(Value::String(e)) if EFFORTS.contains(&e.as_str()) || (req.harness == "plexar-harness" && e == "off") => req.effort = e.clone(),
        Some(_) => return error(400, "unknown effort"),
    }
    match b.get("bypass") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(v)) => req.bypass_permissions = *v,
        Some(_) => return error(400, "bypass must be a boolean"),
    }
    match b.get("fork_of") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) => {
            if gw.terminals.get_terminal(id).is_none() {
                return error(404, "unknown session to fork");
            }
            req.fork_of = id.clone();
            let (t, mut r) = (gw.terminals.clone(), req.clone());
            match tokio::task::spawn_blocking(move || crate::terminal_routes::resolve_fork(&t, &mut r).map(|_| r)).await {
                Ok(Ok(r)) => req = r,
                Ok(Err(m)) => return error(409, &m),
                Err(e) => return error(500, &e.to_string()),
            }
            req.fork_of.clear(); // resolved here; the spawn path must not resolve it again
        }
        Some(_) => return error(400, "fork_of must be a session id"),
    }
    if let Some(spawn) = gw.hooks.spawn_session.clone() {
        let session = match spawn(req).await {
            Ok(s) => s,
            Err((status, body)) => {
                return (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
            }
        };
        return finish_remote_create(&gw, session).await;
    }
    if let Some(guard) = &gw.hooks.new_session_guard {
        let g = guard.clone();
        if let Ok(Some(body)) = tokio::task::spawn_blocking(move || g()).await {
            return (StatusCode::CONFLICT, Json(body)).into_response();
        }
    }
    let t = gw.terminals.clone();
    let session = match tokio::task::spawn_blocking(move || t.create_terminal(&req, 120, 30, None)).await {
        Ok(Ok(s)) => s,
        // ValueError from pty_manager: the phone gets the plain message.
        Ok(Err(CreateError::Refused(m))) => return error(400, &m),
        Ok(Err(e)) => {
            tracing::error!(target: LOG, "spawn failed: {}", e.body());
            return error(500, &e.body());
        }
        Err(e) => return error(500, &format!("Failed to spawn terminal: {e}")),
    };
    // Post-spawn health check: give the CLI time to initialise.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    if !session.process_alive() {
        let cli = match session.harness.as_str() {
            "codex" => "codex",
            "antigravity" => "agy",
            "plexar-harness" => "plexar-harness",
            _ => "claude",
        };
        let (t2, id) = (gw.terminals.clone(), session.id.clone());
        let _ = tokio::task::spawn_blocking(move || t2.kill_terminal(&id)).await;
        return error(500, &format!("{cli} process exited immediately after spawn. Ensure '{cli}' CLI is installed and authenticated."));
    }
    gw.terminals.cleanup_fast_settings(&session);
    finish_remote_create(&gw, session).await
}

/// Tag the new id as phone-made and answer 201 with its view.
async fn finish_remote_create(gw: &Arc<RemoteGateway>, session: Arc<TerminalSession>) -> Response {
    lock(&gw.origin_ids).insert(session.id.clone());
    let (name, model) = {
        let m = lock(&session.meta);
        (m.name.clone(), m.model.clone())
    };
    let record = json!({"id": session.id, "name": name, "model": model, "provider": session.provider, "created_at": session.created_at, "origin": "remote"});
    let g = gw.clone();
    match blocking(move || g.session_view(&record)).await {
        Ok(view) => (StatusCode::CREATED, Json(json!({"session": view}))).into_response(),
        Err(r) => r,
    }
}

async fn close_session(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>) -> Response {
    let _d = authed!(gw, headers);
    if gw.terminals.get_terminal(&terminal_id).is_none() {
        return error(404, "unknown session");
    }
    let t = gw.terminals.clone();
    match blocking(move || t.kill_terminal(&terminal_id)).await {
        Ok(closed) => Json(json!({"closed": closed})).into_response(),
        Err(r) => r,
    }
}

async fn rename_session(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let b = read_json(&body);
    let name = match b.get("name").and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return error(400, "name is required"),
    };
    if name.chars().count() > 100 {
        return error(400, "name must be 100 characters or fewer");
    }
    let sync = b.get("sync_cli").or_else(|| b.get("sync_claude")).map(truthy).unwrap_or(true);
    let Some(session) = gw.terminals.rename_terminal(&terminal_id, &name) else {
        return error(404, "unknown session");
    };
    let mut synced = false;
    if sync
        && session.is_alive()
        && matches!(session.harness.as_str(), "claude-code" | "antigravity")
        && wait_for_idle_simple(&gw.terminals, &terminal_id, Duration::from_secs(3)).await
    {
        synced = paste_and_submit(&gw.terminals, &terminal_id, &format!("/rename {name}")).await;
    }
    let g = gw.clone();
    let tid = terminal_id.clone();
    match blocking(move || {
        let mut rec = g.terminals.session_to_dict(&session);
        if g.is_remote_origin(&tid) {
            rec["origin"] = json!("remote");
        }
        g.session_view(&rec)
    })
    .await
    {
        Ok(view) => Json(json!({"ok": true, "synced": synced, "session": view})).into_response(),
        Err(r) => r,
    }
}

const REMOTE_COMMAND_PREFIXES: [&str; 6] = ["/compact", "/clear", "/rename", "/model", "/fast", "/effort"];

async fn send_command(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let b = read_json(&body);
    let command = match b.get("command").and_then(Value::as_str) {
        Some(s) if s.starts_with('/') => s.to_string(),
        _ => return error(400, "command must start with '/'"),
    };
    if command.contains('\n') || command.contains('\r') {
        return error(400, "command must be a single line");
    }
    if command.chars().count() > 500 {
        return error(400, "command must be 500 characters or fewer");
    }
    if !REMOTE_COMMAND_PREFIXES.iter().any(|p| command.starts_with(p)) {
        return error(400, &format!("command must start with one of: {}", REMOTE_COMMAND_PREFIXES.join(", ")));
    }
    match gw.terminals.get_terminal(&terminal_id) {
        Some(s) if s.is_alive() => {}
        _ => return error(404, "unknown session"),
    }
    if !wait_for_idle_simple(&gw.terminals, &terminal_id, Duration::from_secs(5)).await {
        return error(409, "session is busy");
    }
    if !paste_and_submit(&gw.terminals, &terminal_id, &command).await {
        return error(500, "failed to send command");
    }
    Json(json!({"ok": true})).into_response()
}

async fn list_approvals(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let Some(f) = gw.hooks.list_approvals.clone() else {
        return Json(json!({"approvals": []})).into_response();
    };
    match blocking(move || f()).await {
        Ok(approvals) => Json(json!({"approvals": approvals})).into_response(),
        Err(r) => r,
    }
}

async fn answer_approval(State(gw): Gw, headers: HeaderMap, UrlPath(approval_id): UrlPath<String>, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let Some(approve) = read_json(&body).get("approve").and_then(Value::as_bool) else {
        return error(400, "approve must be true or false");
    };
    let Some(f) = gw.hooks.answer_approval.clone() else {
        return error(404, "no such pending request");
    };
    match f(approval_id, approve).await {
        Ok(payload) => Json(payload).into_response(),
        Err((status, payload)) => (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(payload)).into_response(),
    }
}

/// Submit text to a session: bracketed paste for agent TUIs (or any screen with DECSET `?2004h`),
/// plain `text\r` for shells/custom CLIs without bracketed paste so no raw `^[[200~` escapes leak.
async fn submit_input(terminals: &PtyManager, terminal_id: &str, text: &str) -> bool {
    let Some(session) = terminals.get_terminal(terminal_id) else { return false };
    if !matches!(session.harness.as_str(), "claude-code" | "codex" | "antigravity") {
        session.record_submitted_turn(text);
    }
    let use_bp = matches!(session.harness.as_str(), "claude-code" | "codex" | "antigravity" | "plexar-harness")
        || lock(&session.screen).screen().bracketed_paste();
    if use_bp {
        paste_and_submit(terminals, terminal_id, text).await
    } else {
        let line = format!("{}\r", text.trim_end_matches(['\r', '\n']));
        terminals.write_pty_async(terminal_id, &line).await
    }
}

async fn send_input(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let device = authed!(gw, headers);
    if gw.terminals.get_terminal(&terminal_id).is_none() {
        return error(404, "unknown session");
    }
    let b = read_json(&body);
    let Some(text) = b.get("text").and_then(Value::as_str) else { return error(400, "text must be a string") };
    if let Some(Value::String(rid)) = b.get("request_id") {
        if !rid.is_empty() && !gw.remember_request(&device.id, rid) {
            return Json(json!({"accepted": true, "duplicate": true})).into_response();
        }
    }
    let submit = match b.get("submit") {
        None | Some(Value::Null) => true,
        Some(v) => truthy(v),
    };
    // O4: what the CLI will do with it, judged before the write changes the screen.
    let receipt = gw.terminals.get_terminal(&terminal_id).map(|s| input_receipt(&s));
    let accepted = if submit { submit_input(&gw.terminals, &terminal_id, text).await } else { gw.terminals.write_pty_async(&terminal_id, text).await };
    let receipt = if accepted { receipt.map(Value::from).unwrap_or(Value::Null) } else { Value::Null };
    Json(json!({"accepted": accepted, "duplicate": false, "receipt": receipt})).into_response()
}

/// `held_for_approval` while a prompt waits on screen, `queued` while the CLI is
/// busy (it takes the text after its turn), else `delivered`.
pub fn input_receipt(s: &TerminalSession) -> &'static str {
    if s.pending().is_some() {
        "held_for_approval"
    } else if matches!(s.activity_state(), "busy" | "starting") {
        "queued"
    } else {
        "delivered"
    }
}

/// O3: the session's recent output as text, as local `plexar-studio read` gives it.
async fn read_session(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let Some(session) = gw.terminals.get_terminal(&terminal_id) else { return error(404, "unknown session") };
    let lines = match q.get("lines").map(|l| l.parse::<i64>()) {
        None => 80,
        Some(Ok(n)) => n.clamp(1, 1000) as usize,
        Some(Err(_)) => return error(400, "lines must be an integer"),
    };
    match blocking(move || {
        let kept: Vec<String> = crate::agents::AgentApi::output_text(&session, None)
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim_end().to_string())
            .collect();
        let ended = ended_reason(&session);
        let state = if ended.is_null() { session.activity_state() } else { "ended" };
        json!({
            "session": session.id,
            "machine": super::peers::local_machine_name(),
            "state": state,
            "ended": ended,
            "screen": kept[kept.len().saturating_sub(lines)..].join("\n"),
        })
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

/// Answer the session's waiting prompt (REMOTE.md "Pending prompts"). 409 when
/// `pending_id` is no longer what the screen shows, so a stale tap answers nothing.
async fn answer(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let device = authed!(gw, headers);
    let Some(session) = gw.terminals.get_terminal(&terminal_id) else { return error(404, "unknown session") };
    let b = read_json(&body);
    let Some(pid) = b.get("pending_id").and_then(Value::as_str) else { return error(400, "pending_id must be a string") };
    let choice = b.get("choice").and_then(Value::as_str);
    let text = b.get("text").and_then(Value::as_str).filter(|t| !t.is_empty());
    if choice.is_none() && text.is_none() {
        return error(400, "give choice or text");
    }
    if let Some(Value::String(rid)) = b.get("request_id") {
        if !rid.is_empty() && !gw.remember_request(&device.id, rid) {
            return Json(json!({"accepted": true, "duplicate": true})).into_response();
        }
    }
    let s2 = session.clone();
    let Ok(current) = tokio::task::spawn_blocking(move || {
        lock(&s2.tracker).tick();
        s2.pending()
    })
    .await
    else {
        return error(500, "pending check failed");
    };
    let Some(p) = current.filter(|p| p["id"] == pid) else { return error(409, "that prompt is no longer waiting") };
    let key = match (choice, text) {
        (Some(c), _) => {
            if !p["options"].as_array().into_iter().flatten().any(|o| o["key"] == c) {
                return error(400, "choice is not one of the options");
            }
            c.to_string()
        }
        (None, Some(_)) => match p["text_key"].as_str() {
            Some(k) => k.to_string(),
            None => return error(400, "this prompt takes no typed reply"),
        },
        (None, None) => unreachable!(),
    };
    let mut accepted = gw.terminals.write_pty_async(&terminal_id, &key).await;
    if let (true, Some(t)) = (accepted, text) {
        // The CLI swaps the menu for a text field after the key; give it a beat.
        tokio::time::sleep(Duration::from_millis(400)).await;
        accepted = paste_and_submit(&gw.terminals, &terminal_id, t).await;
    }
    Json(json!({"accepted": accepted, "duplicate": false})).into_response()
}

async fn interrupt(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>) -> Response {
    let _d = authed!(gw, headers);
    if gw.terminals.get_terminal(&terminal_id).is_none() {
        return error(404, "unknown session");
    }
    let accepted = gw.terminals.write_pty_async(&terminal_id, "\x1b").await;
    Json(json!({"accepted": accepted})).into_response()
}

async fn list_subagents(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let Some(f) = gw.hooks.subagents.clone() else { return Json(json!({"subagents": {}})).into_response() };
    match blocking(move || f()).await {
        Ok(v) => Json(json!({"subagents": v})).into_response(),
        Err(r) => r,
    }
}

async fn subagent_report(State(gw): Gw, headers: HeaderMap, UrlPath((terminal_id, agent_id)): UrlPath<(String, String)>) -> Response {
    let _d = authed!(gw, headers);
    let Some(f) = gw.hooks.subagent_report.clone() else { return error(404, "unknown agent") };
    if agent_id.is_empty() || !agent_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return error(404, "unknown agent");
    }
    if gw.terminals.get_terminal(&terminal_id).is_none() {
        return error(404, "unknown session");
    }
    match blocking(move || f(&terminal_id, &agent_id)).await {
        Ok(Some(report @ Value::Object(_))) => Json(report).into_response(),
        Ok(_) => error(404, "unknown agent"),
        Err(r) => r,
    }
}

async fn resize(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let session = gw.terminals.get_terminal(&terminal_id);
    let Some(session) = session.filter(|s| s.is_alive()) else { return error(404, "unknown session") };
    let b = read_json(&body);
    let msg = format!("cols must be {}..{} and rows {}..{}", RESIZE_COLS.0, RESIZE_COLS.1, RESIZE_ROWS.0, RESIZE_ROWS.1);
    // A bool is not an int here, and neither is a float.
    let int = |k: &str| b.get(k).and_then(Value::as_i64);
    let (Some(cols), Some(rows)) = (int("cols"), int("rows")) else { return error(400, &msg) };
    if !(RESIZE_COLS.0..=RESIZE_COLS.1).contains(&cols) || !(RESIZE_ROWS.0..=RESIZE_ROWS.1).contains(&rows) {
        return error(400, &msg);
    }
    let resized = gw.terminals.resize_terminal(&terminal_id, &json!(cols), &json!(rows));
    if resized {
        // Wake every stream so each sends its own `resize` frame.
        session.bump();
    }
    Json(json!({"resized": resized})).into_response()
}

async fn list_workdirs(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let g = gw.clone();
    let res = blocking(move || {
        let mut workdirs: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut add = |path: Option<&str>, name: Option<&str>, source: &str, last_used: Option<&str>| {
            let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) else { return };
            if !seen.insert(messages::dedupe_key(p)) {
                return;
            }
            workdirs.push(json!({
                "path": p,
                "name": name.filter(|n| !n.is_empty()),
                "source": source,
                "last_used": last_used.filter(|l| !l.is_empty()),
            }));
        };
        for e in g.read_locations() {
            add(e.get("path").and_then(Value::as_str), e.get("name").and_then(Value::as_str), "saved", None);
        }
        // Live sessions, newest first. sort_by is stable under the reversed key.
        let mut sessions = g.terminals.list_terminals();
        sessions.sort_by(|a, b| b.get("created_at").and_then(Value::as_str).unwrap_or("").cmp(a.get("created_at").and_then(Value::as_str).unwrap_or("")));
        for s in &sessions {
            add(s.get("working_dir").and_then(Value::as_str), None, "session", s.get("created_at").and_then(Value::as_str));
        }
        if let Some(f) = &g.hooks.recent_workdirs {
            for row in f(30) {
                add(row.get("path").and_then(Value::as_str), None, "history", row.get("last_used").and_then(Value::as_str));
            }
        }
        let roots: Vec<String> = crate::terminal_routes::browse_blocking("", &[])
            .get("dirs")
            .and_then(Value::as_array)
            .map(|d| d.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        json!({"workdirs": workdirs, "roots": if roots.is_empty() { vec!["/".to_string()] } else { roots }})
    })
    .await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn browse(State(gw): Gw, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let requested = q.get("path").map(|p| p.trim().to_string()).unwrap_or_default();
    if !requested.is_empty() && !messages::is_browsable_path(&requested) {
        return error(400, "path must be absolute");
    }
    let live: Vec<String> = gw.terminals.all().iter().map(|s| s.working_dir.clone()).filter(|w| !w.is_empty()).collect();
    let req2 = requested.clone();
    let data = match blocking(move || crate::terminal_routes::browse_blocking(&req2, &live)).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let parent = data.get("parent").and_then(Value::as_str).filter(|p| !p.is_empty()).map(Value::from).unwrap_or(Value::Null);
    let mut entries = Vec::new();
    for entry in data.get("entries").and_then(Value::as_array).into_iter().flatten() {
        if !entry.is_object() {
            continue;
        }
        let mut row = Map::new();
        for k in BROWSE_ENTRY_FIELDS {
            row.insert(k.to_string(), entry.get(k).cloned().unwrap_or(Value::Null));
        }
        let git = row.get("git").is_some_and(truthy);
        row.insert("git".into(), json!(git));
        let count = row.get("session_count").and_then(Value::as_i64).unwrap_or(0);
        row.insert("session_count".into(), json!(count));
        entries.push(Value::Object(row));
    }
    Json(json!({"path": requested, "parent": parent, "entries": entries})).into_response()
}

fn clip(text: &Value, limit: usize) -> String {
    let raw = match text {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        flat
    } else {
        format!("{}\u{2026}", flat.chars().take(limit - 1).collect::<String>())
    }
}

/// `{id, name}` for a run's pane: the framework's own name wins, then the live
/// session's, else null so the phone can fall back to the short id.
fn orch_session(gw: &RemoteGateway, session_id: &Value, name: &Value) -> Value {
    let sid = match session_id {
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => return Value::Null,
    };
    let mut name = match name {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    if name.is_none() {
        name = gw.terminals.get_terminal(&sid).map(|s| s.name()).filter(|n| !n.is_empty());
    }
    json!({"id": sid, "name": name.map(|n| clip(&json!(n), 100))})
}

async fn orch_runs(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let stages = json!(ORCH_STAGES);
    let unavailable = |reason: String| json!({"available": false, "reason": reason, "runs": [], "stages": stages, "poll_seconds": ORCH_RUNS_POLL_SECONDS});
    let Some(f) = gw.hooks.orch_runs.clone() else { return Json(unavailable("not supported by this Studio".into())).into_response() };
    let data = match blocking(move || f()).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    if !data.get("up").is_some_and(truthy) {
        let reason = data.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or("unreachable").to_string();
        return Json(unavailable(reason)).into_response();
    }
    let mut runs: Vec<Value> = Vec::new();
    for run in data.get("runs").and_then(Value::as_array).into_iter().flatten() {
        let Some(r) = run.as_object() else { continue };
        let Some(run_id) = r.get("run_id").filter(|v| truthy(v)).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())) else { continue };
        let gate = match r.get("gate_exit") {
            None | Some(Value::Null) => Value::Null,
            Some(g) => json!({"status": if g.as_i64() == Some(0) { "passed" } else { "failed" }, "detail": format!("exit {}", g.as_i64().map(|n| n.to_string()).unwrap_or_else(|| g.to_string()))}),
        };
        let workers: Vec<Value> = r
            .get("workers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .map(|w| {
                let sid = w.get("session_id").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null);
                json!({"id": w.get("worker").cloned().unwrap_or(Value::Null), "lane": w.get("lane").cloned().unwrap_or(Value::Null), "status": w.get("status").cloned().unwrap_or(Value::Null), "session_id": sid})
            })
            .collect();
        runs.push(json!({
            "run_id": run_id,
            "state": r.get("state").cloned().unwrap_or(Value::Null),
            "stage": r.get("stage").cloned().unwrap_or(Value::Null),
            "task": clip(r.get("task").unwrap_or(&Value::Null), 300),
            "started_at": r.get("started_at").cloned().unwrap_or(Value::Null),
            "updated_at": r.get("updated_at").cloned().unwrap_or(Value::Null),
            "session": orch_session(&gw, r.get("orchestrator_session_id").unwrap_or(&Value::Null), r.get("orchestrator_session_name").unwrap_or(&Value::Null)),
            "gate": gate,
            "workers": workers,
        }));
    }
    let key = |r: &Value| -> String {
        r.get("updated_at").filter(|v| truthy(v)).or_else(|| r.get("started_at")).and_then(Value::as_str).unwrap_or("").to_string()
    };
    runs.sort_by_key(|r| std::cmp::Reverse(key(r)));
    Json(json!({"available": true, "reason": null, "runs": runs, "stages": stages, "poll_seconds": ORCH_RUNS_POLL_SECONDS})).into_response()
}

fn orch_kind(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "refusal" => ("refused", "Move refused"),
        "gate_fail" => ("gate_failed", "Gate failed"),
        "halted_for_decision" => ("halted", "Waiting on your decision"),
        "run_closed" => ("closed", "Run closed"),
        _ => return None,
    })
}

async fn orch_events(State(gw): Gw, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let since = q.get("since").cloned();
    let mut after: Option<i64> = None;
    if let Some(s) = since.as_deref().filter(|s| !s.is_empty()) {
        if !s.chars().all(|c| c.is_ascii_digit()) || s.len() > 18 {
            return error(400, "since must be a cursor from a previous reply");
        }
        after = s.parse().ok();
    }
    let since_s = since.clone().unwrap_or_default();
    let empty = |available: bool, reason: Value| json!({"available": available, "reason": reason, "events": [], "cursor": since_s, "dropped": 0, "poll_seconds": ORCH_EVENTS_POLL_SECONDS});
    let Some(f) = gw.hooks.orch_events.clone() else { return Json(empty(false, json!("not supported by this Studio"))).into_response() };
    let data = match blocking(move || f(after)).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    if !data.get("up").is_some_and(truthy) {
        return Json(empty(false, json!(data.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or("unreachable")))).into_response();
    }
    let mut events: Vec<Value> = Vec::new();
    for ev in data.get("events").and_then(Value::as_array).into_iter().flatten() {
        let Some(e) = ev.as_object() else { continue };
        let Some((kind, lead)) = e.get("kind").and_then(Value::as_str).and_then(orch_kind) else { continue };
        let session = orch_session(&gw, e.get("session_id").unwrap_or(&Value::Null), e.get("session_name").unwrap_or(&Value::Null));
        let mut bits: Vec<String> = Vec::new();
        if let Some(n) = session.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
            bits.push(n.to_string());
        }
        bits.push(lead.to_string());
        if let Some(w) = e.get("worker").filter(|v| truthy(v)) {
            bits.push(w.as_str().map(str::to_string).unwrap_or_else(|| w.to_string()));
        }
        if let Some(d) = e.get("detail").filter(|v| truthy(v)) {
            bits.push(clip(d, ORCH_TEXT_MAX));
        }
        events.push(json!({
            "id": e.get("id").cloned().unwrap_or(Value::Null),
            "at": e.get("ts").cloned().unwrap_or(Value::Null),
            "kind": kind,
            "close_status": e.get("close_status").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
            "run_id": e.get("run_id").cloned().unwrap_or(Value::Null),
            "session": session,
            "machine": super::peers::local_machine_name(),
            "text": bits.join(" \u{b7} "),
        }));
    }
    let dropped = events.len().saturating_sub(ORCH_EVENTS_MAX);
    let kept: Vec<Value> = events.split_off(dropped);
    let cursor = match data.get("cursor") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => since_s,
    };
    Json(json!({"available": true, "reason": null, "events": kept, "cursor": cursor, "dropped": dropped, "poll_seconds": ORCH_EVENTS_POLL_SECONDS})).into_response()
}

async fn catalog(State(gw): Gw, headers: HeaderMap) -> Response {
    let _d = authed!(gw, headers);
    let mut claude_models: Vec<Value> = Vec::new();
    if let Some(f) = gw.hooks.anthropic_models.clone() {
        let data = blocking(move || f()).await.unwrap_or(Value::Null);
        for m in data.get("models").and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = m.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else { continue };
            let label = m.get("display_name").filter(|v| truthy(v)).or_else(|| m.get("label").filter(|v| truthy(v))).and_then(Value::as_str).unwrap_or(id);
            claude_models.push(json!({"id": id, "label": label, "efforts": EFFORTS}));
        }
    }
    let mut harness_models: Vec<Value> = Vec::new();
    if let Some(f) = gw.hooks.harness_models.clone() {
        let data = blocking(move || f()).await.unwrap_or(Value::Null);
        for m in data.get("models").and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = m.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else { continue };
            let label = m.get("label").filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or(id);
            let efforts = m.get("efforts").cloned().unwrap_or(Value::Null);
            harness_models.push(json!({"id": id, "label": label, "efforts": efforts}));
        }
    }
    let harness_default = harness_models.first().and_then(|m| m.get("id").cloned()).unwrap_or(Value::Null);
    let settings = gw.settings().await;
    let configured = settings.pointer("/sessions/model").and_then(Value::as_str).map(|m| m.trim().to_string()).unwrap_or_default();
    let claude_default = if !configured.is_empty() {
        json!(configured)
    } else {
        claude_models.first().and_then(|m| m.get("id").cloned()).unwrap_or(Value::Null)
    };
    let agy_models: Vec<Value> = ANTIGRAVITY_MODELS
        .iter()
        .map(|(id, label)| {
            let efforts: &[&str] = if matches!(*id, "gemini-4-carbon" | "gemini-pro-orchestrator") {
                &["low", "medium", "high"]
            } else {
                &EFFORTS
            };
            json!({"id": id, "label": label, "efforts": efforts})
        })
        .collect();
    let mut harnesses = vec![
        json!({"id": "claude-code", "label": "Claude Code", "models": claude_models, "default_model": claude_default, "efforts": EFFORTS, "supports_permissions": true}),
        json!({"id": "codex", "label": "Codex", "models": CODEX_MODELS.iter().map(|(id, label)| json!({"id": id, "label": label, "efforts": EFFORTS})).collect::<Vec<_>>(), "default_model": CODEX_DEFAULT_MODEL, "efforts": EFFORTS, "supports_permissions": true}),
        json!({"id": "antigravity", "label": "Antigravity", "models": agy_models, "default_model": "antigravity-default", "efforts": EFFORTS, "supports_permissions": true}),
        json!({"id": "plexar-harness", "label": "Plexar Harness", "models": harness_models, "default_model": harness_default, "efforts": ["off", "high"], "supports_permissions": true}),
        json!({"id": "shell", "label": "Shell", "models": [], "default_model": null, "efforts": [], "supports_permissions": false}),
    ];
    let data_dir = gw.data_dir.clone();
    if let Ok(custom) = blocking(move || crate::harness_registry::HarnessRegistry::new(&data_dir).custom()).await {
        for d in custom {
            harnesses.push(json!({
                "id": d.id,
                "label": d.label,
                "models": [],
                "default_model": Value::Null,
                "efforts": [],
                "supports_permissions": d.permission_bypass_flag.is_some(),
            }));
        }
    }
    Json(json!({
        "harnesses": harnesses,
        "permission_modes": PERMISSION_MODES.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>(),
        "efforts": EFFORTS,
    }))
    .into_response()
}

async fn get_limits(State(gw): Gw, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let force = matches!(q.get("refresh").map(|s| s.to_lowercase()).as_deref(), Some("true" | "1" | "yes" | "on"));
    let Some(hook) = gw.hooks.usage_limits.clone() else {
        return Json(json!({"available": false})).into_response();
    };
    match blocking(move || hook(force)).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn list_messages(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let limit_raw = match q.get("limit") {
        None => MESSAGE_LIMIT_DEFAULT,
        Some(l) => match l.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => return unprocessable(&["query", "limit"], "value is not a valid integer"),
        },
    };
    let Some(session) = gw.terminals.get_terminal(&terminal_id) else { return error(404, "unknown session") };
    let limit = messages::clamp_limit(limit_raw);
    let harness = if session.harness.is_empty() { "claude-code".to_string() } else { session.harness.clone() };
    let activity_state = session.activity_state();
    let (after, before) = (q.get("after").cloned(), q.get("before").cloned());
    let mut cursor_reset = false;
    let (page, complete): (Vec<Value>, bool);
    if harness == "claude-code" {
        let Some(read) = gw.hooks.messages_claude.clone() else { return error(503, "messages are not available") };
        let (g, s2) = (gw.clone(), session.clone());
        let res = blocking(move || {
            let roots = g.serve_roots(Some(&s2));
            let mapped: Vec<Value> = read(&s2).iter().filter_map(|e| messages::claude_message(e, &roots)).collect();
            messages::page_by_id(&mapped, after.as_deref(), before.as_deref(), limit)
        })
        .await;
        match res {
            Ok((p, c, r)) => {
                page = p;
                complete = c;
                cursor_reset = r;
            }
            Err(r) => return r,
        }
    } else if harness == "antigravity" {
        if let Some(read) = gw.hooks.messages_antigravity.clone() {
            let (g, s2) = (gw.clone(), session.clone());
            let res = blocking(move || {
                let roots = g.serve_roots(Some(&s2));
                let mapped = read(&s2, &roots);
                messages::page_by_id(&mapped, after.as_deref(), before.as_deref(), limit)
            })
            .await;
            match res {
                Ok((p, c, r)) => {
                    page = p;
                    complete = c;
                    cursor_reset = r;
                }
                Err(r) => return r,
            }
        } else {
            // No transcript reader: never fall into another session's Codex rollout.
            page = Vec::new();
            complete = true;
        }
    } else if harness == "codex" {
        let Some(f) = gw.hooks.transcript_codex.clone() else { return error(503, "messages are not available") };
        // Codex ids are rollout byte offsets: its own `before` paging is used directly.
        let mut before_index: Option<i64> = None;
        if let Some(b) = &before {
            match b.parse::<i64>() {
                Ok(n) => before_index = Some(n),
                Err(_) => cursor_reset = true,
            }
        }
        let s2 = session.clone();
        let data = blocking(move || f(&s2, before_index, limit)).await.unwrap_or(Value::Null);
        let rows = data.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut mapped: Vec<Value> = rows.iter().filter_map(messages::codex_message).collect();
        let mut done = !data.get("has_more").is_some_and(truthy);
        if let Some(a) = &after {
            match a.parse::<i64>() {
                Err(_) => cursor_reset = true,
                Ok(ai) => {
                    let kept: Vec<Value> = mapped.iter().filter(|m| m.get("id").and_then(Value::as_str).and_then(|i| i.parse::<i64>().ok()).is_some_and(|i| i > ai)).cloned().collect();
                    if kept.len() != mapped.len() {
                        // Only messages the phone already holds were dropped.
                        done = true;
                    }
                    mapped = kept;
                }
            }
        }
        page = mapped;
        complete = done;
    } else {
        let (g, s2) = (gw.clone(), session.clone());
        let res = blocking(move || {
            let roots = g.serve_roots(Some(&s2));
            let mapped = messages::pty_messages(&s2, &roots);
            messages::page_by_id(&mapped, after.as_deref(), before.as_deref(), limit)
        })
        .await;
        match res {
            Ok((p, c, r)) => {
                page = p;
                complete = c;
                cursor_reset = r;
            }
            Err(r) => return r,
        }
    }
    let mut body = json!({"messages": page, "harness": harness, "activity_state": activity_state, "complete": complete, "pending": session.pending()});
    if cursor_reset {
        body["cursor_reset"] = json!(true);
    }
    Json(body).into_response()
}

// -- upload (a small multipart reader: the `multipart` axum feature is not enabled)

struct Part {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find_sub(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() || from > hay.len() - needle.len() {
        return None;
    }
    hay[from..].windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn boundary_of(content_type: &str) -> Option<String> {
    let lower = content_type.to_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    let idx = lower.find("boundary=")?;
    let rest = &content_type[idx + "boundary=".len()..];
    let b = match rest.strip_prefix('"') {
        Some(q) => q.split('"').next().unwrap_or("").to_string(),
        None => rest.split(';').next().unwrap_or("").trim().to_string(),
    };
    (!b.is_empty()).then_some(b)
}

fn param(disposition: &str, key: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(r#"(?i)(?:^|;)\s*{key}="([^"]*)""#)).ok()?;
    re.captures(disposition).map(|c| c[1].to_string())
}

fn parse_multipart(content_type: &str, body: &[u8]) -> Option<Vec<Part>> {
    let boundary = boundary_of(content_type)?;
    let delim = format!("--{boundary}").into_bytes();
    let next_delim = format!("\r\n--{boundary}").into_bytes();
    let mut pos = find_sub(body, &delim, 0)? + delim.len();
    let mut parts = Vec::new();
    loop {
        if body[pos..].starts_with(b"--") {
            break;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
        let hdr_end = find_sub(body, b"\r\n\r\n", pos)?;
        let head = String::from_utf8_lossy(&body[pos..hdr_end]).to_string();
        let data_start = hdr_end + 4;
        let data_end = find_sub(body, &next_delim, data_start)?;
        let disposition = head.lines().find(|l| l.to_lowercase().starts_with("content-disposition:")).unwrap_or("").to_string();
        parts.push(Part { name: param(&disposition, "name").unwrap_or_default(), filename: param(&disposition, "filename"), data: body[data_start..data_end].to_vec() });
        pos = data_end + next_delim.len();
    }
    Some(parts)
}

async fn upload_to_session(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, body: Bytes) -> Response {
    let _d = authed!(gw, headers);
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    // FastAPI validates the body before the handler body runs.
    let Some(parts) = parse_multipart(&ct, &body) else { return unprocessable(&["body", "files"], "field required") };
    let files: Vec<Part> = parts.into_iter().filter(|p| p.name == "files" && p.filename.is_some()).collect();
    if files.is_empty() {
        return unprocessable(&["body", "files"], "field required");
    }
    let Some(save) = gw.hooks.save_upload.clone() else { return error(503, "uploads are not available") };
    if gw.terminals.get_terminal(&terminal_id).is_none() {
        return error(404, "unknown session");
    }
    if files.len() > MAX_UPLOAD_FILES {
        return error(400, &format!("at most {MAX_UPLOAD_FILES} files"));
    }
    let res = blocking(move || {
        let (mut paths, mut errors): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for f in files {
            let fname = f.filename.clone().unwrap_or_default();
            match save(&fname, &f.data) {
                Ok(p) if !p.is_empty() => paths.push(p),
                Ok(_) => errors.push(format!("Rejected '{fname}'")),
                Err(e) => errors.push(e),
            }
        }
        json!({"paths": paths, "errors": errors})
    })
    .await;
    match res {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(r) => r,
    }
}

fn refuse_file(raw: &str, why: &str) -> Response {
    tracing::debug!(target: LOG, "Remote files route refused {raw:?}: {why}");
    error(404, "not served")
}

async fn get_file(State(gw): Gw, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let _d = authed!(gw, headers);
    let raw = q.get("path").map(|p| p.trim().to_string()).unwrap_or_default();
    if raw.is_empty() {
        return refuse_file(&raw, "empty path");
    }
    // UNC is refused BEFORE resolution: no root this route serves from is ever one.
    if raw.starts_with("\\\\") || (cfg!(windows) && raw.starts_with("//")) {
        return refuse_file(&raw, "UNC path");
    }
    let ext = Path::new(&raw).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    if !SERVABLE_IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return refuse_file(&raw, "extension is not servable");
    }
    let g = gw.clone();
    let raw2 = raw.clone();
    let res = blocking(move || -> Result<Vec<u8>, &'static str> {
        let resolved = messages::real(&raw2);
        if resolved.is_empty() {
            return Err("unresolvable");
        }
        if resolved.starts_with("\\\\") {
            return Err("resolved to a UNC path");
        }
        let roots = g.serve_roots(None);
        if !roots.iter().any(|r| messages::within(&resolved, r)) && !g.transcript_references(&raw2) {
            return Err("outside every served root and not named in a transcript");
        }
        let meta = std::fs::metadata(&resolved).map_err(|_| "could not stat")?;
        if !meta.is_file() {
            return Err("not a file");
        }
        if meta.len() > FILES_MAX_BYTES {
            return Err("exceeds the cap");
        }
        std::fs::read(&resolved).map_err(|_| "could not read")
    })
    .await;
    match res {
        Ok(Ok(bytes)) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(messages::image_media_type(&ext)));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Ok(Err(why)) => refuse_file(&raw, why),
        Err(r) => r,
    }
}

async fn list_commands(State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>) -> Response {
    let _d = authed!(gw, headers);
    let Some(session) = gw.terminals.get_terminal(&terminal_id) else { return error(404, "unknown session") };
    let harness = if session.harness.is_empty() { "claude-code".to_string() } else { session.harness.clone() };
    let (home, wd) = (gw.home.clone(), session.working_dir.clone());
    match blocking(move || super::slash::catalog(&home, &wd, &harness)).await {
        Ok(commands) => Json(json!({"commands": commands})).into_response(),
        Err(r) => r,
    }
}

// ---------------------------------------------------------------- stream WebSocket

/// Read-only live terminal stream for a paired device.
///
/// Deliberately NOT `/ws/terminal/{id}`: this handler never reads or writes
/// `active_consumer`, the desktop's latest-connection-wins generation. A phone
/// attaching must never displace the pane the owner is typing in. Input goes
/// through the REST `/input` route, so this socket is output-only.
///
/// Every refusal happens BEFORE the upgrade (an HTTP 403 on the handshake), so
/// a caller without a device token never holds a live socket and a 101-then-close
/// never leaks a terminal-id oracle.
async fn ws_stream(ws: WebSocketUpgrade, State(gw): Gw, headers: HeaderMap, UrlPath(terminal_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !gw.remote_enabled().await {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(device) = gw.authenticate_websocket(&headers).await else { return StatusCode::FORBIDDEN.into_response() };
    let Some(session) = gw.terminals.get_terminal(&terminal_id) else { return StatusCode::FORBIDDEN.into_response() };
    let cursor = q.get("after").and_then(|a| a.parse::<i64>().ok()).filter(|a| *a >= 0);
    ws.on_upgrade(move |socket| run_stream(gw, socket, session, device, cursor))
}

fn frame(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

async fn run_stream(gw: Arc<RemoteGateway>, socket: WebSocket, session: Arc<TerminalSession>, device: Device, mut cursor: Option<i64>) {
    let (reg_id, mut close_rx) = gw.registry.register(&device.id);
    let (mut sink, mut stream) = socket.split();
    // This socket's OWN wake-up: every append and every resize bumps the
    // session's watch channel, so N devices and the desktop pane each wake
    // independently and none consumes another's event.
    let mut wake = session.changed.subscribe();
    let mut initial = true;
    // The dims this socket last told the phone about.
    let mut last_dims: Option<(u16, u16)> = None;
    let mut closing_code: Option<u16> = None;
    let mut last_pending: Option<Value> = None;
    'outer: loop {
        // Marked seen BEFORE the snapshot: an append racing the sends below
        // re-arms the watch and is picked up next iteration (no lost wakeup).
        wake.borrow_and_update();
        let snap = lock(&session.history).snapshot(cursor);
        if initial || snap.reset {
            let dims = session.dims();
            last_dims = Some(dims);
            if sink.send(frame(json!({"type": "replay_start", "reset": snap.reset, "truncated": snap.truncated, "cols": dims.0, "rows": dims.1}))).await.is_err() {
                break;
            }
        }
        for (seq, data) in coalesce_chunks(&snap.chunks, REPLAY_FRAME_BYTES) {
            if sink.send(frame(json!({"type": "output", "seq": seq, "data": data}))).await.is_err() {
                break 'outer;
            }
        }
        cursor = Some(snap.sequence as i64);
        if (initial || snap.reset) && sink.send(frame(json!({"type": "replay_end", "seq": snap.sequence}))).await.is_err() {
            break;
        }
        initial = false;
        if !session.is_alive() {
            let _ = sink.send(frame(json!({"type": "ended", "machine": super::peers::local_machine_name(), "ended": ended_reason(&session)}))).await;
            break;
        }
        // Every wake re-checks the PTY's own dims; a resize frame only ever
        // follows a replay_end and goes out at most once per actual change.
        let dims = session.dims();
        if Some(dims) != last_dims {
            last_dims = Some(dims);
            if sink.send(frame(json!({"type": "resize", "cols": dims.0, "rows": dims.1}))).await.is_err() {
                break;
            }
        }
        let pending = session.pending().unwrap_or(Value::Null);
        if last_pending.as_ref() != Some(&pending) {
            if (last_pending.is_some() || !pending.is_null()) && sink.send(frame(json!({"type": "pending", "pending": pending}))).await.is_err() {
                break;
            }
            last_pending = Some(pending);
        }
        tokio::select! {
            // The 0.5 s timeout is a liveness re-check for the branch above ONLY.
            _ = tokio::time::timeout(Duration::from_millis(500), wake.changed()) => {}
            code = close_rx.recv() => {
                closing_code = Some(code.unwrap_or(4401));
                break;
            }
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&t) {
                        if m.get("type").and_then(Value::as_str) == Some("ping") && sink.send(frame(json!({"type": "pong"}))).await.is_err() {
                            break;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }
    if let Some(code) = closing_code {
        let _ = sink.send(Message::Close(Some(CloseFrame { code, reason: "".into() }))).await;
    } else {
        let _ = sink.send(Message::Close(None)).await;
    }
    gw.registry.unregister(&device.id, reg_id);
}

// ---------------------------------------------------------------- admin routes

async fn create_pairing(State(gw): Gw) -> Response {
    let settings = gw.settings().await;
    if !RemoteGateway::remote_enabled_in(&settings) {
        return error(409, "remote disabled");
    }
    let (wanted, lan_port) = lan_settings(&settings);
    let hostname = RemoteGateway::hostname_in(&settings);
    // The main listener is loopback-only, so without LAN mode or a saved address no URL can reach us.
    if !wanted && hostname.is_empty() {
        return error(409, "no address can reach this machine: turn on \"Only devices on this network\" or save an address");
    }
    let devices = gw.devices.clone();
    let pairing = match tokio::task::spawn_blocking(move || devices.create_pairing()).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            tracing::error!(target: LOG, "Could not store the pairing code: {e}");
            return error(500, "could not store the pairing code");
        }
        Err(e) => return error(500, &e.to_string()),
    };
    let url = match blocking(move || {
        // Local-network mode is a choice of HOW devices reach this machine, so
        // it wins over a stored hostname (that address stays saved).
        if wanted {
            format!("http://{}:{lan_port}", lan_ipv4())
        } else {
            hostname
        }
    })
    .await
    {
        Ok(u) => u,
        Err(r) => return r,
    };
    // Cloudflare Access sits in front of a tunnel, never the local-network listener.
    let access = RemoteGateway::access_required_in(&settings) && !wanted;
    Json(json!({"code": pairing.code, "expires_at": pairing.expires_at, "url": url, "qr_payload": qr_payload(&url, &pairing.code, access)})).into_response()
}

async fn remote_status(State(gw): Gw) -> Response {
    let settings = gw.settings().await;
    let (wanted_unused, port) = lan_settings(&settings);
    let _ = wanted_unused;
    let lan_enabled = RemoteGateway::remote_block(&settings).and_then(|r| r.get("lan")).and_then(|l| l.get("enabled")).is_some_and(truthy);
    let live = gw.lan.status_json();
    let running = live["running"].as_bool().unwrap_or(false);
    let url = if running { format!("http://{}:{}", blocking(lan_ipv4).await.unwrap_or_else(|_| "127.0.0.1".into()), live["port"].as_u64().unwrap_or(port as u64)) } else { String::new() };
    let devices = gw.devices.clone();
    let list = tokio::task::spawn_blocking(move || devices.list_devices()).await.unwrap_or_default();
    Json(json!({
        "enabled": RemoteGateway::remote_enabled_in(&settings),
        "hostname": RemoteGateway::hostname_in(&settings),
        "lan": {"enabled": lan_enabled, "port": port, "running": running, "url": url, "error": live["error"]},
        "protocol": PROTOCOL_VERSION,
        "devices": list.iter().map(Device::to_json).collect::<Vec<_>>(),
    }))
    .into_response()
}

async fn revoke_device(State(gw): Gw, UrlPath(device_id): UrlPath<String>) -> Response {
    let (devices, id) = (gw.devices.clone(), device_id.clone());
    match tokio::task::spawn_blocking(move || devices.revoke(&id)).await {
        Ok(Ok(true)) => {
            gw.registry.close_device(&device_id);
            Json(json!({"revoked": true})).into_response()
        }
        Ok(Ok(false)) => error(404, "unknown device"),
        Ok(Err(e)) => {
            tracing::error!(target: LOG, "Could not persist the revoke: {e}");
            error(500, "could not save the revoke")
        }
        Err(e) => error(500, &e.to_string()),
    }
}

async fn put_locations(State(gw): Gw, body: Bytes) -> Response {
    let b = read_json(&body);
    let Some(raw) = b.get("locations").and_then(Value::as_array) else { return error(400, "locations must be a list") };
    if raw.len() > MAX_SAVED_LOCATIONS {
        return error(400, &format!("at most {MAX_SAVED_LOCATIONS} locations"));
    }
    let mut cleaned: Vec<Value> = Vec::new();
    for item in raw {
        let Some(o) = item.as_object() else { return error(400, "each location must be an object") };
        let Some(path) = o.get("path").and_then(Value::as_str).filter(|p| messages::is_absolute_path(p)) else {
            return error(400, "each location needs an absolute path");
        };
        let name = o.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(Value::from).unwrap_or(Value::Null);
        cleaned.push(json!({"path": path.trim(), "name": name}));
    }
    let (file, n) = (gw.locations_file(), cleaned.len());
    let res = blocking(move || write_json_atomic(&file, &json!({"locations": cleaned}), "remote_locations_", 1, Duration::ZERO)).await;
    match res {
        Ok(Ok(())) => Json(json!({"count": n})).into_response(),
        Ok(Err(e)) => {
            tracing::warn!(target: LOG, "Failed to write saved locations: {e}");
            error(500, "could not save locations")
        }
        Err(r) => r,
    }
}

// -- self-hosted Cloudflare deployment tools (Settings > Remote)

static HOSTNAME_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$").unwrap());

fn valid_hostname(h: &str) -> bool {
    (3..=253).contains(&h.len()) && !h.contains("://") && HOSTNAME_RE.is_match(h)
}

/// Reduce what the Public URL field holds to a bare hostname: scheme, port,
/// path and userinfo dropped, lowercased, trailing dot stripped.
pub fn hostname_from(raw: &str) -> String {
    let raw = raw.trim();
    let host: String = if let Some((_, rest)) = raw.split_once("://") {
        let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
        let auth = auth.rsplit('@').next().unwrap_or("");
        if let Some(stripped) = auth.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("").to_string()
        } else {
            auth.split(':').next().unwrap_or("").to_string()
        }
    } else {
        let mut h = raw.split('/').next().unwrap_or("").rsplit('@').next().unwrap_or("").to_string();
        if h.matches(':').count() == 1 {
            h = h.split(':').next().unwrap_or("").to_string();
        }
        h
    };
    host.to_lowercase().trim_end_matches('.').to_string()
}

async fn cloudflared_config(State(gw): Gw, Query(q): Query<HashMap<String, String>>) -> Response {
    let hostname = hostname_from(q.get("hostname").map(String::as_str).unwrap_or(""));
    if !valid_hostname(&hostname) {
        return error(400, "invalid hostname");
    }
    let port = gw.app_port();
    let config_yml = format!(
        "tunnel: <tunnel-id>\ncredentials-file: %USERPROFILE%\\.cloudflared\\<tunnel-id>.json\n\ningress:\n  - hostname: {hostname}\n    path: ^(/remote/v1/|/\\.well-known/plexar$)\n    service: http://127.0.0.1:{port}\n\n  - service: http_status:404\n"
    );
    let commands = [
        "cloudflared tunnel login".to_string(),
        format!("cloudflared tunnel create {TUNNEL_NAME}"),
        format!("cloudflared tunnel route dns {TUNNEL_NAME} {hostname}"),
        "Write the config above to %USERPROFILE%\\.cloudflared\\config.yml".to_string(),
        "cloudflared service install".to_string(),
    ];
    Json(json!({"hostname": hostname, "config_yml": config_yml, "commands": commands})).into_response()
}

fn cloudflared_path() -> Option<String> {
    if let Ok(p) = which::which("cloudflared") {
        return Some(p.to_string_lossy().to_string());
    }
    Path::new(CLOUDFLARED_WIN_PATH).is_file().then(|| CLOUDFLARED_WIN_PATH.to_string())
}

async fn cloudflared_status() -> Response {
    match blocking(|| (cloudflared_path(), super::tunnel::cloudflared_running())).await {
        Ok((path, running)) => Json(json!({"installed": path.is_some(), "path": path, "version": null, "running": running})).into_response(),
        Err(r) => r,
    }
}

/// Cloudflare's default bot rules answer a library's own agent with a bare 403
/// (measured 2026-09-08); a probe that announces itself honestly gets the same
/// answer a phone would.
async fn default_probe(hostname: String) -> ProbeResult {
    let client = match reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(5)).build() {
        Ok(c) => c,
        Err(_) => return (None, HashMap::new(), String::new()),
    };
    let mut resp = match client.get(format!("https://{hostname}/remote/v1/hello")).header("User-Agent", PROBE_USER_AGENT).send().await {
        Ok(r) => r,
        Err(_) => return (None, HashMap::new(), String::new()),
    };
    let status = resp.status().as_u16();
    let headers: HashMap<String, String> = resp.headers().iter().filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_lowercase(), v.to_string()))).collect();
    let mut body = Vec::new();
    while body.len() < 65536 {
        match resp.chunk().await {
            Ok(Some(c)) => body.extend_from_slice(&c),
            _ => break,
        }
    }
    body.truncate(65536);
    (Some(status), headers, String::from_utf8_lossy(&body).to_string())
}

fn header_of(headers: &HashMap<String, String>, name: &str) -> String {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default()
}

/// `unreachable | access | guarded | disabled | unexpected`.
pub fn classify_probe(status: Option<u16>, headers: &HashMap<String, String>, body: &str) -> &'static str {
    let Some(status) = status else { return "unreachable" };
    if (300..400).contains(&status) && header_of(headers, "location").contains("cloudflareaccess.com") {
        return "access";
    }
    let content_type = header_of(headers, "content-type").to_lowercase();
    let stripped = body.trim().to_lowercase();
    if content_type.contains("html") || stripped.starts_with("<!doctype html") || stripped.starts_with("<html") {
        return "access";
    }
    let as_obj = serde_json::from_str::<Value>(body).ok().and_then(|v| v.as_object().cloned());
    if status == 401 && as_obj.is_some() {
        return "guarded";
    }
    if status == 404 && as_obj.as_ref().is_some_and(|o| o.get("error").and_then(Value::as_str) == Some("remote disabled")) {
        return "disabled";
    }
    "unexpected"
}

async fn probe_public_url(State(gw): Gw, body: Bytes) -> Response {
    // `payload: dict = Body(default={})`: an empty body is {}; anything that is
    // not a JSON object is a 422.
    let payload = if body.iter().all(u8::is_ascii_whitespace) {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(m)) => m,
            _ => return unprocessable(&["body"], "value is not a valid dict"),
        }
    };
    let raw = match payload.get("hostname") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let hostname = hostname_from(&raw);
    if !valid_hostname(&hostname) {
        return error(400, "invalid hostname");
    }
    let probe = lock(&gw.probe).clone();
    let (status, headers, text) = probe(hostname.clone()).await;
    let classification = classify_probe(status, &headers, &text);
    Json(json!({"hostname": hostname, "classification": classification, "status": status})).into_response()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod request_log_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use std::io::Write;
    use tower::ServiceExt;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn remote_requests_are_logged_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(AppState::new(crate::settings::SettingsStore::new(dir.path())));
        core.settings.update(&json!({"remote": {"enabled": true}})).unwrap();
        let terminals = Arc::new(PtyManager::new(dir.path(), 8520));
        let gw = RemoteGateway::new(core, terminals, dir.path(), Hooks::default()).with_home(dir.path().join("home"));
        let buf = Buf::default();
        let writer = buf.clone();
        let sub = tracing_subscriber::fmt().with_writer(move || writer.clone()).with_ansi(false).finish();
        let req = HttpRequest::builder()
            .uri("/remote/v1/sessions/t1/messages?code=123456")
            .header("host", "studio.example.com")
            .header("authorization", "Bearer SECRETTOKEN")
            .body(Body::empty())
            .unwrap();
        let resp = router(gw).oneshot(req).with_subscriber(sub).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = out.lines().filter(|l| l.contains("studio.remote")).collect();
        assert_eq!(lines.len(), 1, "{out}");
        assert!(lines[0].contains("GET /remote/v1/sessions/{terminal_id}/messages -> 401"), "{out}");
        assert!(!out.contains("SECRETTOKEN") && !out.contains("123456"), "{out}");
    }
}
