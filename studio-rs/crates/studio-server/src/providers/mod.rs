//! Local inference providers: the registry, every `/api/local/*` route, the
//! Plexar client, managed vLLM, Prometheus `/metrics`, `/api/tsdb/*` and
//! `/api/history/*` (port of `web/server.py` 3881-7500 and `web/plexar_client.py`).
//!
//! WIRING. Build ONE `Arc<Providers>` (BLOCKING: it reads the providers file and
//! the persisted endpoint/models-dir files, so call it before the runtime or from
//! `spawn_blocking`), add one router line, and start the background work:
//!
//! ```ignore
//! // main.rs, with `store: Arc<SettingsStore>` shared with settings_keys/harness:
//! let providers = crate::providers::Providers::new(
//!     crate::settings_keys::KeyResolver::new(store.clone()),
//!     data_dir.clone(),
//!     which::which("lms").ok().map(|p| p.display().to_string()),
//! );
//! // lib.rs app() sub_routers:
//! crate::providers::router(providers.clone()),
//! // after the runtime exists (startup + shutdown hooks, and the samplers):
//! providers.startup().await;            // managed vLLM (opt-in), best-effort
//! let _tasks = providers.spawn_background();   // vLLM sampler + fleet history
//! providers.shutdown().await;           // `docker rm -f` of OUR container
//! ```
//!
//! INTERFACE for other modules (pty_manager's `provider="local"` launch path and
//! `/api/terminals` creation): `resolve_local_base_url`, `resolve_local_openai_base_url`,
//! `resolve_local_auth_token` (sync, may read files; call from `spawn_blocking`) and
//! `provider_speaks_responses` (async; True / False / None, where None is UNKNOWN
//! and must never narrow a model). `set_context_window_hook` receives the context
//! windows each `/models` read publishes (`context_window.set_local_model_windows`).
//!
//! RULES that survive from the Python module and are pinned by tests:
//! * Nothing queues. vLLM is served DIRECT; LM Studio is direct too.
//! * URLs and credentials NEVER reach the browser.
//! * A REFUSAL IS NOT UNREACHABILITY: a provider that answered 401/403 is
//!   `reachable: true, authorized: false`, three states never collapsed.
//! * UNKNOWN IS NOT FALSE (`responses_api: null`).
//! * A capability is a PROMISE the route will keep.
//! * `vllm-local` is deregistered, not deleted, unless declared.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use serde_json::Value;

use crate::settings_keys::{EnvFn, KeyResolver};

pub mod http;
pub mod managed;
pub mod metrics;
pub mod models;
pub mod plexar_client;
pub mod registry;
mod routes;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_routes;

pub use registry::{Auth, Provider, Registry};

const SCOPE_TTL: Duration = Duration::from_secs(300);
const RESPONSES_PROBE_TTL: Duration = Duration::from_secs(300);

/// Plexar scope -> the capabilities it may reach. An EMPTY set means "no
/// narrowing" (`owner`); a scope ABSENT from this table, and a scope we could
/// not read at all, narrow NOTHING (a scope Plexar adds later must not silently
/// disable working surfaces; the reactive 403 demotion catches it instead).
fn scope_capabilities(scope: &str) -> Option<&'static [&'static str]> {
    match scope {
        "owner" => Some(&[]),
        "model-control" => Some(&["models", "health", "identity", "instances", "model-control"]),
        // UNVERIFIED (taken from Plexar's own scope prose; no guest key exists here).
        "guest" => Some(&["models", "health", "identity"]),
        _ => None,
    }
}

/// `declared` narrowed to what `scope` may reach, order preserved.
pub fn capabilities_for_scope(declared: &[String], scope: Option<&str>) -> Vec<String> {
    match scope.and_then(scope_capabilities) {
        Some(allowed) if !allowed.is_empty() => declared.iter().filter(|c| allowed.contains(&c.as_str())).cloned().collect(),
        _ => declared.to_vec(),
    }
}

