//! Health/identity/platform, the model catalog, uploads, git status, open-url
//! and shutdown (contract server-routes.md s1 and s2).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path as UrlPath, Query, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::m3_support::{lock, round_to};
use crate::pty_manager::PtyManager;
use crate::uploads::Uploads;

const LOG: &str = "studio.server";
/// `UPDATE_EXIT_CODE`: tells the Tauri supervisor the exit was requested.
pub const UPDATE_EXIT_CODE: i32 = 4;
const MODELS_TTL: Duration = Duration::from_secs(600);
const ANTHROPIC_MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=100";
const CLI_VERSION_TIMEOUT: Duration = Duration::from_secs(3);
const GIT_BROWSE_TIMEOUT: Duration = Duration::from_secs(3);
const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(5);

pub fn fallback_models() -> Value {
    json!([
        {"id": "claude-opus-5-6", "display_name": "Claude Opus 5.6"},
        {"id": "claude-sonnet-5-6", "display_name": "Claude Sonnet 5.6"},
        {"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5"},
        {"id": "claude-sonnet-5-5", "display_name": "Claude Sonnet 5.5"},
        {"id": "claude-haiku-5-5", "display_name": "Claude Haiku 5.5"},
        {"id": "claude-fable-5-2", "display_name": "Claude Fable 5.2"},
        {"id": "claude-opus-5", "display_name": "Claude Opus 5"},
        {"id": "claude-sonnet-5", "display_name": "Claude Sonnet 5"},
        {"id": "claude-fable-5-1", "display_name": "Claude Fable 5.1"},
        {"id": "claude-fable-5", "display_name": "Claude Fable 5"},
        {"id": "claude-opus-4-8", "display_name": "Claude Opus 4.8"},
        {"id": "claude-haiku-4-5-20251001", "display_name": "Claude Haiku 4.5"},
    ])
}

pub struct SystemApi {
    pub mgr: Arc<PtyManager>,
    pub uploads: Arc<Uploads>,
    pub started: Instant,
    pub home: PathBuf,
    /// Overridable for tests: returns the live catalog or None.
    pub models_fetch: Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, Option<Value>> + Send + Sync>,
    models_cache: Mutex<Option<(Instant, Value)>>,
    cli_cache: Mutex<HashMap<String, Option<String>>>,
    upload_lock: tokio::sync::Mutex<()>,
}

impl SystemApi {
    pub fn new(mgr: Arc<PtyManager>, uploads: Arc<Uploads>) -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        let creds = home.join(".claude").join(".credentials.json");
        SystemApi {
            mgr,
            uploads,
            started: Instant::now(),
            home,
            models_fetch: Arc::new(move || {
                let creds = creds.clone();
                Box::pin(fetch_models(creds))
            }),
            models_cache: Mutex::new(None),
            cli_cache: Mutex::new(HashMap::new()),
            upload_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// `claude --version` for `path`, cached per path for the process (failures too).
    pub async fn cli_version_for(&self, path: &str) -> Option<String> {
        if let Some(v) = lock(&self.cli_cache).get(path) {
            return v.clone();
        }
        let v = probe_cli_version(path).await;
        lock(&self.cli_cache).insert(path.to_string(), v.clone());
        v
    }
}

type St = Arc<SystemApi>;

pub fn router(api: St) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/me", get(me))
        .route("/api/platform", get(platform))
        .route("/api/system", get(system))
        .route("/api/cli", get(cli))
        .route("/api/shutdown", post(shutdown))
        .route("/api/models", get(models))
        // axum defaults to 2 MiB; a full-screen screenshot PNG is larger and the reset surfaces as "Failed to fetch".
        .route("/api/upload", post(upload).layer(DefaultBodyLimit::max(crate::uploads::MAX_FILE_SIZE as usize + 1024 * 1024)).delete(clear_uploads))
        .route("/api/upload/{name}", get(get_upload))
        .route("/api/browse/git", get(browse_git))
        .route("/api/git/status", get(git_status))
        .route("/api/open-url", post(open_url))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn missing_query(name: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [{"type": "missing", "loc": ["query", name], "msg": "Field required", "input": null}]})),
    )
        .into_response()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

// ------------------------------------------------------------------ health / identity

async fn health(State(api): State<St>) -> Json<studio_protocol::system::HealthResponse> {
    Json(studio_protocol::system::HealthResponse { status: "ok".into(), sessions: api.mgr.len(), uptime_seconds: api.started.elapsed().as_secs() })
}

async fn me() -> Json<studio_protocol::system::MeResponse> {
    Json(studio_protocol::system::MeResponse { authenticated: true, mode: "local".into(), email: "local@localhost".into(), name: "Local User".into() })
}

