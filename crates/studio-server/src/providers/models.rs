//! Model catalog normalisation, the vLLM on-disk models directory and the
//! "how many are serving" count (port of `web/server.py` 4455-4640, 5708-5830,
//! 6493-6530).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

pub const MODEL_FIELDS: [&str; 9] = [
    "id",
    "type",
    "arch",
    "quantization",
    "state",
    "max_context_length",
    "loaded_context_length",
    "container_path",
    // Plexar addresses load/unload by INSTANCE: its catalog can list the same
    // served name twice. Null for every other backend.
    "instance_id",
];

const QUANT_HINTS: [&str; 7] = ["awq", "gptq", "int4", "int8", "fp8", "q4", "q8"];
pub const MODELS_DIR_MAX_LEN: usize = 4096;

/// Best-effort quantization guess from a model directory name.
pub fn sniff_quantization(name: &str) -> Option<String> {
    let lowered = name.to_lowercase();
    QUANT_HINTS.iter().find(|h| lowered.contains(**h)).map(|h| h.to_string())
}

fn is_null_or_missing(m: &Map<String, Value>, k: &str) -> bool {
    m.get(k).is_none_or(Value::is_null)
}

/// vLLM's native `/v1/models` entry onto the common model-fields shape. A model
/// vLLM lists IS being served, by definition.
pub fn normalize_vllm_model(m: &Map<String, Value>) -> Map<String, Value> {
    let mut out = m.clone();
    if is_null_or_missing(&out, "state") {
        out.insert("state".into(), "loaded".into());
    }
    if let Some(len) = m.get("max_model_len").filter(|v| !v.is_null()) {
        if is_null_or_missing(&out, "max_context_length") {
            out.insert("max_context_length".into(), len.clone());
        }
        if is_null_or_missing(&out, "loaded_context_length") {
            out.insert("loaded_context_length".into(), len.clone());
        }
    }
    let root = m.get("root").cloned().unwrap_or(Value::Null);
    out.insert("container_path".into(), root.clone());
    if is_null_or_missing(&out, "quantization") {
        let source = root.as_str().filter(|s| !s.is_empty()).or_else(|| m.get("id").and_then(|v| v.as_str())).unwrap_or("");
        out.insert("quantization".into(), if source.is_empty() { Value::Null } else { sniff_quantization(source).into() });
    }
    out
}

/// A catalog entry the rig marks as something other than an LLM. An ABSENT
/// `plexar.kind` is an LLM (only the classifier carries the field), so only an
/// explicit non-`llm` kind is dropped.
pub fn is_plexar_non_llm(m: &Value) -> bool {
    let kind = m.get("plexar").and_then(|e| e.as_object()).and_then(|e| e.get("kind"));
    match kind {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => s != "llm",
        Some(_) => true,
    }
}

/// Plexar's `/v1/models` entry onto the common shape. `serving` and `degraded`
/// both map to "loaded" (both can take a request); anything else is NOT loaded
/// and carries its own `reason` and `eta_seconds`.
pub fn normalize_plexar_model(m: &Map<String, Value>) -> Map<String, Value> {
    let mut out = m.clone();
    if let Some(env) = m.get("plexar").and_then(|e| e.as_object()) {
        let state = env.get("state").cloned().unwrap_or(Value::Null);
        let mapped = if matches!(state.as_str(), Some("serving") | Some("degraded")) { Value::String("loaded".into()) } else { state };
        out.insert("state".into(), mapped);
        out.insert("reason".into(), env.get("reason").cloned().unwrap_or(Value::Null));
        out.insert("eta_seconds".into(), env.get("eta_seconds").cloned().unwrap_or(Value::Null));
        out.insert("instance_id".into(), env.get("instance_id").cloned().unwrap_or(Value::Null));
    }
    // THE PUBLISHED WINDOW (this mapping used to be missing: every Plexar model
    // arrived with a null window, so Codex fell back to metadata twice the real
    // size). Same both-fields rule as the vLLM sibling.
    if let Some(len) = m.get("max_model_len").filter(|v| !v.is_null()) {
        if is_null_or_missing(&out, "max_context_length") {
            out.insert("max_context_length".into(), len.clone());
        }
        if is_null_or_missing(&out, "loaded_context_length") {
            out.insert("loaded_context_length".into(), len.clone());
        }
    }
    if is_null_or_missing(&out, "quantization") {
        let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
        out.insert("quantization".into(), if id.is_empty() { Value::Null } else { sniff_quantization(id).into() });
    }
    out
}

/// One listed row: the nine common fields plus `name` and `host_path`.
pub fn shape_row(m: &Value) -> Value {
    let obj = m.as_object();
    let mut row = Map::new();
    for f in MODEL_FIELDS {
        row.insert(f.to_string(), obj.and_then(|o| o.get(f)).cloned().unwrap_or(Value::Null));
    }
    row.insert("name".into(), obj.and_then(|o| o.get("name")).cloned().unwrap_or(Value::Null));
    row.insert("host_path".into(), obj.and_then(|o| o.get("host_path")).cloned().unwrap_or(Value::Null));
    Value::Object(row)
}

