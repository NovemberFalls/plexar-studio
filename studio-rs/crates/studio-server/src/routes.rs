//! HTTP surface for M1: the origin-guard middleware, `/api/version`,
//! `/api/settings` and the embedded frontend (`/.well-known/plexar` is
//! Studio Remote's handshake router).

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::origin_guard::{self, GuardEnv};
use crate::settings::{SettingsStore, UpdateError};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Progress of the first-start import (`/api/version`'s `import` field).
/// `state`: "none" (not a first start / nothing to import), "running", "done".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProgress {
    pub state: &'static str,
    pub done: usize,
    pub total: usize,
}

impl Default for ImportProgress {
    fn default() -> Self {
        ImportProgress { state: "none", done: 0, total: 0 }
    }
}

/// Called after a successful `PUT /api/settings` with the patch.
pub type SettingsHook = Arc<dyn Fn(Value) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

pub struct AppState {
    pub settings: SettingsStore,
    cli_version: tokio::sync::OnceCell<Option<String>>,
    pub import: std::sync::Mutex<ImportProgress>,
    /// Set once by the app wiring (Studio Remote re-reconciles on a write).
    pub on_settings_changed: std::sync::OnceLock<SettingsHook>,
}

impl AppState {
    pub fn new(settings: SettingsStore) -> Self {
        AppState {
            settings,
            cli_version: tokio::sync::OnceCell::new(),
            import: std::sync::Mutex::new(ImportProgress::default()),
            on_settings_changed: std::sync::OnceLock::new(),
        }
    }

    pub fn set_import(&self, p: ImportProgress) {
        *self.import.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }

    pub fn import_progress(&self) -> ImportProgress {
        self.import.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Resolve `claude --version` in the background so `/api/version` never
    /// waits on a process spawn at startup.
    pub fn prime_cli_version(self: &Arc<Self>) {
        let st = self.clone();
        tokio::spawn(async move {
            st.cli_version.get_or_init(detect_cli_version).await;
        });
    }
}

/// How long `/api/version` waits for an unresolved CLI version before
/// answering `cli: null` (it fills in on a later call).
const CLI_VERSION_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(rust_embed::RustEmbed)]
#[folder = "../../frontend/dist"]
#[allow_missing = true]
struct Frontend;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/version", get(version))
        .route("/api/settings", get(get_settings).put(put_settings))
        .fallback(frontend)
        .layer(middleware::from_fn(origin_guard_mw))
        .with_state(state)
}

fn header_str(h: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// Both clauses on every non-exempt path, then CORS for the allowlisted
/// origins only. The embedded UI is served from the Tauri origin, so its calls
/// to 127.0.0.1:8520 are cross-origin and need CORS; CORS is NOT the guard.
async fn origin_guard_mw(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if origin_guard::is_origin_exempt(&path) {
        return next.run(req).await;
    }
    let env = GuardEnv::from_env();
    let host = header_str(req.headers(), header::HOST).unwrap_or("").to_string();
    // A non-UTF-8 Origin is present-but-unreadable: refuse, never treat as absent.
    let origin: Option<String> = req
        .headers()
        .get(header::ORIGIN)
        .map(|v| v.to_str().map(str::to_string).unwrap_or_else(|_| "<non-utf8>".to_string()));

    if let Some(reason) = origin_guard::check_http(&env, &host, origin.as_deref()) {
        tracing::warn!(target: "studio.server", "Refused {} {} -- {}", req.method(), path, reason);
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden", "reason": reason}))).into_response();
    }

    let preflight = req.method() == Method::OPTIONS && req.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let wants_private_network = req.headers().contains_key("access-control-request-private-network");

    let mut resp = if preflight { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };

    if let Some(o) = origin {
        if let Ok(v) = HeaderValue::from_str(&o) {
            let h = resp.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
            h.insert(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
            h.append(header::VARY, HeaderValue::from_static("Origin"));
            if preflight {
                h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"));
                h.insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static("Content-Type, Authorization, X-Plexar-Session-Token"),
                );
                h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
                if wants_private_network {
                    h.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
                }
            }
        }
    }
    resp
}

fn platform() -> &'static str {
    // Python's sys.platform spellings, which the frontend already understands.
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// `claude --version` for the CLI the spawn path would run (same resolver and
/// version regex as `/api/cli`), resolved once per process.
async fn detect_cli_version() -> Option<String> {
    let home = dirs::home_dir().unwrap_or_default();
    let path = tokio::task::spawn_blocking(move || crate::system_routes::resolve_claude(&home)).await.ok().flatten()?;
    crate::system_routes::probe_cli_version(&path).await
}

async fn version(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cli = match st.cli_version.get() {
        Some(v) => v.clone(),
        None => tokio::time::timeout(CLI_VERSION_WAIT, st.cli_version.get_or_init(detect_cli_version)).await.ok().cloned().flatten(),
    };
    let imp = st.import_progress();
    Json(json!({
        "app": APP_VERSION,
        "cli": cli,
        "python": Value::Null,
        "runtime": "rust",
        "platform": platform(),
        "import": {"state": imp.state, "done": imp.done, "total": imp.total},
    }))
}

async fn get_settings(State(st): State<Arc<AppState>>) -> Response {
    let res = tokio::task::spawn_blocking(move || json!({"path": st.settings.settings_path(), "settings": st.settings.read()})).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e.to_string()),
    }
}

async fn put_settings(State(st): State<Arc<AppState>>, body: axum::body::Bytes) -> Response {
    let Ok(patch) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "body must be valid JSON"}))).into_response();
    };
    let sections: Vec<String> = patch.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let st2 = st.clone();
    let patch2 = patch.clone();
    let res = tokio::task::spawn_blocking(move || st2.settings.update(&patch2)).await;
    match res {
        Ok(Ok(effective)) => {
            tracing::info!(target: "studio.server", "Settings updated (sections: {})", sections.join(", "));
            if let Some(hook) = st.on_settings_changed.get() {
                hook(patch).await;
            }
            Json(effective).into_response()
        }
        Ok(Err(UpdateError::Invalid(msg))) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Ok(Err(UpdateError::Io(e))) => internal(format!("could not write settings: {e}")),
        Err(e) => internal(e.to_string()),
    }
}

fn internal(msg: String) -> Response {
    tracing::error!(target: "studio.server", "{msg}");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": msg}))).into_response()
}

const SIDECAR_PREFIXES: [&str; 6] = ["/api/", "/ws/", "/remote/", "/shim/", "/v1/", "/.well-known/"];

/// Serve the embedded frontend (the Tauri-free browser fallback UI).
async fn frontend(method: Method, uri: axum::http::Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    let path = uri.path();
    if SIDECAR_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    let rel = path.trim_start_matches('/');
    let (file, rel) = match Frontend::get(rel).filter(|_| !rel.is_empty()) {
        Some(f) => (f, rel),
        None => match Frontend::get("index.html") {
            Some(f) => (f, "index.html"),
            None => {
                return (StatusCode::NOT_FOUND, "frontend not built (run npm run build in studio-rs/frontend)").into_response();
            }
        },
    };
    let mime = file.metadata.mimetype().to_string();
    let mut resp = Response::new(Body::from(file.data.into_owned()));
    if let Ok(v) = HeaderValue::from_str(&mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    if rel.starts_with("assets/") {
        resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    }
    resp
}
