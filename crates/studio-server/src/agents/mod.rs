//! Agent workers (`web/agent_api.py`): a session can spawn, drive, watch and
//! close its OWN worker panes through `/api/agent/*`.
//!
//! The spawn token (`X-Plexar-Session-Token`, compared in constant time) is the
//! boundary. Every route except the two desktop `/api/agent-approvals*` routes
//! is scoped to the caller's own children; a non-child answers 404, never 403.
//!
//! WIRING (see the report): `agents::router(api)` where
//! `api = Arc::new(AgentApi::new(mgr.clone()))`, added to `lib.rs`'s
//! `sub_routers`; `GET /api/terminals` should carry
//! `api.pending_approvals()` as `agent_approvals` and read lineage through
//! `api.parent_of(&session)` (adoption re-parents a session that holds an
//! immutable `parent_id`, so the new parent lives in an overlay here).

pub mod keys;
pub mod pyfmt;
pub mod worktree;

mod approvals;
mod clear;
mod events;
#[cfg(test)]
mod tests;

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::launch::LaunchRequest;
use crate::pty_manager::{PtyManager, TerminalSession};
use pyfmt::{repr, truthy};

pub const TOKEN_HEADER: &str = "x-plexar-session-token";
pub const MAX_PROMPT_BYTES: usize = 100_000;
pub const WAIT_MAX_MS: i64 = 900_000;
const MAX_REGEX: usize = 500;
const OUTPUT_CHUNKS: usize = 400;
const LOG: &str = "studio.agent";
const UNAUTH: &str = "missing or invalid X-Plexar-Session-Token";
const NOT_MINE: &str = "no such worker of this session";

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").expect("ansi regex"));
static BRANCH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,99}$").expect("branch regex"));
static ORCH_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._:-]{1,128}$").expect("orch id regex"));
static ORCH_HASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("orch hash regex"));

/// env var -> body field, in the order the response echoes them.
const ORCH_FIELDS: [(&str, &str); 3] =
    [("PLEXAR_ORCH_RUN", "orch_run"), ("PLEXAR_ORCH_NODE", "orch_node"), ("PLEXAR_BRIEF_SHA256", "brief_sha256")];

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A refusal from the one spawn path, already shaped as an HTTP answer.
#[derive(Debug, Clone)]
pub struct SpawnRefusal {
    pub status: u16,
    pub payload: Value,
}

pub type SpawnFn =
    Arc<dyn Fn(Map<String, Value>, String, BTreeMap<String, String>) -> BoxFut<Result<Arc<TerminalSession>, SpawnRefusal>> + Send + Sync>;
pub type PasteFn = Arc<dyn Fn(String, String) -> BoxFut<bool> + Send + Sync>;
pub type IdleFn = Arc<dyn Fn(String, Duration) -> BoxFut<bool> + Send + Sync>;
pub type WriteFn = Arc<dyn Fn(String, String) -> BoxFut<bool> + Send + Sync>;

/// The injected primitives (Python's `agent_api.configure`). Tests replace them.
#[derive(Clone)]
pub struct Deps {
    pub spawn: SpawnFn,
    pub paste: PasteFn,
    pub idle: IdleFn,
    pub write: WriteFn,
}

impl Deps {
    /// The production wiring over a `PtyManager`.
    ///
    /// LIMITATION: `PtyManager::create_terminal` takes no orchestration env, so
    /// `orch_run`/`orch_node`/`brief_sha256` are validated and echoed but NOT
    /// stamped into the child's environment until the manager grows that
    /// parameter (`LaunchCtx.orch` already exists). Swap `spawn` for the shared
    /// create path (with the spend gate) when it is exposed as a function.
    pub fn production(mgr: Arc<PtyManager>) -> Deps {
        let m = mgr.clone();
        let spawn: SpawnFn = Arc::new(move |body, parent_id, orch| {
            let m = m.clone();
            Box::pin(async move { spawn_via_manager(m, body, parent_id, orch).await })
        });
        let m = mgr.clone();
        let paste: PasteFn = Arc::new(move |id, text| {
            let m = m.clone();
            Box::pin(async move { crate::injection::paste_and_submit(&m, &id, &text).await })
        });
        let m = mgr.clone();
        let idle: IdleFn = Arc::new(move |id, timeout| {
            let m = m.clone();
            Box::pin(async move { crate::injection::wait_for_idle_simple(&m, &id, timeout).await })
        });
        let m = mgr;
        let write: WriteFn = Arc::new(move |id, data| {
            let m = m.clone();
            Box::pin(async move { m.write_pty_async(&id, &data).await })
        });
        Deps { spawn, paste, idle, write }
    }
}

