//! Plexar Harness support: the key, status and the model/effort catalog (port of
//! the key/status/catalog half of `web/harness_manager.py` and the four
//! `/api/harness/*` routes of `web/server.py`).
//!
//! WIRING (one line in `app()`'s `sub_routers`; `store` is the SAME
//! `Arc<SettingsStore>` as `settings_keys` and `providers`):
//!
//! ```ignore
//! crate::harness::router(Arc::new(crate::harness::HarnessApi::new(
//!     crate::settings_keys::KeyResolver::new(store.clone()), data_dir.clone())))
//! ```
//!
//! Studio's `plexar-harness` PANES are PTY terminals running the `plexar-harness`
//! CLI (launched by the terminal core, which reads `HarnessApi::get_key()` and
//! `HarnessApi::resolve_rig_url()`). The ACP side here is used ONLY by the lazy
//! `/api/harness/models` probe.
//!
//! RULES that survive from Python (harness docs/plexar/07-studio-api-contract.md v3):
//! * The key is `PLEXAR_HARNESS_KEY`, stored in `config.json` (field
//!   `plexar_harness_key`) beside the other secrets, NEVER `settings.json`, never
//!   returned, never logged. `PLEXAR_API_KEY` is the rig control plane: never this.
//! * The ACP probe is the ONLY source of the model list. There is deliberately NO
//!   rig `/v1/models` fallback: that endpoint lists `plexar-signal` (a classifier,
//!   never a selectable chat model) indistinguishably from the real models and
//!   carries no effort data.
//! * **No read may spawn a harness process** unless the catalog is empty or older
//!   than 24 h: 2.1.41 listed harness sessions per saved folder and started 71 node
//!   runtimes at startup (R-231). So `/api/harness/models` does AT MOST ONE short
//!   probe, never two at once (a second caller answers from the cache it has), and
//!   never at startup.
//! * `effort` is per model: `efforts: null` = no `reasoning_effort` entry observed,
//!   `""` is a REAL value ("Provider default").

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use serde_json::{json, Map, Value};

use crate::settings_keys::KeyResolver;

#[cfg(test)]
mod tests;

pub const KEY_FIELD: &str = "plexar_harness_key";
pub const PROBE_MAX_AGE_S: f64 = 24.0 * 3600.0;
pub const MIN_NODE: (u32, u32) = (22, 19);
const MODELS_CACHE_FILE: &str = "harness_models_cache.json";
const PROTOCOL_VERSION: i64 = 1;
const INIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Why a harness operation could not run, with the launcher's failure code.
#[derive(Debug)]
pub struct HarnessError {
    pub message: String,
    pub reason: Option<String>,
}

impl std::fmt::Display for HarnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub fn friendly(reason: Option<&str>) -> &'static str {
    match reason {
        Some("key_missing") => "No Plexar Harness key is set. Add one in Settings.",
        Some("key_rejected") => "The model server rejected your Plexar Harness key.",
        Some("rig_unreachable") => "The model server did not answer. Check that it is running.",
        Some("node_too_old") => "Node.js 22.19 or newer is required to run the Plexar Harness.",
        Some("profile_install_failed") => "The Plexar Harness could not create its plexar-acp profile.",
        Some("bad_rig_url") => "The Plexar Harness rig URL in Settings is not a valid http(s) address.",
        _ => "The Plexar Harness could not start.",
    }
}

type NodeFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
type LauncherFn = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

struct Cache {
    last: Option<Vec<Value>>,
    at: Option<f64>,
}

pub struct HarnessApi {
    keys: KeyResolver,
    data_dir: PathBuf,
    cache: Mutex<Cache>,
    probe_busy: AtomicBool,
    node_version: NodeFn,
    launcher: LauncherFn,
    /// Replaces the resolved launch command (tests; never set in production).
    probe_command: Option<Vec<String>>,
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// `node --version`, 3 s budget, hidden-spawned. `None` on any failure.
fn default_node_version() -> Option<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::process::hidden_command("node").arg("--version").stdin(std::process::Stdio::null()).output());
    });
    let out = rx.recv_timeout(Duration::from_secs(3)).ok()?.ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// `(major, minor) >= (22, 19)` for `v22.19.0`, `22.20`, ...
