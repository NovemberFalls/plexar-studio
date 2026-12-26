//! Data-driven harness registry: every CLI harness is a `HarnessDescriptor`.
//! The five built-ins describe how `launch.rs` launches them today (their launch
//! code path is unchanged); extra harnesses are `<data_dir>/harnesses/<id>.json`
//! and launch through `launch::build_custom_plan` (argv only, never a shell).
//!
//! Routes: GET /api/harnesses, PUT|DELETE /api/harnesses/{id} (custom only).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Path as UrlPath, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessDescriptor {
    pub id: String,
    pub label: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub model_flag: Option<String>,
    #[serde(default)]
    pub resume_flag: Option<String>,
    #[serde(default)]
    pub permission_bypass_flag: Option<String>,
    /// "esc" | "ctrl_c"
    pub interrupt: String,
    #[serde(default)]
    pub transcript_glob: Option<String>,
    #[serde(default)]
    pub idle_regex: Option<String>,
    #[serde(default)]
    pub builtin: bool,
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

/// The harnesses `launch::build_plan` knows, as it launches them.
pub fn builtins() -> Vec<HarnessDescriptor> {
    let d = |id: &str, label: &str, command: &str, model: Option<String>, resume: Option<String>, bypass: Option<String>, interrupt: &str, glob: Option<String>| HarnessDescriptor {
        id: id.into(), label: label.into(), command: command.into(), args: vec![], model_flag: model, resume_flag: resume,
        permission_bypass_flag: bypass, interrupt: interrupt.into(), transcript_glob: glob, idle_regex: None, builtin: true,
    };
    vec![
        d("claude-code", "Claude Code", "claude", s("--model"), s("--resume"), s("--dangerously-skip-permissions"), "esc", s("~/.claude/projects/*/*.jsonl")),
        d("codex", "Codex", "codex", s("-m"), s("resume"), s("--dangerously-bypass-approvals-and-sandbox"), "esc", s("~/.codex/sessions/**/*.jsonl")),
        d("antigravity", "Antigravity", "agy", s("--model"), s("--resume"), s("--dangerously-skip-permissions"), "esc", None),
        d("plexar-harness", "Plexar Harness", "plexar-harness", None, s("--resume"), None, "esc", None),
        // The shell's program is `launch::shell_command()` (pwsh / $SHELL), resolved at launch.
        d("shell", "Shell", "shell", None, None, None, "ctrl_c", None),
    ]
}

fn flag_ok(f: &Option<String>) -> bool {
    f.as_ref().is_none_or(|f| arg_ok(f) && !f.is_empty())
}

/// A plain argv element: no control chars, nothing a shell would interpret.
fn arg_ok(a: &str) -> bool {
    !a.chars().any(|c| c.is_control() || "\"'`$&|;<>^%!(){}*?\\\n".contains(c))
}

pub fn validate(d: &HarnessDescriptor) -> Result<(), String> {
    let id_ok = !d.id.is_empty() && d.id.len() <= 64 && d.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !id_ok {
        return Err(format!("Invalid harness id: {:?} (use a-z, 0-9 and -)", d.id));
    }
    if builtins().iter().any(|b| b.id == d.id) {
        return Err(format!("{} is a built-in harness", d.id));
    }
    if d.label.trim().is_empty() || d.label.chars().any(char::is_control) {
        return Err("label is required".into());
    }
    let bare = !d.command.is_empty() && d.command.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) && !d.command.starts_with('-');
    let abs = Path::new(&d.command).is_absolute() && !d.command.starts_with("\\\\") && !d.command.starts_with("//") && !d.command.chars().any(|c| c.is_control() || "\"'`$&|;<>^%!*?\n".contains(c));
    if !(bare || abs) {
        return Err(format!("command must be a bare program name or an absolute path: {:?}", d.command));
    }
    if !d.args.iter().all(|a| arg_ok(a)) {
        return Err("args must be plain strings (no shell characters)".into());
    }
    if !(flag_ok(&d.model_flag) && flag_ok(&d.resume_flag) && flag_ok(&d.permission_bypass_flag)) {
        return Err("flags must be plain strings (no shell characters)".into());
    }
    if d.interrupt != "esc" && d.interrupt != "ctrl_c" {
        return Err("interrupt must be \"esc\" or \"ctrl_c\"".into());
    }
    if let Some(re) = &d.idle_regex {
        regex::Regex::new(re).map_err(|e| format!("idle_regex: {e}"))?;
    }
    Ok(())
}