/// Timings, overridable so tests do not wait real seconds.
#[derive(Debug, Clone)]
pub struct Tuning {
    pub poll: Duration,
    pub ready_timeout: Duration,
    pub activity_grace: Duration,
    pub clear_confirm: Duration,
    pub idle_wait: Duration,
    pub self_refresh_idle: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            poll: Duration::from_millis(500),
            ready_timeout: Duration::from_secs(60),
            activity_grace: Duration::from_secs(5),
            clear_confirm: Duration::from_secs(15),
            idle_wait: Duration::from_secs(30),
            self_refresh_idle: Duration::from_secs(1800),
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn now_epoch() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub struct AgentApi {
    pub(crate) mgr: Arc<PtyManager>,
    pub(crate) deps: Deps,
    pub(crate) home: PathBuf,
    pub(crate) codex: Option<Arc<crate::codex_bind::CodexBinder>>,
    pub(crate) antigravity: Option<Arc<crate::antigravity::AntigravityBinder>>,
    pub(crate) mailbox: Option<Arc<crate::mailbox::MailboxApi>>,
    pub tuning: Tuning,
    pub(crate) approvals: Mutex<IndexMap<String, approvals::Approval>>,
    pub(crate) events: Mutex<HashMap<String, events::EventState>>,
    /// Adoption overlay: child id -> new parent id.
    parents: RwLock<HashMap<String, String>>,
}

impl AgentApi {
    pub fn new(mgr: Arc<PtyManager>) -> AgentApi {
        let deps = Deps::production(mgr.clone());
        Self::with_deps(mgr, deps)
    }

