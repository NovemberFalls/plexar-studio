//! Provider keys in `config.json` and the `/api/settings/{openrouter,anthropic,plexar}`
//! routes, plus `POST /api/settings/reveal` (port of the key half of
//! `web/settings_store.py` and the routes in `web/server.py` 3117-3490).
//!
//! WIRING (one line in `app()`'s `sub_routers`, `store` is ONE `Arc<SettingsStore>`
//! shared with `harness` and `providers` so the config-file lock is shared):
//!
//! ```ignore
//! crate::settings_keys::router(Arc::new(crate::settings_keys::KeysApi::new(store.clone()))),
//! ```
//!
//! RULES (all from the Python module):
//! * Keys live in `config.json` ONLY, never `settings.json` (exportable). No route
//!   ever returns a key: `configured` / `source` / `masked` only.
//! * A UI key beats the environment variable; an env key cannot be unset from
//!   here and the delete routes say so instead of reporting success.
//! * Every file read/write is blocking and runs under `spawn_blocking`.
//!
//! Deliberate difference from Python: the routes that call a bare
//! `await request.json()` there (a 500 on an empty or malformed body) answer a
//! clean 400 `{"ok":false,"error":"body must be valid JSON"}` here. The frontend
//! never sends such a body.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};

use crate::settings::SettingsStore;

#[cfg(test)]
mod tests;

/// Environment lookup, injectable so tests never touch the process environment.
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub fn process_env() -> EnvFn {
    Arc::new(|k: &str| std::env::var(k).ok())
}

pub const OPENROUTER_FIELD: &str = "openrouter_api_key";
pub const ANTHROPIC_FIELD: &str = "anthropic_api_key";
pub const PLEXAR_FIELD: &str = "plexar_api_key";
pub const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_PLEXAR_URL: &str = "http://127.0.0.1:8760";

/// `(config.json field, environment variable)` for a provider key.
pub fn key_fields(provider: &str) -> Option<(&'static str, &'static str)> {
    match provider {
        "openrouter" => Some((OPENROUTER_FIELD, "OPENROUTER_API_KEY")),
        "anthropic" => Some((ANTHROPIC_FIELD, "ANTHROPIC_API_KEY")),
        "plexar" => Some((PLEXAR_FIELD, "COCKPIT_PLEXAR_KEY")),
        _ => None,
    }
}