pub struct HarnessRegistry {
    dir: PathBuf,
}

impl HarnessRegistry {
    pub fn new(data_dir: &Path) -> Self {
        HarnessRegistry { dir: data_dir.join("harnesses") }
    }

    /// Valid custom descriptors on disk; a bad file is skipped (and logged by name).
    pub fn custom(&self) -> Vec<HarnessDescriptor> {
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return out };
        let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        paths.sort();
        for p in paths {
            let parsed = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<HarnessDescriptor>(&b).ok());
            match parsed {
                Some(mut d) if validate(&d).is_ok() && p.file_stem().is_some_and(|s| s == d.id.as_str()) => {
                    d.builtin = false;
                    out.push(d);
                }
                _ => tracing::warn!("ignoring invalid harness descriptor {}", p.display()),
            }
        }
        out
    }

    pub fn list(&self) -> Vec<HarnessDescriptor> {
        let mut v = builtins();
        v.extend(self.custom());
        v
    }

    pub fn get(&self, id: &str) -> Option<HarnessDescriptor> {
        self.list().into_iter().find(|d| d.id == id)
    }

    pub fn put(&self, mut d: HarnessDescriptor) -> Result<(), String> {
        d.builtin = false;
        validate(&d)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let body = serde_json::to_vec_pretty(&d).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut tmp, &body).map_err(|e| e.to_string())?;
        tmp.persist(self.dir.join(format!("{}.json", d.id))).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Ok(false) = no such custom harness.
    pub fn delete(&self, id: &str) -> Result<bool, String> {
        if builtins().iter().any(|b| b.id == id) {
            return Err(format!("{id} is a built-in harness"));
        }
        if !self.custom().iter().any(|d| d.id == id) {
            return Ok(false);
        }
        std::fs::remove_file(self.dir.join(format!("{id}.json"))).map_err(|e| e.to_string())?;
        Ok(true)
    }
}

pub struct HarnessRegistryApi {
    pub registry: HarnessRegistry,
}

pub fn router(api: Arc<HarnessRegistryApi>) -> Router {
    Router::new()
        .route("/api/harnesses", get(list))
        .route("/api/harnesses/{id}", put(put_one).delete(delete_one))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

async fn list(State(api): State<Arc<HarnessRegistryApi>>) -> Response {
    jr(StatusCode::OK, json!({"harnesses": api.registry.list()}))
}

async fn put_one(State(api): State<Arc<HarnessRegistryApi>>, UrlPath(id): UrlPath<String>, Json(mut body): Json<Value>) -> Response {
    if let Some(o) = body.as_object_mut() {
        o.insert("id".into(), json!(id));
        o.remove("builtin");
    }
    let d: HarnessDescriptor = match serde_json::from_value(body) {
        Ok(d) => d,
        Err(e) => return jr(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    match api.registry.put(d.clone()) {
        Ok(()) => jr(StatusCode::OK, json!({"harness": HarnessDescriptor { builtin: false, ..d }})),
        Err(e) => jr(StatusCode::BAD_REQUEST, json!({"error": e})),
    }
}

async fn delete_one(State(api): State<Arc<HarnessRegistryApi>>, UrlPath(id): UrlPath<String>) -> Response {
    match api.registry.delete(&id) {
        Ok(true) => jr(StatusCode::OK, json!({"ok": true})),
        Ok(false) => jr(StatusCode::NOT_FOUND, json!({"error": "no such harness"})),
        Err(e) => jr(StatusCode::BAD_REQUEST, json!({"error": e})),
    }
}
