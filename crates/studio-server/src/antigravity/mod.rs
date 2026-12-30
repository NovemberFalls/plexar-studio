//! Antigravity (`agy`) account quota limits, per-pane conversation discovery,
//! token/cost/context ingestion, and transcript reading.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::sync::LazyLock;

use crate::m3_support::lock;
use crate::pty_manager::{PtyManager, TerminalSession};
use crate::remote::messages::{dedupe_key, extract_image_tags, image_paths_in, referenced_image_paths};
use crate::usage::UsageTracker;

const CACHE_TTL: Duration = Duration::from_secs(300);
const FAILURE_CACHE_TTL: Duration = Duration::from_secs(30);
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_MIN: Duration = Duration::from_secs(2);
const REDISCOVER_BOUND: Duration = Duration::from_secs(30);
const REDISCOVER_UNBOUND: Duration = Duration::from_secs(10);
const TOOL_RESULT_MAX: usize = 2000;
const DISCOVER_SLACK_SECS: i64 = 2;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static USER_REQUEST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>").unwrap());
static STRIP_META_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<ADDITIONAL_METADATA>.*?</ADDITIONAL_METADATA>|<USER_SETTINGS_CHANGE>.*?</USER_SETTINGS_CHANGE>").unwrap()
});

// ---------------------------------------------------------------- account quota

fn unavailable(reason: &str, detail: &str) -> Value {
    json!({
        "available": false,
        "reason": reason,
        "detail": detail,
        "limits": [],
        "extra_usage": null,
        "fetched_at": null,
    })
}

/// Normalize `agy usage --json` output into the exact `anthropic_usage` payload shape.
/// `agy` reports `remaining_fraction`; Studio bars display USED percentage (`1 - remaining`).
pub fn parse_usage_json(raw: &Value) -> Value {
    if raw.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return unavailable("bad_response", "Antigravity CLI did not return quota data.");
    }
    let Some(groups) = raw
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
    else {
        return unavailable("bad_response", "Antigravity CLI quota output was missing groups.");
    };

    let mut limits: Vec<(i32, String, Value)> = Vec::new();
    for group in groups {
        let gname = group.get("name").and_then(Value::as_str).unwrap_or("Antigravity");
        let gl = gname.to_lowercase();
        let short = if gl.contains("gemini") {
            "Gemini"
        } else if gl.contains("claude") {
            "Claude & GPT"
        } else {
            gname
        };
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else { continue };
        for bucket in buckets {
            let Some(rem) = bucket.get("remaining_fraction").and_then(Value::as_f64).filter(|f| f.is_finite()) else {
                continue;
            };
            let percent = ((1.0 - rem.clamp(0.0, 1.0)) * 1000.0).round() / 10.0;
            let window = bucket.get("window").and_then(Value::as_str).unwrap_or("");
            let (rank, grp, win_label) = match window {
                "5h" => (0, "session", "5-hour"),
                "weekly" => (1, "weekly", "weekly"),
                "" => (2, "other", "limit"),
                other => (2, "other", other),
            };
            let kind = bucket
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(if window.is_empty() { "limit" } else { window })
                .to_string();
            let resets_at = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| json!(s))
                .unwrap_or(Value::Null);
            let severity = if percent >= 90.0 {
                "critical"
            } else if percent >= 75.0 {
                "warning"
            } else {
                "normal"
            };
            let is_active = percent > 0.0 || resets_at != Value::Null;
            limits.push((
                rank,
                kind.clone(),
                json!({
                    "kind": kind,
                    "label": format!("{short} ({win_label})"),
                    "group": grp,
                    "percent": percent,
                    "severity": severity,
                    "resets_at": resets_at,
                    "is_active": is_active,
                }),
            ));
        }
    }
    limits.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let fetched_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    json!({
        "available": true,
        "reason": null,
        "detail": null,
        "limits": limits.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
        "extra_usage": null,
        "fetched_at": fetched_at,
    })
}

struct UsageCache {
    at: Option<Instant>,
    payload: Option<Value>,
    ttl: Duration,
}

pub struct AntigravityUsage {
    cache: Mutex<UsageCache>,
    home: PathBuf,
}

impl Default for AntigravityUsage {
    fn default() -> Self {
        Self::new(dirs::home_dir().unwrap_or_default())
    }
}

impl AntigravityUsage {
    pub fn new(home: PathBuf) -> Self {
        AntigravityUsage {
            cache: Mutex::new(UsageCache { at: None, payload: None, ttl: CACHE_TTL }),
            home,
        }
    }

    fn cache_failure(&self, reason: &str, detail: &str) -> Value {
        let payload = unavailable(reason, detail);
        let mut c = lock(&self.cache);
        c.at = Some(Instant::now());
        c.payload = Some(payload.clone());
        c.ttl = FAILURE_CACHE_TTL;
        payload
    }

    pub fn fetch_usage_blocking(&self, force: bool) -> Value {
        let now = Instant::now();
        if !force {
            let c = lock(&self.cache);
            if let (Some(p), Some(at)) = (&c.payload, c.at) {
                if now.duration_since(at) < c.ttl {
                    return p.clone();
                }
            }
        }
        let payload = self.fetch_from_cli();
        if payload.get("available").and_then(Value::as_bool) == Some(true) {
            let mut c = lock(&self.cache);
            c.at = Some(Instant::now());
            c.payload = Some(payload.clone());
            c.ttl = CACHE_TTL;
        }
        payload
    }

