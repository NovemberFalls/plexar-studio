//! settings.json (non-secret preferences) and config.json (secrets).
//! A port of the settings half of `web/settings_store.py`:
//!
//! * `DEFAULT_SETTINGS` deep-merged with disk, disk winning per leaf.
//! * Unknown keys on disk are PRESERVED through a read and a save.
//! * A patch is validated all-or-nothing; nothing is written on failure.
//! * Free-form leaves (`token_overrides`, `user_palettes`, `keybindings`) are
//!   REPLACED wholesale, never merged, so deleting an entry is possible.
//! * config.json holds secrets and is never returned by any route.
//!
//! Every function here does blocking file IO; async callers use
//! `tokio::task::spawn_blocking`.

use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub fn default_settings() -> Value {
    json!({
        "general": {"autostart_broker": true, "minimize_to_tray": false, "check_updates": true},
        "providers": {
            "lmstudio": {"base_url": "http://127.0.0.1:1234", "cli_path": "", "models_dir": "", "default": true},
            "vllm": {"base_url": "http://127.0.0.1:8001", "managed": false, "launch_command": "", "gpu_util": 0.90},
            "ollama": {"base_url": "http://127.0.0.1:11434", "enabled": false},
            "openrouter": {"enabled": false},
            "plexar": {"base_url": ""}
        },
        "chat": {"url": "https://chat.plexar.tech"},
        "framework": {"url": "http://127.0.0.1:8430"},
        "harness": {"permission_mode": "workspace-write", "root": "", "rig_url": ""},
        "claude_cli": {"binary_path": "", "detected_version": null},
        "sessions": {"model": null, "permission_mode": null, "effort": null, "fast": false, "max_sessions": 0},
        "appearance": {
            "theme": null, "accent": null, "glow_enabled": true, "glow_size": 30,
            "token_overrides": {}, "user_palettes": {},
            "background": {"enabled": false, "dim": 0.55, "blur": 0, "pane_opacity": 0.85, "speed": 1.0}
        },
        "data": {"retention_days": 90},
        "spend": {
            "mode": "subscription",
            "period": "monthly",
            "monthly_reset_day": 1,
            "caps": {"real_usd": null, "equivalent_usd": null},
            "alert_at_percent": 80,
            "block": {"real": false, "equivalent": false},
            "enforce_on": {"bridges": true, "new_sessions": false}
        },
        "system": {"keybindings": {}},
        "remote": {
            "enabled": false,
            "hostname": "",
            "access_required": false,
            "tunnel": {"enabled": false, "autostart": true, "cloudflared_path": ""},
            "lan": {"enabled": false, "port": 8521},
            "account": {"enabled": false, "service_url": "https://studio-remote.plexar.tech"}
        },
        "terminal": {
            "no_color": false,
            "font_family": "",
            "font_size": 13,
            "scrollback": 10000,
            "cursor_style": "",
            "cursor_blink": true
        },
        "dictation": {
            "enabled": true,
            "model": "large-v3-turbo",
            "device": "auto",
            "language": "en",
            "vocabulary": ""
        }
    })
}

const FREEFORM_LEAVES: [&str; 3] = ["token_overrides", "user_palettes", "keybindings"];

const NUMERIC_BOUNDS: [(&str, f64, f64); 13] = [
    ("providers.vllm.gpu_util", 0.05, 1.0),
    ("appearance.glow_size", 0.0, 48.0),
    ("appearance.background.dim", 0.0, 0.95),
    ("appearance.background.blur", 0.0, 40.0),
    ("appearance.background.pane_opacity", 0.3, 1.0),
    ("appearance.background.speed", 0.0, 4.0),
    ("sessions.max_sessions", 0.0, 1024.0),
    ("data.retention_days", 1.0, 3650.0),
    ("remote.lan.port", 1024.0, 65535.0),
    ("spend.monthly_reset_day", 1.0, 28.0),
    ("spend.alert_at_percent", 1.0, 100.0),
    ("terminal.font_size", 8.0, 28.0),
    ("terminal.scrollback", 100.0, 100000.0),
];

const INT_LEAVES: [&str; 2] = ["appearance.background.blur", "remote.lan.port"];

const ENUM_VALUES: [(&str, &[&str]); 4] = [
    ("spend.mode", &["subscription", "api"]),
    ("spend.period", &["daily", "weekly", "monthly"]),
    ("dictation.model", &["large-v3-turbo", "large-v3", "small", "base", "cohere-transcribe-2", "cohere-transcribe-2-nano"]),
    ("dictation.device", &["auto", "gpu", "cpu"]),
];