pub fn node_ok(version: Option<&str>) -> bool {
    let Some(v) = version else { return false };
    let v = v.strip_prefix('v').unwrap_or(v);
    let mut it = v.split('.');
    let parse = |s: Option<&str>| s.and_then(|s| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok());
    match (parse(it.next()), parse(it.next())) {
        (Some(a), Some(b)) => (a, b) >= MIN_NODE,
        _ => false,
    }
}

fn valid_http_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()))
}

impl HarnessApi {
    pub fn new(keys: KeyResolver, data_dir: PathBuf) -> HarnessApi {
        HarnessApi {
            keys,
            data_dir,
            cache: Mutex::new(Cache { last: None, at: None }),
            probe_busy: AtomicBool::new(false),
            node_version: Arc::new(default_node_version),
            launcher: Arc::new(|| which::which("plexar-harness").ok()),
            probe_command: None,
        }
    }

    pub fn with_node_version(mut self, f: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        self.node_version = Arc::new(f);
        self
    }

    pub fn with_launcher(mut self, f: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        self.launcher = Arc::new(f);
        self
    }

    pub fn with_probe_command(mut self, argv: Vec<String>) -> Self {
        self.probe_command = Some(argv);
        self
    }

    // ---- key (config.json) ------------------------------------------------------

