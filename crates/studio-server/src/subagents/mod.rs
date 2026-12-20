//! Read-only view of Claude Code's IN-PROCESS subagents (`web/subagent_watch.py`)
//! plus `GET /api/subagents` and `GET /api/terminals/{id}/subagents/{agent_id}`.
//!
//! Layout on disk (measured against Claude Code 2.1.283):
//!
//! ```text
//! ~/.claude/projects/<proj>/<session-id>.jsonl
//! ~/.claude/projects/<proj>/<session-id>/subagents/agent-<id>.meta.json
//! ~/.claude/projects/<proj>/<session-id>/subagents/agent-<id>.jsonl
//! ```
//!
//! `codex exec` runs a pane leads have no such directory; [`codex_exec`] finds
//! them by process lineage and lists them in the same rows (`agent_type: "codex"`).
//!
//! OBSERVE ONLY: nothing here writes, removes or signals anything.
//!
//! WIRING: `subagents::router(mgr.clone())`. Remote v1 reuses
//! `subagent_report(&mgr, terminal_id, agent_id, true)` and `snapshot(&mgr)`.

use axum::{
    extract::{Path as UrlPath, State},
    middleware,
    response::Response,
    routing::get,
    Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use crate::agents::json_resp;
use crate::pty_manager::PtyManager;

mod codex_exec;

pub const TAIL_BYTES: u64 = 64 * 1024;
/// Windows a tail read grows through. Measured 2026-10-01: a trailing "attachment"
/// record was ~65 KB on its own, so a single 64 KB tail started mid-line, parsed
/// nothing and reported a FINISHED agent as running.
const TAIL_WINDOWS: [u64; 3] = [TAIL_BYTES, 512 * 1024, 4 * 1024 * 1024];
/// No write for 10 min and not finished -> "stopped".
pub const STALE_AFTER_S: f64 = 600.0;
/// Finished agents stay listed for 30 min.
pub const SHOW_FINISHED_FOR_S: f64 = 1800.0;
pub const MAX_PER_SESSION: usize = 12;

type CacheKey = (SystemTime, u64);
static CACHE: LazyLock<Mutex<HashMap<PathBuf, (CacheKey, &'static str)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// `<jsonl minus .jsonl>/subagents` when that directory exists.
pub fn subagents_dir(jsonl_path: Option<&Path>) -> Option<PathBuf> {
    let p = jsonl_path?.to_str()?;
    let stem = p.strip_suffix(".jsonl")?;
    let d = PathBuf::from(stem).join("subagents");
    d.is_dir().then_some(d)
}

/// Walk complete records from the END of a JSONL file, newest first, widening the
/// read window until `want` returns `Some` or the whole file has been read. A
/// window that starts mid-line drops that first (partial) line.
fn tail_records<T>(path: &Path, mut want: impl FnMut(&Value) -> Option<T>) -> Option<T> {
    let size = std::fs::metadata(path).ok()?.len();
    let mut windows: Vec<u64> = TAIL_WINDOWS.to_vec();
    windows.push(size);
    for window in windows {
        let start = size.saturating_sub(window);
        let mut f = std::fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut data = Vec::new();
        f.read_to_end(&mut data).ok()?;
        let text = String::from_utf8_lossy(&data);
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0); // partial
        }
        for line in lines.iter().rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
            if let Some(v) = want(&rec) {
                return Some(v);
            }
        }
        if start == 0 {
            return None;
        }
    }
    None
}

