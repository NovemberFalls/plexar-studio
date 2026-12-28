//! Harness launch: validation, argv and child environment for `claude-code`,
//! `codex`, `antigravity`, `plexar-harness` and `shell`, exactly as `web/pty_manager.py`
//! `create_terminal` builds them. Pure except for the fast-mode temp file and
//! the CLI resolvers at the bottom (which read the filesystem).
//!
//! argv is built as a vector rather than a command string: Python's string is
//! `shlex.split(posix=False)` with surrounding quotes stripped, which yields the
//! same elements.

use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const ALLOWED_HARNESSES: [&str; 5] = ["claude-code", "codex", "antigravity", "plexar-harness", "shell"];
const ALLOWED_PROVIDERS: [&str; 3] = ["anthropic", "openrouter", "local"];
const ALLOWED_PERMISSION_MODES: [&str; 6] = ["default", "plan", "acceptEdits", "bypassPermissions", "auto", "dontAsk"];
const ALLOWED_EFFORT_LEVELS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];
const ALLOWED_MODELS: [&str; 17] = [
    "sonnet", "opus", "haiku",
    "claude-opus-5", "claude-opus-5[1m]",
    "claude-opus-4-7", "claude-opus-4-7[1m]",
    "claude-opus-4-8", "claude-opus-4-8[1m]",
    "claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5-20251001",
    "claude-sonnet-4-6[1m]", "claude-opus-4-6[1m]",
    "claude-3-5-sonnet-20241022", "claude-3-5-haiku-20241022",
    "claude-fable-5",
];
const ANTHROPIC_MODEL_ALIASES: [&str; 3] = ["sonnet", "opus", "haiku"];
/// "The account's own default": no `--model` flag is passed.
pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "antigravity-default";
pub const CODEX_LOCAL_KEY_ENV: &str = "PLEXAR_STUDIO_LOCAL_KEY";

static ANTHROPIC_MODEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._\-]{0,62}(?:\[1m\])?$").unwrap());
static SESSION_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-f0-9\-]{8,64}$").unwrap());
static OPENROUTER_SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9\-\.]*/[a-z0-9][a-z0-9\-\.:]*$").unwrap());
static LOCAL_MODEL_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:\-/]{0,127}$").unwrap());
static LOCAL_PROVIDER_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._\-]{0,63}$").unwrap());
static CODEX_MODEL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").unwrap());

/// Python `repr()` of a str, close enough for error messages.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn looks_anthropic(model: &str) -> bool {
    let s = model.trim();
    s.to_lowercase().starts_with("claude-") || ANTHROPIC_MODEL_ALIASES.contains(&s)
}

/// Studio's Plexar Harness model value -> PLEXAR_MODEL (or None for "").
pub fn plexar_harness_model_name(model: &str) -> Result<Option<String>, String> {
    let mut value = model.trim().to_string();
    if value.is_empty() {
        return Ok(None);
    }
    let bad = || format!("Invalid Plexar Harness model: {}", py_repr(model));
    if value.starts_with('[') {
        let parsed: Value = serde_json::from_str(&value).map_err(|_| bad())?;
        let arr = parsed.as_array().filter(|a| a.len() == 2 && a.iter().all(Value::is_string)).ok_or_else(bad)?;
        if arr[0].as_str() != Some("plexar") {
            return Err(format!(
                "Plexar Harness model {} is not on the Plexar rig provider; the harness can only select Plexar rig models.",
                py_repr(model)
            ));
        }
        value = arr[1].as_str().unwrap_or("").to_string();
    }
    if looks_anthropic(&value) {
        return Err(format!(
            "{} is a Claude model and the Plexar Harness cannot run it — pick a Plexar Harness model, or switch the harness to Claude Code.",
            py_repr(&value)
        ));
    }
    if !LOCAL_MODEL_ID_RE.is_match(&value) {
        return Err(bad());
    }
    Ok(Some(value))
}

/// The POST /api/terminals body, already defaulted.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub name: String,
    pub workdir: String,
    pub model: String,
    pub provider: String,
    pub harness: String,
    pub provider_model: String,
    pub resume_session_id: String,
    pub continue_last: bool,
    pub bypass_permissions: bool,
    pub permission_mode: String,
    pub effort: String,
    pub fast: bool,
    /// Terminal id whose live conversation the new session forks (`resolve_fork`).
    pub fork_of: String,
    /// `--fork-session` with `--resume`: a new conversation from that one.
    pub fork_session: bool,
}

impl Default for LaunchRequest {
    fn default() -> Self {
        LaunchRequest {
            name: String::new(),
            workdir: String::new(),
            model: "sonnet".into(),
            provider: "anthropic".into(),
            harness: "claude-code".into(),
            provider_model: String::new(),
            resume_session_id: String::new(),
            continue_last: false,
            bypass_permissions: false,
            permission_mode: "default".into(),
            effort: String::new(),
            fast: false,
            fork_of: String::new(),
            fork_session: false,
        }
    }
}

/// The local-provider registry seen from a launch (implemented by
/// `providers::Providers`; BLOCKING calls, the build runs on the blocking pool).
pub trait LocalProviders: Send + Sync {
    /// `ANTHROPIC_BASE_URL` for the claude CLI (session-scoped shim URL), or None.
    fn base_url(&self, provider_id: &str, terminal_id: &str) -> Option<String>;
    /// The engine's own OpenAI surface (`.../v1`) for codex, or None.
    fn openai_base_url(&self, provider_id: &str) -> Option<String>;
    /// The credential; None = none needed.
    fn auth_token(&self, provider_id: &str) -> Option<String>;
    /// The window the provider published for this model (loaded wins over max).
    fn context_window(&self, model_id: &str) -> Option<i64>;
}

/// Python `resolve_local_output_reservation`: a quarter of the window,
/// floored at 1024, capped at 8000. None when the window is unknown.
pub fn local_output_reservation(window: Option<i64>) -> Option<i64> {
    window.filter(|w| *w > 0).map(|w| (w / 4).clamp(1024, 8000))
}


