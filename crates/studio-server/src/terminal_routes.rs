//! Terminal REST routes, `/ws/terminal/{id}` and `/api/browse` (contract
//! `server-routes.md` sections 2, 3 and 4).

use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::injection::{paste_and_submit, wait_for_idle_simple};
use crate::launch::LaunchRequest;
use crate::origin_guard::{self, GuardEnv};
use crate::pty_manager::{PtyManager, TerminalSession};
use crate::terminal_history::{coalesce_chunks, encode_binary_output_frames, REPLAY_FRAME_BYTES};

const LOG: &str = "studio.server";
const SESSION_ENDED: &str = "\r\n\x1b[33m[Session ended]\x1b[0m\r\n";
const HEARTBEAT: Duration = Duration::from_secs(30);
const POST_SPAWN_CHECK: Duration = Duration::from_millis(1500);
const RENAME_SYNC_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_GATE_TIMEOUT: Duration = Duration::from_secs(5);
const ALLOWED_COMMAND_PREFIXES: [&str; 5] = ["/compact", "/clear", "/rename", "/model", "/fast"];

type Mgr = Arc<PtyManager>;

/// The spend guard consulted on session create (`enforce_on.new_sessions`).
/// None = no usage store (tests, or the store failed to open): allow.
pub type SpendGate = Option<Arc<crate::spend::SpendGuard>>;

/// What `GET /api/terminals` adds beyond the session records: the pending
/// agent approvals (`agent_api.pending_approvals`) and the `origin: "remote"`
/// tag for phone-made sessions. Both default to "none".
pub type ApprovalsFn = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;
pub type RemoteOriginFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct ListDecor {
    pub approvals: Option<ApprovalsFn>,
    pub remote_origin: Option<RemoteOriginFn>,
}

/// HTTP routes carry the origin-guard layer; the WS route checks its own rule.
pub fn router(mgr: Mgr, spend: SpendGate) -> Router {
    router_with(mgr, spend, ListDecor::default())
}