const POSITIVE_OR_NULL_LEAVES: [&str; 2] = ["spend.caps.real_usd", "spend.caps.equivalent_usd"];

const DICTATION_VOCAB_MAX: usize = 500;

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Object(_) => "dict",
        Value::Array(_) => "list",
        Value::Null => "NoneType",
    }
}

/// `_same_json_type`: bool never satisfies a number and vice versa (serde_json
/// keeps them distinct, so the Python bool-before-int trap cannot occur);
/// int and float are interchangeable; a null default accepts anything.
fn same_json_type(default: &Value, value: &Value) -> bool {
    match default {
        Value::Bool(_) => value.is_boolean(),
        Value::Number(_) => value.is_number(),
        Value::String(_) => value.is_string(),
        Value::Object(_) => value.is_object(),
        Value::Array(_) => value.is_array(),
        Value::Null => true,
    }
}

fn fmt_bound(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

fn validate_patch(patch: &Map<String, Value>, defaults: Option<&Map<String, Value>>, prefix: &str) -> Result<(), String> {
    for (key, value) in patch {
        let dotted = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };

        if FREEFORM_LEAVES.contains(&key.as_str()) {
            if !value.is_object() {
                return Err(format!("'{dotted}' must be an object"));
            }
            continue;
        }

        match defaults.and_then(|d| d.get(key)) {
            Some(default) => {
                if !value.is_null() && !same_json_type(default, value) {
                    return Err(format!("'{dotted}' must be {} or null", type_name(default)));
                }
                if value.is_null() {
                    continue;
                }
                if let Some((_, allowed)) = ENUM_VALUES.iter().find(|(k, _)| *k == dotted) {
                    // dictation.device also takes "gpu:<n>", one named card on a machine
                    // with more than one. The index is checked when the model loads, not
                    // here: cards come and go, and a saved choice must survive a reboot.
                    let named_card = dotted == "dictation.device"
                        && value.as_str().and_then(|s| s.strip_prefix("gpu:")).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
                    if !named_card && !value.as_str().is_some_and(|s| allowed.contains(&s)) {
                        return Err(format!("'{dotted}' must be one of {}", allowed.join(", ")));
                    }
                }
                if dotted == "dictation.language" {
                    let s = value.as_str().unwrap_or("");
                    if s.len() > 3 || !s.chars().all(|c| c.is_ascii_lowercase()) {
                        return Err(format!("'{dotted}' must be a short language code or empty"));
                    }
                }
                if dotted == "dictation.vocabulary" && value.as_str().map(|s| s.chars().count()).unwrap_or(0) > DICTATION_VOCAB_MAX {
                    return Err(format!("'{dotted}' must be at most {DICTATION_VOCAB_MAX} characters"));
                }
                if POSITIVE_OR_NULL_LEAVES.contains(&dotted.as_str()) {
                    let Some(n) = value.as_f64().filter(|_| value.is_number()) else {
                        return Err(format!("'{dotted}' must be a number or null"));
                    };
                    if n <= 0.0 {
                        return Err(format!("'{dotted}' must be greater than 0, or null for no cap"));
                    }
                }
                if INT_LEAVES.contains(&dotted.as_str()) {
                    if let Some(n) = value.as_f64() {
                        if n.fract() != 0.0 {
                            return Err(format!("'{dotted}' must be a whole number"));
                        }
                    }
                }
                if let Some((_, low, high)) = NUMERIC_BOUNDS.iter().find(|(k, _, _)| *k == dotted) {
                    let n = value.as_f64().unwrap_or(f64::NAN);
                    if !(n >= *low && n <= *high) {
                        return Err(format!("'{dotted}' must be between {} and {}", fmt_bound(*low), fmt_bound(*high)));
                    }
                }
                if let (Value::Object(d), Value::Object(v)) = (default, value) {
                    validate_patch(v, Some(d), &dotted)?;
                }
            }
            None => {
                // A key this build does not know: preserved, but still recursed.
                if let Value::Object(v) = value {
                    validate_patch(v, None, &dotted)?;
                }
            }
        }
    }
    Ok(())
}

/// Validate a whole patch. `Err` names the offending dotted key.
pub fn validate(patch: &Value) -> Result<(), String> {
    let Value::Object(p) = patch else {
        return Err("settings patch must be an object".to_string());
    };
    let defaults = default_settings();
    let d = defaults.as_object().expect("defaults are an object");
    if let Some(unknown) = p.keys().find(|k| !d.contains_key(*k)) {
        return Err(format!("unknown settings section '{unknown}'"));
    }
    validate_patch(p, Some(d), "")
}