    pub fn with_deps(mgr: Arc<PtyManager>, deps: Deps) -> AgentApi {
        AgentApi {
            mgr,
            deps,
            home: dirs::home_dir().unwrap_or_default(),
            codex: None,
            antigravity: None,
            mailbox: None,
            tuning: Tuning::default(),
            approvals: Mutex::new(IndexMap::new()),
            events: Mutex::new(HashMap::new()),
            parents: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_binders(
        mut self,
        codex: Arc<crate::codex_bind::CodexBinder>,
        antigravity: Arc<crate::antigravity::AntigravityBinder>,
    ) -> Self {
        self.codex = Some(codex);
        self.antigravity = Some(antigravity);
        self
    }

    pub fn with_mailbox(mut self, mailbox: Arc<crate::mailbox::MailboxApi>) -> Self {
        self.mailbox = Some(mailbox);
        self
    }

    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = home;
        self
    }

    pub fn with_tuning(mut self, t: Tuning) -> Self {
        self.tuning = t;
        self
    }

    /// The effective parent: an adoption overlay entry wins over the spawn-time field.
    pub fn parent_of(&self, s: &TerminalSession) -> Option<String> {
        if let Some(p) = self.parents.read().unwrap_or_else(|p| p.into_inner()).get(&s.id) {
            return Some(p.clone());
        }
        s.parent_id()
    }

    pub(crate) fn set_parent(&self, child_id: &str, parent_id: &str) {
        self.parents.write().unwrap_or_else(|p| p.into_inner()).insert(child_id.to_string(), parent_id.to_string());
        // The session record is the lineage GET /api/terminals and Remote read.
        if let Some(s) = self.mgr.get_terminal(child_id) {
            s.set_parent_id(Some(parent_id.to_string()));
        }
    }

    pub(crate) fn caller(&self, headers: &HeaderMap) -> Option<Arc<TerminalSession>> {
        let token = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
        if token.is_empty() {
            return None;
        }
        for s in self.mgr.all() {
            if !s.spawn_token.is_empty() && ct_eq(s.spawn_token.as_bytes(), token.as_bytes()) {
                return if s.is_alive() { Some(s) } else { None };
            }
        }
        None
    }

    pub(crate) fn children(&self, parent_id: &str) -> Vec<Arc<TerminalSession>> {
        self.mgr.all().into_iter().filter(|s| s.is_alive() && self.parent_of(s).as_deref() == Some(parent_id)).collect()
    }

    /// A worker by terminal id or exact unique name. None for a non-child.
    pub(crate) fn resolve_child(&self, caller: &TerminalSession, rf: &str) -> Option<Arc<TerminalSession>> {
        if let Some(s) = self.mgr.get_terminal(rf) {
            if self.parent_of(&s).as_deref() == Some(caller.id.as_str()) {
                return Some(s);
            }
        }
        let named: Vec<_> = self.children(&caller.id).into_iter().filter(|s| s.name() == rf).collect();
        if named.len() == 1 {
            named.into_iter().next()
        } else {
            None
        }
    }

    pub(crate) fn authed_child(
        &self,
        headers: &HeaderMap,
        rf: &str,
        alive: bool,
    ) -> Result<(Arc<TerminalSession>, Arc<TerminalSession>), Response> {
        let Some(caller) = self.caller(headers) else { return Err(err(401, UNAUTH)) };
        match self.resolve_child(&caller, rf) {
            Some(child) if !alive || child.is_alive() => Ok((caller, child)),
            _ => Err(err(404, NOT_MINE)),
        }
    }

    pub(crate) fn state_of(&self, s: &TerminalSession) -> String {
        let state = lock(&s.tracker).tick();
        if s.harness == "shell" {
            "n/a".into()
        } else {
            state.to_string()
        }
    }

    pub(crate) fn summary(&self, s: &TerminalSession) -> Value {
        let (name, model) = {
            let m = lock(&s.meta);
            (m.name.clone(), m.model.clone())
        };
        json!({
            "id": s.id, "name": name, "harness": s.harness, "model": model,
            "working_dir": s.working_dir, "parent_id": self.parent_of(s),
            "state": self.state_of(s), "alive": s.is_alive(),
        })
    }

    fn next_child_name(&self, parent: &TerminalSession) -> String {
        let pname = parent.name();
        let taken: Vec<String> = self
            .mgr
            .all()
            .iter()
            .filter(|s| self.parent_of(s).as_deref() == Some(parent.id.as_str()) || s.is_alive())
            .map(|s| s.name())
            .collect();
        let mut n = 1;
        while taken.contains(&format!("{pname}.{n}")) {
            n += 1;
        }
        format!("{pname}.{n}")
    }

    /// Initial prompt for a freshly spawned worker: wait for its CLI, then paste.
    pub(crate) async fn deliver_when_ready(self: Arc<Self>, child_id: String, text: String) {
        if !(self.deps.idle)(child_id.clone(), self.tuning.ready_timeout).await {
            tracing::warn!(target: LOG, "Worker {child_id} never became idle; initial prompt not delivered");
            return;
        }
        if !(self.deps.paste)(child_id.clone(), text).await {
            tracing::warn!(target: LOG, "Initial prompt write failed for worker {child_id}");
        }
    }

    /// Joined ANSI-stripped output of the last 400 chunks (optionally `seq > after`).
    pub(crate) fn output_text(child: &TerminalSession, after: Option<i64>) -> String {
        let snap = lock(&child.history).snapshot(None);
        let start = snap.chunks.len().saturating_sub(OUTPUT_CHUNKS);
        let raw: String =
            snap.chunks[start..].iter().filter(|(seq, _)| after.map(|a| (*seq as i64) > a).unwrap_or(true)).map(|(_, d)| d.as_str()).collect();
        ANSI_RE.replace_all(&raw, "").replace("\r\n", "\n").replace('\r', "\n")
    }

    fn tail(child: &TerminalSession, lines: usize, ansi: bool) -> String {
        if ansi {
            let snap = lock(&child.history).snapshot(None);
            let start = snap.chunks.len().saturating_sub(OUTPUT_CHUNKS);
            let raw: String = snap.chunks[start..].iter().map(|(_, d)| d.as_str()).collect();
            let normalized = raw.replace("\r\n", "\n");
            let parts: Vec<&str> = normalized.split('\n').collect();
            return parts[parts.len().saturating_sub(lines)..].join("\n");
        }
        let kept: Vec<String> =
            Self::output_text(child, None).split('\n').filter(|l| !l.trim().is_empty()).map(|l| l.trim_end().to_string()).collect();
        kept[kept.len().saturating_sub(lines)..].join("\n")
    }

    fn latest_assistant(&self, child: &TerminalSession) -> Option<String> {
        match child.harness.as_str() {
            "claude-code" => {
                let path = self.mgr.get_jsonl_path(child)?;
                crate::jsonl_discovery::latest_assistant_text(&path).map(|(t, _, _)| t)
            }
            "antigravity" => self.antigravity.as_ref()?.latest_assistant_text(&self.mgr, child),
            "codex" => {
                let page = self.codex.as_ref()?.transcript(&self.mgr, child, None, None, 20, "messages");
                page.get("messages")?.as_array()?.iter().rev().find_map(|m| {
                    if m.get("role").and_then(Value::as_str) != Some("assistant") {
                        return None;
                    }
                    // `codex::transcript::transcript_page` emits top-level `text` (no `blocks`).
                    m.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
                })
            }
            _ => None,
        }
    }
}

/// Constant-time byte comparison (length is not secret here, as with
/// `hmac.compare_digest`).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn err(status: u16, msg: &str) -> Response {
    json_resp(status, json!({"error": msg}))
}

pub(crate) fn json_resp(status: u16, v: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(v)).into_response()
}

