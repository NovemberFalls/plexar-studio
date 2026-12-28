//! Per-session read routes and Claude transcript history (contract
//! server-routes.md s3 and s6): output, messages (+SSE stream), export,
//! workflows, usage, Codex transcript, subagents, awareness, history.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path as UrlPath, Query, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};

use crate::pty_manager::{PtyManager, TerminalSession};
use crate::transcripts;
use crate::usage::UsageTracker;

pub struct SessionApi {
    pub mgr: Arc<PtyManager>,
    pub tracker: Option<Arc<UsageTracker>>,
    pub home: PathBuf,
    /// Codex rollout binding (usage + native transcript).
    pub codex: Arc<crate::codex_bind::CodexBinder>,
    /// Antigravity conversation binding (usage + native transcript).
    pub antigravity: Arc<crate::antigravity::AntigravityBinder>,
}

type St = Arc<SessionApi>;

pub fn router(api: St) -> Router {
    Router::new()
        .route("/api/terminals/{id}/output", get(output))
        .route("/api/terminals/{id}/messages", get(messages))
        .route("/api/terminals/{id}/messages/stream", get(stream))
        .route("/api/terminals/{id}/export", get(export))
        .route("/api/terminals/{id}/workflows", get(workflows))
        .route("/api/terminals/{id}/usage", get(usage))
        .route("/api/terminals/{id}/transcript", get(codex_transcript))
        .route("/api/awareness", get(awareness))
        .route("/api/history", get(history))
        .route("/api/history/{session_id}/messages", get(history_messages))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

fn not_found() -> Response {
    err(StatusCode::NOT_FOUND, "Terminal not found")
}

/// FastAPI's 422 for a typed query value that does not parse.
pub fn int_422(name: &str, input: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [{"type": "int_parsing", "loc": ["query", name],
            "msg": "Input should be a valid integer, unable to parse string as an integer", "input": input}]})),
    )
        .into_response()
}