/// Everything the build reads from outside the request.
pub struct LaunchCtx {
    /// The local-provider registry (None: every local id is unknown).
    pub local: Option<std::sync::Arc<dyn LocalProviders>>,
    pub terminal_id: String,
    pub spawn_token: String,
    pub port: u16,
    pub studio_cli: String,
    pub base_env: Vec<(String, String)>,
    pub is_windows: bool,
    pub home: String,
    pub no_color: bool,
    pub openrouter_key: Option<String>,
    pub plexar_harness_key: Option<String>,
    /// Err = the friendly refusal (bad harness.rig_url).
    pub plexar_rig_url: Result<Option<String>, String>,
    pub shell_cmd: Vec<String>,
    pub assigned_session_id: String,
    pub session_count: usize,
    pub max_sessions: usize,
    pub cwd: String,
    pub orch: BTreeMap<String, String>,
    /// Lets tests skip writing the real fast-mode temp file.
    pub write_fast_settings: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub name: String,
    pub workdir: String,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub display_model: String,
    pub claude_session_id: Option<String>,
    pub codex_session_id: Option<String>,
    pub effective_bypass: bool,
    pub session_id_assigned: bool,
    pub resumed_at_spawn: bool,
    pub fast_settings_path: Option<String>,
}

/// Python `ValueError` / `RuntimeError` message (both answer 500 "Failed to spawn terminal: ...").
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchRefused(pub String);

fn key_eq(a: &str, b: &str, windows: bool) -> bool {
    if windows { a.eq_ignore_ascii_case(b) } else { a == b }
}