/// Malformed or non-object JSON is `{}` (the field checks then answer 400).
pub(crate) fn json_body(body: &Bytes) -> Map<String, Value> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// An integer query parameter; FastAPI answers 422 for a non-integer.
pub(crate) fn q_int(q: &HashMap<String, String>, key: &str, default: Option<i64>) -> Result<Option<i64>, Response> {
    match q.get(key) {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map(Some).map_err(|_| {
            json_resp(
                422,
                json!({"detail": [{"type": "int_parsing", "loc": ["query", key],
                    "msg": "Input should be a valid integer, unable to parse string as an integer", "input": raw}]}),
            )
        }),
    }
}

pub(crate) fn prompt_arg(body: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= MAX_PROMPT_BYTES => Ok(Some(s.clone())),
        Some(_) => Err(err(400, &format!("{key} must be a non-empty string under 100 KB"))),
    }
}

fn orch_env(body: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (env_key, field) in ORCH_FIELDS {
        if let Some(Value::String(v)) = body.get(field) {
            let re = if field == "brief_sha256" { &*ORCH_HASH_RE } else { &*ORCH_ID_RE };
            if re.is_match(v) {
                out.insert(env_key.to_string(), v.clone());
            }
        }
    }
    out
}

// ------------------------------------------------------------------ the spawn path

