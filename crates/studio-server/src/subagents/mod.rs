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
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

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

const QWEN_STALE_AFTER_S: f64 = 1800.0;
const QWEN_DEFAULT_MODEL: &str = "Qwen/Qwen4-35B-A3B";
const DESCRIPTION_CHARS: usize = 80;

fn safe_subagent_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn agy_root() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".gemini").join("antigravity-cli")
}

fn orch_home() -> PathBuf {
    if let Ok(v) = std::env::var("ORCH_HOME") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir().unwrap_or_default().join(".orch")
}

fn epoch_to_iso(ts: f64) -> String {
    let t = if ts.is_finite() && ts > 0.0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs_f64(ts)
    } else {
        SystemTime::UNIX_EPOCH
    };
    iso(t)
}

fn compact(text: &str, max_chars: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max_chars).collect()
}

fn agy_transcript_path(root: &Path, cid: &str) -> PathBuf {
    root.join("brain").join(cid).join(".system_generated").join("logs").join("transcript.jsonl")
}

fn parse_agy_time(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis() as f64 / 1000.0);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(dt.timestamp_millis() as f64 / 1000.0);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%:z") {
        return Some(dt.timestamp_millis() as f64 / 1000.0);
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(ndt.and_utc().timestamp_millis() as f64 / 1000.0);
    }
    None
}

fn extract_agy_prompt(content: &str) -> String {
    if let (Some(a), Some(b)) = (content.find("<USER_REQUEST>"), content.find("</USER_REQUEST>")) {
        let start = a + "<USER_REQUEST>".len();
        if start <= b {
            return content[start..b].trim().to_string();
        }
    }
    content.trim().to_string()
}

fn agy_row_has_parent(root: &Path, agent_id: &str) -> bool {
    let db_path = root.join("conversation_summaries.db");
    let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return false;
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    conn.query_row(
        "SELECT 1 FROM conversation_summaries WHERE conversation_id = ?1 AND (parent_conversation_id != '' OR spawner_conversation_id != '')",
        [agent_id],
        |_| Ok(()),
    )
    .is_ok()
}

