//! Claude Code transcript readers (port of `web/jsonl_watcher.py`'s message
//! parser + `workflow_calls`, `web/subagent_watch.py`, and the history scan in
//! `web/server.py`). Every function here is BLOCKING (disk I/O): call it from
//! `spawn_blocking`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Map, Value};

use crate::m3_support::{iso, lock, round_to};

const LOG: &str = "studio.server";
const SKIP_TYPES: [&str; 2] = ["queue-operation", "last-prompt"];

// ------------------------------------------------------------------ python-ish helpers

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(value)` for the JSON shapes a transcript can carry.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn get_str<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

// ------------------------------------------------------------------ message parser

fn summarize_tool_input(input: Option<&Value>) -> Value {
    let mut out = Map::new();
    if let Some(Value::Object(m)) = input {
        for (k, v) in m {
            match v {
                Value::String(s) if s.chars().count() > 200 => {
                    out.insert(k.clone(), Value::String(format!("{}...", take_chars(s, 200))));
                }
                other => {
                    out.insert(k.clone(), other.clone());
                }
            }
        }
    }
    Value::Object(out)
}

/// `parse_jsonl_entry`: one transcript line -> a chat-renderable message, or None.
pub fn parse_jsonl_entry(line: &str) -> Option<Value> {
    let obj: Map<String, Value> = match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(o)) => o,
        _ => return None,
    };
    let entry_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if SKIP_TYPES.contains(&entry_type) {
        return None;
    }
    let empty = Map::new();
    let msg = obj.get("message").and_then(Value::as_object).unwrap_or(&empty);
    let uuid = obj.get("uuid").filter(|v| truthy(Some(v)))?.clone();
    let timestamp = obj.get("timestamp").cloned().unwrap_or(Value::Null);
    let parent = obj.get("parentUuid").cloned().unwrap_or(Value::Null);

    match entry_type {
        "user" => match msg.get("content") {
            None => Some(json!({"id": uuid, "type": "user", "role": "user",
                "content": [{"type": "text", "text": ""}], "timestamp": timestamp, "parentId": parent})),
            Some(Value::String(s)) => Some(json!({"id": uuid, "type": "user", "role": "user",
                "content": [{"type": "text", "text": s}], "timestamp": timestamp, "parentId": parent})),
            Some(Value::Array(blocks)) => {
                let has_result = blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
                if !has_result {
                    return None;
                }
                let mut out = Vec::new();
                for b in blocks.iter().filter_map(Value::as_object) {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let content = match b.get("content") {
                        None => String::new(),
                        Some(Value::Array(parts)) => parts
                            .iter()
                            .filter_map(Value::as_object)
                            .map(|p| p.get("text").map(py_str).unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Some(other) => py_str(other),
                    };
                    out.push(json!({
                        "type": "tool_result",
                        "tool_use_id": b.get("tool_use_id").cloned().unwrap_or(Value::Null),
                        "content": take_chars(&content, 2000),
                        "is_error": b.get("is_error").cloned().unwrap_or(Value::Bool(false)),
                    }));
                }
                Some(json!({"id": uuid, "type": "tool_result", "role": "user", "content": out,
                    "timestamp": timestamp, "parentId": parent}))
            }
            Some(_) => None,
        },
        "assistant" => {
            let Some(Value::Array(content)) = msg.get("content") else { return None };
            let mut blocks = Vec::new();
            for b in content.iter().filter_map(Value::as_object) {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").filter(|v| truthy(Some(v))) {
                            blocks.push(json!({"type": "text", "text": t}));
                        }
                    }
                    Some("tool_use") => blocks.push(json!({
                        "type": "tool_use",
                        "tool_name": b.get("name").cloned().unwrap_or(json!("unknown")),
                        "tool_id": b.get("id").cloned().unwrap_or(json!("")),
                        "input": summarize_tool_input(b.get("input")),
                    })),
                    Some("thinking") => {
                        if let Some(Value::String(t)) = b.get("thinking") {
                            if !t.is_empty() {
                                blocks.push(json!({"type": "thinking", "text": take_chars(t, 1000)}));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if blocks.is_empty() {
                return None;
            }
            Some(json!({"id": uuid, "type": "assistant", "role": "assistant", "content": blocks,
                "timestamp": timestamp, "parentId": parent,
                "model": msg.get("model").cloned().unwrap_or(Value::Null),
                "stop_reason": msg.get("stop_reason").cloned().unwrap_or(Value::Null)}))
        }
        "system" => {
            let text = match msg.get("content") {
                None => String::new(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                    .map(|p| p.get("text").map(py_str).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n"),
                Some(other) => py_str(other),
            };
            Some(json!({"id": uuid, "type": "system", "role": "system",
                "content": [{"type": "text", "text": take_chars(&text, 500)}],
                "timestamp": timestamp, "parentId": parent}))
        }
        _ => None,
    }
}

fn parse_lines(text: &str, out: &mut Vec<Value>) {
    for line in text.split('\n') {
        let line = line.trim();
        if !line.is_empty() {
            if let Some(e) = parse_jsonl_entry(line) {
                out.push(e);
            }
        }
    }
}

/// `read_all_messages`.
pub fn read_all_messages(path: &Path) -> Vec<Value> {
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let mut out = Vec::new();
    parse_lines(&String::from_utf8_lossy(&bytes), &mut out);
    out
}

/// Incremental tail for the SSE stream: parses only COMPLETE lines appended
/// since `offset` and returns the new offset. (Python re-read a trailing
/// partial line and lost it; this keeps it for the next poll.)
pub fn read_new_messages(path: &Path, offset: u64) -> (Vec<Value>, u64) {
    let mut out = Vec::new();
    let Ok(mut f) = std::fs::File::open(path) else { return (out, offset) };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return (out, offset) };
    let offset = if len < offset { 0 } else { offset };
    if len == offset || f.seek(SeekFrom::Start(offset)).is_err() {
        return (out, offset);
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return (out, offset);
    }
    let Some(cut) = buf.iter().rposition(|b| *b == b'\n') else { return (out, offset) };
    parse_lines(&String::from_utf8_lossy(&buf[..=cut]), &mut out);
    (out, offset + cut as u64 + 1)
}

pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

// ------------------------------------------------------------------ workflows (R-193 incremental)

#[derive(Default)]
struct WorkflowScan {
    offset: u64,
    uses: Vec<Map<String, Value>>,
    results: HashMap<String, (Value, Value)>,
}

static WORKFLOW_SCANS: Mutex<Vec<(PathBuf, WorkflowScan)>> = Mutex::new(Vec::new());
const WORKFLOW_SCANS_MAX: usize = 64;

fn apply_workflow_entry(entry: &Value, uses: &mut Vec<Map<String, Value>>, results: &mut HashMap<String, (Value, Value)>) {
    let blocks = entry.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
    match entry.get("type").and_then(Value::as_str) {
        Some("tool_result") => {
            for b in &blocks {
                if let Some(t) = b.get("tool_use_id").filter(|v| truthy(Some(v))) {
                    results.insert(
                        py_str(t),
                        (
                            entry.get("timestamp").cloned().unwrap_or(Value::Null),
                            b.get("is_error").cloned().unwrap_or(Value::Bool(false)),
                        ),
                    );
                }
            }
        }
        Some("assistant") => {
            for b in &blocks {
                if b.get("type").and_then(Value::as_str) != Some("tool_use") || b.get("tool_name").and_then(Value::as_str) != Some("Workflow") {
                    continue;
                }
                let empty = Map::new();
                let inp = b.get("input").and_then(Value::as_object).unwrap_or(&empty);
                let or = |keys: &[&str], d: Value| keys.iter().find_map(|k| inp.get(*k).filter(|v| truthy(Some(v))).cloned()).unwrap_or(d);
                let mut u = Map::new();
                u.insert("tool_id".into(), b.get("tool_id").cloned().unwrap_or(json!("")));
                u.insert("name".into(), or(&["name", "title"], json!("workflow")));
                u.insert("description".into(), or(&["description"], json!("")));
                u.insert("args".into(), inp.get("args").cloned().unwrap_or(Value::Null));
                u.insert("script_preview".into(), inp.get("script").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null));
                u.insert("script_path".into(), inp.get("scriptPath").cloned().unwrap_or(Value::Null));
                u.insert("started_at".into(), entry.get("timestamp").cloned().unwrap_or(Value::Null));
                uses.push(u);
            }
        }
        _ => {}
    }
}

/// `workflow_calls`: every Workflow tool call, paired with its result. Parses
/// only bytes appended since the previous call for this path.
pub fn workflow_calls(path: &Path) -> Vec<Value> {
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else { return Vec::new() };
    let mut scans = lock(&WORKFLOW_SCANS);
    let mut scan = match scans.iter().position(|(p, _)| p == path) {
        Some(i) => scans.remove(i).1,
        None => WorkflowScan::default(),
    };
    if len < scan.offset {
        scan = WorkflowScan::default();
    }
    let mut tail = Vec::new();
    if len > scan.offset {
        let mut chunk = Vec::new();
        if let Ok(mut f) = std::fs::File::open(path) {
            if f.seek(SeekFrom::Start(scan.offset)).is_ok() {
                let _ = f.read_to_end(&mut chunk);
            }
        }
        let (complete, rest) = match chunk.iter().rposition(|b| *b == b'\n') {
            Some(cut) => (chunk[..=cut].to_vec(), chunk[cut + 1..].to_vec()),
            None => (Vec::new(), chunk),
        };
        let mut entries = Vec::new();
        parse_lines(&String::from_utf8_lossy(&complete), &mut entries);
        for e in &entries {
            apply_workflow_entry(e, &mut scan.uses, &mut scan.results);
        }
        scan.offset += complete.len() as u64;
        tail = rest;
    }
    let mut uses = scan.uses.clone();
    let mut results = scan.results.clone();
    let pending_text = String::from_utf8_lossy(&tail).to_string();
    if !pending_text.trim().is_empty() {
        let mut pending = Vec::new();
        parse_lines(&pending_text, &mut pending);
        for e in &pending {
            apply_workflow_entry(e, &mut uses, &mut results);
        }
    }
    scans.push((path.to_path_buf(), scan));
    while scans.len() > WORKFLOW_SCANS_MAX {
        scans.remove(0);
    }
    drop(scans);
    uses.into_iter()
        .map(|mut u| {
            let tid = u.get("tool_id").map(py_str).unwrap_or_default();
            let r = results.get(&tid);
            u.insert("completed_at".into(), r.map(|r| r.0.clone()).unwrap_or(Value::Null));
            u.insert("is_error".into(), r.map(|r| r.1.clone()).unwrap_or(Value::Bool(false)));
            u.insert("status".into(), json!(if r.is_some() { "completed" } else { "in_progress" }));
            Value::Object(u)
        })
        .collect()
}

/// The `/workflows` route body: newest first by `started_at`, at most 20.
pub fn recent_workflows(path: &Path) -> Vec<Value> {
    let mut w = workflow_calls(path);
    let key = |v: &Value| v.get("started_at").and_then(Value::as_str).unwrap_or("").to_string();
    w.sort_by_key(|v| std::cmp::Reverse(key(v)));
    w.truncate(20);
    w
}

/// `_render_markdown_export` minus the clock (passed in for tests).
pub fn render_markdown_export(name: &str, model: &str, workdir: &str, messages: &[Value], exported_at: &str) -> String {
    let or_unknown = |s: &str| if s.is_empty() { "unknown".to_string() } else { s.to_string() };
    let mut lines = vec![
        format!("# {name}"),
        String::new(),
        format!("_Model: {} · Workdir: {} · Exported: {exported_at}_", or_unknown(model), or_unknown(workdir)),
        String::new(),
    ];
    for m in messages {
        let t = m.get("type").and_then(Value::as_str).unwrap_or("");
        if t != "user" && t != "assistant" {
            continue;
        }
        let parts: Vec<String> = m
            .get("content")
            .and_then(Value::as_array)
            .map(|bs| {
                bs.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").filter(|v| truthy(Some(v))).map(py_str))
                    .collect()
            })
            .unwrap_or_default();
        let text = parts.join("\n\n").trim().to_string();
        if text.is_empty() {
            continue;
        }
        lines.push(if t == "user" { "## User".into() } else { "## Assistant".into() });
        lines.push(String::new());
        lines.push(text);
        lines.push(String::new());
    }
    format!("{}\n", lines.join("\n").trim_end())
}

/// `_sanitize_export_filename`.
pub fn sanitize_export_filename(name: &str) -> String {
    let re = regex::Regex::new(r"[^A-Za-z0-9._-]+").expect("static regex");
    let ascii: String = name.chars().filter(char::is_ascii).collect();
    let s = re.replace_all(&ascii, "-").trim_matches('-').to_string();
    if s.is_empty() { "session".into() } else { s }
}

// ------------------------------------------------------------------ subagents

const TAIL_WINDOWS: [u64; 3] = [64 * 1024, 512 * 1024, 4 * 1024 * 1024];
const STALE_AFTER_S: f64 = 600.0;
const SHOW_FINISHED_FOR_S: f64 = 1800.0;
const MAX_PER_SESSION: usize = 12;

static STATUS_CACHE: Mutex<Vec<(PathBuf, f64, u64, &'static str)>> = Mutex::new(Vec::new());

pub fn subagents_dir(jsonl: Option<&Path>) -> Option<PathBuf> {
    let s = jsonl?.to_string_lossy().to_string();
    let stem = s.strip_suffix(".jsonl")?;
    let d = PathBuf::from(stem).join("subagents");
    d.is_dir().then_some(d)
}

fn epoch(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn mtime_f(p: &Path) -> Option<f64> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().map(epoch)
}

pub fn iso_from_epoch(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let micros = ((ts - ts.floor()) * 1_000_000.0).round() as u32;
    let dt = DateTime::<Utc>::from_timestamp(secs, micros.min(999_999) * 1000).unwrap_or_default();
    iso(dt)
}

/// `_tail_records`: newest-first complete records, widening the window until
/// `want` returns Some or the whole file has been read.
fn tail_records<T>(path: &Path, mut want: impl FnMut(&Value) -> Option<T>) -> Option<T> {
    let size = std::fs::metadata(path).ok()?.len();
    let mut windows: Vec<u64> = TAIL_WINDOWS.to_vec();
    windows.push(size);
    for w in windows {
        let start = size.saturating_sub(w);
        let mut f = std::fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf).to_string();
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0);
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

fn subagent_status(path: &Path, now: f64) -> &'static str {
    let Ok(md) = std::fs::metadata(path) else { return "stopped" };
    let mt = md.modified().map(epoch).unwrap_or(0.0);
    let size = md.len();
    let cached = lock(&STATUS_CACHE).iter().find(|c| c.0 == path && c.1 == mt && c.2 == size).map(|c| c.3);
    let base = match cached {
        Some(b) => b,
        None => {
            let b = if finished(path) { "done" } else { "running" };
            let mut c = lock(&STATUS_CACHE);
            c.retain(|e| e.0 != path);
            c.push((path.to_path_buf(), mt, size, b));
            if c.len() > 512 {
                c.remove(0);
            }
            b
        }
    };
    if base == "running" && now - mt > STALE_AFTER_S {
        return "stopped";
    }
    base
}

pub fn list_subagents(jsonl: Option<&Path>, now: Option<f64>) -> Vec<Value> {
    let Some(d) = subagents_dir(jsonl) else { return Vec::new() };
    let now = now.unwrap_or_else(|| epoch(SystemTime::now()));
    let Ok(rd) = std::fs::read_dir(&d) else { return Vec::new() };
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(name) = e.file_name().into_string() else { continue };
        let Some(agent_id) = name.strip_prefix("agent-").and_then(|n| n.strip_suffix(".meta.json")) else { continue };
        let meta_path = d.join(&name);
        let transcript = d.join(format!("agent-{agent_id}.jsonl"));
        let meta: Value = match std::fs::read_to_string(&meta_path).ok().and_then(|t| serde_json::from_str(&t).ok()) {
            Some(v) => v,
            None => {
                tracing::debug!(target: LOG, "Unreadable subagent meta {}", meta_path.display());
                continue;
            }
        };
        let Some(started) = mtime_f(&meta_path) else { continue };
        let exists = transcript.exists();
        let updated = if exists { mtime_f(&transcript).unwrap_or(started) } else { started };
        let status = if exists { subagent_status(&transcript, now) } else { "running" };
        if status != "running" && now - updated > SHOW_FINISHED_FOR_S {
            continue;
        }
        let pick = |k: &str| meta.get(k).filter(|v| truthy(Some(v))).cloned();
        rows.push((
            started,
            json!({
                "id": agent_id,
                "agent_type": pick("agentType").unwrap_or(json!("general-purpose")),
                "description": pick("description").unwrap_or(json!("")),
                "model": pick("model").unwrap_or(Value::Null),
                "status": status,
                "started_at": iso_from_epoch(started),
                "updated_at": iso_from_epoch(updated),
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let skip = rows.len().saturating_sub(MAX_PER_SESSION);
    rows.into_iter().skip(skip).map(|r| r.1).collect()
}

pub fn is_py_alnum(s: &str) -> bool {
    !s.is_empty() && s.chars().all(char::is_alphanumeric)
}

pub fn subagent_latest_text(jsonl: Option<&Path>, agent_id: &str) -> Option<String> {
    let d = subagents_dir(jsonl)?;
    if !is_py_alnum(agent_id) {
        return None;
    }
    tail_records(&d.join(format!("agent-{agent_id}.jsonl")), |rec| {
        if rec.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let parts: Vec<String> = rec
            .pointer("/message/content")
            .and_then(Value::as_array)
            .map(|bs| {
                bs.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .map(|b| b.get("text").map(py_str).unwrap_or_default())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let t = parts.join("\n").trim().to_string();
        (!t.is_empty()).then_some(t)
    })
}

// ------------------------------------------------------------------ history

/// The last non-empty line, read from the TAIL. The whole-file read this
/// replaced cost ~26 s on a 15 GB history (every transcript read in full just
/// to look at its final record). Reads backwards in growing windows until a
/// line break precedes the last line, so an arbitrarily long final record is
/// still returned whole.
fn read_last_line(path: &Path) -> String {
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return String::new() };
    let mut window: u64 = 64 * 1024;
    loop {
        let start = len.saturating_sub(window);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut bytes = Vec::with_capacity((len - start) as usize);
        if f.by_ref().take(len - start).read_to_end(&mut bytes).is_err() {
            return String::new();
        }
        let mut end = bytes.len();
        while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
            end -= 1;
        }
        match bytes[..end].iter().rposition(|b| *b == b'\n') {
            Some(i) => return String::from_utf8_lossy(&bytes[i + 1..end]).trim().to_string(),
            None if start == 0 => return String::from_utf8_lossy(&bytes[..end]).trim().to_string(),
            None => window = window.saturating_mul(4),
        }
    }
}

/// `_clean_first_message`.
pub fn clean_first_message(text: &str) -> String {
    if text.is_empty() {
        return text.to_string();
    }
    let block = regex::Regex::new(r"<(?:system-reminder|local-command-caveat)[^>]*>[\s\S]*?</(?:system-reminder|local-command-caveat)>").expect("re");
    let args = regex::Regex::new(r"<command-args>([\s\S]*?)</command-args>").expect("re");
    let simple = regex::Regex::new(r"</?(?:command-message|command-name|command-args|scheduled-task)[^>]*>").expect("re");
    let cleaned = block.replace_all(text, "").to_string();
    if let Some(c) = args.captures(&cleaned) {
        return c[1].trim().to_string();
    }
    let cleaned = simple.replace_all(&cleaned, "").trim().to_string();
    if cleaned.is_empty() { text.to_string() } else { cleaned }
}

/// `_scan_session_file`.
pub fn scan_session_file(path: &Path) -> Option<Value> {
    let file_size = std::fs::metadata(path).ok()?.len();
    if file_size == 0 {
        return None;
    }
    let mut session_id: Option<Value> = None;
    let mut first: Option<String> = None;
    let mut model: Option<Value> = None;
    let mut cwd: Option<Value> = None;
    let f = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(f);
    for _ in 0..20 {
        let mut raw = Vec::new();
        match std::io::BufRead::read_until(&mut reader, b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else { continue };
        if session_id.is_none() {
            session_id = obj.get("sessionId").filter(|v| !v.is_null()).cloned();
        }
        let et = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let empty = Map::new();
        let msg = obj.get("message").and_then(Value::as_object).unwrap_or(&empty);
        if first.is_none() && et == "user" {
            match msg.get("content") {
                Some(Value::String(s)) if !s.trim().is_empty() => first = Some(s.trim().to_string()),
                Some(Value::Array(bs)) => {
                    for b in bs.iter().filter_map(Value::as_object) {
                        if get_str(b, "type") == "text" {
                            let t = get_str(b, "text").trim();
                            if !t.is_empty() {
                                first = Some(t.to_string());
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if model.is_none() && et == "assistant" {
            model = msg.get("model").filter(|v| !v.is_null()).cloned();
        }
        if cwd.is_none() {
            cwd = obj.get("cwd").filter(|v| !v.is_null()).cloned();
        }
    }
    let session_id = session_id.filter(|v| truthy(Some(v)))?;
    let mut last_modified: Option<Value> = None;
    let last = read_last_line(path);
    if !last.is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(&last) {
            last_modified = v.get("timestamp").filter(|t| truthy(Some(t))).cloned();
        }
    }
    let last_modified = last_modified.unwrap_or_else(|| json!(iso_from_epoch(mtime_f(path).unwrap_or(0.0))));
    // Python reads min(10240, size) CHARACTERS, counts newlines, extrapolates.
    let chunk_size = file_size.min(10240);
    let mut message_count: i64 = 0;
    if let Ok(mut f) = std::fs::File::open(path) {
        let mut buf = vec![0u8; (chunk_size as usize) * 4];
        let n = f.read(&mut buf).unwrap_or(0);
        let text = String::from_utf8_lossy(&buf[..n]);
        let lines = text.chars().take(chunk_size as usize).filter(|c| *c == '\n').count() as f64;
        message_count = if chunk_size < file_size { (lines * (file_size as f64 / chunk_size as f64)) as i64 } else { lines as i64 };
    }
    let first = first.map(|f| clean_first_message(&f)).filter(|s| !s.is_empty());
    Some(json!({
        "session_id": session_id,
        "first_message": first.unwrap_or_else(|| "(no message)".into()),
        "last_modified": last_modified,
        "message_count": message_count,
        "model": model.unwrap_or(Value::Null),
        "file_size_kb": round_to(file_size as f64 / 1024.0, 1),
        "workdir": cwd.filter(|v| truthy(Some(v))).unwrap_or(json!("")),
    }))
}

fn sort_ts(v: &Value) -> f64 {
    let ts = match v.get("last_modified") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return 0.0,
    };
    if ts.is_empty() {
        return 0.0;
    }
    if let Ok(f) = ts.parse::<f64>() {
        return if f > 1e12 { f / 1000.0 } else { f };
    }
    let fixed = ts.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&fixed) {
        return dt.timestamp() as f64 + dt.timestamp_subsec_micros() as f64 / 1e6;
    }
    if let Ok(nd) = NaiveDateTime::parse_from_str(&fixed, "%Y-%m-%dT%H:%M:%S%.f") {
        return nd.and_utc().timestamp() as f64;
    }
    0.0
}

fn sort_sessions(v: &mut [Value]) {
    // Python: sort(key=_sort_ts, reverse=True) -- stable, equal keys keep order.
    v.sort_by(|a, b| sort_ts(b).partial_cmp(&sort_ts(a)).unwrap_or(std::cmp::Ordering::Equal));
}

/// Per-file scan cache keyed by path + mtime + size, persisted to the data
/// dir so the FIRST `/api/history` after a restart only rescans files that
/// changed. `None` results are cached too (empty / id-less transcripts).
type ScanKey = (u64, u64); // (mtime nanos since epoch, size)
type ScanMap = HashMap<PathBuf, (ScanKey, Option<Value>)>;
static SCAN_CACHE: Mutex<Option<ScanMap>> = Mutex::new(None);
static SCAN_CACHE_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static SCAN_CACHE_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const SCAN_CACHE_VERSION: u64 = 1;

fn scan_key(path: &Path) -> Option<ScanKey> {
    let md = std::fs::metadata(path).ok()?;
    let mt = md.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    Some((mt, md.len()))
}

/// Point the persisted cache at `file` and load it (best-effort: a missing or
/// corrupt file just means a cold scan).
pub fn init_history_cache(file: PathBuf) {
    let mut map = HashMap::new();
    if let Some(v) = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        if v.get("version").and_then(Value::as_u64) == Some(SCAN_CACHE_VERSION) {
            if let Some(Value::Array(rows)) = v.get("files") {
                for r in rows {
                    let (Some(p), Some(mt), Some(sz)) = (r.get("path").and_then(Value::as_str), r.get("mtime").and_then(Value::as_u64), r.get("size").and_then(Value::as_u64)) else { continue };
                    let scan = r.get("scan").cloned().filter(|s| !s.is_null());
                    map.insert(PathBuf::from(p), ((mt, sz), scan));
                }
            }
        }
    }
    // Entries a request already scanned this process are fresher; keep them.
    let mut g = lock(&SCAN_CACHE);
    if let Some(cur) = g.take() {
        map.extend(cur);
    }
    *g = Some(map);
    drop(g);
    *lock(&SCAN_CACHE_FILE) = Some(file);
}

/// Write the cache if anything changed since the last save.
pub fn save_history_cache() {
    if !SCAN_CACHE_DIRTY.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Some(file) = lock(&SCAN_CACHE_FILE).clone() else { return };
    let rows: Vec<Value> = match lock(&SCAN_CACHE).as_ref() {
        Some(m) => m.iter().map(|(p, ((mt, sz), scan))| json!({"path": p.to_string_lossy(), "mtime": mt, "size": sz, "scan": scan})).collect(),
        None => return,
    };
    let body = json!({"version": SCAN_CACHE_VERSION, "files": rows});
    let tmp = file.with_extension("json.tmp");
    let res = serde_json::to_vec(&body).map_err(std::io::Error::other).and_then(|b| std::fs::write(&tmp, b)).and_then(|_| std::fs::rename(&tmp, &file));
    if let Err(e) = res {
        tracing::warn!("history cache could not be saved: {e}");
    }
}

fn scan_cached(path: &Path) -> Option<Value> {
    let key = scan_key(path)?;
    if let Some(hit) = lock(&SCAN_CACHE).get_or_insert_with(HashMap::new).get(path).filter(|e| e.0 == key) {
        return hit.1.clone();
    }
    let v = scan_session_file(path);
    lock(&SCAN_CACHE).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (key, v.clone()));
    SCAN_CACHE_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
    v
}

/// Startup warm-up: scan every transcript once (cache hits are a stat), drop
/// entries for files that no longer exist, and persist.
pub fn warm_history(home: &Path) {
    let projects = home.join(".claude").join("projects");
    let mut live = std::collections::HashSet::new();
    if let Ok(rd) = std::fs::read_dir(&projects) {
        for d in rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()) {
            for f in jsonl_files(&d) {
                scan_cached(&f);
                live.insert(f);
            }
        }
    }
    if let Some(m) = lock(&SCAN_CACHE).as_mut() {
        let before = m.len();
        m.retain(|p, _| live.contains(p));
        if m.len() != before {
            SCAN_CACHE_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    save_history_cache();
}

fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false) && p.is_file())
                .collect()
        })
        .unwrap_or_default()
}

/// `GET /api/history` body (`sessions` list). Each file is scanned through the
/// path+mtime+size cache, so a call after the startup warm-up is stats only,
/// and an appended transcript is rescanned (the old directory-mtime key went
/// stale when a file grew without the directory changing).
pub fn history_sessions(home: &Path, workdir: &str) -> Vec<Value> {
    let projects = home.join(".claude").join("projects");
    let out = if workdir.is_empty() {
        let mut all = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&projects) {
            for d in rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()) {
                all.extend(jsonl_files(&d).iter().filter_map(|f| scan_cached(f)));
            }
        }
        sort_sessions(&mut all);
        all
    } else {
        let dir = projects.join(crate::jsonl_discovery::claude_project_id(workdir));
        let mut v: Vec<Value> = jsonl_files(&dir)
            .iter()
            .filter_map(|f| scan_cached(f))
            .map(|mut m| {
                if !truthy(m.get("workdir")) {
                    m["workdir"] = json!(workdir);
                }
                m
            })
            .collect();
        sort_sessions(&mut v);
        v
    };
    save_history_cache();
    out
}

/// A history session id must be a bare file stem (contract 6: Python only
/// checked `is_file()`; we refuse separators and dot-segments).
pub fn safe_session_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\', ':', '\0'])
}

// ------------------------------------------------------------------ awareness

fn read_json_file(p: &Path) -> Option<Value> {
    if !p.is_file() {
        return None;
    }
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
}

fn read_text_file(p: &Path, max_chars: usize) -> Option<String> {
    if !p.is_file() {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    let s = String::from_utf8_lossy(&bytes).to_string();
    if s.chars().count() > max_chars {
        Some(format!("{}\n...(truncated)", take_chars(&s, max_chars)))
    } else {
        Some(s)
    }
}

/// `sorted(Path.iterdir())`: WindowsPath sorts case-insensitively.
fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default();
    if cfg!(windows) {
        v.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    } else {
        v.sort();
    }
    v
}

fn suffix_is(p: &Path, ext: &str) -> bool {
    p.extension().map(|e| e.to_string_lossy() == ext).unwrap_or(false)
}

pub fn awareness(home: &Path, workdir: &str) -> Value {
    let mut servers = Vec::new();
    for (path, source) in [(home.join(".claude").join("settings.json"), "user"), (Path::new(workdir).join(".mcp.json"), "project")] {
        if let Some(Value::Object(m)) = read_json_file(&path).as_ref().and_then(|v| v.get("mcpServers")).cloned() {
            for (name, cfg) in m {
                servers.push(json!({"name": name, "source": source,
                    "command": cfg.get("command").cloned().unwrap_or(json!(""))}));
            }
        }
    }
    let mut skills = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (base, source) in [(Path::new(workdir).join(".claude").join("commands"), "project"), (home.join(".claude").join("commands"), "user")] {
        if !base.is_dir() {
            continue;
        }
        for f in sorted_entries(&base) {
            let fname = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if !suffix_is(&f, "md") || fname.starts_with('.') {
                continue;
            }
            let name = f.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if !seen.insert(name.clone()) {
                continue;
            }
            let mut desc = String::new();
            if let Ok(bytes) = std::fs::read(&f) {
                let head = take_chars(&String::from_utf8_lossy(&bytes), 1024);
                for line in head.split('\n') {
                    if let Some(rest) = line.trim().strip_prefix("description:") {
                        desc = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                        break;
                    }
                }
            }
            skills.push(json!({"name": name, "description": desc, "source": source}));
        }
    }
    let projects = home.join(".claude").join("projects");
    let memory = if !projects.is_dir() {
        json!({"index": null, "files": []})
    } else {
        let md = projects.join(crate::jsonl_discovery::claude_project_id(workdir)).join("memory");
        if !md.is_dir() {
            json!({"index": null, "files": []})
        } else {
            let files: Vec<Value> = sorted_entries(&md)
                .iter()
                .filter(|f| suffix_is(f, "md") && f.file_name().map(|n| n != "MEMORY.md").unwrap_or(false))
                .map(|f| json!({"name": f.file_stem().map(|n| n.to_string_lossy().to_string()),
                    "filename": f.file_name().map(|n| n.to_string_lossy().to_string())}))
                .collect();
            json!({"index": read_text_file(&md.join("MEMORY.md"), 4096), "files": files, "path": md.to_string_lossy()})
        }
    };
    let mut claude_md = None;
    let mut cur = PathBuf::from(workdir);
    for _ in 0..10 {
        for n in ["CLAUDE.md", ".claude/CLAUDE.md"] {
            if let Some(c) = read_text_file(&cur.join(n), 4096) {
                claude_md = Some(c);
                break;
            }
        }
        if claude_md.is_some() {
            break;
        }
        match cur.parent() {
            Some(p) if p != cur && !p.as_os_str().is_empty() => cur = p.to_path_buf(),
            _ => break,
        }
    }
    json!({"mcp_servers": servers, "skills": skills, "memory": memory, "claude_md": claude_md})
}

#[cfg(test)]
mod tests;