    pub async fn fetch_usage(&self, force: bool) -> Value {
        let now = Instant::now();
        if !force {
            let c = lock(&self.cache);
            if let (Some(p), Some(at)) = (&c.payload, c.at) {
                if now.duration_since(at) < c.ttl {
                    return p.clone();
                }
            }
        }
        let home = self.home.clone();
        let payload = tokio::task::spawn_blocking(move || run_agy_usage_cli(&home))
            .await
            .unwrap_or_else(|e| unavailable("unreachable", &format!("Antigravity usage task failed: {e}")));
        let mut c = lock(&self.cache);
        c.at = Some(Instant::now());
        c.payload = Some(payload.clone());
        c.ttl = if payload.get("available").and_then(Value::as_bool) == Some(true) {
            CACHE_TTL
        } else {
            FAILURE_CACHE_TTL
        };
        payload
    }

    fn fetch_from_cli(&self) -> Value {
        let payload = run_agy_usage_cli(&self.home);
        if payload.get("available").and_then(Value::as_bool) != Some(true) {
            return self.cache_failure(
                payload.get("reason").and_then(Value::as_str).unwrap_or("unreachable"),
                payload.get("detail").and_then(Value::as_str).unwrap_or("Could not read Antigravity usage."),
            );
        }
        payload
    }
}

fn run_agy_usage_cli(home: &Path) -> Value {
    let path_env = std::env::var("PATH").unwrap_or_default();
    let (cli, effective_path) = match crate::launch::resolve_cli("antigravity", &path_env, home) {
        Ok(x) => x,
        Err(msg) => return unavailable("no_cli", &msg),
    };
    let mut cmd = Command::new(&cli);
    cmd.args(["usage", "--json"])
        .env("PATH", effective_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return unavailable("unreachable", &format!("Could not run `agy usage --json`: {e}")),
    };
    let deadline = Instant::now() + CLI_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return unavailable("timeout", "Antigravity CLI timed out while reporting usage.");
            }
            Err(e) => return unavailable("unreachable", &format!("Failed waiting for `agy usage`: {e}")),
        }
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return unavailable("unreachable", &format!("Could not read `agy usage` output: {e}")),
    };
    if !output.status.success() {
        return unavailable("bad_response", "Antigravity CLI exited with an error while checking usage.");
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(start) = stdout.find('{') else {
        return unavailable("bad_response", "Antigravity CLI did not emit JSON usage output.");
    };
    match serde_json::from_str::<Value>(&stdout[start..]) {
        Ok(v) => parse_usage_json(&v),
        Err(_) => unavailable("bad_response", "Could not parse Antigravity CLI usage JSON."),
    }
}

fn parse_bool(v: Option<&String>) -> bool {
    matches!(v.map(|s| s.to_lowercase()).as_deref(), Some("true" | "1" | "yes" | "on" | "t" | "y"))
}

async fn get_antigravity_usage(
    State(svc): State<Arc<AntigravityUsage>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    Json(svc.fetch_usage(parse_bool(q.get("refresh"))).await).into_response()
}

pub fn router<S>(svc: Arc<AntigravityUsage>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new().route("/api/antigravity/usage", get(get_antigravity_usage)).with_state(svc)
}

// ---------------------------------------------------------------- pricing & context

/// Estimated API-equivalent USD cost for one Antigravity model turn.
/// Rates per 1M tokens: `(input, cache_read, output)`.
pub fn estimate_cost(model: &str, input: i64, cache_read: i64, output: i64) -> Option<f64> {
    let m = model.to_lowercase();
    let (in_r, cr_r, out_r) = if m.starts_with("gemini-4-carbon") {
        (2.50, 0.25, 15.00)
    } else if m.starts_with("gemini-4-neon") {
        (1.25, 0.125, 10.00)
    } else if m.starts_with("gemini-helium") || m.starts_with("gemini-4-hydrogen") || m.contains("flash") {
        (0.30, 0.03, 2.50)
    } else if m.starts_with("claude-opus") {
        (5.00, 0.50, 25.00)
    } else if m.starts_with("claude-sonnet") {
        (3.00, 0.30, 15.00)
    } else {
        return None;
    };
    let cost = (input.max(0) as f64 * in_r + cache_read.max(0) as f64 * cr_r + output.max(0) as f64 * out_r) / 1_000_000.0;
    Some(cost)
}

pub fn context_window_for(model: &str) -> i64 {
    if model.to_lowercase().starts_with("claude-") {
        200_000
    } else {
        512_000
    }
}

// ---------------------------------------------------------------- discovery helpers

fn file_uri_to_path(uri: &str) -> String {
    let rest = if let Some(r) = uri.strip_prefix("file:///") {
        let bytes = r.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            r
        } else {
            uri.strip_prefix("file://").unwrap_or(uri)
        }
    } else {
        uri.strip_prefix("file://").unwrap_or(uri)
    };
    rest.replace("%20", " ")
}

fn transcript_path_for(root: &Path, conv_id: &str) -> PathBuf {
    root.join("brain").join(conv_id).join(".system_generated").join("logs").join("transcript.jsonl")
}