/// `settings_store.mask_key`: first 8 chars + ellipsis + last 4; anything under
/// 14 chars is masked to a bare ellipsis (the halves would overlap).
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() < 14 {
        return "\u{2026}".to_string();
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// Reads and writes the provider keys in config.json. BLOCKING (file IO).
#[derive(Clone)]
pub struct KeyResolver {
    pub store: Arc<SettingsStore>,
    pub env: EnvFn,
}

impl KeyResolver {
    pub fn new(store: Arc<SettingsStore>) -> Self {
        KeyResolver { store, env: process_env() }
    }

    pub fn with_env(mut self, env: EnvFn) -> Self {
        self.env = env;
        self
    }

    pub fn get_ui_key(&self, provider: &str) -> Option<String> {
        let (field, _) = key_fields(provider)?;
        self.store.read_config().get(field).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub fn set_ui_key(&self, provider: &str, key: &str) -> std::io::Result<()> {
        let Some((field, _)) = key_fields(provider) else { return Ok(()) };
        self.store.update_config(|d| {
            d.insert(field.to_string(), Value::String(key.to_string()));
        })?;
        restrict_permissions(&config_path(&self.store));
        Ok(())
    }

    /// True when a key was present and removed.
    pub fn delete_ui_key(&self, provider: &str) -> std::io::Result<bool> {
        let Some((field, _)) = key_fields(provider) else { return Ok(false) };
        let mut removed = false;
        self.store.update_config(|d| {
            if d.get(field).and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()) {
                d.remove(field);
                removed = true;
            }
        })?;
        Ok(removed)
    }

    /// `(key, source)`: a UI key wins over the environment.
    pub fn resolve_provider_key(&self, provider: &str) -> Option<(String, &'static str)> {
        let (_, env_var) = key_fields(provider)?;
        if let Some(k) = self.get_ui_key(provider) {
            return Some((k, "ui"));
        }
        (self.env)(env_var).filter(|s| !s.is_empty()).map(|k| (k, "env"))
    }

    /// The Plexar rig address: stored `providers.plexar.base_url`, then
    /// `COCKPIT_PLEXAR_URL`, then the loopback default. Single source of this
    /// precedence for providers and the harness.
    pub fn resolve_plexar_base_url(&self) -> String {
        let stored = self
            .store
            .read()
            .get("providers")
            .and_then(|p| p.get("plexar"))
            .and_then(|p| p.get("base_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let chosen = if !stored.is_empty() {
            stored
        } else {
            (self.env)("COCKPIT_PLEXAR_URL").filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_PLEXAR_URL.to_string())
        };
        chosen.trim_end_matches('/').to_string()
    }
}

/// `<data dir>/config.json`, derived from the settings path (same directory).
fn config_path(store: &SettingsStore) -> std::path::PathBuf {
    Path::new(&store.settings_path()).parent().map(|p| p.join("config.json")).unwrap_or_else(|| "config.json".into())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::debug!(target: "studio.settings", "Could not chmod {} to 0600: {e}", path.display());
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

/// Open `folder` in the OS file manager, hidden-spawned. Never `shell=True`.
/// BLOCKING; callers use `spawn_blocking`.
pub fn reveal_folder(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let program = "xdg-open";
    let mut child = crate::process::spawn_hidden(program, [folder.as_os_str()])?;
    // explorer.exe exits non-zero by design and may linger; only reap on unix.
    #[cfg(not(windows))]
    {
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let _ = &mut child;
    }
    Ok(())
}

pub struct KeysApi {
    pub keys: KeyResolver,
    pub http: reqwest::Client,
    pub credits_url: String,
    /// Python Studio's data dir, the READ-ONLY source of `import-keys`.
    pub import_source: Option<std::path::PathBuf>,
}

impl KeysApi {
    pub fn new(store: Arc<SettingsStore>) -> Self {
        KeysApi {
            keys: KeyResolver::new(store),
            http: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default(),
            credits_url: OPENROUTER_CREDITS_URL.to_string(),
            import_source: crate::importer::resolve_python_data_dir(&|k| std::env::var(k).ok(), dirs::home_dir().as_deref()),
        }
    }

    pub fn with_import_source(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.import_source = dir;
        self
    }

    pub fn with_env(mut self, env: EnvFn) -> Self {
        self.keys = self.keys.with_env(env);
        self
    }

    pub fn with_credits_url(mut self, url: &str) -> Self {
        self.credits_url = url.to_string();
        self
    }
}

pub fn router(api: Arc<KeysApi>) -> Router {
    Router::new()
        .route("/api/settings/openrouter", get(get_openrouter).post(post_openrouter).delete(delete_openrouter))
        .route("/api/settings/anthropic", get(get_anthropic).post(post_anthropic).delete(delete_anthropic))
        .route("/api/settings/plexar", get(get_plexar).post(post_plexar).delete(delete_plexar))
        .route("/api/settings/reveal", post(reveal_settings))
        .route("/api/settings/import-keys", post(import_keys))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

type Api = State<Arc<KeysApi>>;

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::error!(target: "studio.settings", "blocking task failed: {e}");
            None
        }
    }
}

fn server_error() -> Response {
    jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"ok": false, "error": "internal error"}))
}

fn state_body(keys: &KeyResolver, provider: &str) -> Value {
    let resolved = keys.resolve_provider_key(provider);
    json!({
        "configured": resolved.is_some(),
        "source": resolved.as_ref().map(|(_, s)| *s),
        "masked": resolved.as_ref().map(|(k, _)| mask_key(k)),
    })
}

/// Validate a `key` body field the way the routes do. `Err` is the 400 body.
fn clean_key(v: Option<&Value>) -> Result<String, Response> {
    let raw = match v {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "key must be a string"}))),
    };
    let key = raw.trim();
    if key.is_empty() {
        return Err(jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "key must not be empty"})));
    }
    if key.chars().any(char::is_whitespace) {
        return Err(jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "key must not contain whitespace"})));
    }
    Ok(key.to_string())
}

fn object_body(bytes: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(bytes) {
        Err(_) => Err(jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "body must be valid JSON"}))),
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "body must be a JSON object"}))),
    }
}

// ----- import-keys --------------------------------------------------------

