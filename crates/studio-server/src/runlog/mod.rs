//! Persistent index of finished agent runs (Claude subagents, `codex exec`, workers).
//! An index, not a copy: each entry points at its transcript. Append-only JSONL at
//! `<data_dir>/runlog/runs.jsonl`, pruned to `retention_days` (default 90, 0 = forever).
//!
//! WIRING: `runlog::router(Arc::new(runlog::RunlogApi::global()))`. The router starts
//! the startup + daily prune itself. Producers call `runlog::record(entry)`.
//!
//! Routes: GET /api/runlog?q=&session=&kind=&limit=&before= ; GET /api/runlog/{id};
//! DELETE /api/runlog?confirm=1 ; GET|PUT /api/runlog/settings.

#[cfg(test)]
mod tests;

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    middleware,
    response::Response,
    routing::get,
    Router,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use crate::agents::json_resp;

pub const DEFAULT_RETENTION_DAYS: u32 = 90;
const TEXT_CHARS: usize = 2000;
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const DAY_S: f64 = 86_400.0;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn clip(v: &mut Value, key: &str) {
    if let Some(s) = v.get(key).and_then(Value::as_str).filter(|s| s.chars().count() > TEXT_CHARS) {
        let cut: String = s.chars().take(TEXT_CHARS).collect();
        v[key] = Value::String(cut);
    }
}

pub struct Store {
    dir: PathBuf,
    /// Ids already recorded (loaded lazily from the file); the dedupe set.
    seen: Mutex<Option<HashSet<String>>>,
}

impl Store {
    pub fn new(data_dir: PathBuf) -> Store {
        Store { dir: data_dir.join("runlog"), seen: Mutex::new(None) }
    }

    fn runs(&self) -> PathBuf {
        self.dir.join("runs.jsonl")
    }

    fn read_all(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.runs()).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    fn with_seen<T>(&self, f: impl FnOnce(&mut HashSet<String>) -> T) -> T {
        let mut g = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let set = g.get_or_insert_with(|| self.read_all().iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect());
        f(set)
    }

    /// True when `id` is not recorded yet (cheap pre-check before building an entry).
    pub fn wants(&self, id: &str) -> bool {
        self.with_seen(|s| !s.contains(id))
    }

    /// Append `entry` once per `id`. Returns whether it was written.
    pub fn record(&self, mut entry: Value) -> bool {
        let Some(id) = entry["id"].as_str().filter(|i| !i.is_empty()).map(str::to_string) else { return false };
        for k in ["description", "result_preview"] {
            clip(&mut entry, k);
        }
        if entry.get("ts").and_then(Value::as_f64).is_none() {
            entry["ts"] = json!(now());
        }
        self.with_seen(|seen| {
            if seen.contains(&id) {
                return false;
            }
            let ok = std::fs::create_dir_all(&self.dir).is_ok()
                && std::fs::OpenOptions::new().create(true).append(true).open(self.runs()).and_then(|mut f| writeln!(f, "{entry}")).is_ok();
            if ok {
                seen.insert(id);
            }
            ok
        })
    }

    /// Newest first. `q` matches description, parent title, cwd and result preview.
    pub fn query(&self, q: &str, session: &str, kind: &str, limit: usize, before: Option<f64>) -> Vec<Value> {
        let q = q.to_lowercase();
        let mut rows: Vec<Value> = self
            .read_all()
            .into_iter()
            .filter(|e| session.is_empty() || e["parent_session_id"] == session)
            .filter(|e| kind.is_empty() || e["kind"] == kind)
            .filter(|e| before.is_none_or(|b| e["ts"].as_f64().unwrap_or(0.0) < b))
            .filter(|e| q.is_empty() || ["description", "parent_title", "cwd", "result_preview"].iter().any(|k| e[*k].as_str().is_some_and(|s| s.to_lowercase().contains(&q))))
            .collect();
        rows.sort_by(|a, b| b["ts"].as_f64().unwrap_or(0.0).total_cmp(&a["ts"].as_f64().unwrap_or(0.0)));
        rows.truncate(limit.clamp(1, MAX_LIMIT));
        rows
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.read_all().into_iter().find(|e| e["id"] == id)
    }