pub fn build_plan(req: &LaunchRequest, ctx: &LaunchCtx) -> Result<LaunchPlan, LaunchRefused> {
    let r = |m: String| Err(LaunchRefused(m));
    let (provider, harness) = (req.provider.as_str(), req.harness.as_str());
    if ctx.max_sessions > 0 && ctx.session_count >= ctx.max_sessions {
        return r(format!("Maximum session limit ({}) reached", ctx.max_sessions));
    }
    if !ALLOWED_PROVIDERS.contains(&provider) {
        return r(format!("Invalid provider: {}", py_repr(provider)));
    }
    if !ALLOWED_HARNESSES.contains(&harness) {
        return r(format!("Invalid harness: {}", py_repr(harness)));
    }
    if harness == "shell" && provider != "anthropic" {
        return r("A shell pane has no model provider.".into());
    }
    if harness == "plexar-harness" && provider != "anthropic" {
        return r(format!("The Plexar Harness runs on the Plexar rig and cannot use provider {}.", py_repr(provider)));
    }

    if harness == "antigravity" && provider != "anthropic" {
        return r(format!("Antigravity uses its own Google sign-in and cannot use provider {}.", py_repr(provider)));
    }

    let model = req.model.as_str();
    let mut openrouter_key: Option<String> = None;
    let mut local_model_id: Option<String> = None;
    let mut local_provider_id: Option<String> = None;
    let mut local_base_url: Option<String> = None;
    let mut plexar_model: Option<String> = None;
    match provider {
        "openrouter" => {
            if req.provider_model.is_empty() {
                return r("provider_model is required when provider='openrouter'".into());
            }
            if !OPENROUTER_SLUG_RE.is_match(&req.provider_model) {
                return r(format!("Invalid provider_model slug: {}", py_repr(&req.provider_model)));
            }
            openrouter_key = ctx.openrouter_key.clone().filter(|k| !k.is_empty());
            if openrouter_key.is_none() {
                return r("OpenRouter key not configured — add one via the key icon in the top bar or set OPENROUTER_API_KEY".into());
            }
        }
        "local" => {
            if req.provider_model.is_empty() {
                return r("provider_model is required when provider='local'".into());
            }
            let Some((pid, mid)) = req.provider_model.split_once("::") else {
                return r(format!(
                    "Invalid provider_model for provider='local' (expected '<local_provider_id>::<model_id>'): {}",
                    py_repr(&req.provider_model)
                ));
            };
            if !LOCAL_MODEL_ID_RE.is_match(mid) {
                return r(format!("Invalid local model id: {}", py_repr(mid)));
            }
            if !LOCAL_PROVIDER_ID_RE.is_match(pid) {
                return r(format!("Invalid local provider id: {}", py_repr(pid)));
            }
            let url = ctx.local.as_ref().and_then(|l| {
                if harness == "codex" { l.openai_base_url(pid) } else { l.base_url(pid, &ctx.terminal_id) }
            });
            let Some(url) = url else {
                return r(format!("Unknown or non-local provider id: {}", py_repr(pid)));
            };
            local_base_url = Some(url);
            local_provider_id = Some(pid.to_string());
            local_model_id = Some(mid.to_string());
        }
        _ => match harness {
            "shell" => {}
            "plexar-harness" => plexar_model = plexar_harness_model_name(model).map_err(LaunchRefused)?,
            "codex" => {
                if looks_anthropic(model) {
                    return r(format!(
                        "{} is a Claude model and the Codex harness cannot run it — pick a Codex model, or switch the harness to Claude Code.",
                        py_repr(model)
                    ));
                }
                if !CODEX_MODEL_RE.is_match(model) {
                    return r(format!("Invalid Codex model: {}", py_repr(model)));
                }
            }
            "antigravity" => {
                if ANTHROPIC_MODEL_ALIASES.contains(&model.trim()) {
                    return r(format!(
                        "{} is a Claude Code alias and Antigravity cannot run it — pick an Antigravity model, or switch the harness to Claude Code.",
                        py_repr(model)
                    ));
                }
                if !model.is_empty() && model != ANTIGRAVITY_DEFAULT_MODEL && !CODEX_MODEL_RE.is_match(model) {
                    return r(format!("Invalid Antigravity model: {}", py_repr(model)));
                }
            }
            _ => {
                if !ALLOWED_MODELS.contains(&model) && !ANTHROPIC_MODEL_RE.is_match(model) {
                    return r(format!("Invalid model: {}", py_repr(model)));
                }
            }
        },
    }
    if !ALLOWED_PERMISSION_MODES.contains(&req.permission_mode.as_str()) {
        return r(format!("Invalid permission_mode: {}", py_repr(&req.permission_mode)));
    }
    let effort = req.effort.as_str();
    if !ALLOWED_EFFORT_LEVELS.contains(&effort) && !(harness == "plexar-harness" && (effort == "off" || effort == "high")) {
        return r(format!("Invalid effort: {}", py_repr(effort)));
    }
    let mut rig_url: Option<String> = None;
    if harness == "plexar-harness" {
        rig_url = ctx.plexar_rig_url.clone().map_err(LaunchRefused)?;
    }
    if !req.resume_session_id.is_empty() && !SESSION_ID_RE.is_match(&req.resume_session_id) {
        return r(format!("Invalid session ID format: {}", py_repr(&req.resume_session_id)));
    }
    let name = if req.name.is_empty() { format!("Session {}", ctx.session_count + 1) } else { req.name.clone() };
    let workdir = if req.workdir.is_empty() { ctx.cwd.clone() } else { req.workdir.clone() };

    // ---- environment ----
    let w = ctx.is_windows;
    let mut blocked: Vec<&str> = vec![
        "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_PID",
        "CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CODE_MESSAGING_TOKEN", "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_EXECPATH", "CLAUDE_EFFORT", "NO_COLOR",
    ];
    if provider != "openrouter" && provider != "local" {
        blocked.extend(["ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN"]);
    }
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut current_path = String::new();
    for (k, v) in &ctx.base_env {
        if blocked.iter().any(|b| key_eq(k, b, w)) {
            continue;
        }
        let up = if w { k.to_uppercase() } else { k.clone() };
        if up.starts_with("CLAUDE_CODE_CHILD") || up.starts_with("_PYI") || up.starts_with("_MEI") {
            continue;
        }
        if key_eq(k, "PATH", w) {
            current_path = v.clone();
            continue;
        }
        env.insert(k.clone(), v.clone());
    }
    let set = |env: &mut BTreeMap<String, String>, k: &str, v: String| {
        env.retain(|ek, _| !key_eq(ek, k, w));
        env.insert(k.to_string(), v);
    };
    set(&mut env, "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", "1".into());
    if ctx.no_color {
        set(&mut env, "NO_COLOR", "1".into());
    }
    set(&mut env, "DISABLE_AUTOUPDATER", "1".into());
    set(&mut env, "PLEXAR_SESSION_ID", ctx.terminal_id.clone());
    set(&mut env, "ORCH_SESSION_ID", ctx.terminal_id.clone());
    for k in ["PLEXAR_ORCH_RUN", "PLEXAR_ORCH_NODE", "PLEXAR_BRIEF_SHA256"] {
        env.retain(|ek, _| !key_eq(ek, k, w));
    }
    for (k, v) in &ctx.orch {
        set(&mut env, k, v.clone());
    }
    set(&mut env, "PLEXAR_STUDIO_TOKEN", ctx.spawn_token.clone());
    set(&mut env, "PLEXAR_STUDIO_URL", format!("http://127.0.0.1:{}", ctx.port));
    set(&mut env, "PLEXAR_STUDIO_CLI", ctx.studio_cli.clone());

    let sep = if w { ";" } else { ":" };
    if w {
        let sys_root = ctx
            .base_env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("SystemRoot"))
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| r"C:\Windows".into());
        let essentials = [
            format!(r"{sys_root}\System32"),
            sys_root.clone(),
            format!(r"{sys_root}\System32\Wbem"),
            format!(r"{}\AppData\Roaming\npm", ctx.home),
            format!(r"{}\.local\bin", ctx.home),
        ];
        let lower = current_path.to_lowercase();
        for d in essentials {
            if Path::new(&d).is_dir() && !lower.contains(&d.to_lowercase()) {
                current_path = format!("{d}{sep}{current_path}");
            }
        }
        if !env.keys().any(|k| k.eq_ignore_ascii_case("SystemRoot")) {
            env.insert("SystemRoot".into(), sys_root);
        }
    } else {
        let parts: Vec<&str> = current_path.split(sep).collect();
        let prepend: Vec<String> = [format!("{}/.local/bin", ctx.home), "/usr/local/bin".to_string()]
            .into_iter()
            .filter(|d| Path::new(d).is_dir() && !parts.contains(&d.as_str()))
            .collect();
        if !prepend.is_empty() {
            current_path = format!("{}{sep}{current_path}", prepend.join(sep));
        }
    }
    env.insert("PATH".into(), current_path);

    if harness == "plexar-harness" {
        for k in ["PLEXAR_HARNESS_KEY", "PLEXAR_RIG_URL", "PLEXAR_MODEL"] {
            env.retain(|ek, _| !key_eq(ek, k, w));
        }
        if let Some(k) = &ctx.plexar_harness_key {
            env.insert("PLEXAR_HARNESS_KEY".into(), k.clone());
        }
        if let Some(u) = &rig_url {
            env.insert("PLEXAR_RIG_URL".into(), u.clone());
        }
        if let Some(m) = &plexar_model {
            env.insert("PLEXAR_MODEL".into(), m.clone());
        }
    }
    if provider == "openrouter" {
        let key = openrouter_key.clone().unwrap_or_default();
        if harness == "codex" {
            set(&mut env, "OPENROUTER_API_KEY", key);
        } else {
            set(&mut env, "ANTHROPIC_BASE_URL", "https://openrouter.ai/api".into());
            set(&mut env, "ANTHROPIC_AUTH_TOKEN", key);
            set(&mut env, "ANTHROPIC_API_KEY", String::new());
            set(&mut env, "ANTHROPIC_MODEL", req.provider_model.clone());
            set(&mut env, "ANTHROPIC_SMALL_FAST_MODEL", "qwen/qwen3-coder-next".into());
        }
    }

    if let (Some(pid), Some(mid), Some(url)) = (&local_provider_id, &local_model_id, &local_base_url) {
        let token = ctx.local.as_ref().and_then(|l| l.auth_token(pid)).unwrap_or_else(|| "local".into());
        if harness == "codex" {
            set(&mut env, CODEX_LOCAL_KEY_ENV, token);
        } else {
            let window = ctx.local.as_ref().and_then(|l| l.context_window(mid));
            set(&mut env, "ANTHROPIC_BASE_URL", url.clone());
            set(&mut env, "ANTHROPIC_AUTH_TOKEN", token);
            set(&mut env, "ANTHROPIC_API_KEY", String::new());
            set(&mut env, "ANTHROPIC_MODEL", mid.clone());
            set(&mut env, "ANTHROPIC_SMALL_FAST_MODEL", mid.clone());
            set(&mut env, "CLAUDE_CODE_MAX_OUTPUT_TOKENS", local_output_reservation(window).unwrap_or(8000).to_string());
        }
    }

    // ---- argv ----
    let mut argv: Vec<String> = match harness {
        "shell" => ctx.shell_cmd.clone(),
        "plexar-harness" => vec!["plexar-harness".into()],
        "codex" => {
            let m = if provider == "openrouter" { req.provider_model.clone() } else { local_model_id.clone().unwrap_or_else(|| model.to_string()) };
            let mut a = vec!["codex".into(), "-m".into(), m, "--no-alt-screen".into()];
            if provider == "openrouter" {
                for c in [
                    "model_provider=openrouter",
                    "model_providers.openrouter.name=OpenRouter",
                    "model_providers.openrouter.base_url=https://openrouter.ai/api/v1",
                    "model_providers.openrouter.env_key=OPENROUTER_API_KEY",
                    "model_providers.openrouter.wire_api=responses",
                ] {
                    a.push("-c".into());
                    a.push(c.into());
                }
            } else if let (Some(pid), Some(url)) = (&local_provider_id, &local_base_url) {
                for c in [
                    format!("model_provider={pid}"),
                    format!("model_providers.{pid}.name={pid}"),
                    format!("model_providers.{pid}.base_url={url}"),
                    format!("model_providers.{pid}.env_key={CODEX_LOCAL_KEY_ENV}"),
                    format!("model_providers.{pid}.wire_api=responses"),
                ] {
                    a.push("-c".into());
                    a.push(c);
                }
                let window = local_model_id.as_deref().and_then(|m| ctx.local.as_ref().and_then(|l| l.context_window(m)));
                if let Some(w) = window.filter(|w| *w > 0) {
                    a.extend(["-c".into(), format!("model_context_window={w}")]);
                    if let Some(o) = local_output_reservation(Some(w)) {
                        a.extend(["-c".into(), format!("model_max_output_tokens={o}")]);
                    }
                }
            }
            a
        }
        "antigravity" if model.is_empty() || model == ANTIGRAVITY_DEFAULT_MODEL => vec!["agy".into(), "--no-server".into()],
        "antigravity" => vec!["agy".into(), "--no-server".into(), "--model".into(), model.to_string()],
        _ if provider == "openrouter" || provider == "local" => vec!["claude".into()],
        _ => vec!["claude".into(), "--model".into(), model.to_string()],
    };
    if harness == "claude-code" {
        let unsafe_name = name.starts_with('-')
            || name.chars().any(|c| (c as u32) < 32 || c as u32 == 127 || "\"\\%!$`&|<>^()".contains(c));
        if unsafe_name {
            tracing::info!(target: "studio.pty", "Terminal {}: CLI --name omitted because label needs unsafe command quoting", ctx.terminal_id);
        } else {
            argv.push("--name".into());
            argv.push(name.clone());
        }
    }
    let mut assigned: Option<String> = None;
    if harness == "codex" && (!req.resume_session_id.is_empty() || req.continue_last) {
        let target = if req.resume_session_id.is_empty() { "--last".to_string() } else { req.resume_session_id.clone() };
        argv.splice(1..1, ["resume".to_string(), target]);
    } else if !req.resume_session_id.is_empty() {
        argv.push("--resume".into());
        argv.push(req.resume_session_id.clone());
        if req.fork_session && harness == "claude-code" {
            argv.push("--fork-session".into());
        }
    } else if req.continue_last {
        argv.push("--continue".into());
    } else if harness == "claude-code" {
        assigned = Some(ctx.assigned_session_id.clone());
        argv.push("--session-id".into());
        argv.push(ctx.assigned_session_id.clone());
    }
    let effective_bypass = req.bypass_permissions || req.permission_mode == "bypassPermissions";
    let pm = req.permission_mode.as_str();
    match harness {
        "shell" => {}
        "plexar-harness" => {
            let mode = if effective_bypass {
                "full-access"
            } else {
                match pm {
                    "bypassPermissions" => "full-access",
                    "acceptEdits" => "auto-edit",
                    _ => "ask",
                }
            };
            argv.extend(["-m".into(), mode.into()]);
        }
        "codex" => {
            if effective_bypass {
                argv.push("--dangerously-bypass-approvals-and-sandbox".into());
            } else if pm == "acceptEdits" {
                argv.extend(["--sandbox", "workspace-write", "--ask-for-approval", "on-request"].map(String::from));
            } else if pm == "plan" {
                argv.extend(["--sandbox", "read-only", "--ask-for-approval", "untrusted"].map(String::from));
            }
        }
        "antigravity" => {
            if effective_bypass {
                argv.push("--dangerously-skip-permissions".into());
            } else if let Some(mode) = match pm {
                "acceptEdits" => Some("accept-edits"),
                "plan" => Some("plan"),
                "auto" => Some("auto"),
                _ => None,
            } {
                argv.extend(["--mode".into(), mode.into()]);
            }
        }
        _ => {
            if effective_bypass {
                argv.push("--dangerously-skip-permissions".into());
            } else if !pm.is_empty() && pm != "default" {
                argv.extend(["--permission-mode".into(), pm.to_string()]);
            }
        }
    }
    match harness {
        "shell" => {}
        "plexar-harness" => {
            if effort == "off" || effort == "high" {
                argv.extend(["-e".into(), effort.to_string()]);
            } else if !effort.is_empty() {
                tracing::info!(target: "studio.pty", "Effort level {effort:?} requested but skipped — not offered by the Plexar Harness");
            }
        }
        "antigravity" => {
            if antigravity_supports_effort(model, effort) {
                argv.extend(["--effort".into(), effort.to_string()]);
            } else if !effort.is_empty() {
                let handled_by_planner = match model {
                    "gemini-pro-orchestrator" => matches!(effort, "low" | "medium" | "high"),
                    "gemini-pro-orchestrator-neon" => matches!(effort, "low" | "medium" | "high" | "xhigh"),
                    _ => false,
                };
                if !handled_by_planner {
                    tracing::info!(target: "studio.pty", "Effort level {effort:?} requested but skipped — not supported for Antigravity model {model:?}");
                }
            }
        }
        "codex" if !effort.is_empty() => argv.extend(["-c".into(), format!("model_reasoning_effort={effort}")]),
        _ if !effort.is_empty() && provider == "openrouter" => {
            tracing::info!(target: "studio.pty", "Effort level {effort:?} requested but skipped — not supported for provider={provider}");
        }
        _ if !effort.is_empty() => argv.extend(["--effort".into(), effort.to_string()]),
        _ => {}
    }
    let mut fast_settings_path = None;
    if req.fast && harness == "claude-code" && provider == "anthropic" && model.to_lowercase().contains("opus") {
        let path = if ctx.write_fast_settings { write_fast_settings_file() } else { Some("<fast-settings>".to_string()) };
        if let Some(p) = path {
            argv.extend(["--settings".into(), p.clone()]);
            fast_settings_path = Some(p);
        }
    } else if req.fast {
        tracing::info!(target: "studio.pty", "Fast mode requested but skipped (harness={harness} provider={provider} model={model:?})");
    }
    if harness == "antigravity" {
        if let Some(planner) = antigravity_orchestrator_planner(model, effort) {
            let json = format!(r#"{{"orchestrator":{{"planner":"{planner}"}}}}"#);
            let path = if ctx.write_fast_settings {
                write_temp_settings_file("cockpit_agy_", json.as_bytes())
            } else {
                Some(format!("<agy-settings:{planner}>"))
            };
            if let Some(p) = path {
                argv.extend(["--settings".into(), p.clone()]);
                fast_settings_path = Some(p);
            }
        }
    }

    let display_model = if harness == "shell" {
        "shell".to_string()
    } else if harness == "antigravity" && model.is_empty() {
        ANTIGRAVITY_DEFAULT_MODEL.to_string()
    } else if provider == "openrouter" {
        req.provider_model.clone()
    } else if let Some(m) = &local_model_id {
        m.clone()
    } else {
        model.to_string()
    };
    // A fork gets a NEW conversation id; it is discovered from Claude's pid record.
    let rid = (!req.resume_session_id.is_empty() && !req.fork_session).then(|| req.resume_session_id.clone());
    Ok(LaunchPlan {
        name,
        workdir,
        argv,
        env,
        display_model,
        claude_session_id: if harness == "claude-code" { rid.clone().or(assigned.clone()) } else { None },
        codex_session_id: if harness == "codex" { rid } else { None },
        effective_bypass,
        session_id_assigned: assigned.is_some(),
        resumed_at_spawn: !req.resume_session_id.is_empty() || req.continue_last,
        fast_settings_path,
    })
}