/// Overlay wins per leaf; only dict-vs-dict pairs recurse, and never into a
/// free-form leaf (which is replaced wholesale).
pub fn deep_merge(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(b), Value::Object(o)) => {
            let mut out = b.clone();
            for (k, v) in o {
                let merged = match out.get(k) {
                    Some(cur @ Value::Object(_)) if v.is_object() && !FREEFORM_LEAVES.contains(&k.as_str()) => deep_merge(cur, v),
                    _ => v.clone(),
                };
                out.insert(k.clone(), merged);
            }
            Value::Object(out)
        }
        _ => overlay.clone(),
    }
}

/// Read a JSON object; missing, empty, corrupt or non-object all mean `{}`.
pub fn read_json_object(path: &Path) -> Map<String, Value> {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Map::new(),
        Err(e) => {
            tracing::warn!(target: "studio.settings", "Failed to read {} -- treating as empty: {e}", path.display());
            return Map::new();
        }
    };
    if raw.trim().is_empty() {
        return Map::new();
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            tracing::warn!(target: "studio.settings", "{} did not contain a JSON object -- treating as empty", path.display());
            Map::new()
        }
        Err(e) => {
            tracing::warn!(target: "studio.settings", "{} contains invalid JSON -- treating as empty: {e}", path.display());
            Map::new()
        }
    }
}

/// Atomic write: temp file in the same directory, then rename over the target.
pub fn write_json_object(path: &Path, data: &Value) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::Builder::new().prefix("settings_").suffix(".json.tmp").tempfile_in(parent)?;
    let text = serde_json::to_string_pretty(data).map_err(std::io::Error::other)?;
    tmp.write_all(text.as_bytes())?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The settings + config files of one data directory.
pub struct SettingsStore {
    settings_file: PathBuf,
    config_file: PathBuf,
    lock: Mutex<()>,
}

impl SettingsStore {
    pub fn new(data_dir: &Path) -> Self {
        SettingsStore {
            settings_file: data_dir.join("settings.json"),
            config_file: data_dir.join("config.json"),
            lock: Mutex::new(()),
        }
    }

    pub fn settings_path(&self) -> String {
        let p = std::fs::canonicalize(&self.settings_file).unwrap_or_else(|_| self.settings_file.clone());
        // Strip the Windows verbatim prefix canonicalize adds; the UI shows this.
        let s = p.display().to_string();
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    }

    /// Effective settings: defaults deep-merged with disk. Never fails.
    pub fn read(&self) -> Value {
        deep_merge(&default_settings(), &Value::Object(read_json_object(&self.settings_file)))
    }

    /// Validate all-or-nothing, merge into the ON-DISK blob (so unknown keys
    /// survive), write atomically, and return the effective settings.
    pub fn update(&self, patch: &Value) -> Result<Value, UpdateError> {
        validate(patch).map_err(UpdateError::Invalid)?;
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let on_disk = Value::Object(read_json_object(&self.settings_file));
        let merged = deep_merge(&on_disk, patch);
        write_json_object(&self.settings_file, &merged).map_err(UpdateError::Io)?;
        Ok(deep_merge(&default_settings(), &merged))
    }

    /// Read-modify-write config.json (secrets) under the same process lock.
    /// Never exposed by a route.
    pub fn update_config<F: FnOnce(&mut Map<String, Value>)>(&self, mutate: F) -> std::io::Result<Map<String, Value>> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut data = read_json_object(&self.config_file);
        let before = data.clone();
        mutate(&mut data);
        if data != before {
            write_json_object(&self.config_file, &Value::Object(data.clone()))?;
        }
        Ok(data)
    }

    pub fn read_config(&self) -> Map<String, Value> {
        read_json_object(&self.config_file)
    }
}

#[derive(Debug)]
pub enum UpdateError {
    Invalid(String),
    Io(std::io::Error),
}

#[cfg(test)]
mod catalogue_tests {
    /// A model the picker offers but settings refuse cannot be selected at all.
    #[test]
    fn every_catalogue_model_can_be_saved() {
        let allowed = super::ENUM_VALUES.iter().find(|(k, _)| *k == "dictation.model").unwrap().1;
        for m in crate::dictation::download::default_models() {
            assert!(allowed.contains(&m.id.as_str()), "{} is offered but cannot be saved", m.id);
        }
    }
}