/// The ONLY `config.json` fields `POST /api/settings/import-keys` copies:
/// `(response name, config.json field)`. Field names are identical in both apps.
pub const IMPORTABLE_KEYS: &[(&str, &str)] = &[
    ("openrouter", OPENROUTER_FIELD),
    ("anthropic", ANTHROPIC_FIELD),
    ("plexar", PLEXAR_FIELD),
    ("harness", crate::harness::KEY_FIELD),
    ("cloudflare_tunnel", crate::remote::tunnel::TOKEN_FIELD),
];

/// Copy the provider secrets from `<source>/config.json` (read-only) into ours.
/// Returns the body. Never puts a value in the body or a log line.
pub fn import_keys_from(store: &SettingsStore, source: Option<&Path>, overwrite: bool) -> std::io::Result<Value> {
    let empty = |reason: &str| json!({"ok": true, "source_found": false, "imported": [], "skipped_existing": [], "reason": reason});
    let Some(dir) = source else { return Ok(empty("no Python Studio data directory found")) };
    let src = dir.join("config.json");
    let ours = config_path(store);
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(&src), std::fs::canonicalize(&ours)) {
        if a == b {
            return Ok(empty("the source is this app's own config.json"));
        }
    }
    let Ok(text) = std::fs::read_to_string(&src) else { return Ok(empty("no config.json in the Python Studio data directory")) };
    let Ok(Value::Object(theirs)) = serde_json::from_str::<Value>(&text) else {
        return Ok(empty("the Python Studio config.json is not a JSON object"));
    };
    let (mut imported, mut skipped) = (Vec::new(), Vec::new());
    store.update_config(|d| {
        for (name, field) in IMPORTABLE_KEYS {
            let Some(v) = theirs.get(*field).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else { continue };
            let have = d.get(*field).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            if have && !overwrite {
                skipped.push(*name);
                continue;
            }
            d.insert(field.to_string(), Value::String(v.to_string()));
            imported.push(*name);
        }
    })?;
    if !imported.is_empty() {
        restrict_permissions(&ours);
    }
    tracing::info!(target: "studio.settings", "{}", import_log_line(&imported, &skipped, overwrite));
    Ok(json!({"ok": true, "source_found": true, "imported": imported, "skipped_existing": skipped}))
}

/// The one log line an import writes. Built from key NAMES only: no value is
/// in scope here, so none can reach the log.
pub fn import_log_line(imported: &[&str], skipped: &[&str], overwrite: bool) -> String {
    format!("import-keys: imported {imported:?}, kept existing {skipped:?} (overwrite={overwrite})")
}

async fn import_keys(State(api): Api, body: Bytes) -> Response {
    let overwrite = if body.iter().all(u8::is_ascii_whitespace) {
        false
    } else {
        match object_body(&body) {
            Ok(m) => match m.get("overwrite") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "overwrite must be a boolean"})),
            },
            Err(r) => return r,
        }
    };
    let (store, src) = (api.keys.store.clone(), api.import_source.clone());
    match blocking(move || import_keys_from(&store, src.as_deref(), overwrite)).await {
        Some(Ok(b)) => jr(StatusCode::OK, b),
        Some(Err(e)) => {
            tracing::error!(target: "studio.settings", "import-keys could not write config.json: {e}");
            server_error()
        }
        None => server_error(),
    }
}

// ----- OpenRouter ---------------------------------------------------------

async fn get_openrouter(State(api): Api) -> Response {
    let keys = api.keys.clone();
    match blocking(move || state_body(&keys, "openrouter")).await {
        Some(b) => jr(StatusCode::OK, b),
        None => server_error(),
    }
}

enum Validation {
    Ok(Option<Value>),
    Rejected,
    NetworkError,
}