pub fn router_with(mgr: Mgr, spend: SpendGate, decor: ListDecor) -> Router {
    let http = Router::new()
        .route("/api/terminals", get(list_terminals).post(create_terminal))
        .route("/api/terminals/{id}", axum::routing::delete(delete_terminal).patch(rename_terminal))
        .route("/api/terminals/{id}/resize", post(resize_terminal))
        .route("/api/terminals/{id}/command", post(send_command))
        .route("/api/terminals/{id}/input", post(send_input))
        .route("/api/terminals/{id}/interrupt", post(interrupt))
        .route("/api/terminals/{id}/latest-assistant", get(latest_assistant))
        .route("/api/browse", get(browse))
        .layer(axum::Extension(spend))
        .layer(axum::Extension(decor))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(mgr.clone());
    let ws = Router::new().route("/ws/terminal/{id}", get(ws_terminal)).with_state(mgr);
    http.merge(ws)
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

/// The frontend never sends a malformed body; Python answered 500 text/plain.
/// We answer a deliberate 400 JSON instead (contract 0.5 leaves this to the port).
fn parse_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(err(StatusCode::BAD_REQUEST, "request body must be a JSON object")),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn str_field(m: &Map<String, Value>, k: &str, default: &str) -> String {
    match m.get(k) {
        None => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

// ------------------------------------------------------------------ create/list/delete

/// A refusal from the one spawn path, already shaped as an HTTP answer.
#[derive(Debug, Clone)]
pub enum SpawnFailure {
    /// The spend guardrail (`enforce_on.new_sessions`): 409 `{"error", "spend"}`.
    Spend(Value),
    /// Input the launcher rejected (Python's ValueError). The desktop route
    /// flattens it to 500 "Failed to spawn terminal: ..."; agent and Remote say 400.
    Refused(String),
    /// Everything else, with the message the desktop route returns as `error`.
    Failed(String),
}

impl SpawnFailure {
    pub fn payload(&self) -> Value {
        match self {
            SpawnFailure::Spend(p) => json!({"error": crate::spend::spend_error_text(p), "spend": p}),
            SpawnFailure::Refused(m) => json!({"error": format!("Failed to spawn terminal: {m}")}),
            SpawnFailure::Failed(m) => json!({"error": m}),
        }
    }
}

/// Body fields -> launch request and size (`_create_terminal_from_body`'s reads).
pub fn launch_request_from_body(b: &Map<String, Value>) -> (LaunchRequest, u16, u16) {
    let req = LaunchRequest {
        name: str_field(b, "name", ""),
        workdir: str_field(b, "workdir", ""),
        model: str_field(b, "model", "sonnet"),
        provider: str_field(b, "provider", "anthropic"),
        harness: str_field(b, "harness", "claude-code"),
        provider_model: str_field(b, "providerModel", ""),
        resume_session_id: str_field(b, "resume_session_id", ""),
        continue_last: truthy(b.get("continue")),
        bypass_permissions: truthy(b.get("bypassPermissions")),
        permission_mode: str_field(b, "permissionMode", "default"),
        effort: str_field(b, "effort", ""),
        fast: truthy(b.get("fast")),
        fork_of: str_field(b, "fork_of", ""),
        fork_session: false,
    };
    let dim = |k: &str, d: u16| b.get(k).and_then(Value::as_u64).map(|n| n.clamp(1, u16::MAX as u64) as u16).unwrap_or(d);
    (req, dim("cols", 120), dim("rows", 30))
}

/// Fill a `fork_of` request from the source pane: its live conversation (exactly,
/// not "latest in the folder"), workdir, model and permissions. Err is the refusal text.
pub fn resolve_fork(mgr: &crate::pty_manager::PtyManager, req: &mut LaunchRequest) -> Result<(), String> {
    if req.fork_of.is_empty() {
        return Ok(());
    }
    let Some(src) = mgr.get_terminal(&req.fork_of) else { return Err("unknown session to fork".into()) };
    if src.harness != "claude-code" {
        return Err("nothing to fork: not a Claude session".into());
    }
    let Some(conv) = mgr.get_jsonl_path(&src).and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string())) else {
        return Err("nothing to fork: the session has no conversation".into());
    };
    let (name, model) = {
        let m = crate::m3_support::lock(&src.meta);
        (m.name.clone(), m.model.clone())
    };
    if req.name.is_empty() {
        req.name = format!("{name} (fork)");
    }
    req.workdir = src.working_dir.clone();
    req.harness = "claude-code".into();
    if !model.is_empty() {
        req.model = model;
    }
    req.bypass_permissions = src.bypass_permissions;
    req.permission_mode = src.permission_mode.clone();
    req.resume_session_id = conv;
    req.continue_last = false;
    req.fork_session = true;
    Ok(())
}

/// THE single spawn path (`server._create_terminal_from_body`), shared by
/// `POST /api/terminals`, `POST /api/agent/spawn` and `POST /remote/v1/sessions`.
///
/// Spend guard first (before anything is spawned), then the spawn with the
/// caller-authenticated lineage (`parent_id`, never read from a body) and the
/// validated orchestration env, then the 1.5 s post-spawn health check and the
/// fast-mode temp-file cleanup.
pub async fn spawn_session(
    mgr: &Mgr,
    spend: SpendGate,
    req: LaunchRequest,
    cols: u16,
    rows: u16,
    parent_id: Option<String>,
    orch: std::collections::BTreeMap<String, String>,
) -> Result<Arc<TerminalSession>, SpawnFailure> {
    if let Some(guard) = spend {
        if let Ok(Some(payload)) = tokio::task::spawn_blocking(move || guard.check_start("new_sessions")).await {
            return Err(SpawnFailure::Spend(payload));
        }
    }
    let mut req = req;
    let (m0, r0) = (mgr.clone(), req.clone());
    req = match tokio::task::spawn_blocking(move || {
        let mut r = r0;
        resolve_fork(&m0, &mut r).map(|_| r)
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(m)) => {
            tracing::warn!(target: LOG, "spawn refused: {m}");
            return Err(SpawnFailure::Refused(m));
        }
        Err(e) => return Err(SpawnFailure::Failed(format!("Failed to spawn terminal: {e}"))),
    };
    if let Some(m) = mgr.codex_local_refusal(&req).await {
        tracing::warn!(target: LOG, "spawn refused: {m}");
        return Err(SpawnFailure::Refused(m));
    }
    let m2 = mgr.clone();
    let res = tokio::task::spawn_blocking(move || m2.create_terminal_with(&req, cols, rows, parent_id, orch)).await;
    let session = match res {
        Ok(Ok(s)) => s,
        Ok(Err(crate::pty_manager::CreateError::Refused(m))) => {
            tracing::warn!(target: LOG, "spawn refused: {m}");
            return Err(SpawnFailure::Refused(m));
        }
        Ok(Err(e)) => {
            tracing::error!(target: LOG, "spawn failed: {}", e.body());
            return Err(SpawnFailure::Failed(e.body()));
        }
        Err(e) => return Err(SpawnFailure::Failed(format!("Failed to spawn terminal: {e}"))),
    };
    tokio::time::sleep(POST_SPAWN_CHECK).await;
    if !session.process_alive() {
        let cli = match session.harness.as_str() {
            "codex" => "codex",
            "antigravity" => "agy",
            "plexar-harness" => "plexar-harness",
            _ => "claude",
        };
        let code = session.pty.as_ref().and_then(|p| p.exit_code());
        tracing::error!(target: LOG, "Session {} died on spawn (exit: {:?})", session.id, code);
        let (m3, id) = (mgr.clone(), session.id.clone());
        let _ = tokio::task::spawn_blocking(move || m3.kill_terminal(&id)).await;
        return Err(SpawnFailure::Failed(format!(
            "{cli} process exited immediately after spawn. Ensure '{cli}' CLI is installed and authenticated."
        )));
    }
    mgr.cleanup_fast_settings(&session);
    tracing::info!(target: LOG, "Session {} alive after spawn", session.id);
    Ok(session)
}

/// `{id, name, model, provider, created_at}`: what a create answers.
pub fn create_terminal_response(session: &TerminalSession) -> studio_protocol::terminal::CreateTerminalResponse {
    let (name, model) = {
        let m = session.meta.lock().unwrap_or_else(|p| p.into_inner());
        (m.name.clone(), m.model.clone())
    };
    studio_protocol::terminal::CreateTerminalResponse { id: session.id.clone(), name, model, provider: session.provider.clone(), created_at: session.created_at.clone() }
}
pub fn create_record(session: &TerminalSession) -> Value {
    serde_json::to_value(create_terminal_response(session)).unwrap_or(Value::Null)
}

async fn create_terminal(State(mgr): State<Mgr>, axum::Extension(spend): axum::Extension<SpendGate>, body: Bytes) -> Response {
    let b = match parse_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (req, cols, rows) = launch_request_from_body(&b);
    match spawn_session(&mgr, spend, req, cols, rows, None, Default::default()).await {
        Ok(session) => Json(create_terminal_response(&session)).into_response(),
        Err(f @ SpawnFailure::Spend(_)) => (StatusCode::CONFLICT, Json(f.payload())).into_response(),
        Err(f) => (StatusCode::INTERNAL_SERVER_ERROR, Json(f.payload())).into_response(),
    }
}

async fn list_terminals(State(mgr): State<Mgr>, axum::Extension(decor): axum::Extension<ListDecor>) -> Response {
    let d2 = decor.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mut t = mgr.list_terminal_records();
        if let Some(is_remote) = &d2.remote_origin {
            for row in &mut t {
                if is_remote(&row.id) {
                    row.origin = Some("remote".into());
                }
            }
        }
        let approvals = d2.approvals.as_ref().map(|f| f()).unwrap_or_default();
        (t, approvals)
    })
    .await;
    match res {
        Ok((t, approvals)) => Json(studio_protocol::terminal::TerminalsListResponse { terminals: t, agent_approvals: approvals }).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn delete_terminal(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>) -> Response {
    let id2 = id.clone();
    match tokio::task::spawn_blocking(move || mgr.kill_terminal(&id2)).await {
        Ok(true) => Json(studio_protocol::terminal::DeleteTerminalResponse { status: "killed".into(), id }).into_response(),
        _ => err(StatusCode::NOT_FOUND, "Terminal not found"),
    }
}

// ------------------------------------------------------------------ per-session actions

async fn rename_terminal(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>, body: Bytes) -> Response {
    let b = match parse_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let sync = truthy(b.get("sync_claude"));
    let name = match b.get("name") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return err(StatusCode::BAD_REQUEST, "name is required"),
    };
    if name.chars().count() > 100 {
        return err(StatusCode::BAD_REQUEST, "name must be 100 characters or fewer");
    }
    let Some(session) = mgr.rename_terminal(&id, &name) else {
        return err(StatusCode::NOT_FOUND, "Terminal not found");
    };
    let mut synced = false;
    if sync && wait_for_idle_simple(&mgr, &id, RENAME_SYNC_TIMEOUT).await {
        synced = paste_and_submit(&mgr, &id, &format!("/rename {name}")).await;
    }
    let m2 = mgr.clone();
    let record = tokio::task::spawn_blocking(move || m2.session_to_dict(&session)).await.unwrap_or(Value::Null);
    Json(json!({"ok": true, "terminal": record, "sync_requested": sync, "claude_synced": synced})).into_response()
}