    /// Where this user's harness key comes from: `settings` (config.json),
    /// `environment` (`PLEXAR_HARNESS_KEY` in Studio's own env) or `None`. The
    /// harness's OWN fallbacks (stored-credentials file, `.env`) are never used:
    /// Studio always passes the key it resolved and refuses to start without one.
    /// BLOCKING.
    pub fn key_source(&self) -> Option<&'static str> {
        if self.saved_key().is_some() {
            Some("settings")
        } else if (self.keys.env)("PLEXAR_HARNESS_KEY").is_some_and(|k| !k.is_empty()) {
            Some("environment")
        } else {
            None
        }
    }

    pub fn get_key(&self) -> Option<String> {
        self.saved_key().or_else(|| (self.keys.env)("PLEXAR_HARNESS_KEY").filter(|k| !k.is_empty()))
    }

    /// Only a key the user saved in Studio, never the inherited environment one.
    pub fn saved_key(&self) -> Option<String> {
        self.keys.store.read_config().get(KEY_FIELD).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub fn set_key(&self, key: &str) -> std::io::Result<()> {
        self.keys.store.update_config(|d| {
            d.insert(KEY_FIELD.to_string(), Value::String(key.to_string()));
        })?;
        Ok(())
    }

    pub fn clear_key(&self) -> std::io::Result<()> {
        self.keys.store.update_config(|d| {
            d.remove(KEY_FIELD);
        })?;
        Ok(())
    }

    fn harness_settings(&self) -> Map<String, Value> {
        self.keys.store.read().get("harness").and_then(|h| h.as_object()).cloned().unwrap_or_default()
    }

    pub fn permission_mode(&self) -> String {
        let s = self.harness_settings();
        s.get("permission_mode").and_then(|p| p.as_str()).filter(|p| !p.is_empty()).unwrap_or("workspace-write").to_string()
    }

    /// Rig URL precedence, three tiers: `harness.rig_url` when non-empty (a set but
    /// invalid value is a graceful `bad_rig_url` refusal, never a panic), else the
    /// resolved Plexar provider `base_url`, else `(None, "harness_default")` and
    /// `PLEXAR_RIG_URL` is omitted so the harness uses its own default.
    pub fn resolve_rig_url(&self, settings: &Map<String, Value>) -> Result<(Option<String>, &'static str), HarnessError> {
        let rig = settings.get("rig_url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if !rig.is_empty() {
            if !valid_http_url(&rig) {
                return Err(HarnessError { message: "harness.rig_url setting is not a valid http(s) URL".into(), reason: Some("bad_rig_url".into()) });
            }
            return Ok((Some(rig), "harness"));
        }
        let provider = self.keys.resolve_plexar_base_url();
        if !provider.is_empty() {
            return Ok((Some(provider), "plexar_provider"));
        }
        Ok((None, "harness_default"))
    }

    fn build_env(&self, api_key: &str, settings: &Map<String, Value>) -> Result<Vec<(String, String)>, HarnessError> {
        let mut env = vec![
            ("PLEXAR_HARNESS_KEY".to_string(), api_key.to_string()),
            (
                "DSH_PERMISSION_MODE".to_string(),
                settings.get("permission_mode").and_then(|p| p.as_str()).filter(|p| !p.is_empty()).unwrap_or("workspace-write").to_string(),
            ),
        ];
        if let (Some(url), _) = self.resolve_rig_url(settings)? {
            env.push(("PLEXAR_RIG_URL".to_string(), url));
        }
        Ok(env)
    }

    // ---- status ---------------------------------------------------------------------

    pub fn status(&self) -> Value {
        let source = self.key_source();
        let version = (self.node_version)();
        let settings = self.harness_settings();
        // A bad harness.rig_url was still an attempt at tier 1.
        let rig_source = self.resolve_rig_url(&settings).map(|(_, s)| s).unwrap_or("harness");
        json!({
            "key_set": source.is_some(),
            "key_source": source,
            "launcher": (self.launcher)().map(|p| p.display().to_string()),
            "node_version": version,
            "node_ok": node_ok(version.as_deref()),
            "permission_mode": self.permission_mode(),
            "rig_url": settings.get("rig_url").and_then(|v| v.as_str()).unwrap_or(""),
            "rig_url_source": rig_source,
        })
    }

    // ---- model catalog ----------------------------------------------------------------

    fn cache_path(&self) -> PathBuf {
        self.data_dir.join(MODELS_CACHE_FILE)
    }

    fn write_cache(&self, config_options: &[Value]) {
        // Atomic temp + rename; best-effort (a failed cache write must not break the
        // in-memory source).
        let path = self.cache_path();
        let tmp = path.with_file_name(format!(".{MODELS_CACHE_FILE}.{}.tmp", uuid::Uuid::new_v4().simple()));
        let res = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.data_dir)?;
            std::fs::write(&tmp, json!({"configOptions": config_options}).to_string())?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = res {
            tracing::warn!(target: "studio.harness", "Could not write the harness models cache: {e}");
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn read_cache(&self) -> Option<Vec<Value>> {
        let path = self.cache_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<Value>(&s) {
                Ok(v) => v.get("configOptions").and_then(|c| c.as_array()).cloned(),
                Err(e) => {
                    tracing::warn!(target: "studio.harness", "Could not read harness models cache at {}: {e}", path.display());
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!(target: "studio.harness", "Could not read harness models cache at {}: {e}", path.display());
                None
            }
        }
    }

    /// Cache the most recent configOptions seen (the rig is one, so most recent
    /// wins across the process) and persist them so a later restart still has a
    /// `cache`-sourced answer. Blocking disk IO.
    pub fn record_config_options(&self, config_options: Vec<Value>) {
        if config_options.is_empty() {
            return;
        }
        {
            let mut c = lock(&self.cache);
            c.last = Some(config_options.clone());
            c.at = Some(unix_now());
        }
        self.write_cache(&config_options);
    }

    fn cache_observed_at(&self) -> Option<f64> {
        {
            let c = lock(&self.cache);
            if c.last.is_some() {
                if let Some(at) = c.at {
                    return Some(at);
                }
            }
        }
        std::fs::metadata(self.cache_path()).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64())
    }

    pub fn models_cache_stale(&self, now: Option<f64>) -> bool {
        match self.cache_observed_at() {
            None => true,
            Some(o) => now.unwrap_or_else(unix_now) - o >= PROBE_MAX_AGE_S,
        }
    }

    /// `{"models": [...], "source": "session"|"cache"|"none"}`. The key never appears.
    pub fn list_models(&self) -> Value {
        let cached = lock(&self.cache).last.clone();
        if let Some(c) = cached.filter(|c| !c.is_empty()) {
            return json!({"models": parse_models_from_config_options(&c), "source": "session"});
        }
        if let Some(d) = self.read_cache().filter(|d| !d.is_empty()) {
            return json!({"models": parse_models_from_config_options(&d), "source": "cache"});
        }
        json!({"models": [], "source": "none"})
    }

    /// The command line of the ACP runtime. The launcher first: `plexar-harness`
    /// found on PATH runs as `node <dir>/plexar-harness.mjs acp`, so no `.cmd` shim
    /// sits between Studio and the process. Without it, the source launch under
    /// `harness_root` (development only).
    fn command(&self, harness_root: &Path) -> Vec<String> {
        if let Some(c) = &self.probe_command {
            return c.clone();
        }
        let node = "node".to_string();
        if let Some(found) = (self.launcher)() {
            let resolved = std::fs::canonicalize(&found).unwrap_or(found);
            if let Some(script) = resolved.parent().map(|p| p.join("plexar-harness.mjs")).filter(|s| s.exists()) {
                return vec![node, script.display().to_string(), "acp".into()];
            }
        }
        let loader = harness_root.join("node_modules/tsx/dist/esm/index.mjs");
        let loader = std::fs::canonicalize(&loader).unwrap_or(loader);
        let uri = format!("file:///{}", loader.display().to_string().trim_start_matches(r"\\?\").replace('\\', "/"));
        vec![node, "--import".into(), uri, harness_root.join("apps/cli/src/bin.ts").display().to_string(), "--profile".into(), "plexar-acp".into()]
    }

    /// Run ONE short-lived ACP probe if (and only if) the cache is empty or older
    /// than 24 h. BLOCKING: call via `spawn_blocking`. Returns true when a probe ran
    /// and recorded configOptions. A missing key, a bad rig URL or a runtime failure
    /// is logged and skipped: the route then answers from whatever cache exists.
    pub fn probe_models_if_stale(&self) -> bool {
        if !self.models_cache_stale(None) {
            return false;
        }
        if self.probe_busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            tracing::info!(target: "studio.harness", "A harness models probe is already running; answering from the cache");
            return false;
        }
        struct Release<'a>(&'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _release = Release(&self.probe_busy);
        if !self.models_cache_stale(None) {
            return false; // another probe finished while we queued
        }
        let Some(api_key) = self.get_key() else {
            tracing::info!(target: "studio.harness", "Harness models probe skipped: no Plexar Harness key");
            return false;
        };
        let settings = self.harness_settings();
        let env = match self.build_env(&api_key, &settings) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(target: "studio.harness", "Harness models probe skipped: bad rig URL setting: {e}");
                return false;
            }
        };
        let root = settings.get("root").and_then(|r| r.as_str()).map(str::trim).filter(|r| !r.is_empty()).map(PathBuf::from).unwrap_or_else(|| {
            PathBuf::from((self.keys.env)("PLEXAR_HARNESS_ROOT").unwrap_or_else(|| r"C:\Code\Personal\plexar-harness".to_string()))
        });
        let workspace = match tempfile::Builder::new().prefix("plexar_harness_probe_").tempdir() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(target: "studio.harness", "Harness models probe failed: no temp dir: {e}");
                return false;
            }
        };
        let argv = self.command(&root);
        match run_acp_probe(&argv, workspace.path(), &env, &root) {
            Ok(options) => {
                tracing::info!(target: "studio.harness", "Harness models probe observed {} config option(s)", options.len());
                let any = !options.is_empty();
                self.record_config_options(options);
                any
            }
            // The key never appears in this message: errors carry stderr tails only.
            Err(e) => {
                tracing::warn!(target: "studio.harness", "Harness models probe failed: {e}");
                false
            }
        }
        // `workspace` (the temp dir) is removed on drop, however the probe ended.
    }
}