fn latest_conv_mtime(root: &Path, conv_id: &str) -> (bool, Option<SystemTime>) {
    let wal = root.join("conversations").join(format!("{conv_id}.db-wal"));
    let db = root.join("conversations").join(format!("{conv_id}.db"));
    let tr = transcript_path_for(root, conv_id);
    let has_wal = wal.is_file();
    let best = [tr, wal, db]
        .into_iter()
        .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok())
        .max();
    (has_wal, best)
}

fn parse_floor(created_at_iso: &str) -> Option<SystemTime> {
    let dt = DateTime::parse_from_rfc3339(created_at_iso).ok()?.with_timezone(&Utc);
    let secs = (dt.timestamp() - DISCOVER_SLACK_SECS).max(0) as u64;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

fn parse_db_time(raw: &str) -> Option<SystemTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("0001-") {
        return None;
    }
    let normalized = trimmed.replacen(' ', "T", 1);
    let dt = DateTime::parse_from_rfc3339(&normalized).ok()?.with_timezone(&Utc);
    let secs = dt.timestamp().max(0) as u64;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

pub fn lookup_conversation_title(root: &Path, conv_id: &str) -> Option<String> {
    query_db_title(root, conv_id)
}

fn query_db_title(root: &Path, conv_id: &str) -> Option<String> {
    let db_path = root.join("conversation_summaries.db");
    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    conn.query_row(
        "SELECT title FROM conversation_summaries WHERE conversation_id = ?1",
        [conv_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .map(|t| t.trim().to_string())
    .filter(|t| !t.is_empty())
}

/// Find the Antigravity conversation backing a Studio pane.
pub fn discover_conversation(
    root: &Path,
    workdir: &str,
    created_at_iso: &str,
    expected_id: Option<&str>,
    claimed: &HashSet<String>,
) -> Option<(String, Option<String>)> {
    discover_conversation_with_resume(root, workdir, created_at_iso, expected_id, claimed, false)
}

pub fn discover_conversation_with_resume(
    root: &Path,
    workdir: &str,
    created_at_iso: &str,
    expected_id: Option<&str>,
    claimed: &HashSet<String>,
    allow_older_resume: bool,
) -> Option<(String, Option<String>)> {
    if let Some(exp) = expected_id.filter(|s| !s.is_empty()) {
        if transcript_path_for(root, exp).is_file()
            || root.join("conversations").join(format!("{exp}.db")).is_file()
        {
            return Some((exp.to_string(), query_db_title(root, exp)));
        }
    }
    let floor = parse_floor(created_at_iso);
    let want_key = dedupe_key(workdir);

    let db_path = root.join("conversation_summaries.db");
    if db_path.is_file() {
        if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) {
            let _ = conn.busy_timeout(Duration::from_millis(250));
            let mut best_fresh: Option<(bool, SystemTime, String, Option<String>)> = None;
            let mut best_any: Option<(bool, SystemTime, String, Option<String>)> = None;
            if let Ok(mut stmt) = conn.prepare(
                "SELECT conversation_id, title, workspace_uris, last_modified_time FROM conversation_summaries WHERE non_top_level = 0",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3).unwrap_or_default(),
                    ))
                }) {
                    for row in rows.flatten() {
                        let (cid, title, uris_raw, db_time_raw) = row;
                        if cid.is_empty() || claimed.contains(&cid) {
                            continue;
                        }
                        if !want_key.is_empty() {
                            let uris: Vec<String> = serde_json::from_str(&uris_raw).unwrap_or_default();
                            let matches = uris.iter().any(|u| dedupe_key(&file_uri_to_path(u)) == want_key);
                            if !matches {
                                continue;
                            }
                        }
                        let (has_wal, file_mtime) = latest_conv_mtime(root, &cid);
                        let db_mtime = parse_db_time(&db_time_raw);
                        let Some(mtime) = [file_mtime, db_mtime].into_iter().flatten().max() else { continue };
                        let clean_title = (!title.trim().is_empty()).then(|| title.trim().to_string());
                        if allow_older_resume
                            && best_any.as_ref().is_none_or(|(bw, bm, _, _)| (has_wal, mtime) > (*bw, *bm))
                        {
                            best_any = Some((has_wal, mtime, cid.clone(), clean_title.clone()));
                        }
                        if floor.is_some_and(|f| mtime < f) {
                            continue;
                        }
                        if best_fresh.as_ref().is_none_or(|(bw, bm, _, _)| (has_wal, mtime) > (*bw, *bm)) {
                            best_fresh = Some((has_wal, mtime, cid, clean_title));
                        }
                    }
                }
            }
            if let Some((_, _, cid, title)) = best_fresh.or(best_any) {
                return Some((cid, title));
            }
        }
    }

    // Fallback when conversation_summaries.db is missing or has not flushed yet.
    let brain = root.join("brain");
    let entries = std::fs::read_dir(brain).ok()?;
    let mut best: Option<(SystemTime, String)> = None;
    let needle = workdir.trim().to_lowercase().replace('\\', "/");
    for entry in entries.flatten() {
        let cid = entry.file_name().to_string_lossy().to_string();
        if cid.is_empty() || claimed.contains(&cid) {
            continue;
        }
        let tr = transcript_path_for(root, &cid);
        let Ok(meta) = std::fs::metadata(&tr) else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        if floor.is_some_and(|f| mtime < f) {
            continue;
        }
        if !needle.is_empty() {
            let mut head = String::new();
            if let Ok(f) = std::fs::File::open(&tr) {
                let _ = f.take(8192).read_to_string(&mut head);
            }
            let head_norm = head.to_lowercase().replace("\\\\", "/").replace('\\', "/");
            if !head_norm.contains(&needle) {
                continue;
            }
        }
        if best.as_ref().is_none_or(|(bm, _)| mtime > *bm) {
            best = Some((mtime, cid));
        }
    }
    best.map(|(_, cid)| (cid, None))
}