/// Every environment variable the provider surface reads, snapshotted once.
#[derive(Clone, Debug)]
pub struct ProviderEnv {
    /// Raw `COCKPIT_MANAGED_VLLM`; `None` when UNSET (distinguishable from "0").
    pub managed_vllm: Option<String>,
    pub vllm_port: String,
    pub vllm_model: String,
    pub vllm_served_name: String,
    pub vllm_image: String,
    pub vllm_gpu_uuid: String,
    pub vllm_models_dir: String,
    pub vllm_max_model_len: String,
    pub vllm_max_num_seqs: String,
    pub vllm_gpu_util: String,
    pub vllm_tool_parser: String,
    pub vllm_direct: String,
    pub lmstudio_url: String,
    pub plexar_url: Option<String>,
    pub providers_file: Option<String>,
    pub prometheus_url: String,
    /// This app's own port (for the `/shim/*` base URLs).
    pub own_port: String,
    pub vllm_sample_interval: f64,
    pub fleet_interval: f64,
    pub fleet_retention_s: f64,
}

impl ProviderEnv {
    pub fn from_env(env: &EnvFn) -> ProviderEnv {
        let get = |k: &str, d: &str| env(k).filter(|s| !s.is_empty()).unwrap_or_else(|| d.to_string());
        let num = |k: &str, d: f64| env(k).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(d);
        ProviderEnv {
            managed_vllm: env("COCKPIT_MANAGED_VLLM").filter(|s| !s.is_empty()),
            vllm_port: get("COCKPIT_VLLM_PORT", "8001"),
            vllm_model: get("COCKPIT_VLLM_MODEL", "/models/Qwen3-Coder-30B-A3B-AWQ"),
            vllm_served_name: get("COCKPIT_VLLM_SERVED_NAME", "qwen3-coder-30b-awq"),
            vllm_image: get("COCKPIT_VLLM_IMAGE", "vllm/vllm-openai:latest"),
            vllm_gpu_uuid: env("COCKPIT_VLLM_GPU_UUID").unwrap_or_default(),
            vllm_models_dir: env("COCKPIT_VLLM_MODELS_DIR").unwrap_or_default(),
            vllm_max_model_len: get("COCKPIT_VLLM_MAX_MODEL_LEN", "49152"),
            vllm_max_num_seqs: get("COCKPIT_VLLM_MAX_NUM_SEQS", "2"),
            vllm_gpu_util: get("COCKPIT_VLLM_GPU_UTIL", "0.90"),
            vllm_tool_parser: get("COCKPIT_VLLM_TOOL_PARSER", "qwen3_coder"),
            vllm_direct: env("COCKPIT_VLLM_DIRECT").unwrap_or_default(),
            lmstudio_url: get("COCKPIT_LMSTUDIO_URL", "http://127.0.0.1:1234"),
            plexar_url: env("COCKPIT_PLEXAR_URL").filter(|s| !s.is_empty()),
            providers_file: env("COCKPIT_PROVIDERS_FILE").filter(|s| !s.is_empty()),
            prometheus_url: get("COCKPIT_PROMETHEUS_URL", "http://127.0.0.1:9491").trim_end_matches('/').to_string(),
            own_port: get(crate::origin_guard::PORT_ENV, crate::origin_guard::DEFAULT_PORT),
            vllm_sample_interval: num("COCKPIT_VLLM_SAMPLE_INTERVAL", 60.0),
            fleet_interval: num("COCKPIT_FLEET_SAMPLE_INTERVAL", 60.0),
            fleet_retention_s: num("COCKPIT_FLEET_RETENTION_S", (45 * 86400) as f64),
        }
    }

    /// `http://127.0.0.1:<vllm port>`.
    pub fn vllm_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.vllm_port)
    }
}

/// What a spawned helper process (docker, lms) produced.
pub struct RunOut {
    pub code: i32,
    pub stderr: String,
}

/// Runs a command line (program first). Injectable so tests never spawn docker.
pub type Runner = Arc<dyn Fn(Vec<String>) -> Pin<Box<dyn Future<Output = Result<RunOut, String>> + Send>> + Send + Sync>;

/// Receives `(provider_id, rows)` of every successful `/models` read.
pub type WindowHook = Arc<dyn Fn(&str, &[Value]) + Send + Sync>;