async fn resize_terminal(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>, body: Bytes) -> Response {
    let b = match parse_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let cols = b.get("cols").cloned().unwrap_or(json!(120));
    let rows = b.get("rows").cloned().unwrap_or(json!(30));
    if mgr.resize_terminal(&id, &cols, &rows) {
        Json(json!({"status": "resized", "cols": cols, "rows": rows})).into_response()
    } else {
        err(StatusCode::NOT_FOUND, "Terminal not found or dead")
    }
}

async fn send_command(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>, body: Bytes) -> Response {
    let b = match parse_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let command = match b.get("command") {
        Some(Value::String(s)) if s.starts_with('/') => s.clone(),
        _ => return err(StatusCode::BAD_REQUEST, "command must start with '/'"),
    };
    if command.contains('\n') || command.contains('\r') {
        return err(StatusCode::BAD_REQUEST, "command must be a single line");
    }
    if command.chars().count() > 500 {
        return err(StatusCode::BAD_REQUEST, "command must be 500 characters or fewer");
    }
    if !ALLOWED_COMMAND_PREFIXES.iter().any(|p| command.starts_with(p)) {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("command must start with one of: {}", ALLOWED_COMMAND_PREFIXES.join(", ")),
        );
    }
    match mgr.get_terminal(&id) {
        Some(s) if s.is_alive() => {}
        _ => return err(StatusCode::NOT_FOUND, "Terminal not found"),
    }
    if !wait_for_idle_simple(&mgr, &id, COMMAND_GATE_TIMEOUT).await {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "error": "Session is busy"}))).into_response();
    }
    if !paste_and_submit(&mgr, &id, &command).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": "PTY write failed"}))).into_response();
    }
    Json(json!({"ok": true})).into_response()
}