// ---- model/effort parsing --------------------------------------------------------------------------

/// Flatten the "model" configOption's (possibly grouped) `options` into
/// `{"id": value, "label": name}`. The `value` is itself a JSON-encoded string
/// (e.g. `["plexar","qwen3.8-27b"]`) and IS what `set_config` expects, so it is
/// used verbatim as the model id.
fn flatten_model_leaves(entry: &Value) -> Vec<Value> {
    let truthy = |v: Option<&Value>| v.is_some_and(|x| x.as_str().map(|s| !s.is_empty()).unwrap_or(!x.is_null() && x != &json!(false) && x != &json!(0)));
    let mut leaves = Vec::new();
    for opt in entry.get("options").and_then(|o| o.as_array()).into_iter().flatten() {
        let Some(opt) = opt.as_object() else { continue };
        if opt.contains_key("options") {
            for leaf in opt.get("options").and_then(|o| o.as_array()).into_iter().flatten() {
                if let Some(l) = leaf.as_object().filter(|l| truthy(l.get("value"))) {
                    let label = if truthy(l.get("name")) { l["name"].clone() } else { l["value"].clone() };
                    leaves.push(json!({"id": l["value"], "label": label}));
                }
            }
        } else if truthy(opt.get("value")) {
            let label = if truthy(opt.get("name")) { opt["name"].clone() } else { opt["value"].clone() };
            leaves.push(json!({"id": opt["value"], "label": label}));
        }
    }
    leaves
}