fn s_field(m: &Map<String, Value>, k: &str, default: &str) -> String {
    match m.get(k) {
        None => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

async fn spawn_via_manager(
    mgr: Arc<PtyManager>,
    b: Map<String, Value>,
    parent_id: String,
    orch: BTreeMap<String, String>,
) -> Result<Arc<TerminalSession>, SpawnRefusal> {
    if !orch.is_empty() {
        tracing::warn!(target: LOG, "orchestration identity is validated but not stamped into the child env yet");
    }
    let req = LaunchRequest {
        name: s_field(&b, "name", ""),
        workdir: s_field(&b, "workdir", ""),
        model: s_field(&b, "model", "sonnet"),
        provider: s_field(&b, "provider", "anthropic"),
        harness: s_field(&b, "harness", "claude-code"),
        provider_model: s_field(&b, "providerModel", ""),
        resume_session_id: String::new(),
        continue_last: false,
        bypass_permissions: truthy(b.get("bypassPermissions")),
        permission_mode: s_field(&b, "permissionMode", "default"),
        effort: s_field(&b, "effort", ""),
        fast: false,
        fork_of: String::new(),
        fork_session: false,
    };
    let m2 = mgr.clone();
    let spawned = tokio::task::spawn_blocking(move || m2.create_terminal(&req, 120, 30, Some(parent_id))).await;
    let refuse = |status: u16, msg: String| SpawnRefusal { status, payload: json!({"error": msg}) };
    use crate::pty_manager::CreateError;
    let session = match spawned {
        Ok(Ok(s)) => s,
        Ok(Err(CreateError::Refused(m))) => return Err(refuse(400, m)),
        Ok(Err(CreateError::CliNotFound(m))) => return Err(refuse(500, m)),
        Ok(Err(e)) => return Err(refuse(500, e.body())),
        Err(e) => return Err(refuse(500, format!("Failed to spawn terminal: {e}"))),
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    if !session.process_alive() {
        let cli = match session.harness.as_str() {
            "codex" => "codex",
            "antigravity" => "agy",
            "plexar-harness" => "plexar-harness",
            _ => "claude",
        };
        let (m3, id) = (mgr.clone(), session.id.clone());
        let _ = tokio::task::spawn_blocking(move || m3.kill_terminal(&id)).await;
        return Err(refuse(
            500,
            format!("{cli} process exited immediately after spawn. Ensure '{cli}' CLI is installed and authenticated."),
        ));
    }
    mgr.cleanup_fast_settings(&session);
    Ok(session)
}

// ------------------------------------------------------------------ router

/// Every `/api/agent*` route behind the HTTP origin guard.
pub fn router(api: Arc<AgentApi>) -> Router {
    Router::new()
        .route("/api/agent/whoami", get(whoami))
        .route("/api/agent/children", get(list_children))
        .route("/api/agent/peers", get(peers))
        .route("/api/agent/relay", post(relay_peer))
        .route("/api/agent/spawn", post(spawn))
        .route("/api/agent/adopt", post(approvals::adopt))
        .route("/api/agent/events", get(events::events))
        .route("/api/agent/self/refresh", post(approvals::self_refresh))
        .route("/api/agent/approvals/{approval_id}", get(approvals::approval_status))
        .route("/api/agent/{rf}/prompt", post(prompt_child))
        .route("/api/agent/{rf}/keys", post(send_keys))
        .route("/api/agent/{rf}/run", post(run_command))
        .route("/api/agent/{rf}/wait", get(wait_child))
        .route("/api/agent/{rf}/wait-output", get(wait_output))
        .route("/api/agent/{rf}/read", get(read_child))
        .route("/api/agent/{rf}/clear", post(clear::clear_child))
        .route("/api/agent/{rf}", delete(close_child))
        .route("/api/agent-approvals", get(approvals::list_approvals))
        .route("/api/agent-approvals/{approval_id}", post(approvals::answer_approval))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

type Api = State<Arc<AgentApi>>;

async fn whoami(State(api): Api, headers: HeaderMap) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let mut v = api.summary(&caller);
    if let Value::Object(m) = &mut v {
        m.insert("can_spawn".into(), json!(api.parent_of(&caller).is_none()));
        m.insert("max_children".into(), Value::Null);
    }
    json_resp(200, v)
}

async fn list_children(State(api): Api, headers: HeaderMap) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let kids: Vec<Value> = api.children(&caller.id).iter().map(|s| api.summary(s)).collect();
    json_resp(200, json!({"children": kids}))
}

async fn peers(State(api): Api, headers: HeaderMap) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let all = api.mgr.all();
    let mut out = Vec::new();
    for s in &all {
        let parent_id = api.parent_of(s);
        if s.id == caller.id || parent_id.as_deref() == Some(caller.id.as_str()) || !s.is_alive() {
            continue;
        }
        let parent = parent_id.as_ref().and_then(|pid| all.iter().find(|p| &p.id == pid));
        let d = api.summary(s);
        out.push(json!({
            "id": d["id"], "name": d["name"], "harness": d["harness"], "state": d["state"],
            "working_dir": d["working_dir"], "parent_id": parent_id,
            "parent_name": parent.map(|p| p.name()),
            "orphaned": parent_id.is_some() && !parent.map(|p| p.is_alive()).unwrap_or(false),
        }));
    }
    json_resp(200, json!({"peers": out}))
}

fn alias(h: &str) -> String {
    match h {
        "plexar" => "plexar-harness",
        "agy" => "antigravity",
        "claude" => "claude-code",
        "terminal" => "shell",
        other => other,
    }
    .to_string()
}

async fn relay_peer(State(api): Api, headers: HeaderMap, body: Bytes) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let b = json_body(&body);
    let rf = match b.get("peer") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return err(400, "peer must be a session id or name"),
    };
    let same_name_other = api.mgr.all().iter().any(|s| s.is_alive() && s.id != caller.id && s.name() == rf);
    if rf == caller.id || (rf == caller.name() && !same_name_other) {
        return err(400, "a session cannot relay to itself");
    }
    let target = match api.resolve_peer(&caller, &rf) {
        Ok(t) => t,
        Err((st, msg)) => return err(st, &msg),
    };
    if target.harness == "shell" {
        return err(409, "cannot relay a peer message to a shell session");
    }
    if target.bypass_permissions && !caller.bypass_permissions {
        return err(
            403,
            &format!("{} runs with bypassed permissions and this session does not; relaying to it would escalate", repr(&target.name())),
        );
    }
    if let Some(mb) = &api.mailbox {
        let busy = mb.busy_ids();
        if busy.contains(&caller.id) || busy.contains(&target.id) {
            return err(409, "one or both sessions already in an active bridge");
        }
    }
    let text = match b.get("text") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= MAX_PROMPT_BYTES => s.clone(),
        _ => return err(400, "text must be a non-empty string under 100 KB"),
    };
    let prefix = match b.get("prefix") {
        None | Some(Value::Null) => Some(format!("[PEER MESSAGE from {} ({}, {})]", repr(&caller.name()), caller.id, caller.harness)),
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) if s.len() <= 1000 => Some(s.clone()),
        Some(_) => return err(400, "prefix must be a string of at most 1000 characters"),
    };
    let timeout_ms = match b.get("timeout_ms") {
        None | Some(Value::Null) => 60_000i64,
        Some(v) => match pyfmt::to_int(v) {
            Some(n) => n,
            None => return err(400, "timeout_ms must be an integer"),
        },
    };
    let wait_dur = Duration::from_millis(timeout_ms.clamp(0, WAIT_MAX_MS) as u64);
    let waiting = |s: &TerminalSession| api.state_of(s) == "waiting" || s.pending().is_some();
    if waiting(&target) {
        return err(409, "target session is blocked on a question or approval; wait for the user to answer it");
    }
    if !(api.deps.idle)(target.id.clone(), wait_dur).await {
        return err(409, "target session is busy \u{2014} try again when it is idle");
    }
    if waiting(&target) {
        return err(409, "target session is blocked on a question or approval; wait for the user to answer it");
    }
    let full_text = match &prefix {
        Some(p) => format!("{p}\n{text}"),
        None => text,
    };
    let file_handoff = full_text.len() > crate::mailbox::relay::RELAY_INLINE_MAX;
    let inject = match crate::mailbox::relay::maybe_file_handoff(&full_text, Some(&caller.name())).await {
        Ok(t) => t,
        Err(e) => return err(500, &format!("could not write relay file: {e}")),
    };
    if !(api.deps.paste)(target.id.clone(), inject).await {
        return err(502, "relay write failed");
    }
    json_resp(
        200,
        json!({
            "ok": true,
            "from": {"id": caller.id, "name": caller.name(), "harness": caller.harness},
            "to": {"id": target.id, "name": target.name(), "harness": target.harness},
            "file_handoff": file_handoff,
        }),
    )
}