/// A custom (data-driven) harness: the generic `shell` environment and checks,
/// then argv = command + args [+ model flag] [+ resume flag] [+ bypass flag].
/// Never run through a shell. Built-ins never come here (`build_plan` is theirs).
pub fn build_custom_plan(
    req: &LaunchRequest,
    desc: &crate::harness_registry::HarnessDescriptor,
    ctx: &LaunchCtx,
) -> Result<LaunchPlan, LaunchRefused> {
    if desc.builtin {
        return Err(LaunchRefused(format!("{} is a built-in harness", py_repr(&desc.id))));
    }
    crate::harness_registry::validate(desc).map_err(LaunchRefused)?;
    if req.provider != "anthropic" {
        return Err(LaunchRefused(format!("The {} harness has no model provider.", desc.label)));
    }
    let model = req.model.as_str();
    if desc.model_flag.is_some() && !model.is_empty() && !LOCAL_MODEL_ID_RE.is_match(model) {
        return Err(LaunchRefused(format!("Invalid model: {}", py_repr(model))));
    }
    let shell_req = LaunchRequest { harness: "shell".into(), continue_last: false, fast: false, fork_session: false, ..req.clone() };
    let mut plan = build_plan(&shell_req, ctx)?;
    // A bare name resolves on PATH only: Windows would otherwise search the session's cwd first.
    let command = if Path::new(&desc.command).is_absolute() {
        desc.command.clone()
    } else {
        which::which_in(&desc.command, std::env::var_os("PATH"), std::env::temp_dir())
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|_| LaunchRefused(format!("{} was not found on PATH.", desc.command)))?
    };
    let mut argv = vec![command];
    argv.extend(desc.args.iter().cloned());
    if let (Some(f), false) = (&desc.model_flag, model.is_empty()) {
        argv.extend([f.clone(), model.to_string()]);
    }
    if let (Some(f), false) = (&desc.resume_flag, req.resume_session_id.is_empty()) {
        argv.extend([f.clone(), req.resume_session_id.clone()]);
    }
    if let (Some(f), true) = (&desc.permission_bypass_flag, plan.effective_bypass) {
        argv.push(f.clone());
    }
    plan.argv = argv;
    plan.display_model = if desc.model_flag.is_some() && !model.is_empty() { model.to_string() } else { desc.id.clone() };
    plan.resumed_at_spawn = desc.resume_flag.is_some() && !req.resume_session_id.is_empty();
    Ok(plan)
}