/// `""` ("Provider default") is a REAL value and is never dropped: checked with
/// "present and not null", never truthiness.
fn flatten_effort_values(entry: &Value) -> Vec<Value> {
    let mut values: Vec<Value> = Vec::new();
    for opt in entry.get("options").and_then(|o| o.as_array()).into_iter().flatten() {
        if let Some(v) = opt.as_object().and_then(|o| o.get("value")).filter(|v| !v.is_null()) {
            if !values.contains(v) {
                values.push(v.clone());
            }
        }
    }
    values
}

/// `[{"id", "label", "efforts": [...] | null}]`. `efforts: null` means the reply
/// carried no `reasoning_effort` entry at all (unknown for this model), distinct
/// from `[]`. Only ONE model's efforts have ever been observed, so the single
/// observed list is applied to every model in the SAME reply; none is invented.
pub fn parse_models_from_config_options(config_options: &[Value]) -> Vec<Value> {
    let by_id = |id: &str| config_options.iter().find(|c| c.get("id").and_then(|i| i.as_str()) == Some(id));
    let models = by_id("model").map(flatten_model_leaves).unwrap_or_default();
    let efforts = by_id("reasoning_effort").map(flatten_effort_values);
    models
        .into_iter()
        .map(|m| json!({"id": m["id"], "label": m["label"], "efforts": efforts.clone().map(Value::Array).unwrap_or(Value::Null)}))
        .collect()
}

// ---- the ACP probe (JSON-RPC over the child's stdio) ----------------------------------------------------

type Stdin = Arc<Mutex<Option<std::process::ChildStdin>>>;

fn write_line(stdin: &Stdin, line: &str) -> std::io::Result<()> {
    let mut g = lock(stdin);
    let w = g.as_mut().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin closed"))?;
    writeln!(w, "{line}")?;
    w.flush()
}

enum Frame {
    Reply(i64, Value),
    Closed,
}