/// The default [`Runner`]: `process::hidden_tokio_command` (CREATE_NO_WINDOW),
/// captured output.
pub fn default_runner() -> Runner {
    Arc::new(|argv: Vec<String>| {
        Box::pin(async move {
            let (program, args) = argv.split_first().ok_or_else(|| "empty command".to_string())?;
            let out = crate::process::hidden_tokio_command(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .map_err(|e| e.to_string())?;
            Ok(RunOut { code: out.status.code().unwrap_or(-1), stderr: String::from_utf8_lossy(&out.stderr).into_owned() })
        })
    })
}

#[derive(Default)]
pub struct Options {
    /// Path of the `lms` CLI, when one was found on PATH.
    pub lms_cli: Option<String>,
    pub runner: Option<Runner>,
    /// Override `cfg!(windows)` (the docker-in-WSL wrap and path derivation).
    pub windows: Option<bool>,
    /// Override WSL distro detection: `Some(None)` = undetectable.
    pub wsl_distro: Option<Option<String>>,
}

/// `(url, bearer)` -> when the scope was learned and what it was.
type ScopeCache = HashMap<(String, String), (Instant, Option<String>)>;

/// Runtime-mutable vLLM state (module globals in Python).
pub(crate) struct VllmState {
    /// The model the managed container is (re)started with.
    pub runtime_model: String,
    /// SCAN path (what we enumerate), MOUNT path (what docker `-v` receives; WSL
    /// style on Windows) and RAW (the exact string the user typed).
    pub models_dir_scan: String,
    pub models_dir_mount: String,
    pub models_dir_raw: String,
    /// `_MANAGED_VLLM["proc"] is not None`: a container launch was attempted.
    pub proc_started: bool,
    /// The startup double-bind probe found something already answering.
    pub external: bool,
}

pub struct Providers {
    pub(crate) env: ProviderEnv,
    pub(crate) keys: KeyResolver,
    pub(crate) data_dir: PathBuf,
    pub(crate) clients: http::Clients,
    pub(crate) reg: Mutex<Registry>,
    pub(crate) vllm_def: Provider,
    managed_memo: Mutex<Option<bool>>,
    pub(crate) vllm: Mutex<VllmState>,
    scope_cache: Mutex<ScopeCache>,
    responses_cache: Mutex<HashMap<String, (Instant, Option<bool>)>>,
    pub(crate) lms_cli: Option<String>,
    pub(crate) runner: Runner,
    pub(crate) window_hook: Mutex<Option<WindowHook>>,
    pub(crate) fleet_last_trim: Mutex<Option<Instant>>,
    pub(crate) windows: bool,
    wsl_distro: Mutex<Option<Option<String>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn router(p: Arc<Providers>) -> Router {
    routes::router(p)
}

impl Providers {
    /// Build the registry exactly as Python's import did: defaults, the
    /// `lms` capability, `vllm-local` retirement, then a `COCKPIT_PROVIDERS_FILE`
    /// replacement (all-or-nothing, logged on failure), the persisted endpoints
    /// and the persisted models dir. BLOCKING.
    pub fn new(keys: KeyResolver, data_dir: PathBuf, lms_cli: Option<String>) -> Arc<Providers> {
        Providers::with_options(keys, data_dir, Options { lms_cli, ..Options::default() })
    }

    pub fn with_options(keys: KeyResolver, data_dir: PathBuf, opts: Options) -> Arc<Providers> {
        let env = ProviderEnv::from_env(&keys.env);
        let reg = registry::default_registry(&env, opts.lms_cli.is_some());
        let vllm_def = registry::vllm_local_definition(&env);
        let p = Providers {
            vllm: Mutex::new(VllmState {
                runtime_model: env.vllm_model.clone(),
                models_dir_scan: env.vllm_models_dir.clone(),
                models_dir_mount: env.vllm_models_dir.clone(),
                models_dir_raw: env.vllm_models_dir.clone(),
                proc_started: false,
                external: false,
            }),
            env,
            keys,
            data_dir,
            clients: http::Clients::new(),
            reg: Mutex::new(reg),
            vllm_def,
            managed_memo: Mutex::new(None),
            scope_cache: Mutex::new(HashMap::new()),
            responses_cache: Mutex::new(HashMap::new()),
            lms_cli: opts.lms_cli,
            runner: opts.runner.unwrap_or_else(default_runner),
            window_hook: Mutex::new(None),
            fleet_last_trim: Mutex::new(None),
            windows: opts.windows.unwrap_or(cfg!(windows)),
            wsl_distro: Mutex::new(opts.wsl_distro),
        };
        let p = Arc::new(p);
        p.retire_vllm_local_if_unused();
        if let Some(path) = p.env.providers_file.clone() {
            match registry::load_providers_from_file(&path) {
                Some(loaded) => *lock(&p.reg) = loaded,
                None => tracing::warn!(
                    target: "studio.providers",
                    "COCKPIT_PROVIDERS_FILE={path} failed to parse/validate; keeping default provider registry"
                ),
            }
        }
        p.refresh_vllm_model_control();
        p.apply_persisted_endpoints();
        p.apply_persisted_vllm_models_dir();
        p
    }

    pub fn set_context_window_hook(&self, hook: WindowHook) {
        *lock(&self.window_hook) = Some(hook);
    }

    // ---- registry reads ------------------------------------------------------

    /// The RAW registry entry (no Plexar refresh, no scope narrowing).
    pub fn get_provider(&self, id: &str) -> Option<Provider> {
        lock(&self.reg).providers.get(id).cloned()
    }

    pub fn provider_ids(&self) -> Vec<String> {
        lock(&self.reg).providers.keys().cloned().collect()
    }

    pub(crate) fn all_providers(&self) -> Vec<Provider> {
        lock(&self.reg).providers.values().cloned().collect()
    }

    pub fn default_provider_id(&self) -> String {
        lock(&self.reg).default_provider.clone()
    }

    /// Plexar's URL and credential, resolved at CALL time (a key entered in
    /// Settings must work without a restart). BLOCKING (settings + config reads).
    pub(crate) fn plexar_config(&self) -> (String, Auth) {
        let url = self.keys.resolve_plexar_base_url();
        let key = self.keys.resolve_provider_key("plexar").map(|(k, _)| k).unwrap_or_default();
        let get = |k: &str| (self.keys.env)(k).unwrap_or_default();
        (
            url,
            Auth {
                bearer: key,
                // Cloudflare Access is being retired in favour of the tunnel alone;
                // the pair stays supported (half a token is still never sent).
                cf_client_id: get("COCKPIT_PLEXAR_CF_CLIENT_ID"),
                cf_client_secret: get("COCKPIT_PLEXAR_CF_CLIENT_SECRET"),
            },
        )
    }

    /// `_require_provider`: look a provider up. For `kind == plexar` the URL and
    /// credential are refreshed into the registry entry, and the returned COPY has
    /// `capabilities` narrowed to what THIS CREDENTIAL's cached scope may reach
    /// (never written back: the declared list is what the rig can serve and must
    /// survive a key change). BLOCKING for plexar (config reads).
    pub fn require_provider_sync(&self, id: &str) -> Option<Provider> {
        let is_plexar = lock(&self.reg).providers.get(id).is_some_and(|p| p.kind == "plexar");
        let refreshed = if is_plexar { Some(self.plexar_config()) } else { None };
        let mut reg = lock(&self.reg);
        let entry = reg.providers.get_mut(id)?;
        if let Some((url, auth)) = refreshed {
            entry.broker_url = url.clone();
            entry.management_url = url;
            entry.auth = auth;
        }
        let mut out = entry.clone();
        drop(reg);
        if out.kind == "plexar" {
            let scope = self.plexar_scope(&out);
            out.capabilities = capabilities_for_scope(&out.capabilities, scope.as_deref());
        }
        Some(out)
    }

    /// Async form: only a plexar provider needs the blocking pool.
    pub async fn require_provider(self: &Arc<Self>, id: &str) -> Option<Provider> {
        let is_plexar = lock(&self.reg).providers.get(id).is_some_and(|p| p.kind == "plexar");
        if !is_plexar {
            return self.get_provider(id);
        }
        let this = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || this.require_provider_sync(&id)).await.ok().flatten()
    }

    // ---- Plexar scope --------------------------------------------------------

    fn scope_key(provider: &Provider) -> (String, String) {
        (provider.management_url.trim_end_matches('/').to_string(), provider.auth.bearer.clone())
    }

    /// The credential's Plexar scope, READ FROM CACHE ONLY. This must never do
    /// I/O: its callers run inline on every `/api/local/*` route (the 2026-09-11
    /// incident was a blocking worker on a route path). A cold cache is UNKNOWN
    /// and narrows nothing. Keyed on the bearer so a NEW key re-probes at once.
    pub(crate) fn plexar_scope(&self, provider: &Provider) -> Option<String> {
        let hit = lock(&self.scope_cache).get(&Self::scope_key(provider)).cloned()?;
        (hit.0.elapsed() < SCOPE_TTL).then_some(hit.1).flatten()
    }

    pub(crate) fn scope_from_me(me: &Value) -> Option<String> {
        let scope = me.get("identity")?.get("scope")?.as_str()?.trim().to_string();
        (!scope.is_empty()).then_some(scope)
    }

    /// Refresh the cached scope. Pass `me` when `/api/me` was already fetched.
    pub(crate) async fn plexar_scope_refresh(&self, provider: &Provider, me: Option<&Value>) -> Option<String> {
        let fetched;
        let me = match me {
            Some(m) => m,
            None => {
                fetched = plexar_client::fetch_me(&self.clients.follow, provider.management_url.trim_end_matches('/'), Some(&provider.auth)).await;
                &fetched
            }
        };
        let scope = Self::scope_from_me(me);
        lock(&self.scope_cache).insert(Self::scope_key(provider), (Instant::now(), scope.clone()));
        scope
    }

    /// Drop `capability` when Plexar said 403 (a measured refusal outranks the
    /// scope table). Only that capability, only on 403, never on 401 (a bad key is
    /// fixed by fixing the key, not by hiding the feature). Returns `payload`.
    pub fn demote_forbidden(&self, provider_id: &str, capability: &str, payload: Value) -> Value {
        if payload.get("reason").and_then(|r| r.as_str()) != Some("forbidden") {
            return payload;
        }
        let mut reg = lock(&self.reg);
        if let Some(p) = reg.providers.get_mut(provider_id) {
            if p.has_cap(capability) {
                p.capabilities.retain(|c| c != capability);
                tracing::info!(
                    target: "studio.providers",
                    "Plexar refused {capability:?} for this credential's scope; capability withdrawn so it is no longer offered"
                );
            }
        }
        payload
    }

    // ---- managed vLLM ownership ---------------------------------------------

    /// `providers.vllm.managed` from settings.json, MEMOIZED for the process: the
    /// container is launched during startup, so the only honest moment to read the
    /// stored intent is startup. `live` bypasses the memo (the ownership surface
    /// must be able to say "you changed this and it has not taken effect yet").
    pub(crate) fn managed_setting(&self, live: bool) -> bool {
        let read = || {
            self.keys
                .store
                .read()
                .get("providers")
                .and_then(|p| p.get("vllm"))
                .and_then(|v| v.get("managed"))
                .is_some_and(|m| match m {
                    Value::Bool(b) => *b,
                    Value::Null => false,
                    Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                })
        };
        if live {
            return read();
        }
        let mut memo = lock(&self.managed_memo);
        *memo.get_or_insert_with(read)
    }

    /// Test hook: drop the memo.
    pub fn reset_managed_cache(&self) {
        *lock(&self.managed_memo) = None;
    }

    /// The CONFIGURED intent to own vLLM: `COCKPIT_MANAGED_VLLM` when set (any
    /// non-empty value; `"0"` is a hard off, `"1"` a hard on), else the stored
    /// setting. Intent only: whether we ACTUALLY own it also defers to an external
    /// server holding the port (`is_managed`).
    pub fn managed_intent(&self, live: bool) -> bool {
        match &self.env.managed_vllm {
            Some(v) => v == "1",
            None => self.managed_setting(live),
        }
    }

    pub fn is_managed(&self) -> bool {
        self.managed_intent(false) && !lock(&self.vllm).external
    }

    /// Who owns vLLM now. Three states the UI must tell apart: EXTERNAL (turning
    /// the toggle on changes nothing until that process stops; a restart will not
    /// help), PENDING RESTART (saved, but the container starts during startup), and
    /// settled.
    pub fn ownership(&self) -> Value {
        let external = lock(&self.vllm).external;
        let effective = self.is_managed();
        let configured = self.managed_intent(true);
        let source = if external {
            "external"
        } else if self.env.managed_vllm.is_some() {
            "env"
        } else {
            "settings"
        };
        let pending = !external && configured != effective;
        let reason = if external {
            "An external vLLM is already answering on this port, so Plexar Studio defers to it and will keep doing so until that process stops. Restarting Plexar Studio will not change this."
        } else if pending && configured {
            "Saved. Plexar Studio starts the vLLM container during startup, so this takes effect the next time Plexar Studio restarts."
        } else if pending {
            "Saved. Plexar Studio still owns the container it started; it is released the next time Plexar Studio restarts."
        } else if effective {
            "Plexar Studio owns this vLLM container."
        } else {
            "vLLM is external \u{2014} start and stop it where you started it."
        };
        serde_json::json!({
            "effective": effective,
            "configured": configured,
            "external": external,
            "source": source,
            "pending_restart": pending,
            "requires_restart": pending,
            "env_set": self.env.managed_vllm.is_some(),
            "reason": reason,
        })
    }

    /// Put the direct-vLLM provider back. Idempotent.
    pub fn register_vllm_local(&self) {
        let mut reg = lock(&self.reg);
        if !reg.providers.contains_key("vllm-local") {
            reg.providers.insert("vllm-local".into(), self.vllm_def.clone());
        }
    }

    /// Drop the direct-vLLM provider unless someone declared one: managed intent on
    /// (we launch that container ourselves, so the provider MUST exist) or
    /// `COCKPIT_VLLM_DIRECT=1` (an external direct vLLM we do not own).
    pub fn retire_vllm_local_if_unused(&self) {
        if self.env.vllm_direct == "1" || self.managed_intent(false) {
            return self.register_vllm_local();
        }
        if lock(&self.reg).providers.shift_remove("vllm-local").is_some() {
            tracing::info!(
                target: "studio.providers",
                "vllm-local not registered: no direct vLLM declared (set COCKPIT_VLLM_DIRECT=1 to keep it). Plexar serves vLLM."
            );
        }
    }

    /// Sync `vllm-local`'s "model-control" capability with `is_managed()`.
    pub fn refresh_vllm_model_control(&self) {
        let managed = self.is_managed();
        let mut reg = lock(&self.reg);
        let Some(p) = reg.providers.get_mut("vllm-local") else { return };
        if managed {
            if !p.has_cap("model-control") {
                p.capabilities.push("model-control".into());
            }
        } else {
            p.capabilities.retain(|c| c != "model-control");
        }
    }

    // ---- persisted state -----------------------------------------------------

    fn endpoints_file(&self) -> PathBuf {
        self.data_dir.join("provider-endpoints.json")
    }

    fn models_dir_file(&self) -> PathBuf {
        self.data_dir.join("vllm-models-dir.json")
    }

    /// The `{provider_id: url}` map; `{}` on missing or unparseable.
    pub(crate) fn load_provider_endpoints(&self) -> serde_json::Map<String, Value> {
        let path = self.endpoints_file();
        match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<Value>(&s) {
                Ok(Value::Object(m)) => m,
                Ok(_) => {
                    tracing::warn!(target: "studio.providers", "provider-endpoints.json is not a JSON object; ignoring");
                    Default::default()
                }
                Err(e) => {
                    tracing::warn!(target: "studio.providers", "Failed to read {}; ignoring persisted endpoints: {e}", path.display());
                    Default::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => {
                tracing::warn!(target: "studio.providers", "Failed to read {}; ignoring persisted endpoints: {e}", path.display());
                Default::default()
            }
        }
    }

    /// Best-effort write; never fails the caller.
    pub(crate) fn save_provider_endpoints(&self, map: &serde_json::Map<String, Value>) {
        if let Err(e) = write_pretty(&self.endpoints_file(), &Value::Object(map.clone())) {
            tracing::error!(target: "studio.providers", "Failed to persist provider endpoints to {}: {e}", self.endpoints_file().display());
        }
    }

    /// Override `management_url`/`broker_url` from the persisted file. Only LOCAL
    /// providers in the registry are touched, only for http(s) URLs whose host
    /// passes the SAME allowlist as the setter (closing the crafted-file bypass).
    pub fn apply_persisted_endpoints(&self) {
        for (id, url) in self.load_provider_endpoints() {
            let mut reg = lock(&self.reg);
            let Some(p) = reg.providers.get_mut(&id) else {
                tracing::debug!(target: "studio.providers", "Persisted endpoint for unknown provider {id} ignored");
                continue;
            };
            if p.scope != "local" {
                tracing::debug!(target: "studio.providers", "Persisted endpoint for non-local provider {id} ignored");
                continue;
            }
            let parsed = url.as_str().and_then(|u| reqwest::Url::parse(u).ok());
            let host_ok = parsed.as_ref().is_some_and(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.host_str().is_some_and(|h| registry::is_allowed_local_host(h.trim_start_matches('[').trim_end_matches(']')))
            });
            if !host_ok {
                tracing::warn!(target: "studio.providers", "ignoring unsafe persisted endpoint for {id}: {url}");
                continue;
            }
            let u = url.as_str().unwrap_or_default().to_string();
            p.management_url = u.clone();
            p.broker_url = u.clone();
            tracing::info!(target: "studio.providers", "Applied persisted endpoint for provider {id}: {u}");
        }
    }

    /// WSL default distro, cached for the process (a failure is environmental, so
    /// retrying per request only adds latency). `None` when undetectable.
    pub(crate) fn wsl_distro(&self) -> Option<String> {
        let mut g = lock(&self.wsl_distro);
        if let Some(cached) = g.as_ref() {
            return cached.clone();
        }
        let detected = detect_wsl_distro();
        *g = Some(detected.clone());
        detected
    }

    pub(crate) fn validate_models_dir(&self, raw: &Value) -> Result<models::ValidDir, String> {
        let distro = if self.windows && raw.as_str().is_some_and(|s| s.starts_with('/')) { self.wsl_distro() } else { None };
        models::validate_models_dir(raw, self.windows, distro.as_deref())
    }

    pub(crate) fn save_models_dir(&self, raw: &str) {
        if let Err(e) = write_pretty(&self.models_dir_file(), &serde_json::json!({"path": raw})) {
            tracing::error!(target: "studio.providers", "Failed to persist vLLM models dir to {}: {e}", self.models_dir_file().display());
        }
    }

    /// Re-validate the persisted models dir exactly as the PUT route does: a stale
    /// file must never block startup or be silently trusted.
    pub fn apply_persisted_vllm_models_dir(&self) {
        let persisted = match std::fs::read_to_string(self.models_dir_file()) {
            Ok(s) => serde_json::from_str::<Value>(&s).ok().and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_string)).unwrap_or_default(),
            Err(_) => String::new(),
        };
        if persisted.is_empty() {
            return;
        }
        match self.validate_models_dir(&Value::String(persisted.clone())) {
            Ok(ok) => {
                let mut v = lock(&self.vllm);
                v.models_dir_scan = ok.scan_path.clone();
                v.models_dir_mount = ok.mount_path.clone();
                v.models_dir_raw = persisted.clone();
                tracing::info!(
                    target: "studio.providers",
                    "Applied persisted vLLM models dir: raw={persisted} mount={} scan={}",
                    ok.mount_path, ok.scan_path
                );
            }
            Err(_) => tracing::warn!(target: "studio.providers", "ignoring unsafe/stale persisted vLLM models dir: {persisted}"),
        }
    }

    // ---- Responses-API probe -------------------------------------------------

    /// Does this engine speak the Responses API (what the Codex harness needs)?
    /// `GET <base>/v1/responses`, chosen because it is SIDE-EFFECT FREE (a POST
    /// would bill a generation to learn whether a route exists):
    /// `200`/`405` -> `Some(true)`, `404` -> `Some(false)`, anything else
    /// (timeout, 5xx, a refused credential) -> `None`, meaning UNKNOWN.
    ///
    /// UNKNOWN IS NOT FALSE: a provider we could not reach has told us nothing
    /// about its protocols. Only a measured `false` may narrow a model. A refusal
    /// is not an absence. Cached 5 minutes.
    pub async fn probe_responses_api(&self, provider: &Provider) -> Option<bool> {
        let now = Instant::now();
        if let Some((at, v)) = lock(&self.responses_cache).get(&provider.id).cloned() {
            if now.duration_since(at) < RESPONSES_PROBE_TTL {
                return v;
            }
        }
        let base = provider.management_url.trim_end_matches('/');
        let verdict = if base.is_empty() {
            None
        } else {
            match http::get_status(
                &self.clients.direct,
                &format!("{base}/v1/responses"),
                &plexar_client::auth_headers(Some(&provider.auth)),
                http::LOCAL_TIMEOUT,
            )
            .await
            {
                Ok(200) | Ok(405) => Some(true),
                Ok(404) => Some(false),
                Ok(_) => None,
                Err(why) => {
                    tracing::debug!(target: "studio.providers", "Responses-API probe failed for {}: {why}", provider.id);
                    None
                }
            }
        };
        lock(&self.responses_cache).insert(provider.id.clone(), (now, verdict));
        verdict
    }

    // ---- seams for other modules --------------------------------------------

    /// `ANTHROPIC_BASE_URL` for a local provider id, or None if unknown or not
    /// local. LM Studio resolves to our own `/shim/lmstudio` and vLLM to
    /// `/shim/vllm` (OpenAI-only, it would 404 a raw Anthropic call). A valid
    /// `terminal_id` makes the URL SESSION-SCOPED (`/s/<id>`): the URL itself is
    /// the attribution, the CLI cannot send custom headers. An invalid id is never
    /// interpolated. Uses `require_provider_sync` so a Settings-entered URL reaches
    /// the SPAWNED session too. BLOCKING for plexar.
    pub fn resolve_local_base_url(&self, provider_id: &str, terminal_id: Option<&str>) -> Option<String> {
        let provider = self.require_provider_sync(provider_id)?;
        if provider.scope != "local" {
            return None;
        }
        let scoped = terminal_id
            .filter(|t| !t.is_empty() && t.len() <= 64 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map(|t| format!("/s/{t}"))
            .unwrap_or_default();
        let port = &self.env.own_port;
        match provider_id {
            "vllm-local" => Some(format!("http://127.0.0.1:{port}/shim/vllm{scoped}")),
            "lmstudio-local" => Some(format!("http://127.0.0.1:{port}/shim/lmstudio{scoped}")),
            _ => Some(provider.broker_url),
        }
    }

    /// The OpenAI-style base URL a `codex` session should use: the engine's REAL
    /// address plus `/v1`. NOT the `/shim/*` routes, which translate the Anthropic
    /// wire shape and would 404 a Responses request.
    pub fn resolve_local_openai_base_url(&self, provider_id: &str) -> Option<String> {
        let provider = self.require_provider_sync(provider_id)?;
        if provider.scope != "local" {
            return None;
        }
        let base = if provider.management_url.is_empty() { &provider.broker_url } else { &provider.management_url };
        let base = base.trim_end_matches('/');
        (!base.is_empty()).then(|| format!("{base}/v1"))
    }

    /// The credential a session's `claude` CLI must send. `None` means NONE NEEDED
    /// (the caller keeps its dummy token), not "could not find one".
    pub fn resolve_local_auth_token(&self, provider_id: &str) -> Option<String> {
        let provider = self.get_provider(provider_id)?;
        if provider.scope != "local" {
            return None;
        }
        let token = if provider.kind == "plexar" { self.plexar_config().1.bearer } else { provider.auth.bearer };
        (!token.is_empty()).then_some(token)
    }

    /// Three-valued: can this provider serve the Codex harness? Refuse the
    /// pairing ONLY on a measured `Some(false)`.
    pub async fn provider_speaks_responses(self: &Arc<Self>, provider_id: &str) -> Option<bool> {
        let provider = self.require_provider(provider_id).await?;
        if provider.scope != "local" {
            return None;
        }
        self.probe_responses_api(&provider).await
    }

    /// The vLLM upstream base URL for the Anthropic shim: `vllm-local`'s
    /// management URL, else the env-derived constant.
    pub fn vllm_base_url(&self) -> String {
        let url = self.get_provider("vllm-local").map(|p| p.management_url).filter(|u| !u.is_empty()).unwrap_or_else(|| self.env.vllm_url());
        url.trim_end_matches('/').to_string()
    }

    /// LM Studio's OWN address for the proxy (direct; there is no intermediary).
    pub fn lmstudio_base_url(&self) -> String {
        let url = self
            .get_provider("lmstudio-local")
            .map(|p| p.management_url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:1234".to_string());
        url.trim_end_matches('/').to_string()
    }
}

/// Default WSL distro via `wsl -l -q` (UTF-16LE on Windows), 5 s budget. `None`
/// on any failure: callers degrade rather than reject the path outright.
fn detect_wsl_distro() -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = crate::process::hidden_command("wsl").args(["-l", "-q"]).output();
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(Duration::from_secs(5)).ok()?.ok()?;
    let raw = out.stdout;
    // UTF-16LE first, then UTF-8 (what Python tried, in order).
    let utf16: String = {
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    for text in [utf16, String::from_utf8_lossy(&raw).into_owned()] {
        let line = text.lines().map(|l| l.trim().trim_matches('\0').trim()).find(|l| !l.is_empty());
        if let Some(l) = line {
            return Some(l.to_string());
        }
    }
    None
}

fn write_pretty(path: &Path, v: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(v).map_err(std::io::Error::other)?)
}

/// Python `str(float)`: a whole number prints with `.0`.
pub(crate) fn py_float(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}