/// Read-only list of Antigravity in-process subagents (`invoke_subagent`) for `parent_conv_id`.
pub fn list_antigravity_subagents(root: &Path, parent_conv_id: &str, now: Option<f64>) -> Vec<Value> {
    if parent_conv_id.is_empty() {
        return Vec::new();
    }
    let db_path = root.join("conversation_summaries.db");
    if !db_path.is_file() {
        return Vec::new();
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, agent_name, title, preview, status, last_modified_time, not_fully_idle, killed FROM conversation_summaries WHERE parent_conversation_id = ?1 OR spawner_conversation_id = ?1",
    ) else {
        return Vec::new();
    };
    let now = now.unwrap_or_else(|| epoch(SystemTime::now()));
    let Ok(iter) = stmt.query_map([parent_conv_id], |row| {
        Ok((
            row.get::<_, String>(0).unwrap_or_default(),
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, String>(2).unwrap_or_default(),
            row.get::<_, String>(3).unwrap_or_default(),
            row.get::<_, String>(4).unwrap_or_default(),
            row.get::<_, String>(5).ok(),
            row.get::<_, i64>(6).unwrap_or(0),
            row.get::<_, i64>(7).unwrap_or(0),
        ))
    }) else {
        return Vec::new();
    };
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for item in iter.flatten() {
        let (cid, agent_name, title, preview, run_status, ts_raw, not_fully_idle, killed) = item;
        if !safe_subagent_id(&cid) {
            continue;
        }
        let transcript = agy_transcript_path(root, &cid);
        let updated = ts_raw
            .as_deref()
            .and_then(parse_agy_time)
            .or_else(|| mtime(&transcript).map(epoch))
            .or_else(|| mtime(&root.join("conversations").join(format!("{cid}.db"))).map(epoch))
            .unwrap_or(now);
        let status = if killed != 0 {
            "stopped"
        } else if run_status == "CASCADE_RUN_STATUS_RUNNING" || not_fully_idle != 0 {
            if now - updated > STALE_AFTER_S { "stopped" } else { "running" }
        } else {
            "done"
        };
        if status != "running" && now - updated > SHOW_FINISHED_FOR_S {
            continue;
        }
        let need_prompt = title.trim().is_empty() && preview.trim().is_empty();
        let mut model: Option<String> = None;
        let mut prompt: Option<String> = None;
        if transcript.is_file() {
            tail_records(&transcript, |rec| {
                if model.is_none() {
                    model = rec.get("model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                }
                if need_prompt && prompt.is_none() {
                    let src = rec.get("source").and_then(Value::as_str).unwrap_or("");
                    let typ = rec.get("type").and_then(Value::as_str).unwrap_or("");
                    if src == "USER_EXPLICIT" || typ == "USER_INPUT" || typ == "SYSTEM_MESSAGE" {
                        prompt = rec
                            .get("content")
                            .and_then(Value::as_str)
                            .map(extract_agy_prompt)
                            .filter(|s| !s.is_empty());
                    }
                }
                if model.is_some() && (!need_prompt || prompt.is_some()) {
                    Some(())
                } else {
                    None
                }
            });
        }
        let agent_name = agent_name.trim();
        let label = if !title.trim().is_empty() {
            title.trim().to_string()
        } else if !preview.trim().is_empty() {
            preview.trim().to_string()
        } else {
            prompt.unwrap_or_default()
        };
        let description = match (agent_name.is_empty(), label.is_empty()) {
            (false, false) => compact(&format!("{agent_name}: {label}"), DESCRIPTION_CHARS),
            (false, true) => compact(agent_name, DESCRIPTION_CHARS),
            (true, false) => compact(&label, DESCRIPTION_CHARS),
            (true, true) => "Antigravity subagent".to_string(),
        };
        let iso_ts = epoch_to_iso(updated);
        rows.push((
            updated,
            json!({
                "id": cid,
                "agent_type": "antigravity",
                "description": description,
                "model": model,
                "status": status,
                "started_at": iso_ts,
                "updated_at": iso_ts,
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let skip = rows.len().saturating_sub(MAX_PER_SESSION);
    rows.into_iter().skip(skip).map(|(_, v)| v).collect()
}

/// Last `DONE` `MODEL` non-`GENERIC` text entry from an Antigravity subagent transcript.
pub fn antigravity_subagent_report(root: &Path, agent_id: &str) -> Option<Value> {
    if !safe_subagent_id(agent_id) {
        return None;
    }
    let path = agy_transcript_path(root, agent_id);
    let text = tail_records(&path, |rec| {
        if rec.get("status").and_then(Value::as_str) != Some("DONE")
            || rec.get("source").and_then(Value::as_str) != Some("MODEL")
            || rec.get("type").and_then(Value::as_str) == Some("GENERIC")
        {
            return None;
        }
        rec.get("content").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    })?;
    Some(json!({"id": agent_id, "text": text}))
}

fn qwen_default_model(orch_home: &Path) -> String {
    std::fs::read_to_string(orch_home.join("local.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| QWEN_DEFAULT_MODEL.to_string())
}

fn qwen_worker_id(run_id: &str, wid: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(run_id.as_bytes());
    let short: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    let wid_clean: String = wid
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    format!("qwen-{short}-{wid_clean}")
}

fn qwen_run_files(orch_home: &Path, now_wall: Option<f64>) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(orch_home.join("runs")) else { return Vec::new() };
    let max_age = SHOW_FINISHED_FOR_S + 3600.0;
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("orch-") || !name.ends_with(".json") || name == "orch-index.json" || name == "orch-events.json" {
            continue;
        }
        let path = entry.path();
        if let Some(nw) = now_wall {
            if let Some(m) = mtime(&path) {
                if nw - epoch(m) > max_age {
                    continue;
                }
            }
        }
        files.push(path);
    }
    files
}

fn match_orch_pane<'a>(orch: &Value, panes: &'a [(String, String, String, String)]) -> Option<&'a (String, String, String, String)> {
    let session = orch.get("session").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(sid) = session {
        return panes.iter().find(|(id, _, _, _)| id == sid);
    }
    let orch_cwd = orch.get("cwd").and_then(Value::as_str).unwrap_or("");
    if orch_cwd.is_empty() {
        return None;
    }
    panes
        .iter()
        .filter(|(_, cwd, _, _)| !cwd.is_empty() && crate::codex::usage::same_directory(orch_cwd, cwd))
        .max_by_key(|(_, _, harness, state)| {
            let busy = u8::from(state == "busy");
            let hrank = match harness.as_str() {
                "claude-code" => 3u8,
                "antigravity" => 2u8,
                "codex" => 1u8,
                _ => 0u8,
            };
            (busy, hrank)
        })
}

fn collect_qwen_subagents(
    orch_home: &Path,
    panes: &[(String, String, String, String)],
    now: Option<f64>,
) -> (HashMap<String, Vec<Value>>, Vec<Value>) {
    let now_wall = now.is_none().then(|| epoch(SystemTime::now()));
    let now_s = now.unwrap_or_else(|| now_wall.unwrap_or_else(|| epoch(SystemTime::now())));
    let default_model = qwen_default_model(orch_home);
    let mut by_pane: HashMap<String, Vec<(f64, Value)>> = HashMap::new();
    let mut finished_logs = Vec::new();

    for path in qwen_run_files(orch_home, now_wall) {
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else { continue };
        let orch = val.get("orch").unwrap_or(&val);
        let Some(pane) = match_orch_pane(orch, panes) else { continue };
        let run_id = orch
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        let Some(workers) = orch.get("workers").and_then(Value::as_object) else { continue };
        let plan_map: HashMap<&str, &Value> = orch
            .pointer("/plan/workers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|pw| Some((pw.get("id")?.as_str()?, pw)))
            .collect();
        let orch_cwd = orch.get("cwd").and_then(Value::as_str).unwrap_or("");
        let task = orch.get("task").and_then(Value::as_str).unwrap_or("");

        for (wid, w) in workers {
            let plan_w = plan_map.get(wid.as_str()).copied();
            let lane_used = w.get("lane_used").and_then(Value::as_str);
            let plan_lane = plan_w.and_then(|pw| pw.get("lane")).and_then(Value::as_str);
            let t_dispatch = w.get("t_dispatch").and_then(Value::as_f64);
            if lane_used != Some("local") && !(plan_lane == Some("local") && t_dispatch.is_some()) {
                continue;
            }
            let raw_status = w.get("status").and_then(Value::as_str).unwrap_or("");
            let check_exit = w.get("check_exit").and_then(Value::as_i64);
            let t_report = w.get("t_report").and_then(Value::as_f64);
            let started = t_dispatch.or(t_report).unwrap_or(now_s);
            let updated = t_report.unwrap_or(started);
            let status = match raw_status {
                "DISPATCHED" => {
                    if now_s - started > QWEN_STALE_AFTER_S {
                        "stopped"
                    } else {
                        "running"
                    }
                }
                "DONE" => "done",
                "REPORTED" => {
                    if check_exit == Some(0) {
                        "done"
                    } else {
                        "stopped"
                    }
                }
                _ => "stopped",
            };
            if status != "running" && now_s - updated > SHOW_FINISHED_FOR_S {
                continue;
            }
            let id = qwen_worker_id(&run_id, wid);
            let nodes = plan_w
                .and_then(|pw| pw.get("nodes"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","))
                .unwrap_or_default();
            let short_files = plan_w
                .and_then(|pw| pw.get("files"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let tail = if !short_files.is_empty() { short_files.as_str() } else { task };
            let raw_desc = match (!nodes.is_empty(), !tail.is_empty()) {
                (true, true) => format!("{wid} ({nodes}): {tail}"),
                (true, false) => format!("{wid} ({nodes})"),
                (false, true) => format!("{wid}: {tail}"),
                (false, false) => wid.clone(),
            };
            let description = compact(&raw_desc, DESCRIPTION_CHARS);
            let model = w
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| default_model.clone());
            let started_iso = epoch_to_iso(started);
            let updated_iso = epoch_to_iso(updated);
            let row = json!({
                "id": id,
                "agent_type": "qwen",
                "description": description,
                "model": model,
                "status": status,
                "started_at": started_iso,
                "updated_at": updated_iso,
            });
            if status != "running" {
                let notes = w.pointer("/report/notes").and_then(Value::as_str);
                finished_logs.push(json!({
                    "id": format!("qwen:{id}"),
                    "kind": "qwen_local",
                    "parent_session_id": pane.0,
                    "cwd": orch_cwd,
                    "description": description,
                    "model": model,
                    "started": started_iso,
                    "ended": updated_iso,
                    "status": status,
                    "result_preview": notes,
                    "transcript_path": path.to_string_lossy().to_string(),
                }));
            }
            by_pane.entry(pane.0.clone()).or_default().push((started, row));
        }
    }

    let out = by_pane
        .into_iter()
        .map(|(pane_id, mut rows)| {
            rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let skip = rows.len().saturating_sub(MAX_PER_SESSION);
            (pane_id, rows.into_iter().skip(skip).map(|(_, v)| v).collect())
        })
        .collect();
    (out, finished_logs)
}

/// Read-only map of live pane id -> Qwen local-lane worker rows from `orch_home`.
pub fn list_qwen_subagents(
    orch_home: &Path,
    panes: &[(String, String, String, String)],
    now: Option<f64>,
) -> HashMap<String, Vec<Value>> {
    collect_qwen_subagents(orch_home, panes, now).0
}

/// Read-only report for one Qwen local-lane worker from `orch_home`.
pub fn qwen_subagent_report(orch_home: &Path, agent_id: &str) -> Option<Value> {
    if !agent_id.starts_with("qwen-") || !safe_subagent_id(agent_id) {
        return None;
    }
    for path in qwen_run_files(orch_home, None) {
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else { continue };
        let orch = val.get("orch").unwrap_or(&val);
        let run_id = orch
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        let Some(workers) = orch.get("workers").and_then(Value::as_object) else { continue };
        let plan_map: HashMap<&str, &Value> = orch
            .pointer("/plan/workers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|pw| Some((pw.get("id")?.as_str()?, pw)))
            .collect();

        for (wid, w) in workers {
            let plan_w = plan_map.get(wid.as_str()).copied();
            let lane_used = w.get("lane_used").and_then(Value::as_str);
            let plan_lane = plan_w.and_then(|pw| pw.get("lane")).and_then(Value::as_str);
            let t_dispatch = w.get("t_dispatch").and_then(Value::as_f64);
            if lane_used != Some("local") && !(plan_lane == Some("local") && t_dispatch.is_some()) {
                continue;
            }
            if qwen_worker_id(&run_id, wid) != agent_id {
                continue;
            }
            let raw_status = w.get("status").and_then(Value::as_str).unwrap_or("");
            let check_exit = w.get("check_exit").and_then(Value::as_i64);
            let touched = w.get("touched").cloned().unwrap_or_else(|| json!([]));
            let owned_files = plan_w
                .and_then(|pw| pw.get("files"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            if raw_status == "DISPATCHED" {
                let touched_str = touched
                    .as_array()
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                    .unwrap_or_default();
                let mut text = format!("Running on local Qwen lane — owned files: {owned_files}");
                if !touched_str.is_empty() {
                    text.push_str(&format!("\nTouched: {touched_str}"));
                }
                return Some(json!({
                    "id": agent_id,
                    "status": raw_status,
                    "files": owned_files,
                    "touched": touched,
                    "notes": Value::Null,
                    "check_exit": check_exit,
                    "text": text,
                }));
            }
            let files = w
                .pointer("/report/files")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or(owned_files);
            let notes = w.pointer("/report/notes").and_then(Value::as_str).unwrap_or("");
            let mut lines = vec![format!("Status: {raw_status}")];
            if !files.is_empty() {
                lines.push(format!("Files: {files}"));
            }
            if let Some(code) = check_exit {
                lines.push(format!("Check exit: {code}"));
            }
            if !notes.is_empty() {
                lines.push(notes.to_string());
            }
            return Some(json!({
                "id": agent_id,
                "status": raw_status,
                "files": files,
                "notes": if notes.is_empty() { Value::Null } else { json!(notes) },
                "check_exit": check_exit,
                "text": lines.join("\n"),
            }));
        }
    }
    None
}

/// `{terminal_id: [rows]}` for every live session that has any: Claude Code,
/// Antigravity, Qwen local-lane, and headless CLI runs led by any pane.
/// BLOCKING (lists dirs, reads DBs & transcript tails): call from `spawn_blocking`.
pub fn snapshot(mgr: &PtyManager) -> Value {
    let mut out = serde_json::Map::new();
    let sessions = mgr.all();
    let agy = agy_root();
    let mut claimed_agy = HashSet::new();
    let mut panes: Vec<(String, String, String, String)> = Vec::new();
    let mut titles: HashMap<String, String> = HashMap::new();

    for s in &sessions {
        if !s.is_alive() {
            continue;
        }
        let title = s.meta.lock().unwrap_or_else(|p| p.into_inner()).name.clone();
        titles.insert(s.id.clone(), title.clone());
        panes.push((s.id.clone(), s.working_dir.clone(), s.harness.clone(), s.activity_state().to_string()));

        if s.harness == "claude-code" {
            let path = mgr.get_jsonl_path(s);
            let rows = list_subagents(path.as_deref(), None);
            log_finished(&rows, path.as_deref(), &s.id, &title, &s.working_dir);
            if !rows.is_empty() {
                out.insert(s.id.clone(), Value::Array(rows));
            }
        } else if s.harness == "antigravity" {
            let expected = s.meta.lock().ok().and_then(|m| m.antigravity_session_id.clone());
            if let Some((cid, _)) = crate::antigravity::discover_conversation(&agy, &s.working_dir, &s.created_at, expected.as_deref(), &claimed_agy) {
                claimed_agy.insert(cid.clone());
                let rows = list_antigravity_subagents(&agy, &cid, None);
                log_finished_antigravity(&agy, &rows, &s.id, &title, &s.working_dir);
                if !rows.is_empty() {
                    if let Value::Array(a) = out.entry(s.id.clone()).or_insert_with(|| json!([])) {
                        a.extend(rows);
                    }
                }
            }
        }
    }

    let (qwen_rows, qwen_logs) = collect_qwen_subagents(&orch_home(), &panes, None);
    for (pane, rows) in qwen_rows {
        if let Value::Array(a) = out.entry(pane).or_insert_with(|| json!([])) {
            a.extend(rows);
        }
    }
    for mut entry in qwen_logs {
        let Some(log_id) = entry["id"].as_str() else { continue };
        if !crate::runlog::wants(log_id) {
            continue;
        }
        let parent_title = entry["parent_session_id"].as_str().and_then(|id| titles.get(id)).cloned().unwrap_or_default();
        entry["parent_title"] = json!(parent_title);
        crate::runlog::record(entry);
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

/// Index each finished/stopped Antigravity subagent row in the persistent run log, once per run.
fn log_finished_antigravity(agy: &Path, rows: &[Value], session: &str, title: &str, cwd: &str) {
    for r in rows {
        let (Some(cid), Some(status)) = (
            r["id"].as_str().filter(|id| safe_subagent_id(id)),
            r["status"].as_str().filter(|s| *s != "running"),
        ) else {
            continue;
        };
        let log_id = format!("antigravity:{cid}");
        if !crate::runlog::wants(&log_id) {
            continue;
        }
        let result_preview = antigravity_subagent_report(agy, cid).and_then(|v| v["text"].as_str().map(str::to_string));
        let transcript_path = Some(agy_transcript_path(agy, cid).to_string_lossy().to_string());
        crate::runlog::record(json!({
            "id": log_id, "kind": "antigravity_agent", "parent_session_id": session, "parent_title": title, "cwd": cwd,
            "description": r["description"], "model": r["model"], "started": r["started_at"], "ended": r["updated_at"],
            "status": status, "result_preview": result_preview, "transcript_path": transcript_path,
        }));
    }
}

/// `{"id", "text"}` for one subagent, or None for an unknown terminal. Shared by
/// the desktop route and Remote v1. `require_known` also answers None for an
/// invalid id (the traversal guard) or a transcript that does not exist;
/// the desktop route keeps its 200-with-null. BLOCKING.
pub fn subagent_report(mgr: &PtyManager, terminal_id: &str, agent_id: &str, require_known: bool) -> Option<Value> {
    let session = mgr.get_terminal(terminal_id)?;
    if let Some(run) = codex_exec::report(terminal_id, agent_id) {
        return Some(run);
    }
    if agent_id.starts_with("qwen-") {
        if let Some(rep) = qwen_subagent_report(&orch_home(), agent_id) {
            return Some(rep);
        }
    }
    let agy = agy_root();
    if session.harness == "antigravity" || (safe_subagent_id(agent_id) && agy_row_has_parent(&agy, agent_id)) {
        if let Some(rep) = antigravity_subagent_report(&agy, agent_id) {
            return Some(rep);
        }
    }
    let path = mgr.get_jsonl_path(&session);
    if require_known {
        if !safe_subagent_id(agent_id) {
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