    /// Drop entries older than `retention_days` (0 = keep all); returns how many went.
    /// Rewrites atomically (temp file + rename).
    pub fn prune(&self, retention_days: u32, at: f64) -> usize {
        if retention_days == 0 {
            return 0;
        }
        let cutoff = at - retention_days as f64 * DAY_S;
        let all = self.read_all();
        let keep: Vec<&Value> = all.iter().filter(|e| e["ts"].as_f64().unwrap_or(0.0) >= cutoff).collect();
        let gone = all.len() - keep.len();
        if gone > 0 {
            let body: String = keep.iter().map(|e| format!("{e}\n")).collect();
            let tmp = self.dir.join("runs.jsonl.tmp");
            if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, self.runs())).is_err() {
                return 0;
            }
        }
        gone
    }

    /// Clear all entries. The dedupe set is kept so a run still listed in the sidebar is not re-recorded.
    pub fn clear(&self) -> bool {
        match std::fs::remove_file(self.runs()) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }

    pub fn retention_days(&self) -> u32 {
        std::fs::read_to_string(self.dir.join("settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["retention_days"].as_u64())
            .map(|d| d.min(u32::MAX as u64) as u32)
            .unwrap_or(DEFAULT_RETENTION_DAYS)
    }

    pub fn set_retention_days(&self, days: u32) -> bool {
        std::fs::create_dir_all(&self.dir).is_ok() && std::fs::write(self.dir.join("settings.json"), json!({"retention_days": days}).to_string()).is_ok()
    }
}

static GLOBAL: LazyLock<Arc<Store>> = LazyLock::new(|| Arc::new(Store::new(crate::app_paths::data_dir().to_path_buf())));

/// Record one finished run into the app-wide store. BLOCKING (file I/O).
pub fn record(entry: Value) -> bool {
    GLOBAL.record(entry)
}

/// Cheap check producers use to skip building an entry that is already logged.
pub fn wants(id: &str) -> bool {
    GLOBAL.wants(id)
}

pub struct RunlogApi {
    store: Arc<Store>,
}

impl RunlogApi {
    pub fn new(store: Arc<Store>) -> RunlogApi {
        RunlogApi { store }
    }

    pub fn global() -> RunlogApi {
        RunlogApi { store: GLOBAL.clone() }
    }

    fn start_background(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let store = self.store.clone();
        rt.spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(86_400));
            loop {
                every.tick().await; // first tick is immediate: the startup prune
                let s = store.clone();
                let _ = tokio::task::spawn_blocking(move || s.prune(s.retention_days(), now())).await;
            }
        });
    }
}

pub fn router(api: Arc<RunlogApi>) -> Router {
    api.start_background();
    Router::new()
        .route("/api/runlog", get(list).delete(clear))
        .route("/api/runlog/settings", get(settings_get).put(settings_put))
        .route("/api/runlog/{id}", get(one))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn list(State(api): State<Arc<RunlogApi>>, Query(p): Query<HashMap<String, String>>) -> Response {
    let g = |k: &str| p.get(k).cloned().unwrap_or_default();
    let (q, session, kind) = (g("q"), g("session"), g("kind"));
    let limit = p.get("limit").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_LIMIT);
    let before = p.get("before").and_then(|v| v.parse().ok());
    let rows = blocking(move || api.store.query(&q, &session, &kind, limit, before)).await.unwrap_or_default();
    json_resp(200, json!({"runs": rows}))
}

async fn one(State(api): State<Arc<RunlogApi>>, UrlPath(id): UrlPath<String>) -> Response {
    match blocking(move || api.store.get(&id)).await.flatten() {
        Some(e) => json_resp(200, e),
        None => json_resp(404, json!({"error": "Run not found"})),
    }
}

async fn clear(State(api): State<Arc<RunlogApi>>, Query(p): Query<HashMap<String, String>>) -> Response {
    if p.get("confirm").map(String::as_str) != Some("1") {
        return json_resp(400, json!({"error": "Pass ?confirm=1 to clear the run log"}));
    }
    let ok = blocking(move || api.store.clear()).await.unwrap_or(false);
    json_resp(if ok { 200 } else { 500 }, json!({"ok": ok}))
}

async fn settings_get(State(api): State<Arc<RunlogApi>>) -> Response {
    let days = blocking(move || api.store.retention_days()).await.unwrap_or(DEFAULT_RETENTION_DAYS);
    json_resp(200, json!({"retention_days": days}))
}

async fn settings_put(State(api): State<Arc<RunlogApi>>, body: Bytes) -> Response {
    let days = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["retention_days"].as_u64()).filter(|d| *d <= 36_500);
    let Some(days) = days else { return json_resp(400, json!({"error": "retention_days must be a whole number 0-36500"})) };
    let ok = blocking(move || api.store.set_retention_days(days as u32)).await.unwrap_or(false);
    json_resp(if ok { 200 } else { 500 }, json!({"ok": ok, "retention_days": days}))
}