fn windows_build_number() -> Option<i64> {
    if !cfg!(windows) {
        return None;
    }
    // sysinfo reports the Windows build as the kernel version ("19045").
    sysinfo::System::kernel_version().and_then(|k| k.split('.').next_back().and_then(|b| b.trim().parse().ok()))
}

pub fn platform_info() -> Value {
    let (plat, backend) = if cfg!(windows) {
        ("win32", "conpty")
    } else if cfg!(target_os = "macos") {
        ("darwin", "unix")
    } else {
        ("linux", "unix")
    };
    let info = studio_protocol::system::PlatformInfo {
        platform: plat.into(),
        pty_backend: backend.into(),
        build_number: windows_build_number(),
    };
    serde_json::to_value(info).unwrap_or(Value::Null)
}

async fn platform() -> Json<Value> {
    static INFO: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    Json(INFO.get_or_init(platform_info).clone())
}

async fn gpu_percent() -> Option<f64> {
    let mut cmd = crate::process::hidden_tokio_command("nvidia-smi");
    cmd.args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).lines().next()?.trim().parse::<f64>().ok()
}

pub async fn sample_system_stats() -> studio_protocol::system::SystemStats {
    let (cpu, ram_pct, used, total) = blocking(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_usage();
        std::thread::sleep(Duration::from_millis(100).max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL));
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let total = sys.total_memory() as f64;
        let used = sys.used_memory() as f64;
        let pct = if total > 0.0 { used / total * 100.0 } else { 0.0 };
        (sys.global_cpu_usage() as f64, pct, used, total)
    })
    .await
    .unwrap_or((0.0, 0.0, 0.0, 0.0));
    let gb = 1024f64.powi(3);
    studio_protocol::system::SystemStats {
        cpu_percent: round_to(cpu, 1),
        ram_percent: round_to(ram_pct, 1),
        ram_used_gb: round_to(used / gb, 1),
        ram_total_gb: round_to(total / gb, 1),
        gpu_percent: gpu_percent().await,
    }
}

async fn system() -> Json<studio_protocol::system::SystemStats> {
    Json(sample_system_stats().await)
}

// ------------------------------------------------------------------ CLI info

/// `\d+\.\d+(?:\.\d+)?(?:[-+.\w]*)?` over stdout + stderr, 3 s timeout.
pub async fn probe_cli_version(path: &str) -> Option<String> {
    let mut cmd = crate::process::hidden_tokio_command(path);
    cmd.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = match tokio::time::timeout(CLI_VERSION_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(target: LOG, "Failed to run `{path} --version`: {e}");
            return None;
        }
        Err(_) => {
            tracing::warn!(target: LOG, "`{path} --version` timed out after 3s");
            return None;
        }
    };
    if !out.status.success() {
        tracing::warn!(target: LOG, "`{path} --version` exited {:?}", out.status.code());
        return None;
    }
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let re = regex::Regex::new(r"\d+\.\d+(?:\.\d+)?(?:[-+.\w]*)?").expect("static regex");
    re.find(text.trim()).map(|m| m.as_str().to_string())
}

/// The resolved `claude` path, exactly as the spawn path resolves it.
pub fn resolve_claude(home: &Path) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    crate::launch::resolve_cli("claude-code", &path, home).ok().map(|(p, _)| p)
}

async fn cli(State(api): State<St>) -> Json<Value> {
    let env_name = "CLAUDE_CLI_PATH";
    let override_set = !std::env::var(env_name).unwrap_or_default().trim().trim_matches('"').is_empty();
    let home = api.home.clone();
    let path = blocking(move || resolve_claude(&home)).await.flatten();
    let Some(path) = path else {
        tracing::info!(target: LOG, "/api/cli: no `claude` executable could be resolved");
        return Json(json!({"path": null, "source": "not_found", "version": null, "expected_name": "claude",
            "name_matches": false, "override_env": env_name, "override_set": override_set}));
    };
    let version = api.cli_version_for(&path).await;
    let stem = Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    Json(json!({"path": path, "source": if override_set { "env" } else { "search" }, "version": version,
        "expected_name": "claude", "name_matches": stem == "claude", "override_env": env_name, "override_set": override_set}))
}

// ------------------------------------------------------------------ shutdown

async fn shutdown(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let reason = q.get("reason").cloned().unwrap_or_default();
    let update = reason == "update";
    tracing::info!(target: LOG, "Shutdown requested (reason: {reason:?})");
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Python: os._exit(4) for an update, else os.kill(pid, 15), which on
        // Windows is TerminateProcess with exit code 15.
        std::process::exit(if update { UPDATE_EXIT_CODE } else { 15 });
    });
    Json(json!({"status": "shutting down", "reason": if reason.is_empty() { Value::Null } else { json!(reason) }}))
}