/// Start the runtime, `initialize`, `session/new`, read its `configOptions`, stop.
/// Any agent-to-client request is answered (permission prompts with `reject-once`,
/// everything else with a method-not-found error) so the agent never hangs on us.
fn run_acp_probe(argv: &[String], workspace: &Path, env: &[(String, String)], harness_root: &Path) -> Result<Vec<Value>, String> {
    let (program, args) = argv.split_first().ok_or("empty harness command")?;
    let mut cmd = crate::process::hidden_command(program);
    cmd.args(args)
        .current_dir(workspace)
        .env("TSX_TSCONFIG_PATH", harness_root.join("tsconfig.json"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start the harness: {e}"))?;
    let stdin: Stdin = Arc::new(Mutex::new(Some(child.stdin.take().ok_or("no stdin")?)));
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));

    let tail = stderr_tail.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let mut t = lock(&tail);
            t.push(line);
            let n = t.len();
            if n > 50 {
                t.drain(..n - 50);
            }
        }
    });

    let (tx, rx) = mpsc::channel::<Frame>();
    let reply_stdin = stdin.clone();
    std::thread::spawn(move || {
        let send = |frame: Value| {
            let _ = write_line(&reply_stdin, &frame.to_string());
        };
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            // A non-frame stdout line (libtest chatter, a banner) is noise, not an error.
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            let method = msg.get("method").and_then(|m| m.as_str());
            if msg.get("id").is_some() && (msg.get("result").is_some() || msg.get("error").is_some()) && method.is_none() {
                if let Some(id) = msg["id"].as_i64() {
                    let _ = tx.send(Frame::Reply(id, msg));
                }
            } else if method == Some("session/request_permission") {
                send(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": {"outcome": "selected", "optionId": "reject-once"}}}));
            } else if msg.get("id").is_some() && method.is_some() {
                send(json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": format!("unsupported: {}", method.unwrap_or(""))}}));
            }
            // `session/update` notifications are ignored: the probe wants configOptions only.
        }
        let _ = tx.send(Frame::Closed);
    });

    let outcome = (|| -> Result<Vec<Value>, String> {
        let request = |id: i64, method: &str, params: Value| -> Result<Value, String> {
            write_line(&stdin, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()).map_err(|e| format!("{method}: write failed: {e}"))?;
            let deadline = Instant::now() + INIT_TIMEOUT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(Frame::Reply(rid, msg)) if rid == id => {
                        if let Some(err) = msg.get("error") {
                            return Err(format!("{method}: {err}"));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                    Ok(Frame::Reply(..)) => continue,
                    Ok(Frame::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let tail = lock(&stderr_tail).iter().rev().take(5).cloned().collect::<Vec<_>>();
                        return Err(format!("{method}: runtime exited; stderr: {tail:?}"));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let tail = lock(&stderr_tail).iter().rev().take(5).cloned().collect::<Vec<_>>();
                        return Err(format!("{method}: no reply in {}s; stderr: {tail:?}", INIT_TIMEOUT.as_secs()));
                    }
                }
            }
        };
        request(
            1,
            "initialize",
            json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}}),
        )?;
        let res = request(2, "session/new", json!({"cwd": workspace.display().to_string(), "mcpServers": []}))?;
        Ok(res.get("configOptions").and_then(|c| c.as_array()).cloned().unwrap_or_default())
    })();

    // Stop: closing stdin ends the runtime; 30 s, then kill. Sessions stay on disk.
    lock(&stdin).take();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    outcome
}

// ---- routes -------------------------------------------------------------------------------------------------

pub fn router(api: Arc<HarnessApi>) -> Router {
    Router::new()
        .route("/api/harness/status", get(get_status))
        .route("/api/harness/models", get(get_models))
        .route("/api/harness/key", put(put_key).delete(delete_key))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

fn internal() -> Response {
    jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "internal error"}))
}

async fn get_status(State(api): State<Arc<HarnessApi>>) -> Response {
    match tokio::task::spawn_blocking(move || api.status()).await {
        Ok(v) => jr(StatusCode::OK, v),
        Err(_) => internal(),
    }
}

/// Lazy, at most one at a time, only when the cache is empty or older than 24 h.
/// Both steps block (process spawn, disk), so neither runs on the event loop.
async fn get_models(State(api): State<Arc<HarnessApi>>) -> Response {
    match tokio::task::spawn_blocking(move || {
        api.probe_models_if_stale();
        api.list_models()
    })
    .await
    {
        Ok(v) => jr(StatusCode::OK, v),
        Err(_) => internal(),
    }
}

async fn put_key(State(api): State<Arc<HarnessApi>>, body: Bytes) -> Response {
    // Invalid JSON or a non-object is treated as an empty body.
    let key = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v.get("key").and_then(|k| k.as_str()).map(|k| k.trim().to_string()));
    let Some(key) = key.filter(|k| !k.is_empty() && !k.chars().any(char::is_whitespace)) else {
        return jr(StatusCode::BAD_REQUEST, json!({"error": "key must be a non-empty string without whitespace"}));
    };
    match tokio::task::spawn_blocking(move || api.set_key(&key)).await {
        Ok(Ok(())) => {
            tracing::info!(target: "studio.harness", "Plexar Harness key saved");
            jr(StatusCode::OK, json!({"key_set": true}))
        }
        _ => internal(),
    }
}

async fn delete_key(State(api): State<Arc<HarnessApi>>) -> Response {
    let out = tokio::task::spawn_blocking(move || {
        api.clear_key()?;
        Ok::<_, std::io::Error>(api.key_source())
    })
    .await;
    match out {
        Ok(Ok(source)) => {
            tracing::info!(target: "studio.harness", "Plexar Harness key cleared");
            // Clearing the saved key can still leave one in the environment; report the truth.
            jr(StatusCode::OK, json!({"key_set": source.is_some(), "key_source": source}))
        }
        _ => internal(),
    }
}