async fn validate_openrouter_key(api: &KeysApi, key: &str) -> Validation {
    let resp = match api.http.get(&api.credits_url).bearer_auth(key).timeout(VALIDATE_TIMEOUT).send().await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!(target: "studio.settings", "OpenRouter credits check failed for key {}", mask_key(key));
            return Validation::NetworkError;
        }
    };
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Validation::Rejected;
    }
    if status != 200 {
        tracing::warn!(target: "studio.settings", "OpenRouter credits check returned unexpected HTTP {status} for key {}", mask_key(key));
        return Validation::NetworkError;
    }
    let Ok(body) = resp.bytes().await else { return Validation::NetworkError };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else { return Validation::NetworkError };
    let data = payload.get("data").cloned().unwrap_or_else(|| json!({}));
    let remaining = match (data.get("total_credits"), data.get("total_usage")) {
        (Some(Value::Number(a)), Some(Value::Number(b))) => {
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                Some(json!(x - y))
            } else {
                a.as_f64().zip(b.as_f64()).map(|(x, y)| json!(x - y))
            }
        }
        _ => None,
    };
    Validation::Ok(remaining)
}

async fn post_openrouter(State(api): Api, body: Bytes) -> Response {
    let map = match object_body(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let key = match clean_key(map.get("key")) {
        Ok(k) => k,
        Err(r) => return r,
    };
    match validate_openrouter_key(&api, &key).await {
        Validation::Ok(remaining) => {
            let keys = api.keys.clone();
            let k2 = key.clone();
            match blocking(move || keys.set_ui_key("openrouter", &k2)).await {
                Some(Ok(())) => {}
                _ => return server_error(),
            }
            let masked = mask_key(&key);
            tracing::info!(target: "studio.settings", "OpenRouter API key saved (masked: {masked})");
            jr(StatusCode::OK, json!({"ok": true, "masked": masked, "credits_remaining": remaining.unwrap_or(Value::Null)}))
        }
        Validation::Rejected => jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "OpenRouter rejected the key"})),
        Validation::NetworkError => {
            jr(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": "Could not reach OpenRouter to validate the key"}))
        }
    }
}

async fn delete_openrouter(State(api): Api) -> Response {
    let keys = api.keys.clone();
    let out = blocking(move || {
        let _ = keys.delete_ui_key("openrouter");
        let r = keys.resolve_provider_key("openrouter");
        json!({"ok": true, "configured": r.is_some(), "source": r.map(|(_, s)| s)})
    })
    .await;
    match out {
        Some(b) => jr(StatusCode::OK, b),
        None => server_error(),
    }
}

// ----- Anthropic ----------------------------------------------------------

async fn get_anthropic(State(api): Api) -> Response {
    let keys = api.keys.clone();
    match blocking(move || state_body(&keys, "anthropic")).await {
        Some(b) => jr(StatusCode::OK, b),
        None => server_error(),
    }
}