fn write_temp_settings_file(prefix: &str, contents: &[u8]) -> Option<String> {
    let f = tempfile::Builder::new().prefix(prefix).suffix(".json").tempfile().ok()?;
    std::fs::write(f.path(), contents).ok()?;
    let (_, path) = f.keep().ok()?;
    Some(path.to_string_lossy().to_string())
}

fn write_fast_settings_file() -> Option<String> {
    write_temp_settings_file("cockpit_fast_", br#"{"fastMode": true}"#)
}

/// `pwsh -NoLogo` when installed, else Windows PowerShell; `$SHELL` on POSIX.
pub fn shell_command() -> Vec<String> {
    if cfg!(windows) {
        if which::which("pwsh").is_ok() {
            vec!["pwsh".into(), "-NoLogo".into()]
        } else {
            vec!["powershell.exe".into(), "-NoLogo".into()]
        }
    } else {
        vec![std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/bash".into())]
    }
}

// ---------------------------------------------------------------- CLI resolution

fn candidate_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        let up = std::env::var("USERPROFILE").map(PathBuf::from).unwrap_or_else(|_| home.to_path_buf());
        let appdata = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| up.join("AppData").join("Roaming"));
        let local = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| up.join("AppData").join("Local"));
        vec![up.join(".local").join("bin"), appdata.join("npm"), local.join("Programs").join("claude"), up.join("bin"), local.join("agy").join("bin")]
    } else {
        vec![
            home.join(".local/bin"),
            "/usr/local/bin".into(),
            "/opt/homebrew/bin".into(),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
        ]
    }
}