async fn spawn(State(api): Api, headers: HeaderMap, body: Bytes) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    if api.parent_of(&caller).is_some() {
        return err(403, "a worker cannot spawn workers (depth is limited to 1)");
    }
    let body = json_body(&body);
    let prompt_text: Option<String> = match body.get("prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= MAX_PROMPT_BYTES => Some(s.clone()),
        Some(_) => return err(400, "prompt must be a string under 100 KB"),
    };
    let name_in: Option<String> = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 100 => Some(s.trim().to_string()),
        Some(_) => return err(400, "name must be a non-empty string of at most 100 characters"),
    };
    let name = name_in.unwrap_or_else(|| api.next_child_name(&caller));
    if api.children(&caller.id).iter().any(|s| s.name() == name) {
        return err(409, &format!("this session already has a live worker named {}", repr(&name)));
    }
    if let Some(twin) = api.mgr.all().into_iter().find(|s| s.is_alive() && s.name() == name && s.id != caller.id) {
        return json_resp(
            409,
            json!({"error": format!("another live session is already named {}; adopt it instead of spawning a twin", repr(&name)),
                   "live_elsewhere": {"id": twin.id, "parent_id": api.parent_of(&twin)}}),
        );
    }

    let harness_in = match body.get("harness") {
        Some(v) if truthy(Some(v)) => pyfmt::to_str(v),
        _ => caller.harness.clone(),
    };
    let harness = alias(&harness_in);
    let same = harness == caller.harness;
    let has_prompt = prompt_text.as_deref().map(|p| !p.is_empty()).unwrap_or(false);
    if has_prompt && harness == "shell" {
        return err(400, "a shell worker takes command lines via /run, not a prompt");
    }
    let (caller_model, caller_effort) = {
        let m = lock(&caller.meta);
        (m.model.clone(), m.effort.clone())
    };
    let model = match body.get("model") {
        Some(v) if truthy(Some(v)) => pyfmt::to_str(v),
        _ if same => caller_model,
        _ if harness == "shell" || harness == "plexar-harness" || harness == "antigravity" => String::new(),
        _ => return err(400, &format!("model is required when the worker's harness ({harness}) differs from yours")),
    };

    let mut cwd = match body.get("cwd") {
        Some(v) if truthy(Some(v)) => pyfmt::to_str(v),
        _ => caller.working_dir.clone(),
    };
    match body.get("worktree") {
        None | Some(Value::Null) => {}
        Some(Value::String(branch)) if BRANCH_RE.is_match(branch) && !branch.contains("..") => {
            let (cwd2, branch2) = (cwd.clone(), branch.clone());
            match tokio::task::spawn_blocking(move || worktree::make_worktree(&cwd2, &branch2)).await {
                Ok(Ok(path)) => cwd = path,
                Ok(Err(e)) => return err(400, &format!("could not create worktree: {e}")),
                Err(e) => return err(400, &format!("could not create worktree: {e}")),
            }
        }
        Some(_) => return err(400, "worktree must be a branch name"),
    }

    // Inherit, never escalate.
    let effort = match body.get("effort") {
        Some(Value::Null) => String::new(),
        Some(v) => pyfmt::to_str(v),
        None if same => caller_effort,
        None => String::new(),
    };
    let mut spawn_body = Map::new();
    spawn_body.insert("name".into(), json!(name));
    spawn_body.insert("workdir".into(), json!(cwd));
    spawn_body.insert("harness".into(), json!(harness));
    spawn_body.insert("model".into(), json!(model));
    spawn_body.insert("effort".into(), json!(effort));
    spawn_body.insert("permissionMode".into(), json!(caller.permission_mode));
    spawn_body.insert("bypassPermissions".into(), json!(caller.bypass_permissions));
    if same && !matches!(caller.provider.as_str(), "anthropic" | "") {
        spawn_body.insert("provider".into(), json!(caller.provider));
    }
    let orch = orch_env(&body);
    let child = match (api.deps.spawn)(spawn_body, caller.id.clone(), orch.clone()).await {
        Ok(c) => c,
        Err(r) => return json_resp(r.status, r.payload),
    };
    tracing::info!(target: LOG, "Session {} spawned {} worker {} ({})", caller.id, harness, child.id, name);
    if has_prompt {
        tokio::spawn(api.clone().deliver_when_ready(child.id.clone(), prompt_text.unwrap_or_default()));
    }
    let mut echo = Map::new();
    for (env_key, field) in ORCH_FIELDS {
        if let Some(v) = orch.get(env_key) {
            echo.insert(field.into(), json!(v));
        }
    }
    json_resp(201, json!({"worker": api.summary(&child), "prompt_queued": has_prompt, "orch": echo}))
}