// ------------------------------------------------------------------ model catalog

pub fn read_oauth_token(creds: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(creds).ok()?).ok()?;
    v.pointer("/claudeAiOauth/accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string)
}

pub fn parse_models_payload(payload: &Value) -> Option<Value> {
    let out: Vec<Value> = payload
        .get("data")
        .and_then(Value::as_array)
        .map(|d| {
            d.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str).filter(|i| i.starts_with("claude-"))?;
                    let dn = m.get("display_name").filter(|v| crate::transcripts::truthy(Some(v))).cloned().unwrap_or(json!(id));
                    Some(json!({"id": id, "display_name": dn}))
                })
                .collect()
        })
        .unwrap_or_default();
    (!out.is_empty()).then_some(Value::Array(out))
}

async fn fetch_models(creds: PathBuf) -> Option<Value> {
    let token = blocking(move || read_oauth_token(&creds)).await.flatten()?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().ok()?;
    let resp = client
        .get(ANTHROPIC_MODELS_URL)
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    parse_models_payload(&serde_json::from_slice::<Value>(&bytes).ok()?)
}

async fn models(State(api): State<St>) -> Json<Value> {
    Json(api.models_body().await)
}

impl SystemApi {
    /// The `GET /api/models` body (live, stale cache or fallback). Shared with
    /// Studio Remote's catalog.
    pub async fn models_body(&self) -> Value {
        let cached = lock(&self.models_cache).clone();
        if let Some((at, data)) = &cached {
            if at.elapsed() < MODELS_TTL {
                return json!({"models": data, "source": "live"});
            }
        }
        if let Some(live) = (self.models_fetch)().await {
            *lock(&self.models_cache) = Some((Instant::now(), live.clone()));
            return json!({"models": live, "source": "live"});
        }
        match cached {
            Some((_, data)) => json!({"models": data, "source": "stale"}),
            None => json!({"models": fallback_models(), "source": "fallback"}),
        }
    }
}

// ------------------------------------------------------------------ uploads

async fn upload(State(api): State<St>, mut mp: Multipart) -> Response {
    let started = Instant::now();
    let mut paths = Vec::new();
    let mut errors = Vec::new();
    let (mut count, mut total, mut saw_field) = (0usize, 0usize, false);
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed multipart body: {e}")}))).into_response();
            }
        };
        if field.name() != Some("files") {
            continue;
        }
        saw_field = true;
        let filename = field.file_name().unwrap_or("").to_string();
        let data = match field.bytes().await {
            Ok(b) => b,
            Err(e) => {
                errors.push(format!("Rejected '{filename}': {e}"));
                continue;
            }
        };
        count += 1;
        total += data.len();
        let _g = api.upload_lock.lock().await;
        let up = api.uploads.clone();
        match blocking(move || up.save(&filename, &data)).await {
            Some(Ok(p)) => paths.push(p),
            Some(Err(e)) => errors.push(e),
            None => errors.push("Rejected: upload task failed".into()),
        }
    }
    if !saw_field {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"type": "missing", "loc": ["body", "files"], "msg": "Field required", "input": null}]})),
        )
            .into_response();
    }
    tracing::info!(target: LOG, "Upload handled: {count} file(s), {total} bytes, {} saved, {} rejected, {:.3}s server-side",
        paths.len(), errors.len(), started.elapsed().as_secs_f64());
    let mut body = json!({"paths": paths});
    if !errors.is_empty() {
        body["errors"] = json!(errors);
    }
    Json(body).into_response()
}

async fn get_upload(State(api): State<St>, UrlPath(name): UrlPath<String>) -> Response {
    let up = api.uploads.clone();
    let found = blocking(move || up.servable(&name).and_then(|(p, n)| std::fs::read(&p).ok().map(|b| (p, n, b)))).await.flatten();
    let Some((path, name, bytes)) = found else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    };
    let mime = match crate::uploads::suffix_lower(&path.to_string_lossy()).as_str() {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        _ => "image/webp",
    };
    let mut resp = Response::new(Body::from(bytes));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=300"));
    resp
}

async fn clear_uploads(State(api): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let keep = match crate::session_routes::int_param(&q, "keep", Some(10)) {
        Ok(k) => k.unwrap_or(10),
        Err(r) => return r,
    };
    let _g = api.upload_lock.lock().await;
    let up = api.uploads.clone();
    let (deleted, kept, quota) = blocking(move || up.clear(keep)).await.unwrap_or((0, 0, 0));
    Json(json!({"deleted": deleted, "kept": kept, "quota_bytes": quota})).into_response()
}

// ------------------------------------------------------------------ git

