//! Read-only server-side reads of Plexar-Framework (port of
//! `web/framework_client.py` and the four routes in `web/server.py` 2189-2280).
//!
//! WIRING (one line in `app()`'s `sub_routers`):
//!
//! ```ignore
//! crate::framework::router(Arc::new(crate::framework::FrameworkApi::new(store.clone()))),
//! ```
//!
//! Background publisher (optional, in `main.rs` after the runtime exists):
//!
//! ```ignore
//! tokio::spawn(framework_api.clone().session_names_loop(Arc::new(move || rows_of_live_sessions())));
//! ```
//!
//! RULES: every route is ALWAYS 200 (a framework that is down, misconfigured or
//! answering garbage must never become a 5xx: this feeds a rail badge and toast
//! polls). Read-only: the only write this module makes is the session directory
//! `PUT /api/orch/studio/sessions`, which is Studio publishing its own names.
//! An unreachable framework is logged ONCE per outage, not on every poll.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Map, Value};

use crate::settings::SettingsStore;

#[cfg(test)]
mod tests;

const TIMEOUT: Duration = Duration::from_secs(2);
const USER_AGENT: &str = "PlexarStudio/1.0";
const EVENTS_LIMIT: usize = 200;
const MAX_PAGES: usize = 5;
const ORCH_PAGE: usize = 200;
const ORCH_SEED_PAGE: usize = 500;
const ORCH_SEED_MAX_PAGES: usize = 8;
const NAMES_MAX: usize = 500;
pub const NAMES_INTERVAL: Duration = Duration::from_secs(15);
pub const NAMES_RESEND: Duration = Duration::from_secs(300);
const DEFAULT_BASE: &str = "http://127.0.0.1:8430";
const ORCH_EVENT_FIELDS: [&str; 11] = ["id", "ts", "run_id", "session_id", "step", "ok", "worker", "rule", "detail", "kind", "close_status"];
const RUN_FIELDS: [&str; 8] = ["run_id", "state", "stage", "loop", "task", "cwd", "started_at", "updated_at"];

/// Why a framework read failed, mapped 1:1 onto the `reason` strings.
#[derive(Debug)]
enum Fail {
    Http(u16),
    Unreachable(String),
    Timeout(String),
    Bad(String),
}

impl Fail {
    fn reason(&self) -> String {
        match self {
            Fail::Http(c) => format!("http {c}"),
            Fail::Unreachable(_) => "unreachable".into(),
            Fail::Timeout(_) => "timeout".into(),
            Fail::Bad(_) => "bad response".into(),
        }
    }
}

pub struct FrameworkApi {
    store: Arc<SettingsStore>,
    http: reqwest::Client,
    unreachable_logged: Mutex<HashSet<String>>,
    events_refusal_logged: Mutex<HashSet<String>>,
}

fn down(base: &str, reason: &str) -> Value {
    json!({"up": false, "base": base, "reason": reason})
}

/// `http(s)://host...` or None. Trailing slash stripped.
fn validate_base_url(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(url.trim_end_matches('/').to_string())
}

/// `urllib.parse.urlencode`: quote_plus over `A-Za-z0-9_.-~`.
pub fn urlencode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// Python `int(x or 0)` over a JSON value: falsy is 0, numbers truncate, a numeric
/// string parses, anything else is the TypeError/ValueError that Python raised.
fn int_or_zero(v: Option<&Value>) -> Result<i64, ()> {
    match v {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(b)) => Ok(*b as i64),
        Some(Value::Number(n)) => Ok(n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0)),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| ()),
        Some(Value::Array(a)) if a.is_empty() => Ok(0),
        Some(Value::Object(o)) if o.is_empty() => Ok(0),
        Some(_) => Err(()),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

impl FrameworkApi {
    pub fn new(store: Arc<SettingsStore>) -> Self {
        FrameworkApi {
            store,
            http: reqwest::Client::builder().timeout(TIMEOUT).connect_timeout(Duration::from_millis(1500)).user_agent(USER_AGENT).build().unwrap_or_default(),
            unreachable_logged: Mutex::new(HashSet::new()),
            events_refusal_logged: Mutex::new(HashSet::new()),
        }
    }

    /// `settings.framework.url`, re-read on every call so a fresh Settings save
    /// takes effect immediately. BLOCKING (settings.json read).
    pub fn base_url(&self) -> String {
        let url = self.store.read().get("framework").and_then(|f| f.get("url")).and_then(|u| u.as_str()).unwrap_or("").to_string();
        if url.is_empty() {
            DEFAULT_BASE.to_string()
        } else {
            url
        }
    }