/// `(cli_path, effective_PATH)` or the actionable not-found message.
pub fn resolve_cli(harness: &str, search_path: &str, home: &Path) -> Result<(String, String), String> {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cwd = std::env::current_dir().unwrap_or_default();
    let (bin, override_env) = match harness {
        "codex" => ("codex", Some("COCKPIT_CODEX_CLI_PATH")),
        "plexar-harness" => ("plexar-harness", None),
        "antigravity" => ("agy", Some("ANTIGRAVITY_CLI_PATH")),
        _ => ("claude", Some("CLAUDE_CLI_PATH")),
    };
    if let Some(var) = override_env {
        let ov = std::env::var(var).unwrap_or_default().trim().trim_matches('"').to_string();
        if !ov.is_empty() {
            if Path::new(&ov).is_file() {
                let dir = Path::new(&ov).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                return Ok((ov, format!("{dir}{sep}{search_path}")));
            }
            return Err(format!(
                "{var} is set to {} but no file exists there. Point it at the full path of the `{bin}` executable, or unset it to fall back to PATH discovery.",
                py_repr(&ov)
            ));
        }
    }
    if let Ok(p) = which::which_in(bin, Some(search_path), &cwd) {
        return Ok((p.to_string_lossy().to_string(), search_path.to_string()));
    }
    if harness == "plexar-harness" {
        return Err("Plexar Harness launcher not found - run packages/bundle/plexar/profiles/install.ps1 in the plexar-harness checkout, then restart Plexar Studio so it picks up the new PATH.".into());
    }
    let searched = candidate_dirs(home);
    for d in &searched {
        if d.is_dir() {
            if let Ok(p) = which::which_in(bin, Some(d), &cwd) {
                tracing::warn!(target: "studio.pty", "`{bin}` was not on the inherited PATH; found it at {} via the fallback probe.", p.display());
                return Ok((p.to_string_lossy().to_string(), format!("{}{sep}{search_path}", d.display())));
            }
        }
    }
    let list = searched.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
    Err(if harness == "antigravity" {
        format!("Could not find the `agy` CLI. Install Antigravity from https://antigravity.google, then restart Plexar Studio so it picks up the new PATH. If `agy` is installed somewhere unusual, set the ANTIGRAVITY_CLI_PATH environment variable to its full path. Searched PATH plus: {list}")
    } else if harness == "codex" {
        format!("Could not find the `codex` CLI. Install it with `npm install -g @openai/codex`, then restart Plexar Studio so it picks up the new PATH. If `codex` is installed somewhere unusual, set the COCKPIT_CODEX_CLI_PATH environment variable to its full path. Searched PATH plus: {list}")
    } else {
        format!("Could not find the `claude` CLI. Install Claude Code (https://claude.com/download), then restart Plexar Studio so it picks up the new PATH. If `claude` is installed somewhere unusual, set the CLAUDE_CLI_PATH environment variable to its full path. Searched PATH plus: {list}")
    })
}

/// Resolved `orchestrator.planner` model ID passed via `agy --settings <file>`
/// for Antigravity Orchestrator presets. Local `agy 1.6.4` rejects `--effort` on
/// Orchestrator and ignores the preset's family name unless `orchestrator.planner`
/// is set explicitly, falling back to the account default (`Gemini Neon (High)`).
pub fn antigravity_orchestrator_planner(model: &str, effort: &str) -> Option<String> {
    match model {
        "gemini-pro-orchestrator" => {
            let tier = if matches!(effort, "low" | "medium" | "high") { effort } else { "high" };
            Some(format!("gemini-4-carbon-{tier}"))
        }
        "gemini-pro-orchestrator-neon" => {
            let tier = if matches!(effort, "low" | "medium" | "high" | "xhigh") { effort } else { "high" };
            Some(format!("gemini-4-neon-{tier}"))
        }
        _ => None,
    }
}