// ---------------------------------------------------------------- transcript messages

fn clean_user_prompt(raw: &str) -> String {
    if let Some(c) = USER_REQUEST_RE.captures(raw) {
        return c[1].trim().to_string();
    }
    STRIP_META_RE.replace_all(raw, "").trim().to_string()
}

/// Convert an Antigravity `transcript.jsonl` into `remote::messages` unified entries.
pub fn read_messages(path: &Path, roots: &[String]) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(o) = v.as_object() else { continue };
        if o.get("status").and_then(Value::as_str) != Some("DONE") {
            continue;
        }
        let source = o.get("source").and_then(Value::as_str).unwrap_or("");
        let step_type = o.get("type").and_then(Value::as_str).unwrap_or("");
        let id = o
            .get("step_index")
            .map(|x| x.to_string())
            .unwrap_or_else(|| out.len().to_string());
        let ts = o.get("created_at").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);

        match (source, step_type) {
            ("USER_EXPLICIT", "USER_INPUT") => {
                let raw = o.get("content").and_then(Value::as_str).unwrap_or("");
                let cleaned = clean_user_prompt(raw);
                let (remaining, tag_paths) = extract_image_tags(&cleaned);
                let mut blocks: Vec<Value> = Vec::new();
                if !remaining.is_empty() {
                    blocks.push(json!({"type": "text", "text": remaining}));
                }
                for p in tag_paths {
                    blocks.push(json!({"type": "image", "path": p}));
                }
                for p in image_paths_in(&remaining, roots) {
                    if !blocks.iter().any(|b| b.get("path").and_then(Value::as_str) == Some(p.as_str())) {
                        blocks.push(json!({"type": "image", "path": p}));
                    }
                }
                if !blocks.is_empty() {
                    out.push(json!({"id": id, "role": "user", "timestamp": ts, "blocks": blocks}));
                }
            }
            ("MODEL", "GENERIC") => {
                let content = o.get("content").and_then(Value::as_str).unwrap_or("");
                if !content.is_empty() {
                    let text: String = content.chars().take(TOOL_RESULT_MAX).collect();
                    out.push(json!({
                        "id": id,
                        "role": "tool",
                        "timestamp": ts,
                        "blocks": [{"type": "tool_result", "text": text}],
                    }));
                }
            }
            ("MODEL", _) => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(thinking) = o.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    blocks.push(json!({"type": "thinking", "text": thinking}));
                }
                if let Some(content) = o.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    blocks.push(json!({"type": "text", "text": content}));
                    for p in referenced_image_paths(&[content.to_string()]) {
                        if Path::new(&p).is_file() {
                            blocks.push(json!({"type": "image", "path": p}));
                        }
                    }
                }
                if let Some(calls) = o.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let name = call.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown");
                        blocks.push(json!({"type": "tool_use", "name": name}));
                    }
                }
                if !blocks.is_empty() {
                    out.push(json!({"id": id, "role": "assistant", "timestamp": ts, "blocks": blocks}));
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- per-pane binder

#[derive(Default)]
struct Binding {
    conv_id: Option<String>,
    offset: u64,
    checked: Option<Instant>,
    discover_checked: Option<Instant>,
    cum_tokens: u64,
    cum_cost: f64,
    context_tokens: Option<i64>,
    context_window: Option<i64>,
    context_percent: Option<i64>,
    live_model: Option<String>,
    db_title: Option<String>,
    pending: Vec<Value>,
}

pub struct AntigravityBinder {
    root: PathBuf,
    states: Mutex<HashMap<String, Arc<Mutex<Binding>>>>,
    bound_by_pane: Mutex<HashMap<String, String>>,
    ever_bound: Mutex<HashMap<String, String>>,
}

impl Default for AntigravityBinder {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AntigravityBinder {
    pub fn new(root: Option<PathBuf>) -> Self {
        let root = root.unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".gemini").join("antigravity-cli"));
        AntigravityBinder {
            root,
            states: Mutex::new(HashMap::new()),
            bound_by_pane: Mutex::new(HashMap::new()),
            ever_bound: Mutex::new(HashMap::new()),
        }
    }

    fn state(&self, id: &str) -> Arc<Mutex<Binding>> {
        lock(&self.states).entry(id.to_string()).or_default().clone()
    }

    fn claimed_for(&self, mgr: &PtyManager, id: &str, has_expected: bool) -> HashSet<String> {
        let mut out = HashSet::new();
        let others: Vec<String> = mgr
            .all()
            .into_iter()
            .filter(|o| o.id != id && o.is_alive())
            .map(|o| o.id.clone())
            .collect();
        {
            let bound = lock(&self.bound_by_pane);
            for oid in others {
                if let Some(cid) = bound.get(&oid) {
                    out.insert(cid.clone());
                }
            }
        }
        if !has_expected {
            for (cid, owner) in lock(&self.ever_bound).iter() {
                if owner != id {
                    out.insert(cid.clone());
                }
            }
        }
        out
    }

    pub fn prune(&self, live: &HashSet<String>) {
        lock(&self.states).retain(|k, _| live.contains(k));
        lock(&self.bound_by_pane).retain(|k, _| live.contains(k));
    }

    pub fn bound_conversation_id(&self, terminal_id: &str) -> Option<String> {
        lock(&self.bound_by_pane).get(terminal_id).cloned()
    }

    pub fn latest_assistant_text(&self, mgr: &PtyManager, s: &TerminalSession) -> Option<String> {
        let cid = {
            let st = self.state(&s.id);
            let mut b = lock(&st);
            let _ = self.ensure_bound(mgr, s, &mut b, Instant::now());
            b.conv_id.clone()?
        };
        let roots = if s.working_dir.is_empty() { Vec::new() } else { vec![s.working_dir.clone()] };
        let msgs = read_messages(&transcript_path_for(&self.root, &cid), &roots);
        msgs.into_iter().rev().find_map(|m| {
            if m.get("role").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            let text: String = m
                .get("blocks")?
                .as_array()?
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        })
    }

    fn ensure_bound(&self, mgr: &PtyManager, s: &TerminalSession, b: &mut Binding, now: Instant) -> Option<String> {
        let (expected, resume_typed_at) = {
            let m = lock(&s.meta);
            (m.antigravity_session_id.clone(), m.resume_typed_at)
        };
        let resume_recent = resume_typed_at
            .is_some_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < Duration::from_secs(60));
        let interval = if resume_recent {
            Duration::from_secs(2)
        } else if b.conv_id.is_some() {
            REDISCOVER_BOUND
        } else {
            REDISCOVER_UNBOUND
        };
        let due = b.discover_checked.is_none_or(|t| now.duration_since(t) >= interval);
        if !due && b.conv_id.is_some() {
            return None;
        }
        if b.conv_id.is_some() && !s.is_alive() {
            return None;
        }
        b.discover_checked = Some(now);
        let claimed = self.claimed_for(mgr, &s.id, expected.is_some());
        let allow_older_resume = s.resumed_at_spawn || resume_typed_at.is_some();
        if let Some((cid, title)) = discover_conversation_with_resume(
            &self.root,
            &s.working_dir,
            &s.created_at,
            expected.as_deref(),
            &claimed,
            allow_older_resume,
        ) {
            if b.conv_id.as_deref() != Some(cid.as_str()) {
                b.conv_id = Some(cid.clone());
                b.offset = 0;
                lock(&self.bound_by_pane).insert(s.id.clone(), cid.clone());
                lock(&self.ever_bound).entry(cid.clone()).or_insert_with(|| s.id.clone());
                lock(&s.meta).antigravity_session_id = Some(cid);
            }
            return title;
        }
        None
    }

    /// Incrementally ingest new transcript turns and return live context metadata to merge into usage summary.
    pub fn refresh(&self, mgr: &PtyManager, s: &TerminalSession, tracker: Option<&UsageTracker>) -> Value {
        let st = self.state(&s.id);
        let mut b = lock(&st);
        let now = Instant::now();
        let throttled = b.checked.is_some_and(|t| now.duration_since(t) < REFRESH_MIN);
        if !throttled {
            b.checked = Some(now);
            let discover_title = self.ensure_bound(mgr, s, &mut b, now);
            let mut pending_rename: Option<String> = None;
            if let Some(cid) = b.conv_id.clone() {
                if let Some(t) = discover_title.or_else(|| query_db_title(&self.root, &cid)) {
                    if b.db_title.as_deref() != Some(t.as_str()) {
                        b.db_title = Some(t.clone());
                        pending_rename = Some(t);
                    }
                }
                let path = transcript_path_for(&self.root, &cid);
                if let Ok(meta) = std::fs::metadata(&path) {
                    let len = meta.len();
                    if len < b.offset {
                        b.offset = 0;
                    }
                    if len > b.offset {
                        let mut buf = Vec::new();
                        if let Ok(mut f) = std::fs::File::open(&path) {
                            if f.seek(SeekFrom::Start(b.offset)).is_ok() && f.read_to_end(&mut buf).is_ok() {
                                if let Some(nl) = buf.iter().rposition(|&ch| ch == b'\n') {
                                    let slice = &buf[..=nl];
                                    b.offset += slice.len() as u64;
                                    let text = String::from_utf8_lossy(slice);
                                    for line in text.lines() {
                                        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                                        let Some(o) = v.as_object() else { continue };
                                        if o.get("status").and_then(Value::as_str) != Some("DONE")
                                            || o.get("source").and_then(Value::as_str) != Some("MODEL")
                                        {
                                            continue;
                                        }
                                        let has_in = o.get("input_tokens").and_then(Value::as_i64);
                                        let has_out = o.get("output_tokens").and_then(Value::as_i64);
                                        if has_in.is_none() && has_out.is_none() {
                                            continue;
                                        }
                                        let input_tokens = has_in.unwrap_or(0).max(0);
                                        let cache_read_tokens = o.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0).max(0);
                                        let output_tokens = has_out.unwrap_or(0).max(0);
                                        let model = o.get("model").and_then(Value::as_str).unwrap_or("gemini-4-neon").to_string();
                                        let step_index = o.get("step_index").and_then(Value::as_i64).unwrap_or(0);
                                        let ts = o.get("created_at").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&s.created_at).to_string();
                                        let cost = estimate_cost(&model, input_tokens, cache_read_tokens, output_tokens);
                                        let ctx_tok = input_tokens + cache_read_tokens + output_tokens;
                                        let ctx_win = context_window_for(&model);
                                        let ctx_pct = ((ctx_tok as f64 / ctx_win as f64) * 100.0).round().clamp(0.0, 100.0) as i64;
                                        b.cum_tokens = b.cum_tokens.saturating_add(ctx_tok as u64);
                                        b.cum_cost += cost.unwrap_or(0.0);
                                        b.context_tokens = Some(ctx_tok);
                                        b.context_window = Some(ctx_win);
                                        b.context_percent = Some(ctx_pct);
                                        b.live_model = Some(model.clone());
                                        b.pending.push(json!({
                                            "session_id": cid,
                                            "uuid": format!("agy:{cid}:{step_index}"),
                                            "timestamp": ts,
                                            "model": model,
                                            "input_tokens": input_tokens,
                                            "output_tokens": output_tokens,
                                            "cache_creation_tokens": 0,
                                            "cache_read_tokens": cache_read_tokens,
                                            "estimated_cost_usd": cost,
                                        }));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(t) = tracker {
                    if !b.pending.is_empty() {
                        let events = std::mem::take(&mut b.pending);
                        if let Err(e) = t.ingest_antigravity_events(&s.id, &cid, &events, Some(&s.working_dir)) {
                            tracing::warn!(target: "studio.antigravity", "Antigravity usage ingest failed for {}: {e}", s.id);
                            b.pending = events;
                        }
                    }
                }
            }
            {
                let mut tr = lock(&s.tracker);
                if b.cum_tokens > 0 {
                    tr.total_tokens = b.cum_tokens;
                    tr.total_cost = b.cum_cost;
                }
                if let Some(pct) = b.context_percent {
                    tr.derived_context_percent = Some(pct);
                }
                if let Some(m) = &b.live_model {
                    tr.live_model = Some(m.clone());
                }
                if let Some(title) = pending_rename {
                    tr.cli_renamed = Some(title);
                }
            }
        }
        json!({
            "conversation_id": b.conv_id,
            "context_percent": b.context_percent,
            "context_tokens": b.context_tokens,
            "context_window": b.context_window,
            "live_model": b.live_model,
        })
    }

    pub fn remote_messages(&self, mgr: &PtyManager, s: &TerminalSession, roots: &[String]) -> Vec<Value> {
        let st = self.state(&s.id);
        let mut b = lock(&st);
        self.ensure_bound(mgr, s, &mut b, Instant::now());
        let Some(cid) = b.conv_id.clone() else { return Vec::new() };
        read_messages(&transcript_path_for(&self.root, &cid), roots)
    }

    /// Tail-read the latest DONE user/model text preview and transcript mtime for Remote v1.
    pub fn preview_and_updated_at(&self, mgr: &PtyManager, s: &TerminalSession) -> (Option<Value>, Option<String>) {
        let cid = {
            let st = self.state(&s.id);
            let mut b = lock(&st);
            self.ensure_bound(mgr, s, &mut b, Instant::now());
            b.conv_id.clone()
        };
        let Some(cid) = cid else { return (None, None) };
        let path = transcript_path_for(&self.root, &cid);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => return (None, None),
        };
        let updated_at = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| crate::remote::util::iso_from_epoch(d.as_secs_f64()));
        let len = meta.len();
        let start = len.saturating_sub(crate::preview::DEFAULT_TAIL_BYTES);
        let mut buf = Vec::new();
        if let Ok(mut f) = std::fs::File::open(&path) {
            if f.seek(SeekFrom::Start(start)).is_ok() {
                let _ = f.read_to_end(&mut buf);
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0);
        }
        let preview = lines.iter().rev().find_map(|line| {
            let v = serde_json::from_str::<Value>(line.trim()).ok()?;
            let o = v.as_object()?;
            if o.get("status").and_then(Value::as_str) != Some("DONE") {
                return None;
            }
            let (role, raw) = match (
                o.get("source").and_then(Value::as_str).unwrap_or(""),
                o.get("type").and_then(Value::as_str).unwrap_or(""),
            ) {
                ("USER_EXPLICIT", "USER_INPUT") => ("user", clean_user_prompt(o.get("content").and_then(Value::as_str).unwrap_or(""))),
                ("MODEL", "PLANNER_RESPONSE") => ("assistant", o.get("content").and_then(Value::as_str).unwrap_or("").trim().to_string()),
                _ => return None,
            };
            let collapsed = crate::preview::strip_markdown(&raw).split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                return None;
            }
            let clipped = if collapsed.chars().count() > crate::preview::MAX_PREVIEW_TEXT_LEN {
                let cut: String = collapsed.chars().take(crate::preview::MAX_PREVIEW_TEXT_LEN).collect();
                format!("{}…", cut.trim_end())
            } else {
                collapsed
            };
            Some(json!({
                "role": role,
                "text": clipped,
                "timestamp": o.get("created_at").cloned().unwrap_or(Value::Null),
            }))
        });
        (preview, updated_at)
    }

    pub fn desktop_messages(&self, mgr: &PtyManager, s: &TerminalSession) -> Value {
        let st = self.state(&s.id);
        let mut b = lock(&st);
        self.ensure_bound(mgr, s, &mut b, Instant::now());
        let Some(cid) = b.conv_id.clone() else {
            return json!({"messages": [], "jsonl_path": null});
        };
        let path = transcript_path_for(&self.root, &cid);
        let roots = if s.working_dir.is_empty() { Vec::new() } else { vec![s.working_dir.clone()] };
        let msgs = read_messages(&path, &roots);
        json!({"messages": msgs, "jsonl_path": path.to_string_lossy(), "antigravity_session_id": cid})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usage_json_maps_remaining_to_used_and_handles_errors() {
        let sample = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.183, "reset_time": "2027-01-02T03:59:28Z"},
                                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.858, "reset_time": "2026-12-28T18:01:59Z"}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id": "3p-5h", "window": "5h", "remaining_fraction": 1.0}
                            ]
                        }
                    ]
                }
            }
        });
        let out = parse_usage_json(&sample);
        assert_eq!(out["available"], true);
        let limits = out["limits"].as_array().unwrap();
        assert_eq!(limits.len(), 3);
        // 5-hour buckets sort ahead of weekly.
        assert_eq!(limits[0]["kind"], "3p-5h");
        assert_eq!(limits[0]["label"], "Claude & GPT (5-hour)");
        assert_eq!(limits[0]["percent"], 0.0);
        assert_eq!(limits[1]["kind"], "gemini-5h");
        assert_eq!(limits[1]["label"], "Gemini (5-hour)");
        assert_eq!(limits[1]["percent"], 14.2);
        assert_eq!(limits[2]["kind"], "gemini-weekly");
        assert_eq!(limits[2]["label"], "Gemini (weekly)");
        assert_eq!(limits[2]["percent"], 81.7);
        assert_eq!(limits[2]["severity"], "warning");

        let bad = parse_usage_json(&json!({"status": "ERROR"}));
        assert_eq!(bad["available"], false);
        assert_eq!(bad["reason"], "bad_response");
    }

    #[test]
    fn estimate_cost_covers_gemini_and_claude() {
        let c = estimate_cost("gemini-4-carbon-low", 100_000, 1_000_000, 10_000).unwrap();
        assert!((c - (0.25 + 0.25 + 0.15)).abs() < 1e-6);
        assert!(estimate_cost("gemini-4-neon-high", 1_000_000, 0, 0).unwrap() - 1.25 < 1e-6);
        assert!(estimate_cost("unknown-model", 100, 0, 100).is_none());
    }

    #[test]
    fn read_messages_maps_user_model_and_tool_steps() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("transcript.jsonl");
        let lines = [
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-12-28T13:00:00Z",
                "content": "<USER_REQUEST>\nCheck status\n</USER_REQUEST>\n<ADDITIONAL_METADATA>secret meta</ADDITIONAL_METADATA>"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-28T13:00:01Z",
                "thinking": "Looking at repo",
                "content": "Checking now.",
                "tool_calls": [{"name": "run_command"}]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-28T13:00:02Z",
                "content": "ok"
            }),
        ];
        std::fs::write(&p, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let msgs = read_messages(&p, &[]);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["blocks"][0]["text"], "Check status");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["blocks"][0]["type"], "thinking");
        assert_eq!(msgs[1]["blocks"][1]["text"], "Checking now.");
        assert_eq!(msgs[1]["blocks"][2]["name"], "run_command");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["blocks"][0]["text"], "ok");
    }

    #[test]
    fn binder_discovers_and_ingests_incrementally() {
        let d = tempfile::tempdir().unwrap();
        let cid = "11111111-2222-3333-4444-555555555555";
        let tr = transcript_path_for(d.path(), cid);
        std::fs::create_dir_all(tr.parent().unwrap()).unwrap();
        let line1 = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-28T13:00:00Z",
            "content": "working in C:/code/demo"
        });
        let line2 = json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-28T13:00:05Z",
            "model": "gemini-4-carbon-low",
            "input_tokens": 1000,
            "cache_read_tokens": 50000,
            "output_tokens": 200,
            "content": "done"
        });
        std::fs::write(&tr, format!("{line1}\n{line2}\n")).unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new(data_dir.path(), 8520);
        let tracker = UsageTracker::open(&data_dir.path().join("usage.sqlite3"), None).unwrap();
        let s = TerminalSession::bare("agy1", "antigravity", "C:/code/demo");
        let binder = AntigravityBinder::new(Some(d.path().to_path_buf()));

        let info = binder.refresh(&mgr, &s, Some(&tracker));
        assert_eq!(info["conversation_id"], cid);
        assert_eq!(info["context_tokens"], 51200);
        assert_eq!(info["context_window"], 512000);
        assert_eq!(info["context_percent"], 10);
        let summary = tracker.session_summary("agy1");
        assert_eq!(summary["total_tokens"], 51200);
        assert_eq!(summary["input_tokens"], 1000);
        assert_eq!(summary["cache_read_tokens"], 50000);
        assert_eq!(summary["output_tokens"], 200);
        // Re-running without new lines does not double-count.
        {
            let st = binder.state("agy1");
            lock(&st).checked = None;
        }
        binder.refresh(&mgr, &s, Some(&tracker));
        assert_eq!(tracker.session_summary("agy1")["total_tokens"], 51200);
    }

    #[test]
    fn latest_assistant_text_and_refresh_only_emits_changed_db_title() {
        let d = tempfile::tempdir().unwrap();
        let cid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let tr = transcript_path_for(d.path(), cid);
        std::fs::create_dir_all(tr.parent().unwrap()).unwrap();
        let lines = [
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "content": "working in C:/code/title-test"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "first reply"
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "content": "tool output"
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "thinking": "hmm",
                "tool_calls": [{"name": "run_command"}]
            }),
        ];
        std::fs::write(&tr, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();

        let db_path = d.path().join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, non_top_level INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, 0)",
            [cid, "Initial Title", r#"["file:///C:/code/title-test"]"#],
        )
        .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new(data_dir.path(), 8520);
        let s = TerminalSession::bare("agy-t", "antigravity", "C:/code/title-test");
        let binder = AntigravityBinder::new(Some(d.path().to_path_buf()));

        assert_eq!(binder.bound_conversation_id("agy-t"), None);
        assert_eq!(binder.latest_assistant_text(&mgr, &s).as_deref(), Some("first reply"));
        assert_eq!(binder.bound_conversation_id("agy-t").as_deref(), Some(cid));

        binder.refresh(&mgr, &s, None);
        assert_eq!(lock(&s.tracker).cli_renamed.as_deref(), Some("Initial Title"));

        // Clear cli_renamed like a manual Studio rename; unchanged DB title must not re-emit.
        lock(&s.tracker).cli_renamed = None;
        lock(&binder.state("agy-t")).checked = None;
        binder.refresh(&mgr, &s, None);
        assert_eq!(lock(&s.tracker).cli_renamed, None);

        // Changing DB title emits once.
        conn.execute("UPDATE conversation_summaries SET title = ?1 WHERE conversation_id = ?2", ["Renamed Title", cid]).unwrap();
        lock(&binder.state("agy-t")).checked = None;
        binder.refresh(&mgr, &s, None);
        assert_eq!(lock(&s.tracker).cli_renamed.as_deref(), Some("Renamed Title"));
    }

    #[test]
    fn refresh_concurrent_panes_does_not_deadlock() {
        let d = tempfile::tempdir().unwrap();
        for (cid, workdir) in [("conv-a", "C:/code/agy-a"), ("conv-b", "C:/code/agy-b")] {
            let tr = transcript_path_for(d.path(), cid);
            std::fs::create_dir_all(tr.parent().unwrap()).unwrap();
            let line = json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "content": format!("working in {workdir}")
            });
            std::fs::write(&tr, format!("{line}\n")).unwrap();
        }

        let data_dir = tempfile::tempdir().unwrap();
        let mgr = Arc::new(PtyManager::new(data_dir.path(), 8521));
        let pane_a = Arc::new(TerminalSession::bare("agy-a", "antigravity", "C:/code/agy-a"));
        let pane_b = Arc::new(TerminalSession::bare("agy-b", "antigravity", "C:/code/agy-b"));
        mgr.insert(pane_a.clone());
        mgr.insert(pane_b.clone());

        let binder = Arc::new(AntigravityBinder::new(Some(d.path().to_path_buf())));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();
        let handles: Vec<_> = [(pane_a, "conv-a"), (pane_b, "conv-b")]
            .into_iter()
            .map(|(pane, expected_cid)| {
                let mgr = mgr.clone();
                let binder = binder.clone();
                let barrier = barrier.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..100 {
                        {
                            let st = binder.state(&pane.id);
                            let mut b = lock(&st);
                            b.checked = None;
                            b.discover_checked = None;
                        }
                        let info = binder.refresh(&mgr, &pane, None);
                        assert_eq!(info["conversation_id"].as_str(), Some(expected_cid));
                    }
                    tx.send(pane.id.clone()).unwrap();
                })
            })
            .collect();
        drop(tx);
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(3)).expect("AntigravityBinder::refresh deadlocked");
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn resume_allows_older_db_conversation_and_writes_antigravity_session_id() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("conversation_summaries.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, last_modified_time TEXT, non_top_level INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, 0)",
            ["old-cid", "p.studio", r#"["file:///C:/code/plexar-studio"]"#, "2020-01-01 00:00:00+00:00"],
        )
        .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new(data_dir.path(), 8522);
        let pane = Arc::new(TerminalSession::bare("agy-res", "antigravity", "C:/code/plexar-studio"));
        mgr.insert(pane.clone());
        let binder = AntigravityBinder::new(Some(d.path().to_path_buf()));

        // Fresh pane without /resume does not steal an old conversation.
        let info = binder.refresh(&mgr, &pane, None);
        assert!(info["conversation_id"].is_null());

        // After typing /resume, discovery binds the older conversation and records its id on meta.
        lock(&pane.meta).resume_typed_at = Some(SystemTime::now());
        {
            let st = binder.state(&pane.id);
            let mut b = lock(&st);
            b.checked = None;
            b.discover_checked = None;
        }
        let info = binder.refresh(&mgr, &pane, None);
        assert_eq!(info["conversation_id"].as_str(), Some("old-cid"));
        assert_eq!(lock(&pane.meta).antigravity_session_id.as_deref(), Some("old-cid"));
        assert_eq!(lock(&pane.tracker).cli_renamed.as_deref(), Some("p.studio"));
    }
}
