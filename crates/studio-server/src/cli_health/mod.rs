//! N8: CLI install, version and sign-in health per harness.
//!
//! `GET /api/cli-health` reads (cached) `<bin> --version` and `npm view <pkg> version`;
//! `POST /api/cli-health/{harness}/update` is the ONLY thing that runs an update.
//!
//! WIRING: `cli_health::router(Arc::new(CliHealthApi::new()))` (see the wire note).

#[cfg(test)]
mod tests;

use axum::{
    extract::{Path as UrlPath, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const VERSION_TTL: Duration = Duration::from_secs(10 * 60);
const LATEST_TTL: Duration = Duration::from_secs(6 * 3600);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const LATEST_TIMEOUT: Duration = Duration::from_secs(10);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);
const OUTPUT_TAIL: usize = 4096;
const HARNESSES: [&str; 5] = ["claude-code", "codex", "antigravity", "cursor-agent", "plexar-harness"];

static SEMVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+\.\d+\.\d+[0-9A-Za-z.+-]*").expect("semver regex"));

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn npm_pkg(harness: &str) -> Option<&'static str> {
    match harness {
        "claude-code" => Some("@anthropic-ai/claude-code"),
        "codex" => Some("@openai/codex"),
        _ => None,
    }
}

/// `(program, args)` run by the update POST, or None when the harness has no updater.
fn update_cmd(harness: &str) -> Option<(&'static str, &'static [&'static str])> {
    match harness {
        "claude-code" => Some(("npm", &["i", "-g", "@anthropic-ai/claude-code"])),
        "codex" => Some(("npm", &["i", "-g", "@openai/codex"])),
        "cursor-agent" => Some(("cursor-agent", &["update"])),
        "antigravity" => Some(("agy", &["update"])),
        _ => None,
    }
}

pub fn parse_version(out: &str) -> Option<String> {
    if let Some(m) = SEMVER.find(out) {
        return Some(m.as_str().to_string());
    }
    out.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(64).collect())
}