/// `int` query param with a default; Err is the 422 response.
pub fn int_param(q: &HashMap<String, String>, name: &str, default: Option<i64>) -> Result<Option<i64>, Response> {
    match q.get(name) {
        None => Ok(default),
        Some(s) => s.trim().parse::<i64>().map(Some).map_err(|_| int_422(name, s)),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn jsonl_of(api: &St, s: &Arc<TerminalSession>) -> Option<PathBuf> {
    let (m, s) = (api.mgr.clone(), s.clone());
    blocking(move || m.get_jsonl_path(&s)).await.flatten()
}

async fn output(State(api): State<St>, UrlPath(id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let since = match int_param(&q, "since", Some(0)) {
        Ok(v) => v.unwrap_or(0),
        Err(r) => return r,
    };
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    let (lines, state, ctx) = {
        let t = s.tracker.lock().unwrap_or_else(|p| p.into_inner());
        (t.output_lines.iter().cloned().collect::<Vec<_>>(), t.state, t.context_percent())
    };
    let total = lines.len() as i64;
    // Python list slicing: lines[since:] for since > 0 (a negative since is "all").
    let sliced: Vec<String> = if since > 0 { lines.into_iter().skip(since as usize).collect() } else { lines };
    Json(json!({"terminal_id": id, "lines": sliced, "total_lines": total, "activity_state": state, "context_percent": ctx})).into_response()
}

async fn messages(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    if s.harness == "antigravity" {
        let (m, agy, s2) = (api.mgr.clone(), api.antigravity.clone(), s.clone());
        let body = blocking(move || agy.desktop_messages(&m, &s2))
            .await
            .unwrap_or_else(|| json!({"messages": [], "jsonl_path": null}));
        return Json(body).into_response();
    }
    let Some(path) = jsonl_of(&api, &s).await else {
        return Json(json!({"messages": [], "jsonl_path": null})).into_response();
    };
    let p2 = path.clone();
    let msgs = blocking(move || transcripts::read_all_messages(&p2)).await.unwrap_or_default();
    let sid = s.meta.lock().unwrap_or_else(|p| p.into_inner()).claude_session_id.clone();
    Json(json!({"messages": msgs, "jsonl_path": path.to_string_lossy(), "claude_session_id": sid})).into_response()
}

const TAIL_POLL: Duration = Duration::from_millis(300);

async fn stream(State(api): State<St>, UrlPath(id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let from_beginning = q.get("from_beginning").map(|v| v.to_lowercase() == "true").unwrap_or(true);
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    let Some(path) = jsonl_of(&api, &s).await else {
        return err(StatusCode::NOT_FOUND, "No JSONL path available");
    };
    // state: (path, offset or None until the file exists, pending messages, wait count)
    let init: (PathBuf, Option<u64>, std::collections::VecDeque<Value>, u32) = (path, None, Default::default(), 0);
    let events = futures_util::stream::unfold(init, move |(path, mut offset, mut pending, mut waits)| async move {
        loop {
            if let Some(m) = pending.pop_front() {
                let ev = Event::default().data(m.to_string());
                return Some((Ok::<Event, std::convert::Infallible>(ev), (path, offset, pending, waits)));
            }
            if offset.is_none() {
                let p = path.clone();
                let exists = blocking(move || p.exists()).await.unwrap_or(false);
                if !exists {
                    waits += 1;
                    if waits > 100 {
                        tracing::warn!(target: "studio.server", "JSONL file never appeared: {}", path.display());
                        return None;
                    }
                    tokio::time::sleep(TAIL_POLL).await;
                    continue;
                }
                offset = Some(if from_beginning {
                    0
                } else {
                    let p = path.clone();
                    blocking(move || transcripts::file_len(&p)).await.unwrap_or(0)
                });
                continue;
            }
            let (p, off) = (path.clone(), offset.unwrap_or(0));
            let (msgs, new_off) = blocking(move || transcripts::read_new_messages(&p, off)).await.unwrap_or((Vec::new(), off));
            offset = Some(new_off);
            if msgs.is_empty() {
                tokio::time::sleep(TAIL_POLL).await;
            } else {
                pending.extend(msgs);
            }
        }
    });
    let mut resp = Sse::new(events).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

async fn export(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    let Some(path) = jsonl_of(&api, &s).await else {
        return err(StatusCode::NOT_FOUND, "No conversation to export yet");
    };
    let (name, model) = {
        let m = s.meta.lock().unwrap_or_else(|p| p.into_inner());
        (m.name.clone(), m.model.clone())
    };
    let workdir = s.working_dir.clone();
    let now = chrono::Utc::now();
    let stamp = now.format("%Y-%m-%d %H:%M UTC").to_string();
    let n2 = name.clone();
    let md = blocking(move || transcripts::render_markdown_export(&n2, &model, &workdir, &transcripts::read_all_messages(&path), &stamp))
        .await
        .unwrap_or_default();
    let filename = format!("{}-{}.md", transcripts::sanitize_export_filename(&name), now.format("%Y%m%d-%H%M"));
    let mut resp = md.into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/markdown; charset=utf-8"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

async fn workflows(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    let Some(path) = jsonl_of(&api, &s).await else {
        return Json(json!({"workflows": []})).into_response();
    };
    let w = blocking(move || transcripts::recent_workflows(&path)).await.unwrap_or_default();
    Json(json!({"workflows": w})).into_response()
}

/// Until the Codex rollout reader (codex_usage.py) is ported, a Codex pane's
/// usage is the honest "not available" shape `refresh_codex_usage` returns
/// before a rollout is bound.
pub fn codex_usage_unavailable() -> Value {
    json!({"usage_available": false, "total_tokens": null, "est_cost_usd": null,
        "context_percent": null, "context_tokens": null, "context_window": null})
}

async fn usage(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(s) = api.mgr.get_terminal(&id) else { return not_found() };
    if s.harness == "codex" {
        let (mgr, codex, tracker) = (api.mgr.clone(), api.codex.clone(), api.tracker.clone());
        let body = blocking(move || codex.refresh(&mgr, &s, tracker.as_deref())).await.unwrap_or_else(codex_usage_unavailable);
        return Json(body).into_response();
    }
    let agy_info = if s.harness == "antigravity" {
        let (mgr, agy, tracker, s2) = (api.mgr.clone(), api.antigravity.clone(), api.tracker.clone(), s.clone());
        blocking(move || agy.refresh(&mgr, &s2, tracker.as_deref())).await
    } else {
        None
    };
    let Some(tracker) = api.tracker.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"reachable": false}))).into_response();
    };
    let effort = s.meta.lock().unwrap_or_else(|p| p.into_inner()).effort.clone();
    let id2 = id.clone();
    let mut summary = blocking(move || tracker.session_summary(&id2)).await.unwrap_or(Value::Null);
    if let Value::Object(m) = &mut summary {
        m.insert("effort".into(), if effort.is_empty() { Value::Null } else { json!(effort) });
        if let Some(Value::Object(info)) = agy_info {
            for k in ["context_percent", "context_tokens", "context_window", "live_model", "conversation_id"] {
                if let Some(v) = info.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
        }
    }
    Json(summary).into_response()
}

async fn codex_transcript(State(api): State<St>, UrlPath(id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = int_param(&q, "before", None) {
        return r;
    }
    if let Err(r) = int_param(&q, "limit", Some(50)) {
        return r;
    }
    let detail = q.get("detail").map(String::as_str).unwrap_or("messages");
    if detail != "messages" && detail != "full" {
        return err(StatusCode::BAD_REQUEST, "detail must be messages or full");
    }
    let s = match api.mgr.get_terminal(&id) {
        Some(s) if s.harness == "codex" => s,
        _ => return err(StatusCode::NOT_FOUND, "Codex terminal not found"),
    };
    let before = q.get("before").and_then(|v| v.trim().parse::<i64>().ok());
    let limit = q.get("limit").and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(50);
    let detail = detail.to_string();
    let (mgr, codex, tracker) = (api.mgr.clone(), api.codex.clone(), api.tracker.clone());
    let body = blocking(move || codex.transcript(&mgr, &s, tracker.as_deref(), before, limit, &detail))
        .await
        .unwrap_or_else(|| json!({"messages": [], "before": null, "has_more": false, "available": false}));
    Json(body).into_response()
}

// /api/subagents and /api/terminals/{id}/subagents/{agent_id} are served by
// `crate::subagents::router` (one owner per path).

async fn awareness(State(api): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let workdir = q.get("workdir").cloned().unwrap_or_default();
    if workdir.is_empty() {
        return err(StatusCode::BAD_REQUEST, "workdir parameter required");
    }
    let home = api.home.clone();
    Json(blocking(move || transcripts::awareness(&home, &workdir)).await.unwrap_or(Value::Null)).into_response()
}

async fn history(State(api): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let workdir = q.get("workdir").cloned().unwrap_or_default();
    let home = api.home.clone();
    let sessions = blocking(move || transcripts::history_sessions(&home, &workdir)).await.unwrap_or_default();
    Json(json!({"sessions": sessions})).into_response()
}

async fn history_messages(State(api): State<St>, UrlPath(session_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let workdir = q.get("workdir").cloned().unwrap_or_default();
    if workdir.is_empty() {
        return err(StatusCode::BAD_REQUEST, "workdir parameter required");
    }
    let missing = || err(StatusCode::NOT_FOUND, &format!("Session file not found: {session_id}"));
    if !transcripts::safe_session_id(&session_id) {
        return missing();
    }
    let path = api.home.join(".claude").join("projects").join(crate::jsonl_discovery::claude_project_id(&workdir)).join(format!("{session_id}.jsonl"));
    let p2 = path.clone();
    if !blocking(move || p2.is_file()).await.unwrap_or(false) {
        return missing();
    }
    let msgs = blocking(move || transcripts::read_all_messages(&path)).await.unwrap_or_default();
    Json(json!({"session_id": session_id, "messages": msgs})).into_response()
}