async fn prompt_child(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, child) = match api.authed_child(&headers, &rf, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    if child.harness == "shell" {
        return err(409, "a shell worker takes command lines via /run");
    }
    let text = match json_body(&body).get("text") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= MAX_PROMPT_BYTES => s.clone(),
        _ => return err(400, "text must be a non-empty string under 100 KB"),
    };
    if api.state_of(&child) == "waiting" {
        return err(409, "worker is blocked on a question or approval; read it and ask the user");
    }
    if !(api.deps.idle)(child.id.clone(), api.tuning.idle_wait).await {
        return err(409, "worker did not become idle within 30s");
    }
    if !(api.deps.paste)(child.id.clone(), text).await {
        return err(502, "prompt write failed");
    }
    json_resp(200, json!({"ok": true, "worker": child.id}))
}

async fn send_keys(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, child) = match api.authed_child(&headers, &rf, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let keys: Vec<Value> = match json_body(&body).get("keys") {
        Some(Value::String(s)) => s.split_whitespace().map(|k| json!(k)).collect(),
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    if keys.is_empty() || keys.len() > 64 {
        return err(400, "keys must be a non-empty list of at most 64 key names");
    }
    let mut unknown = Vec::new();
    let mut bytes = String::new();
    for k in &keys {
        match k.as_str().and_then(keys::key_bytes) {
            Some(b) => bytes.push_str(&b),
            None => unknown.push(pyfmt::repr_value(k)),
        }
    }
    if !unknown.is_empty() {
        return err(400, &format!("unknown keys: [{}]", unknown.join(", ")));
    }
    if !(api.deps.write)(child.id.clone(), bytes).await {
        return err(502, "key write failed");
    }
    json_resp(200, json!({"ok": true, "sent": keys.len()}))
}

async fn run_command(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, child) = match api.authed_child(&headers, &rf, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    if child.harness != "shell" {
        return err(409, "run is for shell workers; use /prompt for an agent worker");
    }
    let command = match json_body(&body).get("command") {
        Some(Value::String(c)) if !c.trim().is_empty() && !c.contains('\n') && !c.contains('\r') && c.chars().count() <= 8000 => c.clone(),
        _ => return err(400, "command must be one non-empty line under 8000 characters"),
    };
    let mark = lock(&child.history).sequence;
    if !(api.deps.write)(child.id.clone(), format!("{command}\r")).await {
        return err(502, "command write failed");
    }
    json_resp(200, json!({"ok": true, "after": mark}))
}

pub(crate) fn deadline_after(timeout_ms: i64) -> Instant {
    Instant::now() + Duration::from_millis(timeout_ms.clamp(0, WAIT_MAX_MS) as u64)
}

async fn wait_child(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let timeout_ms = match q_int(&q, "timeout_ms", Some(120_000)) {
        Ok(v) => v.unwrap_or(120_000),
        Err(r) => return r,
    };
    let (_, child) = match api.authed_child(&headers, &rf, false) {
        Ok(x) => x,
        Err(r) => return r,
    };
    if child.harness == "shell" {
        return err(409, "a shell worker has no agent state; use /wait-output");
    }
    let until = q.get("until").map(String::as_str).unwrap_or("settled");
    if !matches!(until, "settled" | "idle" | "waiting") {
        return err(400, "until must be settled, idle or waiting");
    }
    let deadline = deadline_after(timeout_ms);
    let grace_end = Instant::now() + api.tuning.activity_grace;
    let mut saw_activity = false;
    loop {
        let state = if child.is_alive() { api.state_of(&child) } else { "ended".to_string() };
        if state == "busy" || state == "waiting" {
            saw_activity = true;
        }
        let done = state == "ended"
            || (until == "waiting" && state == "waiting")
            || (until == "idle" && state == "idle")
            || (until == "settled" && (state == "idle" || state == "waiting") && (saw_activity || Instant::now() >= grace_end));
        if done {
            let stalled = until == "settled" && state != "ended" && !saw_activity;
            return json_resp(200, json!({"state": state, "timed_out": false, "saw_activity": saw_activity, "stalled": stalled}));
        }
        if Instant::now() >= deadline {
            return json_resp(200, json!({"state": state, "timed_out": true, "saw_activity": saw_activity, "stalled": false}));
        }
        tokio::time::sleep(api.tuning.poll).await;
    }
}

async fn wait_output(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let timeout_ms = match q_int(&q, "timeout_ms", Some(120_000)) {
        Ok(v) => v.unwrap_or(120_000),
        Err(r) => return r,
    };
    let after = match q_int(&q, "after", None) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (_, child) = match api.authed_child(&headers, &rf, false) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let (m, rx) = (q.get("match"), q.get("regex"));
    if m.is_some() == rx.is_some() {
        return err(400, "give exactly one of match or regex");
    }
    // The Rust `regex` crate: leftmost-first without backtracking, so lookaround
    // and backreferences are an `invalid regex` 400 (Python `re` accepts them).
    let pattern = if let Some(rx) = rx {
        if rx.chars().count() > MAX_REGEX {
            return err(400, "regex too long");
        }
        match Regex::new(rx) {
            Ok(p) => p,
            Err(e) => return err(400, &format!("invalid regex: {e}")),
        }
    } else {
        Regex::new(&regex::escape(m.map(String::as_str).unwrap_or(""))).expect("escaped literal")
    };
    let deadline = deadline_after(timeout_ms);
    loop {
        let c2 = child.clone();
        let text = tokio::task::spawn_blocking(move || AgentApi::output_text(&c2, after)).await.unwrap_or_default();
        if let Some(found) = pattern.find(&text) {
            let start = text[..found.start()].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let end = text[found.end()..].find('\n').map(|i| i + found.end()).unwrap_or(text.len());
            let line = text[start..end].trim().to_string();
            return json_resp(200, json!({"matched": true, "line": line, "timed_out": false, "ended": false}));
        }
        if !child.is_alive() {
            return json_resp(200, json!({"matched": false, "line": null, "timed_out": false, "ended": true}));
        }
        if Instant::now() >= deadline {
            return json_resp(200, json!({"matched": false, "line": null, "timed_out": true, "ended": false}));
        }
        tokio::time::sleep(api.tuning.poll).await;
    }
}

async fn read_child(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let lines = match q_int(&q, "lines", Some(80)) {
        Ok(v) => v.unwrap_or(80),
        Err(r) => return r,
    };
    let (_, child) = match api.authed_child(&headers, &rf, false) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let format = q.get("format").map(String::as_str).unwrap_or("text");
    if !matches!(format, "text" | "ansi") {
        return err(400, "format must be text or ansi");
    }
    let lines = lines.clamp(1, 1000) as usize;
    let (a2, c2) = (api.clone(), child.clone());
    let latest = tokio::task::spawn_blocking(move || a2.latest_assistant(&c2)).await.unwrap_or(None);
    let c3 = child.clone();
    let ansi = format == "ansi";
    let screen = tokio::task::spawn_blocking(move || AgentApi::tail(&c3, lines, ansi)).await.unwrap_or_default();
    let state = if child.is_alive() { api.state_of(&child) } else { "ended".to_string() };
    json_resp(200, json!({"worker": child.id, "state": state, "latest_assistant": latest, "screen": screen}))
}

async fn close_child(State(api): Api, UrlPath(rf): UrlPath<String>, headers: HeaderMap) -> Response {
    let (_, child) = match api.authed_child(&headers, &rf, false) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let (mgr, id) = (api.mgr.clone(), child.id.clone());
    let _ = tokio::task::spawn_blocking(move || mgr.kill_terminal(&id)).await;
    json_resp(200, json!({"ok": true, "closed": child.id}))
}