async fn post_anthropic(State(api): Api, body: Bytes) -> Response {
    let map = match object_body(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let key = match clean_key(map.get("key")) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let keys = api.keys.clone();
    let k2 = key.clone();
    match blocking(move || keys.set_ui_key("anthropic", &k2)).await {
        Some(Ok(())) => {}
        _ => return server_error(),
    }
    let masked = mask_key(&key);
    tracing::info!(target: "studio.settings", "Anthropic API key saved (masked: {masked})");
    jr(StatusCode::OK, json!({"ok": true, "configured": true, "source": "ui", "masked": masked}))
}

async fn delete_anthropic(State(api): Api) -> Response {
    let keys = api.keys.clone();
    let out = blocking(move || {
        let removed = keys.delete_ui_key("anthropic").unwrap_or(false);
        (removed, keys.resolve_provider_key("anthropic"))
    })
    .await;
    let Some((removed, resolved)) = out else { return server_error() };
    if let Some((key, "env")) = &resolved {
        return jr(
            StatusCode::OK,
            json!({
                "ok": false,
                "configured": true,
                "source": "env",
                "masked": mask_key(key),
                "error": "This key comes from the ANTHROPIC_API_KEY environment variable, which Plexar Studio cannot unset. Remove it from your environment (or web/.env) and restart Plexar Studio.",
            }),
        );
    }
    jr(
        StatusCode::OK,
        json!({
            "ok": true,
            "removed": removed,
            "configured": resolved.is_some(),
            "source": resolved.as_ref().map(|(_, s)| *s),
            "masked": resolved.as_ref().map(|(k, _)| mask_key(k)),
        }),
    )
}

// ----- Plexar -------------------------------------------------------------

fn plexar_state(keys: &KeyResolver) -> Value {
    let url = keys.resolve_plexar_base_url();
    let resolved = keys.resolve_provider_key("plexar");
    json!({
        "base_url": url,
        "configured": resolved.is_some(),
        "source": resolved.as_ref().map(|(_, s)| *s),
        "masked": resolved.as_ref().map(|(k, _)| mask_key(k)),
    })
}

async fn get_plexar(State(api): Api) -> Response {
    let keys = api.keys.clone();
    let out = blocking(move || {
        let mut body = plexar_state(&keys);
        let cf = (keys.env)("COCKPIT_PLEXAR_CF_CLIENT_ID").is_some_and(|s| !s.is_empty())
            && (keys.env)("COCKPIT_PLEXAR_CF_CLIENT_SECRET").is_some_and(|s| !s.is_empty());
        body["cf_configured"] = json!(cf);
        body
    })
    .await;
    match out {
        Some(b) => jr(StatusCode::OK, b),
        None => server_error(),
    }
}

fn unprocessable_body(input: Value) -> Response {
    jr(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": [{"type": "dict_type", "loc": ["body"], "msg": "Input should be a valid dictionary", "input": input}]}),
    )
}

async fn post_plexar(State(api): Api, body: Bytes) -> Response {
    // FastAPI `body: dict`: anything that is not a JSON object is a 422.
    let map = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m,
        Ok(other) => return unprocessable_body(other),
        Err(_) => return unprocessable_body(Value::Null),
    };

    if let Some(k) = map.get("key") {
        let key = match k {
            Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => return jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "key must not be empty"})),
        };
        if key.chars().any(char::is_whitespace) {
            return jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "key must not contain whitespace"}));
        }
        let keys = api.keys.clone();
        let k2 = key.clone();
        match blocking(move || keys.set_ui_key("plexar", &k2)).await {
            Some(Ok(())) => {}
            _ => return server_error(),
        }
        tracing::info!(target: "studio.settings", "Plexar key saved (masked: {})", mask_key(&key));
    }

    if let Some(u) = map.get("base_url") {
        let Value::String(raw) = u else {
            return jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "base_url must be a string"}));
        };
        let url = raw.trim().trim_end_matches('/').to_string();
        if !(url.is_empty() || url.starts_with("http://") || url.starts_with("https://")) {
            return jr(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "base_url must start with http:// or https://"}));
        }
        let keys = api.keys.clone();
        let patch = json!({"providers": {"plexar": {"base_url": url}}});
        match blocking(move || keys.store.update(&patch)).await {
            Some(Ok(_)) => {}
            _ => return server_error(),
        }
    }

    let keys = api.keys.clone();
    match blocking(move || plexar_state(&keys)).await {
        Some(mut b) => {
            b["ok"] = json!(true);
            // Same key order as the Python body: ok first.
            let ordered = json!({
                "ok": true,
                "base_url": b["base_url"],
                "configured": b["configured"],
                "source": b["source"],
                "masked": b["masked"],
            });
            jr(StatusCode::OK, ordered)
        }
        None => server_error(),
    }
}

async fn delete_plexar(State(api): Api) -> Response {
    let keys = api.keys.clone();
    let out = blocking(move || {
        let _ = keys.delete_ui_key("plexar");
        keys.resolve_provider_key("plexar")
    })
    .await;
    let Some(resolved) = out else { return server_error() };
    if let Some((key, "env")) = &resolved {
        return jr(
            StatusCode::OK,
            json!({
                "ok": false, "configured": true, "source": "env", "masked": mask_key(key),
                "error": "This key comes from the COCKPIT_PLEXAR_KEY environment variable, which Plexar Studio cannot unset.",
            }),
        );
    }
    jr(StatusCode::OK, json!({"ok": true, "configured": false, "source": null}))
}

// ----- reveal -------------------------------------------------------------

async fn reveal_settings(State(api): Api) -> Response {
    let store = api.keys.store.clone();
    let out = blocking(move || {
        let path = store.settings_path();
        let folder = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_default();
        match reveal_folder(&folder) {
            Ok(()) => json!({"ok": true, "path": path}),
            Err(e) => {
                tracing::warn!(target: "studio.settings", "Failed to reveal settings folder {}: {e}", folder.display());
                json!({"ok": false, "path": path, "error": e.to_string()})
            }
        }
    })
    .await;
    match out {
        Some(b) => jr(StatusCode::OK, b),
        None => server_error(),
    }
}