/// Whether `agy` accepts `--effort <effort>` for `model` without falling back to
/// its account default (`Gemini Neon (High)`). Verified against `agy models` 1.6.4:
/// Orchestrator presets take no `--effort` at all, Carbon/Claude stop at `high`,
/// and all other Gemini families stop at `xhigh` (none support `max`).
pub fn antigravity_supports_effort(model: &str, effort: &str) -> bool {
    if effort.is_empty() || model.starts_with("gemini-pro-orchestrator") {
        return false;
    }
    if ["-low", "-medium", "-high", "-xhigh"].iter().any(|s| model.ends_with(s)) {
        return false;
    }
    if model == "gemini-4-carbon" || model.starts_with("claude-") {
        return matches!(effort, "low" | "medium" | "high");
    }
    matches!(effort, "low" | "medium" | "high" | "xhigh")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LaunchCtx {
        LaunchCtx {
            local: None,
            terminal_id: "abcd1234".into(),
            spawn_token: "tok".into(),
            port: 8520,
            studio_cli: "cli".into(),
            base_env: vec![
                ("PATH".into(), "/bin".into()),
                ("CLAUDECODE".into(), "1".into()),
                ("CLAUDE_CODE_CHILD_NOTES_DIR".into(), "x".into()),
                ("NO_COLOR".into(), "1".into()),
                ("ANTHROPIC_BASE_URL".into(), "http://evil".into()),
                ("PLEXAR_ORCH_RUN".into(), "inherited".into()),
                ("PLEXAR_STUDIO_TOKEN".into(), "parent".into()),
                ("KEEP".into(), "me".into()),
            ],
            is_windows: false,
            home: "/nonexistent-home".into(),
            no_color: false,
            openrouter_key: Some("sk-or".into()),
            plexar_harness_key: Some("hk".into()),
            plexar_rig_url: Ok(Some("http://rig".into())),
            shell_cmd: vec!["pwsh".into(), "-NoLogo".into()],
            assigned_session_id: "11111111-2222-3333-4444-555555555555".into(),
            session_count: 2,
            max_sessions: 0,
            cwd: "/work".into(),
            orch: BTreeMap::new(),
            write_fast_settings: false,
        }
    }

    fn req(h: &str) -> LaunchRequest {
        LaunchRequest { harness: h.into(), workdir: "/w".into(), ..Default::default() }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn claude_default_argv_and_env() {
        let p = build_plan(&req("claude-code"), &ctx()).unwrap();
        assert_eq!(p.name, "Session 3");
        assert_eq!(
            p.argv,
            s(&["claude", "--model", "sonnet", "--name", "Session 3", "--session-id", "11111111-2222-3333-4444-555555555555"])
        );
        assert_eq!(p.claude_session_id.as_deref(), Some("11111111-2222-3333-4444-555555555555"));
        assert!(p.session_id_assigned && !p.resumed_at_spawn);
        let e = &p.env;
        for gone in ["CLAUDECODE", "CLAUDE_CODE_CHILD_NOTES_DIR", "NO_COLOR", "ANTHROPIC_BASE_URL", "PLEXAR_ORCH_RUN"] {
            assert!(!e.contains_key(gone), "{gone} leaked");
        }
        assert_eq!(e["KEEP"], "me");
        assert_eq!(e["PLEXAR_STUDIO_TOKEN"], "tok");
        assert_eq!(e["PLEXAR_STUDIO_URL"], "http://127.0.0.1:8520");
        assert_eq!(e["PLEXAR_SESSION_ID"], "abcd1234");
        assert_eq!(e["ORCH_SESSION_ID"], "abcd1234");
        assert_eq!(e["CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN"], "1");
        assert_eq!(e["DISABLE_AUTOUPDATER"], "1");
    }

    #[test]
    fn fork_resumes_with_fork_session_and_claims_no_id() {
        let mut r = req("claude-code");
        r.resume_session_id = "abcdef12-3456".into();
        r.fork_session = true;
        let p = build_plan(&r, &ctx()).unwrap();
        let i = p.argv.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(&p.argv[i..i + 3], s(&["--resume", "abcdef12-3456", "--fork-session"]).as_slice());
        assert_eq!(p.claude_session_id, None, "a fork's new id is discovered, never the source's");
    }

    #[test]
    fn claude_resume_bypass_effort() {
        let mut r = req("claude-code");
        r.resume_session_id = "abcdef12-3456".into();
        r.permission_mode = "plan".into();
        r.effort = "high".into();
        r.name = "My \"pane\"".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["claude", "--model", "sonnet", "--resume", "abcdef12-3456", "--permission-mode", "plan", "--effort", "high"]));
        assert!(p.resumed_at_spawn && !p.session_id_assigned);
        r.bypass_permissions = true;
        let p = build_plan(&r, &ctx()).unwrap();
        assert!(p.argv.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!p.argv.contains(&"--permission-mode".to_string()));
    }

    #[test]
    fn codex_mapping_and_resume() {
        let mut r = req("codex");
        r.model = "gpt-5.5".into();
        r.permission_mode = "acceptEdits".into();
        r.effort = "medium".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(
            p.argv,
            s(&["codex", "-m", "gpt-5.5", "--no-alt-screen", "--sandbox", "workspace-write", "--ask-for-approval", "on-request", "-c", "model_reasoning_effort=medium"])
        );
        assert!(p.claude_session_id.is_none());
        r.continue_last = true;
        r.permission_mode = "bypassPermissions".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(&p.argv[..5], &s(&["codex", "resume", "--last", "-m", "gpt-5.5"])[..]);
        assert!(p.argv.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!p.argv.iter().any(|a| a == "--dangerously-skip-permissions"));
        r.model = "claude-opus-5".into();
        assert!(build_plan(&r, &ctx()).unwrap_err().0.contains("is a Claude model and the Codex harness cannot run it"));
    }

    #[test]
    fn antigravity_argv_default_and_model_effort() {
        let mut r = req("antigravity");
        r.model = ANTIGRAVITY_DEFAULT_MODEL.into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["agy", "--no-server"]));
        assert_eq!(p.display_model, ANTIGRAVITY_DEFAULT_MODEL);
        r.model = String::new();
        assert_eq!(build_plan(&r, &ctx()).unwrap().display_model, ANTIGRAVITY_DEFAULT_MODEL);
        r.model = "gemini-4-neon".into();
        r.effort = "high".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-4-neon", "--effort", "high"]));
        assert_eq!(p.display_model, "gemini-4-neon");
        r.model = "claude-opus-5".into();
        assert!(build_plan(&r, &ctx()).is_ok(), "agy serves some Claude models");
    }

    #[test]
    fn antigravity_skips_unsupported_effort_pairs() {
        let argv = |model: &str, effort: &str| {
            let mut r = req("antigravity");
            r.model = model.into();
            r.effort = effort.into();
            build_plan(&r, &ctx()).unwrap().argv
        };
        // Carbon stops at high; Neon/Helium/Hydrogen/default stop at xhigh.
        assert_eq!(argv("gemini-4-carbon", "low"), s(&["agy", "--no-server", "--model", "gemini-4-carbon", "--effort", "low"]));
        assert_eq!(argv("gemini-4-carbon", "xhigh"), s(&["agy", "--no-server", "--model", "gemini-4-carbon"]));
        assert_eq!(argv("gemini-4-neon", "xhigh"), s(&["agy", "--no-server", "--model", "gemini-4-neon", "--effort", "xhigh"]));
        assert_eq!(argv("gemini-4-neon", "max"), s(&["agy", "--no-server", "--model", "gemini-4-neon"]));
        assert_eq!(argv(ANTIGRAVITY_DEFAULT_MODEL, "low"), s(&["agy", "--no-server", "--effort", "low"]));
        assert_eq!(argv(ANTIGRAVITY_DEFAULT_MODEL, "max"), s(&["agy", "--no-server"]));
        assert_eq!(argv("gemini-4-neon-low", "high"), s(&["agy", "--no-server", "--model", "gemini-4-neon-low"]));
    }

    #[test]
    fn antigravity_orchestrator_passes_planner_settings() {
        let plan = |model: &str, effort: &str| {
            let mut r = req("antigravity");
            r.model = model.into();
            r.effort = effort.into();
            build_plan(&r, &ctx()).unwrap()
        };
        let p = plan("gemini-pro-orchestrator", "");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator", "--settings", "<agy-settings:gemini-4-carbon-high>"]));
        assert_eq!(p.fast_settings_path.as_deref(), Some("<agy-settings:gemini-4-carbon-high>"));

        let p = plan("gemini-pro-orchestrator", "low");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator", "--settings", "<agy-settings:gemini-4-carbon-low>"]));
        assert!(!p.argv.iter().any(|a| a == "--effort"));

        let p = plan("gemini-pro-orchestrator", "xhigh");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator", "--settings", "<agy-settings:gemini-4-carbon-high>"]));

        let p = plan("gemini-pro-orchestrator-neon", "");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator-neon", "--settings", "<agy-settings:gemini-4-neon-high>"]));

        let p = plan("gemini-pro-orchestrator-neon", "xhigh");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator-neon", "--settings", "<agy-settings:gemini-4-neon-xhigh>"]));

        let p = plan("gemini-pro-orchestrator-neon", "max");
        assert_eq!(p.argv, s(&["agy", "--no-server", "--model", "gemini-pro-orchestrator-neon", "--settings", "<agy-settings:gemini-4-neon-high>"]));

        let mut c = ctx();
        c.write_fast_settings = true;
        let mut r = req("antigravity");
        r.model = "gemini-pro-orchestrator".into();
        r.effort = "low".into();
        let p = build_plan(&r, &c).unwrap();
        let path = p.fast_settings_path.expect("temp settings file should be created");
        assert_eq!(p.argv, vec!["agy", "--no-server", "--model", "gemini-pro-orchestrator", "--settings", path.as_str()]);
        let body = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(body, r#"{"orchestrator":{"planner":"gemini-4-carbon-low"}}"#);
    }

    #[test]
    fn antigravity_permission_modes_and_bypass() {
        let argv = |mode: &str, bypass: bool| {
            let mut r = req("antigravity");
            r.model = String::new();
            r.permission_mode = mode.into();
            r.bypass_permissions = bypass;
            build_plan(&r, &ctx()).unwrap().argv
        };
        assert_eq!(argv("default", false), s(&["agy", "--no-server"]));
        assert_eq!(argv("acceptEdits", false), s(&["agy", "--no-server", "--mode", "accept-edits"]));
        assert_eq!(argv("plan", false), s(&["agy", "--no-server", "--mode", "plan"]));
        assert_eq!(argv("auto", false), s(&["agy", "--no-server", "--mode", "auto"]));
        assert_eq!(argv("dontAsk", false), s(&["agy", "--no-server"]));
        assert_eq!(argv("bypassPermissions", false), s(&["agy", "--no-server", "--dangerously-skip-permissions"]));
        assert_eq!(argv("plan", true), s(&["agy", "--no-server", "--dangerously-skip-permissions"]));
    }

    #[test]
    fn antigravity_resume_and_continue_use_generic_flags() {
        let mut r = req("antigravity");
        r.model = String::new();
        r.resume_session_id = "abcdef12-3456".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["agy", "--no-server", "--resume", "abcdef12-3456"]));
        assert!(p.resumed_at_spawn && !p.session_id_assigned && p.claude_session_id.is_none());
        r.resume_session_id = String::new();
        r.continue_last = true;
        assert_eq!(build_plan(&r, &ctx()).unwrap().argv, s(&["agy", "--no-server", "--continue"]));
    }

    #[test]
    fn antigravity_refusals() {
        let mut r = req("antigravity");
        r.model = "sonnet".into();
        let e = build_plan(&r, &ctx()).unwrap_err().0;
        assert!(e.contains("is a Claude Code alias and Antigravity cannot run it"), "{e}");
        r.model = "bad model".into();
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "Invalid Antigravity model: 'bad model'");
        r.model = String::new();
        r.provider = "openrouter".into();
        assert_eq!(
            build_plan(&r, &ctx()).unwrap_err().0,
            "Antigravity uses its own Google sign-in and cannot use provider 'openrouter'."
        );
    }

    #[test]
    fn plexar_harness_argv_and_env() {
        let mut r = req("plexar-harness");
        r.model = r#"["plexar","qwen3.8-27b"]"#.into();
        r.permission_mode = "acceptEdits".into();
        r.effort = "off".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["plexar-harness", "-m", "auto-edit", "-e", "off"]));
        assert_eq!(p.env["PLEXAR_MODEL"], "qwen3.8-27b");
        assert_eq!(p.env["PLEXAR_RIG_URL"], "http://rig");
        assert_eq!(p.env["PLEXAR_HARNESS_KEY"], "hk");
        r.effort = "medium".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert!(!p.argv.contains(&"-e".to_string()), "a Claude effort is dropped, not passed");
        r.effort = "turbo".into();
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "Invalid effort: 'turbo'");
    }

    #[test]
    fn shell_has_no_model_flags() {
        let mut r = req("shell");
        r.effort = "high".into();
        r.permission_mode = "bypassPermissions".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(p.argv, s(&["pwsh", "-NoLogo"]));
        assert_eq!(p.display_model, "shell");
        r.provider = "openrouter".into();
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "A shell pane has no model provider.");
    }

    #[test]
    fn validation_messages() {
        let mut r = req("claude-code");
        r.model = "sonnet --dangerously-skip-permissions".into();
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "Invalid model: 'sonnet --dangerously-skip-permissions'");
        let mut r = req("nope");
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "Invalid harness: 'nope'");
        r = req("claude-code");
        r.resume_session_id = "x;rm".into();
        assert_eq!(build_plan(&r, &ctx()).unwrap_err().0, "Invalid session ID format: 'x;rm'");
        let mut c = ctx();
        c.max_sessions = 2;
        assert_eq!(build_plan(&req("shell"), &c).unwrap_err().0, "Maximum session limit (2) reached");
    }

    #[test]
    fn openrouter_claude_env() {
        let mut r = req("claude-code");
        r.provider = "openrouter".into();
        r.provider_model = "qwen/qwen3-coder-next".into();
        let p = build_plan(&r, &ctx()).unwrap();
        assert_eq!(&p.argv[..1], &s(&["claude"])[..]);
        assert_eq!(p.env["ANTHROPIC_BASE_URL"], "https://openrouter.ai/api");
        assert_eq!(p.env["ANTHROPIC_MODEL"], "qwen/qwen3-coder-next");
        assert_eq!(p.display_model, "qwen/qwen3-coder-next");
    }
}