    fn log_unreachable(&self, base: &str, why: &str) {
        let mut set = self.unreachable_logged.lock().unwrap_or_else(|p| p.into_inner());
        if set.insert(base.to_string()) {
            tracing::info!(target: "studio.framework", "framework unreachable at {base} (logged once until it answers): {why}");
        }
    }

    fn mark_reachable(&self, base: &str) {
        let mut set = self.unreachable_logged.lock().unwrap_or_else(|p| p.into_inner());
        if set.remove(base) {
            tracing::info!(target: "studio.framework", "framework answering again at {base}");
        }
    }

    async fn get_json(&self, url: &str) -> Result<Map<String, Value>, Fail> {
        let resp = self.http.get(url).header("Accept", "application/json").send().await.map_err(classify)?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Err(Fail::Http(status));
        }
        let bytes = resp.bytes().await.map_err(classify)?;
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err(Fail::Bad("framework response was not a JSON object".into())),
            Err(e) => Err(Fail::Bad(e.to_string())),
        }
    }

    async fn put_json(&self, url: &str, body: &Value) -> Result<(), Fail> {
        let resp = self
            .http
            .put(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(classify)?;
        if !resp.status().is_success() {
            return Err(Fail::Http(resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(classify)?;
        if bytes.is_empty() {
            return Ok(());
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(_)) => Ok(()),
            _ => Err(Fail::Bad("framework response was not a JSON object".into())),
        }
    }

    /// Map a failure to the body, logging the way each Python arm did.
    fn fail_body(&self, base: &str, f: &Fail, what: &str) -> Value {
        match f {
            Fail::Unreachable(why) => self.log_unreachable(base, why),
            Fail::Http(_) => tracing::info!(target: "studio.framework", "framework {what} refused: {}", f.reason()),
            Fail::Timeout(why) => tracing::info!(target: "studio.framework", "framework request timed out or errored: {why}"),
            Fail::Bad(why) => tracing::info!(target: "studio.framework", "framework returned unparseable/unexpected JSON: {why}"),
        }
        down(base, &f.reason())
    }

    async fn orch_running(&self, base: &str) -> Option<usize> {
        match self.get_json(&format!("{base}/api/orch/runs")).await {
            Ok(m) => m.get("runs").and_then(|r| r.as_array()).map(Vec::len),
            Err(_) => None,
        }
    }

    async fn legacy_buckets(&self, base: &str) -> (Map<String, Value>, i64) {
        let r = async {
            let summary = self.get_json(&format!("{base}/api/summary")).await.ok()?;
            let daemon = self.get_json(&format!("{base}/api/daemon")).await.ok()?;
            let buckets = merge_buckets(&summary, &daemon).ok()?;
            let pending = int_or_zero(summary.get("pending_approvals")).ok()?;
            Some((buckets, pending))
        }
        .await;
        r.unwrap_or_default()
    }

    /// Merge `/api/summary` and `/api/daemon` (or the orch-era `/api/orch/runs`).
    pub async fn fetch_summary(&self, base: &str) -> Value {
        let Some(validated) = validate_base_url(base) else { return down(base, "bad url") };

        if let Some(running) = self.orch_running(&validated).await {
            let (buckets, pending) = self.legacy_buckets(&validated).await;
            self.mark_reachable(&validated);
            return json!({"up": true, "base": validated, "orch": true, "pending_approvals": pending, "running": running, "buckets": buckets});
        }

        let (summary, daemon) = match async {
            let s = self.get_json(&format!("{validated}/api/summary")).await?;
            let d = self.get_json(&format!("{validated}/api/daemon")).await?;
            Ok::<_, Fail>((s, d))
        }
        .await
        {
            Ok(x) => x,
            Err(f) => return self.fail_body(&validated, &f, "/api/summary or /api/daemon"),
        };

        let shaped = (|| -> Result<(i64, i64, Map<String, Value>), ()> {
            Ok((int_or_zero(summary.get("pending_approvals"))?, int_or_zero(summary.get("running"))?, merge_buckets(&summary, &daemon)?))
        })();
        let Ok((pending, running, buckets)) = shaped else {
            tracing::info!(target: "studio.framework", "framework summary/daemon had unexpected shape");
            return down(&validated, "bad response");
        };
        self.mark_reachable(&validated);
        json!({"up": true, "base": validated, "orch": false, "pending_approvals": pending, "running": running, "buckets": buckets})
    }

    /// Paginate `/api/events?limit=200&since=`.
    pub async fn fetch_events(&self, base: &str, since: Option<&str>) -> Value {
        let Some(validated) = validate_base_url(base) else { return down(base, "bad url") };
        let mut events: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = since.map(str::to_string);
        let outcome: Result<(), Fail> = async {
            for _page in 0..MAX_PAGES {
                let limit = EVENTS_LIMIT.to_string();
                let mut pairs = vec![("limit", limit.as_str())];
                if let Some(c) = cursor.as_deref().filter(|c| !c.is_empty()) {
                    pairs.push(("since", c));
                }
                let page = self.get_json(&format!("{validated}/api/events?{}", urlencode(&pairs))).await?;
                let page_events: Vec<Value> = match page.get("events") {
                    None | Some(Value::Null) => vec![],
                    Some(Value::Array(a)) => a.clone(),
                    Some(_) => return Err(Fail::Bad("events field was not a list".into())),
                };
                for ev in &page_events {
                    let Some(ev) = ev.as_object() else { return Err(Fail::Bad("event was not an object".into())) };
                    let sid = match ev.get("session_id") {
                        Some(Value::String(s)) if s.is_empty() => Value::Null,
                        Some(v) => v.clone(),
                        None => Value::Null,
                    };
                    events.push(json!({
                        "task_id": ev.get("task_id").cloned().unwrap_or(Value::Null),
                        "bucket": ev.get("bucket").cloned().unwrap_or(Value::Null),
                        "to": ev.get("to").cloned().unwrap_or(Value::Null),
                        "gate_exit": ev.get("gate_exit").cloned().unwrap_or(Value::Null),
                        "branch": ev.get("branch").cloned().unwrap_or(Value::Null),
                        "session_id": sid,
                    }));
                }
                cursor = match page.get("cursor") {
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(Value::Null) | None => None,
                    Some(v) => Some(v.to_string()),
                };
                if page_events.len() != EVENTS_LIMIT || cursor.as_deref().is_none_or(str::is_empty) {
                    break;
                }
            }
            Ok(())
        }
        .await;
        if let Err(f) = outcome {
            if let Fail::Http(_) = f {
                // An orch-era framework has no /api/events and is asked every 10 s:
                // say so once, not on every poll.
                let first = self.events_refusal_logged.lock().unwrap_or_else(|p| p.into_inner()).insert(validated.clone());
                if first {
                    tracing::info!(target: "studio.framework", "framework /api/events refused (logged once): {}", f.reason());
                }
                return down(&validated, &f.reason());
            }
            return self.fail_body(&validated, &f, "/api/events");
        }
        self.mark_reachable(&validated);
        let out_cursor = cursor.filter(|c| !c.is_empty()).unwrap_or_else(|| since.unwrap_or("").to_string());
        json!({"up": true, "base": validated, "events": events, "cursor": out_cursor})
    }

    /// `/api/orch/events`. `since: None` SEEDS: pages to the end, discards the
    /// events and returns only the final cursor so history is never toasted.
    pub async fn fetch_orch_events(&self, base: &str, since: Option<i64>) -> Value {
        let Some(validated) = validate_base_url(base) else { return down(base, "bad url") };
        let seeding = since.is_none();
        let mut cursor: i64 = since.unwrap_or(0);
        let limit = if seeding { ORCH_SEED_PAGE } else { ORCH_PAGE };
        let mut events: Vec<Value> = Vec::new();
        let outcome: Result<(), Fail> = async {
            let pages = if seeding { ORCH_SEED_MAX_PAGES } else { MAX_PAGES };
            for _ in 0..pages {
                let (c, l) = (cursor.to_string(), limit.to_string());
                let q = urlencode(&[("since", &c), ("limit", &l)]);
                let page = self.get_json(&format!("{validated}/api/orch/events?{q}")).await?;
                let page_events: Vec<Value> = match page.get("events") {
                    None | Some(Value::Null) => vec![],
                    Some(Value::Array(a)) => a.clone(),
                    Some(_) => return Err(Fail::Bad("events field was not a list".into())),
                };
                if let Some(next) = page.get("cursor").and_then(|v| v.as_i64()) {
                    if next > cursor {
                        cursor = next;
                    }
                }
                if !seeding {
                    for ev in &page_events {
                        let Some(ev) = ev.as_object() else { continue };
                        if truthy(ev.get("kind")) {
                            let mut row = Map::new();
                            for k in ORCH_EVENT_FIELDS {
                                row.insert(k.to_string(), ev.get(k).cloned().unwrap_or(Value::Null));
                            }
                            if !truthy(row.get("session_id")) {
                                row.insert("session_id".into(), Value::Null);
                            }
                            events.push(Value::Object(row));
                        }
                    }
                }
                let done = if seeding { page_events.is_empty() } else { page_events.len() != limit };
                if done {
                    break;
                }
            }
            Ok(())
        }
        .await;
        if let Err(f) = outcome {
            return self.fail_body(&validated, &f, "/api/orch/events");
        }
        self.mark_reachable(&validated);
        json!({"up": true, "base": validated, "events": events, "cursor": cursor, "seeded": seeding})
    }

    /// Open orchestration runs, trimmed to the fields the page reads.
    pub async fn fetch_orch_runs(&self, base: &str) -> Value {
        let Some(validated) = validate_base_url(base) else { return down(base, "bad url") };
        let outcome = async {
            let m = self.get_json(&format!("{validated}/api/orch/runs")).await?;
            let runs = m.get("runs").and_then(|r| r.as_array()).ok_or_else(|| Fail::Bad("runs field was not a list".into()))?;
            Ok::<_, Fail>(runs.iter().filter_map(|r| r.as_object()).filter(|r| truthy(r.get("run_id"))).map(shape_run).collect::<Vec<_>>())
        }
        .await;
        match outcome {
            Ok(shaped) => {
                self.mark_reachable(&validated);
                json!({"up": true, "base": validated, "runs": shaped})
            }
            Err(f) => self.fail_body(&validated, &f, "/api/orch/runs"),
        }
    }

    /// `PUT /api/orch/studio/sessions`: Studio publishes its own pane names.
    pub async fn put_session_names(&self, base: &str, sessions: &[Value]) -> Value {
        let Some(validated) = validate_base_url(base) else { return down(base, "bad url") };
        let rows = session_directory(sessions);
        match self.put_json(&format!("{validated}/api/orch/studio/sessions"), &json!({"sessions": rows})).await {
            Ok(()) => {
                self.mark_reachable(&validated);
                json!({"up": true, "base": validated, "sent": rows.len()})
            }
            Err(f) => {
                if let Fail::Unreachable(why) = &f {
                    self.log_unreachable(&validated, why);
                }
                down(&validated, &f.reason())
            }
        }
    }

    /// Publish the directory when it changed, or every `NAMES_RESEND`. Runs until
    /// the task is dropped. `rows` returns `{id,name,cwd,parent_id}` of every live
    /// session.
    pub async fn session_names_loop(self: Arc<Self>, rows: Arc<dyn Fn() -> Vec<Value> + Send + Sync>) {
        let mut last_sent: Option<Vec<Value>> = None;
        let mut last_ok = std::time::Instant::now();
        loop {
            tokio::time::sleep(NAMES_INTERVAL).await;
            let current = session_directory(&rows());
            if last_sent.as_ref() == Some(&current) && last_ok.elapsed() < NAMES_RESEND {
                continue;
            }
            if current.is_empty() && last_sent.is_none() {
                continue;
            }
            let api = self.clone();
            let base = match tokio::task::spawn_blocking(move || api.base_url()).await {
                Ok(b) => b,
                Err(_) => continue,
            };
            let result = self.put_session_names(&base, &current).await;
            if result["up"] == json!(true) {
                last_sent = Some(current);
                last_ok = std::time::Instant::now();
            }
        }
    }
}

fn classify(e: reqwest::Error) -> Fail {
    if e.is_timeout() && !e.is_connect() {
        Fail::Timeout(e.to_string())
    } else if e.is_decode() || e.is_body() {
        Fail::Bad(e.to_string())
    } else {
        Fail::Unreachable(e.to_string())
    }
}

fn as_obj(v: Option<&Value>) -> Result<Map<String, Value>, ()> {
    match v {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(o)) => Ok(o.clone()),
        Some(other) if !truthy(Some(other)) => Ok(Map::new()),
        Some(_) => Err(()),
    }
}

fn merge_buckets(summary: &Map<String, Value>, daemon: &Map<String, Value>) -> Result<Map<String, Value>, ()> {
    let daemon_buckets = as_obj(daemon.get("buckets"))?;
    let summary_buckets = as_obj(summary.get("buckets"))?;
    let mut names: Vec<&String> = daemon_buckets.keys().collect();
    for k in summary_buckets.keys() {
        if !daemon_buckets.contains_key(k) {
            names.push(k);
        }
    }
    let mut out = Map::new();
    for name in names {
        let d = as_obj(daemon_buckets.get(name))?;
        let s = as_obj(summary_buckets.get(name))?;
        out.insert(
            name.clone(),
            json!({"cwd": d.get("cwd").cloned().unwrap_or(Value::Null), "pending_approvals": int_or_zero(s.get("pending_approvals"))?}),
        );
    }
    Ok(out)
}

fn shape_run(run: &Map<String, Value>) -> Value {
    let gate_exit = run.get("gate").and_then(|g| g.as_object()).and_then(|g| g.get("exit")).cloned().unwrap_or(Value::Null);
    let mut row = Map::new();
    for k in RUN_FIELDS {
        row.insert(k.to_string(), run.get(k).cloned().unwrap_or(Value::Null));
    }
    let or_null = |v: Option<&Value>| if truthy(v) { v.cloned().unwrap() } else { Value::Null };
    row.insert("orchestrator_session_id".into(), or_null(run.get("orchestrator_session_id")));
    row.insert("orchestrator_session_name".into(), or_null(run.get("orchestrator_session_name")));
    row.insert("gate_exit".into(), gate_exit);
    let workers: Vec<Value> = run
        .get("workers")
        .and_then(|w| w.as_array())
        .map(|ws| {
            ws.iter()
                .filter_map(|w| w.as_object())
                .map(|w| {
                    json!({
                        "worker": w.get("worker").cloned().unwrap_or(Value::Null),
                        "lane": w.get("lane").cloned().unwrap_or(Value::Null),
                        "status": w.get("status").cloned().unwrap_or(Value::Null),
                        "session_id": or_null(w.get("session_id")),
                        "session_name": or_null(w.get("session_name")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    row.insert("workers".into(), Value::Array(workers));
    Value::Object(row)
}

fn valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// The rows worth sending: valid ids only, text capped, ids never truncated. A
/// row whose id the framework would refuse is DROPPED, because one bad id makes
/// the framework refuse the whole request and every name with it.
pub fn session_directory(sessions: &[Value]) -> Vec<Value> {
    let cap = |v: Option<&Value>, n: usize| -> String { v.and_then(|x| x.as_str()).unwrap_or("").chars().take(n).collect() };
    let mut out = Vec::new();
    for row in sessions {
        let Some(id) = row.get("id").and_then(|v| v.as_str()).filter(|s| valid_session_id(s)) else { continue };
        let parent = row.get("parent_id").and_then(|v| v.as_str()).filter(|p| valid_session_id(p));
        out.push(json!({
            "id": id,
            "name": cap(row.get("name"), 100),
            "cwd": cap(row.get("cwd"), 300),
            "parent_id": parent,
        }));
        if out.len() >= NAMES_MAX {
            break;
        }
    }
    out
}

pub fn router(api: Arc<FrameworkApi>) -> Router {
    Router::new()
        .route("/api/framework/summary", get(summary))
        .route("/api/framework/events", get(events))
        .route("/api/framework/orch-runs", get(orch_runs))
        .route("/api/framework/orch-events", get(orch_events))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

async fn base_of(api: &Arc<FrameworkApi>) -> String {
    let a = api.clone();
    tokio::task::spawn_blocking(move || a.base_url()).await.unwrap_or_else(|_| DEFAULT_BASE.to_string())
}

fn ok(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}

async fn summary(State(api): State<Arc<FrameworkApi>>) -> Response {
    let base = base_of(&api).await;
    ok(api.fetch_summary(&base).await)
}

#[derive(serde::Deserialize)]
struct SinceQuery {
    since: Option<String>,
}

async fn events(State(api): State<Arc<FrameworkApi>>, Query(q): Query<SinceQuery>) -> Response {
    let base = base_of(&api).await;
    ok(api.fetch_events(&base, q.since.as_deref()).await)
}

async fn orch_runs(State(api): State<Arc<FrameworkApi>>) -> Response {
    let base = base_of(&api).await;
    ok(api.fetch_orch_runs(&base).await)
}

async fn orch_events(State(api): State<Arc<FrameworkApi>>, Query(q): Query<SinceQuery>) -> Response {
    // `since: int | None`: a non-integer is FastAPI's 422, a negative clamps to 0.
    let since = match q.since.as_deref() {
        None => None,
        Some(s) => match s.trim().parse::<i64>() {
            Ok(n) => Some(n.max(0)),
            Err(_) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": [{
                        "type": "int_parsing", "loc": ["query", "since"],
                        "msg": "Input should be a valid integer, unable to parse string as an integer", "input": s,
                    }]})),
                )
                    .into_response()
            }
        },
    };
    let base = base_of(&api).await;
    ok(api.fetch_orch_events(&base, since).await)
}