async fn run_git(dir: &str, args: &[&str], timeout: Duration) -> Option<std::process::Output> {
    let mut cmd = crate::process::hidden_tokio_command("git");
    cmd.args(args).current_dir(dir).stdin(std::process::Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(o)) => Some(o),
        Ok(Err(e)) => {
            tracing::debug!(target: LOG, "git {args:?} failed for {dir}: {e}");
            None
        }
        Err(_) => {
            tracing::debug!(target: LOG, "git {args:?} timed out for {dir}");
            None
        }
    }
}

fn nonblank_lines(b: &[u8]) -> usize {
    String::from_utf8_lossy(b).lines().filter(|l| !l.trim().is_empty()).count()
}

async fn is_dir(p: &str) -> bool {
    let p = p.to_string();
    blocking(move || Path::new(&p).is_dir()).await.unwrap_or(false)
}

async fn browse_git(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(path) = q.get("path").cloned() else { return missing_query("path") };
    let not_git = || Json(json!({"git": false, "branch": null, "dirty": null, "changed": null})).into_response();
    if !is_dir(&path).await {
        return not_git();
    }
    let p2 = path.clone();
    let (git, branch) = blocking(move || crate::terminal_routes::git_branch_from_head(Path::new(&p2))).await.unwrap_or((false, None));
    if !git {
        return not_git();
    }
    let (mut dirty, mut changed) = (Value::Null, Value::Null);
    if let Some(o) = run_git(&path, &["status", "--porcelain"], GIT_BROWSE_TIMEOUT).await {
        if o.status.success() {
            let n = nonblank_lines(&o.stdout);
            changed = json!(n);
            dirty = json!(n > 0);
        }
    }
    Json(json!({"git": true, "branch": branch, "dirty": dirty, "changed": changed})).into_response()
}

async fn git_status(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(path) = q.get("path").cloned() else { return missing_query("path") };
    let no = || Json(studio_protocol::system::GitStatusResponse { git: false, branch: None, dirty: None, files_changed: None }).into_response();
    if !is_dir(&path).await {
        return no();
    }
    let Some(b) = run_git(&path, &["rev-parse", "--abbrev-ref", "HEAD"], GIT_STATUS_TIMEOUT).await else { return no() };
    if !b.status.success() {
        return no();
    }
    let branch = String::from_utf8_lossy(&b.stdout).trim().to_string();
    let Some(s) = run_git(&path, &["status", "--porcelain"], GIT_STATUS_TIMEOUT).await else { return no() };
    let n = nonblank_lines(&s.stdout);
    Json(studio_protocol::system::GitStatusResponse { git: true, branch: Some(branch), dirty: Some(n > 0), files_changed: Some(n) }).into_response()
}

// ------------------------------------------------------------------ open-url

fn open_in_browser(url: &str) -> std::io::Result<()> {
    // argv only, never a shell: `start` would interpret & and ^ in the URL.
    let (prog, args): (&str, Vec<&str>) = if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else {
        ("xdg-open", vec![url])
    };
    crate::process::spawn_hidden(prog, args).map(|_| ())
}

async fn open_url(body: axum::body::Bytes) -> Response {
    let url = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error": "request body must be a JSON object"}))).into_response(),
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "Only HTTP/HTTPS URLs allowed"}))).into_response();
    }
    let u2 = url.clone();
    match blocking(move || open_in_browser(&u2)).await {
        Some(Ok(())) => Json(json!({"ok": true})).into_response(),
        _ => {
            tracing::error!(target: LOG, "Failed to open URL: {url}");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "Failed to open URL"}))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_payload_keeps_claude_ids_and_falls_back_display_name() {
        let v = parse_models_payload(&json!({"data": [{"id": "claude-x", "display_name": ""}, {"id": "gpt-4"}, {"id": "claude-y", "display_name": "Y"}]})).unwrap();
        assert_eq!(v, json!([{"id": "claude-x", "display_name": "claude-x"}, {"id": "claude-y", "display_name": "Y"}]));
        assert!(parse_models_payload(&json!({"data": [{"id": "gpt"}]})).is_none());
        assert_eq!(fallback_models().as_array().unwrap().len(), 12);
    }

    #[test]
    fn oauth_token_read() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".credentials.json");
        assert!(read_oauth_token(&p).is_none());
        std::fs::write(&p, r#"{"claudeAiOauth":{"accessToken":"tok"}}"#).unwrap();
        assert_eq!(read_oauth_token(&p).as_deref(), Some("tok"));
    }

    #[test]
    fn platform_keys() {
        let v = platform_info();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["platform", "pty_backend", "build_number"]);
        if cfg!(windows) {
            assert_eq!(v["pty_backend"], "conpty");
            assert!(v["build_number"].as_i64().unwrap() > 10000);
        }
    }
}