async fn send_input(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>, body: Bytes) -> Response {
    let b = match parse_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match b.get("text") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return err(StatusCode::BAD_REQUEST, "No text provided"),
    };
    let ok = tokio::task::spawn_blocking(move || mgr.write_pty(&id, &text)).await.unwrap_or(false);
    if ok {
        Json(json!({"status": "sent"})).into_response()
    } else {
        err(StatusCode::NOT_FOUND, "Terminal not found or dead")
    }
}

async fn interrupt(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>) -> Response {
    match mgr.get_terminal(&id) {
        Some(s) if s.is_alive() => {}
        _ => return err(StatusCode::NOT_FOUND, "Terminal not found"),
    }
    if !mgr.write_pty_async(&id, "\x1b").await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to send interrupt");
    }
    Json(json!({"ok": true})).into_response()
}

async fn latest_assistant(State(mgr): State<Mgr>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(session) = mgr.get_terminal(&id) else {
        return err(StatusCode::NOT_FOUND, "Terminal not found");
    };
    let res = tokio::task::spawn_blocking(move || {
        let Some(path) = mgr.get_jsonl_path(&session) else {
            return json!({"text": null, "reason": "no JSONL yet"});
        };
        match crate::jsonl_discovery::latest_assistant_text(&path) {
            Some((text, id, ts)) => json!({"text": text, "message_id": id, "timestamp": ts}),
            None => json!({"text": null, "reason": "no assistant message found"}),
        }
    })
    .await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ------------------------------------------------------------------ WebSocket

async fn ws_terminal(
    ws: WebSocketUpgrade,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    State(mgr): State<Mgr>,
) -> Response {
    // BEFORE the upgrade and before the lookup: a refused origin never gets a
    // socket and learns nothing about which ids exist. Starlette turns its
    // pre-accept close(4403) into an HTTP 403 on the handshake; so do we.
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin: Option<String> = headers
        .get(header::ORIGIN)
        .map(|v| v.to_str().map(str::to_string).unwrap_or_else(|_| "<non-utf8>".to_string()));
    if let Some(reason) = origin_guard::check_websocket(&GuardEnv::from_env(), host, origin.as_deref()) {
        tracing::warn!(target: LOG, "Refused WS /ws/terminal/{id} — {reason}");
        return (StatusCode::FORBIDDEN, "Origin not allowed — reload the app").into_response();
    }
    let session = mgr.get_terminal(&id);
    let replay = q.get("replay").map(String::as_str) == Some("1");
    let binary = q.get("binary").map(String::as_str) == Some("1");
    let cursor = q.get("after").and_then(|a| a.parse::<i64>().ok()).filter(|a| *a >= 0);
    ws.on_upgrade(move |socket| handle_socket(socket, mgr, id, session, replay, binary, cursor))
}

async fn handle_socket(
    socket: WebSocket,
    mgr: Mgr,
    id: String,
    session: Option<Arc<TerminalSession>>,
    replay: bool,
    binary: bool,
    cursor: Option<i64>,
) {
    let (mut sink, mut stream) = socket.split();
    let Some(session) = session else {
        let _ = sink
            .send(Message::Close(Some(CloseFrame { code: 4004, reason: "Terminal not found".into() })))
            .await;
        return;
    };
    mgr.resync_alive(&id);
    let gen = session.active_consumer.fetch_add(1, Ordering::SeqCst) + 1;

    // One writer owns the sink; producers queue frames.
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    let reader_task = if replay {
        tokio::spawn(replay_to_ws(session.clone(), gen, cursor, binary, tx.clone()))
    } else {
        tokio::spawn(queue_to_ws(session.clone(), gen, tx.clone()))
    };
    let hb_tx = tx.clone();
    let heartbeat = tokio::spawn(async move {
        loop {
            tokio::time::sleep(HEARTBEAT).await;
            if hb_tx.send(Message::Text(r#"{"type":"ping"}"#.into())).is_err() {
                break;
            }
        }
    });

    while let Some(msg) = stream.next().await {
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(target: LOG, "WS receive error for terminal {id}: {e}");
                break;
            }
        };
        match msg {
            Message::Text(t) => {
                let text = t.as_str();
                if text.is_empty() {
                    continue;
                }
                if text.starts_with('{') {
                    if let Ok(Value::Object(ctrl)) = serde_json::from_str::<Value>(text) {
                        match ctrl.get("type").and_then(Value::as_str) {
                            Some("resize") => {
                                let cols = ctrl.get("cols").cloned().unwrap_or(json!(120));
                                let rows = ctrl.get("rows").cloned().unwrap_or(json!(30));
                                if !mgr.resize_terminal(&id, &cols, &rows) {
                                    let _ = tx.send(Message::Text(r#"{"type":"resize_failed"}"#.into()));
                                }
                                continue;
                            }
                            Some("pong") => continue,
                            _ => {}
                        }
                    }
                }
                if let Some(s) = mgr.get_terminal(&id) {
                    s.stamp_user_input(text);
                }
                mgr.write_pty_async(&id, text).await;
            }
            Message::Binary(b) => {
                if b.is_empty() {
                    continue;
                }
                if let Some(s) = mgr.get_terminal(&id) {
                    s.stamp_user_input(&String::from_utf8_lossy(&b));
                }
                mgr.write_pty_async(&id, &String::from_utf8_lossy(&b)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    reader_task.abort();
    heartbeat.abort();
    drop(tx);
    let _ = writer.await;
}

fn frame(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

/// Event-driven replay: mark-seen BEFORE the snapshot (no lost wake-ups), send,
/// then wait for the next change; the 0.5 s timeout is only a liveness re-check.
async fn replay_to_ws(session: Arc<TerminalSession>, gen: u64, mut cursor: Option<i64>, binary: bool, tx: mpsc::UnboundedSender<Message>) {
    let mut rx = session.changed.subscribe();
    let mut initial = true;
    let mut last_dims = session.dims();
    let current = |s: &TerminalSession| s.active_consumer.load(Ordering::SeqCst) == gen;
    while current(&session) {
        rx.borrow_and_update();
        let snap = session.history.lock().unwrap_or_else(|p| p.into_inner()).snapshot(cursor);
        let boundary = initial || snap.reset;
        if boundary && tx.send(frame(json!({"type": "replay_start", "reset": snap.reset, "truncated": snap.truncated}))).is_err() {
            return;
        }
        if binary {
            for bytes in encode_binary_output_frames(&snap.chunks, REPLAY_FRAME_BYTES) {
                if !current(&session) || tx.send(Message::Binary(bytes.into())).is_err() { return; }
            }
        } else {
            for (seq, data) in coalesce_chunks(&snap.chunks, REPLAY_FRAME_BYTES) {
                if !current(&session) || tx.send(frame(json!({"type": "output", "seq": seq, "data": data}))).is_err() { return; }
            }
        }
        cursor = Some(snap.sequence as i64);
        if boundary && tx.send(frame(json!({"type": "replay_end", "seq": snap.sequence}))).is_err() {
            return;
        }
        let dims = session.dims();
        if dims != last_dims && current(&session) {
            last_dims = dims;
            if tx.send(frame(json!({"type": "resize", "cols": dims.0, "rows": dims.1}))).is_err() {
                return;
            }
        }
        initial = false;
        if !session.is_alive() {
            let _ = tx.send(Message::Text(SESSION_ENDED.into()));
            return;
        }
        let _ = tokio::time::timeout(Duration::from_millis(500), rx.changed()).await;
    }
}

/// Legacy (no `replay=1`) mode: raw text frames from the bounded output queue.
async fn queue_to_ws(session: Arc<TerminalSession>, gen: u64, tx: mpsc::UnboundedSender<Message>) {
    let current = |s: &TerminalSession| s.active_consumer.load(Ordering::SeqCst) == gen;
    while session.is_alive() && current(&session) {
        let item = session.output_queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
        let Some(data) = item else {
            let _ = tokio::time::timeout(Duration::from_millis(500), session.output_notify.notified()).await;
            continue;
        };
        if !current(&session) {
            session.output_queue.lock().unwrap_or_else(|p| p.into_inner()).push_front(data);
            return;
        }
        if tx.send(Message::Text(data.into())).is_err() {
            return;
        }
    }
    if !session.is_alive() {
        let rest: Vec<String> = session.output_queue.lock().unwrap_or_else(|p| p.into_inner()).drain(..).collect();
        for d in rest {
            let _ = tx.send(Message::Text(d.into()));
        }
        let _ = tx.send(Message::Text(SESSION_ENDED.into()));
    }
}

// ------------------------------------------------------------------ /api/browse

const BROWSE_SKIP_DIRS: [&str; 9] = ["node_modules", ".git", "venv", ".venv", "__pycache__", "dist", "build", ".next", "target"];
const BROWSE_MAX_ENTRIES: usize = 2000;

/// pathlib-style string form: Windows forward slashes become backslashes and a
/// trailing separator is dropped (except on a root).
fn norm_path_str(p: &str) -> String {
    let mut s = if cfg!(windows) { p.replace('/', "\\") } else { p.to_string() };
    let sep = if cfg!(windows) { '\\' } else { '/' };
    while s.len() > 1 && s.ends_with(sep) && !(cfg!(windows) && s.len() == 3 && s.as_bytes()[1] == b':') {
        s.pop();
    }
    s
}

fn join_str(parent: &str, name: &str) -> String {
    let sep = if cfg!(windows) { '\\' } else { '/' };
    if parent.ends_with(sep) { format!("{parent}{name}") } else { format!("{parent}{sep}{name}") }
}

/// `(is_git, branch)` from a plain read of `.git/HEAD` (no subprocess).
pub fn git_branch_from_head(dir: &Path) -> (bool, Option<String>) {
    let dot_git = dir.join(".git");
    let head_path = if dot_git.is_dir() {
        dot_git.join("HEAD")
    } else if dot_git.is_file() {
        let Ok(content) = std::fs::read_to_string(&dot_git) else { return (false, None) };
        let content = content.trim();
        if !content.to_lowercase().starts_with("gitdir:") {
            return (true, None);
        }
        let gd = PathBuf::from(content.split_once(':').map(|x| x.1).unwrap_or("").trim());
        let gd = if gd.is_absolute() { gd } else { dir.join(gd) };
        gd.join("HEAD")
    } else {
        return (false, None);
    };
    let Ok(head) = std::fs::read_to_string(&head_path) else { return (true, None) };
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref:") {
        let r = r.trim();
        let b = r.strip_prefix("refs/heads/").unwrap_or(r);
        return (true, (!b.is_empty()).then(|| b.to_string()));
    }
    if !head.is_empty() {
        return (true, Some(head.chars().take(7).collect()));
    }
    (true, None)
}

fn norm_case(p: &str) -> String {
    let s = norm_path_str(p);
    if cfg!(windows) { s.to_lowercase() } else { s }
}

fn browse_entry(dir: &str, live_dirs: &[String]) -> Value {
    let stripped = dir.trim_end_matches(['\\', '/']);
    let base = stripped.rsplit(['\\', '/']).next().unwrap_or("");
    let name = if base.is_empty() || (cfg!(windows) && base.len() == 2 && base.ends_with(':')) { dir.to_string() } else { base.to_string() };
    let mut e = json!({"name": name, "path": dir, "git": false, "branch": null, "dirty": null,
                       "session_count": 0, "entry_count": null, "skipped": false});
    if BROWSE_SKIP_DIRS.contains(&name.as_str()) {
        e["skipped"] = json!(true);
        return e;
    }
    let (git, branch) = git_branch_from_head(Path::new(dir));
    e["git"] = json!(git);
    e["branch"] = json!(branch);
    let base_n = norm_case(dir);
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let count = live_dirs.iter().filter(|wd| {
        let n = norm_case(wd);
        n == base_n || n.starts_with(&format!("{}{sep}", base_n.trim_end_matches(sep)))
    }).count();
    e["session_count"] = json!(count);
    if let Ok(rd) = std::fs::read_dir(dir) {
        e["entry_count"] = json!(rd.count());
    }
    e
}

fn subdirs(parent: &str, filter: impl Fn(&str) -> bool) -> std::io::Result<Vec<String>> {
    let mut out: Vec<String> = std::fs::read_dir(parent)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && filter(n))
        .map(|n| join_str(parent, &n))
        .collect();
    out.sort_by_key(|d| d.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase());
    Ok(out)
}

pub fn browse_blocking(path: &str, live_dirs: &[String]) -> Value {
    let entries = |dirs: &[String]| Value::Array(dirs.iter().map(|d| browse_entry(d, live_dirs)).collect());
    if path.is_empty() {
        let dirs: Vec<String> = if cfg!(windows) {
            (b'A'..=b'Z').map(|c| format!("{}:\\", c as char)).filter(|d| Path::new(d).is_dir()).collect()
        } else {
            vec!["/".into()]
        };
        return json!({"dirs": dirs, "parent": "", "entries": entries(&dirs)});
    }
    let target = norm_path_str(path);
    if !Path::new(&target).is_dir() {
        let tp = Path::new(&target);
        let prefix = tp.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if let Some(parent) = tp.parent().map(|p| p.to_string_lossy().to_string()) {
            let parent = if parent.is_empty() { ".".to_string() } else { parent };
            if Path::new(&parent).is_dir() {
                return match subdirs(&parent, |n| n.to_lowercase().starts_with(&prefix)) {
                    Ok(mut d) => {
                        d.truncate(20);
                        json!({"dirs": d, "parent": parent, "entries": entries(&d)})
                    }
                    Err(_) => json!({"dirs": [], "parent": parent, "entries": []}),
                };
            }
        }
        return json!({"dirs": [], "parent": "", "entries": []});
    }
    match subdirs(&target, |_| true) {
        Ok(mut d) => {
            let truncated = d.len() > BROWSE_MAX_ENTRIES;
            d.truncate(BROWSE_MAX_ENTRIES);
            json!({"dirs": d, "parent": target, "entries": entries(&d), "truncated": truncated})
        }
        Err(_) => json!({"dirs": [], "parent": target, "entries": []}),
    }
}

async fn browse(State(mgr): State<Mgr>, Query(q): Query<HashMap<String, String>>) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    let live: Vec<String> = mgr.all().iter().map(|s| s.working_dir.clone()).filter(|w| !w.is_empty()).collect();
    match tokio::task::spawn_blocking(move || browse_blocking(&path, &live)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_history::BINARY_OUTPUT_TAG;

    #[test]
    fn browse_lists_sorted_with_metadata() {
        let d = tempfile::tempdir().unwrap();
        for n in ["beta", "Alpha", ".hidden", "node_modules", "repo"] {
            std::fs::create_dir(d.path().join(n)).unwrap();
        }
        std::fs::create_dir(d.path().join("repo").join(".git")).unwrap();
        std::fs::write(d.path().join("repo").join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let root = d.path().to_string_lossy().to_string();
        let live = vec![join_str(&root, "repo")];
        let v = browse_blocking(&root, &live);
        let names: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Alpha", "beta", "node_modules", "repo"]);
        assert_eq!(v["truncated"], json!(false));
        let repo = &v["entries"][3];
        assert_eq!(repo["git"], json!(true));
        assert_eq!(repo["branch"], json!("main"));
        assert_eq!(repo["session_count"], json!(1));
        assert_eq!(repo["entry_count"], json!(1));
        assert_eq!(v["entries"][2]["skipped"], json!(true));
        // partial-prefix mode
        let v = browse_blocking(&join_str(&root, "al"), &[]);
        assert_eq!(v["dirs"].as_array().unwrap().len(), 1);
        assert!(v.get("truncated").is_none());
    }

    #[tokio::test]
    async fn replay_to_ws_binary_and_text() {
        let s = Arc::new(TerminalSession::bare("t1", "shell", "/tmp"));
        s.history.lock().unwrap().append("hello 🦀");
        s.active_consumer.store(1, Ordering::SeqCst);
        s.set_alive(false, "test");

        // Binary mode
        let (tx, mut rx) = mpsc::unbounded_channel();
        replay_to_ws(s.clone(), 1, None, true, tx).await;
        let m1 = rx.recv().await.unwrap();
        assert!(matches!(m1, Message::Text(_)));
        let m2 = rx.recv().await.unwrap();
        let bin = match m2 {
            Message::Binary(b) => b,
            _ => panic!("expected binary message"),
        };
        assert_eq!(bin[0], BINARY_OUTPUT_TAG);
        assert_eq!(u64::from_be_bytes(bin[1..9].try_into().unwrap()), 1);
        assert_eq!(&bin[9..], "hello 🦀".as_bytes());
        let m3 = rx.recv().await.unwrap();
        assert!(matches!(m3, Message::Text(_)));
        let m4 = rx.recv().await.unwrap();
        assert!(matches!(m4, Message::Text(_)));

        // Text mode
        let s2 = Arc::new(TerminalSession::bare("t1", "shell", "/tmp"));
        s2.history.lock().unwrap().append("hello 🦀");
        s2.active_consumer.store(1, Ordering::SeqCst);
        s2.set_alive(false, "test");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        replay_to_ws(s2, 1, None, false, tx2).await;
        let m1 = rx2.recv().await.unwrap();
        assert!(matches!(m1, Message::Text(_)));
        let m2 = rx2.recv().await.unwrap();
        let txt = match m2 {
            Message::Text(t) => t,
            _ => panic!("expected text message"),
        };
        let v: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(v["type"], "output");
        assert_eq!(v["seq"], 1);
        assert_eq!(v["data"], "hello 🦀");
        let m3 = rx2.recv().await.unwrap();
        assert!(matches!(m3, Message::Text(_)));
        let m4 = rx2.recv().await.unwrap();
        assert!(matches!(m4, Message::Text(_)));
    }
}