fn tail(mut bytes: Vec<u8>) -> String {
    if bytes.len() > OUTPUT_TAIL {
        bytes.drain(..bytes.len() - OUTPUT_TAIL);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Runs a process with a deadline; `(exit_code, combined stdout+stderr)`, None if it
/// could not start or timed out (killed).
fn run_capture(prog: &Path, args: &[&str], search_path: &str, timeout: Duration) -> Option<(i32, Vec<u8>)> {
    let mut child = crate::process::hidden_command(prog)
        .args(args)
        .env("PATH", search_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut so = child.stdout.take()?;
    let mut se = child.stderr.take()?;
    let t1 = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let t2 = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut out = t1.join().unwrap_or_default();
    out.extend(t2.join().unwrap_or_default());
    Some((code, out))
}

type Cache = Mutex<HashMap<String, (Instant, Option<String>)>>;

pub struct CliHealthApi {
    home: PathBuf,
    search_path: String,
    version_cache: Cache,
    latest_cache: Cache,
    /// Child processes spawned (version, npm view, update); tests assert on it.
    pub spawns: AtomicUsize,
}

impl Default for CliHealthApi {
    fn default() -> Self {
        Self::new()
    }
}

impl CliHealthApi {
    pub fn new() -> Self {
        Self::with_env(dirs::home_dir().unwrap_or_default(), std::env::var("PATH").unwrap_or_default())
    }

    pub fn with_env(home: PathBuf, search_path: String) -> Self {
        Self { home, search_path, version_cache: Default::default(), latest_cache: Default::default(), spawns: AtomicUsize::new(0) }
    }

    /// Same resolution the launcher uses; cursor-agent is PATH-only.
    fn resolve(&self, harness: &str) -> Option<(PathBuf, String)> {
        if harness == "cursor-agent" {
            let cwd = std::env::current_dir().unwrap_or_default();
            return which::which_in("cursor-agent", Some(&self.search_path), cwd).ok().map(|p| (p, self.search_path.clone()));
        }
        crate::launch::resolve_cli(harness, &self.search_path, &self.home).ok().map(|(p, sp)| (PathBuf::from(p), sp))
    }

    fn cached(&self, cache: &Cache, key: &str, ttl: Duration, fill: impl FnOnce() -> Option<String>) -> Option<String> {
        if let Some((at, v)) = lock(cache).get(key) {
            if at.elapsed() < ttl {
                return v.clone();
            }
        }
        let v = fill();
        lock(cache).insert(key.to_string(), (Instant::now(), v.clone()));
        v
    }

    fn signed_in(&self, harness: &str) -> Value {
        match harness {
            "claude-code" => {
                let key = std::env::var("ANTHROPIC_API_KEY").map(|k| !k.trim().is_empty()).unwrap_or(false);
                json!(key || self.home.join(".claude").join(".credentials.json").is_file())
            }
            "codex" => json!(self.home.join(".codex").join("auth.json").is_file()),
            _ => Value::Null,
        }
    }

    fn entry(&self, harness: &str) -> Value {
        let resolved = self.resolve(harness);
        let update = update_cmd(harness).map(|(p, a)| format!("{p} {}", a.join(" ")));
        let version = resolved.as_ref().and_then(|(path, sp)| {
            self.cached(&self.version_cache, harness, VERSION_TTL, || {
                self.spawns.fetch_add(1, Ordering::SeqCst);
                let (code, out) = run_capture(path, &["--version"], sp, VERSION_TIMEOUT)?;
                if code != 0 {
                    return None;
                }
                parse_version(&String::from_utf8_lossy(&out))
            })
        });
        let latest = npm_pkg(harness).and_then(|pkg| {
            self.cached(&self.latest_cache, harness, LATEST_TTL, || {
                let cwd = std::env::current_dir().unwrap_or_default();
                let npm = which::which_in("npm", Some(&self.search_path), cwd).ok()?;
                self.spawns.fetch_add(1, Ordering::SeqCst);
                let (code, out) = run_capture(&npm, &["view", pkg, "version"], &self.search_path, LATEST_TIMEOUT)?;
                if code != 0 {
                    return None;
                }
                SEMVER.find(&String::from_utf8_lossy(&out)).map(|m| m.as_str().to_string())
            })
        });
        json!({
            "harness": harness,
            "installed": resolved.is_some(),
            "path": resolved.as_ref().map(|(p, _)| p.to_string_lossy().to_string()),
            "version": version,
            "latest": latest,
            "signed_in": self.signed_in(harness),
            "update_command": update,
        })
    }

    pub fn status(&self) -> Value {
        let items: Vec<Value> = std::thread::scope(|s| {
            let hs: Vec<_> = HARNESSES.iter().map(|h| s.spawn(move || self.entry(h))).collect();
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        json!({ "harnesses": items })
    }

    /// Only ever called from the explicit POST. `Err` = (status, message).
    pub fn update(&self, harness: &str) -> Result<Value, (u16, String)> {
        let (prog, args) = update_cmd(harness).ok_or((400, format!("no update command for {harness}")))?;
        let cwd = std::env::current_dir().unwrap_or_default();
        let exe = if prog == "npm" {
            which::which_in("npm", Some(&self.search_path), cwd).ok()
        } else {
            self.resolve(harness).map(|(p, _)| p)
        }
        .ok_or((404, format!("`{prog}` not found on PATH")))?;
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let (code, out) = run_capture(&exe, args, &self.search_path, UPDATE_TIMEOUT).ok_or((500, "update did not finish".to_string()))?;
        lock(&self.version_cache).remove(harness);
        Ok(json!({ "exit_code": code, "output": tail(out) }))
    }
}

pub fn router(api: Arc<CliHealthApi>) -> Router {
    Router::new()
        .route("/api/cli-health", get(get_health))
        .route("/api/cli-health/{harness}/update", post(post_update))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn jr(status: u16, v: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(v)).into_response()
}

async fn get_health(State(api): State<Arc<CliHealthApi>>) -> Response {
    match tokio::task::spawn_blocking(move || api.status()).await {
        Ok(v) => jr(200, v),
        Err(_) => jr(500, json!({"error": "internal error"})),
    }
}

async fn post_update(State(api): State<Arc<CliHealthApi>>, UrlPath(harness): UrlPath<String>) -> Response {
    if !HARNESSES.contains(&harness.as_str()) {
        return jr(404, json!({"error": "unknown harness"}));
    }
    match tokio::task::spawn_blocking(move || api.update(&harness)).await {
        Ok(Ok(v)) => jr(200, v),
        Ok(Err((s, m))) => jr(s, json!({"error": m})),
        Err(_) => jr(500, json!({"error": "internal error"})),
    }
}