/// How many listed models are actually serving. Three catalog dialects:
/// LM Studio tags `state: loaded|not-loaded`; Plexar nests the envelope under
/// `plexar` (only `serving`/`degraded` can take a request); a plain OpenAI list
/// has no state at all, so anything listed IS loaded.
pub fn loaded_count(data: &Value) -> usize {
    let Some(list) = data.get("data").and_then(|d| d.as_array()) else { return 0 };
    let mut count = 0;
    for m in list {
        let Some(m) = m.as_object() else { continue };
        if let Some(plexar) = m.get("plexar").and_then(|p| p.as_object()) {
            if matches!(plexar.get("state").and_then(|s| s.as_str()), Some("serving") | Some("degraded")) {
                count += 1;
            }
            continue;
        }
        if m.contains_key("state") {
            if m.get("state").and_then(|s| s.as_str()) == Some("loaded") {
                count += 1;
            }
            continue;
        }
        count += 1;
    }
    count
}

// ---- models directory ---------------------------------------------------------

/// `(mount_path, scan_path)`. docker runs INSIDE WSL on Windows, so the mount
/// must be WSL-style while the scan path must be Windows-visible. On POSIX both
/// are the raw path. `wsl_distro` is the default distro (None when undetectable).
pub fn derive_models_dir_paths(raw: &str, windows: bool, wsl_distro: Option<&str>) -> (String, String) {
    if !windows {
        return (raw.to_string(), raw.to_string());
    }
    if raw.starts_with('/') {
        let scan = match wsl_distro {
            None => String::new(),
            Some(d) => format!("\\\\wsl$\\{d}{}", raw.replace('/', "\\")),
        };
        return (raw.to_string(), scan);
    }
    // "C:\models\sub" -> "/mnt/c/models/sub"
    let (drive, rest) = raw.split_once(':').unwrap_or((raw, ""));
    (format!("/mnt/{}{}", drive.to_lowercase(), rest.replace('\\', "/")), raw.to_string())
}

#[derive(Debug, PartialEq)]
pub struct ValidDir {
    pub mount_path: String,
    pub scan_path: String,
}

fn windows_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || p.starts_with("\\\\")
}

/// Validate a browser-supplied filesystem path. `Err` is the 400 reason.
/// `windows` and `wsl_distro` are injected so the logic is testable anywhere.
pub fn validate_models_dir(raw: &Value, windows: bool, wsl_distro: Option<&str>) -> Result<ValidDir, String> {
    let Some(raw) = raw.as_str().filter(|s| !s.is_empty()) else {
        return Err("path must be a non-empty string".into());
    };
    if raw.chars().count() > MODELS_DIR_MAX_LEN {
        return Err(format!("path must be at most {MODELS_DIR_MAX_LEN} characters"));
    }
    if raw.contains('\0') {
        return Err("path must not contain a NUL byte".into());
    }
    if windows {
        let wsl_style = raw.starts_with('/');
        if !(wsl_style || windows_absolute(raw)) {
            return Err("path must be absolute".into());
        }
        let (mount, scan) = derive_models_dir_paths(raw, true, wsl_distro);
        if wsl_style && scan.is_empty() {
            // The mount may still be valid even though we cannot verify it.
            return Ok(ValidDir { mount_path: mount, scan_path: String::new() });
        }
        let resolved = resolve(&scan);
        if !resolved.is_dir() {
            return Err("path does not exist or is not a directory".into());
        }
        return Ok(ValidDir { mount_path: mount, scan_path: resolved.display().to_string() });
    }
    let p = Path::new(raw);
    if !p.is_absolute() {
        return Err("path must be absolute".into());
    }
    let resolved = resolve(raw);
    if !resolved.is_dir() {
        return Err("path does not exist or is not a directory".into());
    }
    let s = resolved.display().to_string();
    Ok(ValidDir { mount_path: s.clone(), scan_path: s })
}

/// `Path.resolve(strict=False)`: canonical when it exists, else as given.
fn resolve(p: &str) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let s = c.display().to_string();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

/// Disk-only catalog entries for each immediate subdirectory of `scan_dir`. The
/// `id` is the CONTAINER path (`/models/<name>`), which is what a vLLM `--model`
/// restart needs. Never fails: an unset or unreadable dir yields `[]`.
pub fn scan_models_dir(scan_dir: &str) -> Vec<Value> {
    if scan_dir.is_empty() {
        return vec![];
    }
    let base = Path::new(scan_dir);
    let Ok(read) = std::fs::read_dir(base) else { return vec![] };
    let mut names: Vec<(String, PathBuf)> = read
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|(name, path)| {
            json!({
                "id": format!("/models/{name}"),
                "name": name,
                "host_path": path.display().to_string(),
                "state": "available",
                "quantization": sniff_quantization(&name),
                "arch": null,
                "max_context_length": null,
                "container_path": format!("/models/{name}"),
            })
        })
        .collect()
}