/// True when the transcript ends on an assistant `end_turn`. Attachment records
/// (reminders) interleave and never decide the state.
fn finished(path: &Path) -> bool {
    tail_records(path, |rec| {
        let kind = rec.get("type").and_then(Value::as_str);
        if kind == Some("attachment") {
            return None;
        }
        if kind != Some("assistant") {
            return Some(false);
        }
        Some(rec.pointer("/message/stop_reason").and_then(Value::as_str) == Some("end_turn"))
    })
    .unwrap_or(false)
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn epoch(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn status_of(path: &Path, now: f64) -> &'static str {
    let Ok(md) = std::fs::metadata(path) else { return "stopped" };
    let Ok(m) = md.modified() else { return "stopped" };
    let key = (m, md.len());
    let cached = CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(path).filter(|(k, _)| *k == key).map(|(_, s)| *s);
    let base = match cached {
        Some(s) => s,
        None => {
            let s = if finished(path) { "done" } else { "running" };
            CACHE.lock().unwrap_or_else(|p| p.into_inner()).insert(path.to_path_buf(), (key, s));
            s
        }
    };
    if base == "running" && now - epoch(m) > STALE_AFTER_S {
        "stopped"
    } else {
        base
    }
}

/// `datetime.fromtimestamp(ts, tz=utc).isoformat()`.
fn iso(t: SystemTime) -> String {
    crate::pty_manager::utc_isoformat(t)
}

/// Rows for one session, oldest first; running ones always, finished ones for
/// `SHOW_FINISHED_FOR_S`. Never panics: a missing or unreadable dir is empty.
pub fn list_subagents(jsonl_path: Option<&Path>, now: Option<f64>) -> Vec<Value> {
    let Some(dir) = subagents_dir(jsonl_path) else { return Vec::new() };
    let now = now.unwrap_or_else(|| epoch(SystemTime::now()));
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(agent_id) = name.strip_prefix("agent-").and_then(|n| n.strip_suffix(".meta.json")) else { continue };
        let meta_path = e.path();
        let transcript = dir.join(format!("agent-{agent_id}.jsonl"));
        let Ok(meta) = std::fs::read_to_string(&meta_path).map_err(|_| ()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| ())) else {
            continue;
        };
        let Some(started) = mtime(&meta_path) else { continue };
        let updated = mtime(&transcript).unwrap_or(started);
        let status = if transcript.exists() { status_of(&transcript, now) } else { "running" };
        if status != "running" && now - epoch(updated) > SHOW_FINISHED_FOR_S {
            continue;
        }
        let s = |k: &str| meta.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
        rows.push((
            epoch(started),
            json!({
                "id": agent_id,
                "agent_type": s("agentType").unwrap_or_else(|| "general-purpose".into()),
                "description": s("description").unwrap_or_default(),
                "model": s("model"),
                "status": status,
                "started_at": iso(started),
                "updated_at": iso(updated),
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let skip = rows.len().saturating_sub(MAX_PER_SESSION);
    rows.into_iter().skip(skip).map(|(_, v)| v).collect()
}

/// The agent's last assistant text (its report, once done).
pub fn latest_text(jsonl_path: Option<&Path>, agent_id: &str) -> Option<String> {
    let dir = subagents_dir(jsonl_path)?;
    if agent_id.is_empty() || !agent_id.chars().all(char::is_alphanumeric) {
        return None;
    }
    let path = dir.join(format!("agent-{agent_id}.jsonl"));
    tail_records(&path, |rec| {
        if rec.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let parts: Vec<&str> = rec
            .pointer("/message/content")
            .and_then(Value::as_array)
            .map(|c| c.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).filter(|t| !t.is_empty()).collect())
            .unwrap_or_default();
        let joined = parts.join("\n").trim().to_string();
        (!joined.is_empty()).then_some(joined)
    })
}

/// `{terminal_id: [rows]}` for every live session that has any: a Claude Code
/// session's own agents, then the `codex exec` runs any pane leads.
/// BLOCKING (lists dirs, reads transcript tails): call from `spawn_blocking`.
pub fn snapshot(mgr: &PtyManager) -> Value {
    let mut out = serde_json::Map::new();
    for s in mgr.all() {
        if !s.is_alive() || s.harness != "claude-code" {
            continue;
        }
        let path = mgr.get_jsonl_path(&s);
        let rows = list_subagents(path.as_deref(), None);
        log_finished(&rows, path.as_deref(), &s.id, &s.meta.lock().unwrap_or_else(|p| p.into_inner()).name, &s.working_dir);
        if !rows.is_empty() {
            out.insert(s.id.clone(), Value::Array(rows));
        }
    }
    for (pane, rows) in codex_exec::rows() {
        if let Value::Array(a) = out.entry(pane).or_insert_with(|| json!([])) {
            a.extend(rows);
        }
    }
    Value::Object(out)
}

/// Index each finished/stopped row in the persistent run log, once per run (the log dedupes by id).
fn log_finished(rows: &[Value], jsonl: Option<&Path>, session: &str, title: &str, cwd: &str) {
    for r in rows {
        let (Some(id), Some(status)) = (r["id"].as_str(), r["status"].as_str().filter(|s| *s != "running")) else { continue };
        let log_id = format!("claude:{id}");
        if !crate::runlog::wants(&log_id) {
            continue;
        }
        let transcript = subagents_dir(jsonl).map(|d| d.join(format!("agent-{id}.jsonl")).to_string_lossy().to_string());
        let ended = r["updated_at"].clone();
        crate::runlog::record(json!({
            "id": log_id, "kind": "claude_agent", "parent_session_id": session, "parent_title": title, "cwd": cwd,
            "description": r["description"], "model": r["model"], "started": r["started_at"], "ended": ended,
            "status": status, "result_preview": latest_text(jsonl, id), "transcript_path": transcript,
        }));
    }
}

/// `{"id", "text"}` for one subagent, or None for an unknown terminal. Shared by
/// the desktop route and Remote v1. `require_known` also answers None for a
/// non-alphanumeric id (the traversal guard) or a transcript that does not exist;
/// the desktop route keeps its 200-with-null. BLOCKING.
pub fn subagent_report(mgr: &PtyManager, terminal_id: &str, agent_id: &str, require_known: bool) -> Option<Value> {
    let session = mgr.get_terminal(terminal_id)?;
    if let Some(run) = codex_exec::report(terminal_id, agent_id) {
        return Some(run);
    }
    let path = mgr.get_jsonl_path(&session);
    if require_known {
        if agent_id.is_empty() || !agent_id.chars().all(char::is_alphanumeric) {
            return None;
        }
        let dir = subagents_dir(path.as_deref())?;
        if !dir.join(format!("agent-{agent_id}.jsonl")).is_file() {
            return None;
        }
    }
    let text = latest_text(path.as_deref(), agent_id);
    Some(json!({"id": agent_id, "text": text}))
}

pub fn router(mgr: Arc<PtyManager>) -> Router {
    codex_exec::start(mgr.clone());
    Router::new()
        .route("/api/subagents", get(list_route))
        .route("/api/terminals/{terminal_id}/subagents/{agent_id}", get(report_route))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(mgr)
}

async fn list_route(State(mgr): State<Arc<PtyManager>>) -> Response {
    let snap = tokio::task::spawn_blocking(move || snapshot(&mgr)).await.unwrap_or_else(|_| json!({}));
    json_resp(200, json!({"subagents": snap}))
}

async fn report_route(State(mgr): State<Arc<PtyManager>>, UrlPath((terminal_id, agent_id)): UrlPath<(String, String)>) -> Response {
    let report = tokio::task::spawn_blocking(move || subagent_report(&mgr, &terminal_id, &agent_id, false)).await.unwrap_or(None);
    match report {
        Some(b) => json_resp(200, b),
        None => json_resp(404, json!({"error": "Terminal not found"})),
    }
}

#[cfg(test)]
mod tests;
