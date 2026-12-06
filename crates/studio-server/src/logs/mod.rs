//! `/api/logs`, `/api/logs/level`, `/api/logs/reveal` (port of `web/server.py`
//! 3677-3875).
//!
//! WIRING (one line in `app()`'s `sub_routers`):
//!
//! ```ignore
//! crate::logs::router(Arc::new(crate::logs::BasicLogControl::new(app_paths::logs_dir().join("studio.log"))))
//! ```
//!
//! INTERFACE NOTE FOR `logging.rs` (which this module does NOT own): the routes
//! read everything about the logger through the [`LogControl`] trait, so
//! `logging.rs` can later hand in a real implementation. What it would need to
//! provide for the routes to be fully truthful:
//!
//! 1. A runtime level. Install the `EnvFilter` behind
//!    `tracing_subscriber::reload::Layer` and keep its `Handle`; pass
//!    `BasicLogControl::with_level_setter(|lvl| handle.reload(EnvFilter::new(..)))`
//!    where `lvl` is `DEBUG|INFO|WARNING|ERROR` (map WARNING -> `warn`). Without a
//!    setter, `PUT /api/logs/level` records and reports the requested level but
//!    cannot change what the subscriber emits.
//! 2. Rotation. `rolling::never` never rotates, so `studio.log.1..N` do not
//!    exist and "retained" reads the one file. If `logging.rs` adopts a size
//!    rotation (Python: 2 MB x 3 backups, named `<file>.1`, `<file>.2`...), set
//!    `with_rotation(max_bytes, backup_count)` so `rotation` in the body matches.
//! 3. `file_logging_active()`: false when `logging::init` could not create the
//!    log directory (it then logs to stderr only). `with_file_logging(false)`.
//!
//! Every read of the log file is blocking and runs under `spawn_blocking`. Every
//! line handed to the browser is secret-redacted.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use regex::Regex;
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

pub const LINES_DEFAULT: i64 = 500;
pub const LINES_MAX: i64 = 2000;
pub const LEVELS: [&str; 4] = ["DEBUG", "INFO", "WARNING", "ERROR"];
const BLOCK: u64 = 64 * 1024;

/// Everything the routes need to know about the process logger.
pub trait LogControl: Send + Sync {
    fn log_file_path(&self) -> PathBuf;
    fn file_logging_active(&self) -> bool;
    /// One of [`LEVELS`].
    fn current_level(&self) -> String;
    /// `level` is already validated and upper-cased.
    fn set_level(&self, level: &str) -> Result<(), String>;
    /// `(max_bytes per file, backup_count)`.
    fn rotation(&self) -> (u64, u32);
}

type LevelSetter = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// A [`LogControl`] over a fixed log path, with optional hooks into the real
/// subscriber (see the module note).
pub struct BasicLogControl {
    path: PathBuf,
    level: Mutex<String>,
    setter: Option<LevelSetter>,
    rotation: (u64, u32),
    file_logging: bool,
}

impl BasicLogControl {
    pub fn new(path: PathBuf) -> Self {
        BasicLogControl { path, level: Mutex::new("INFO".to_string()), setter: None, rotation: (2 * 1024 * 1024, 3), file_logging: true }
    }
    pub fn with_level_setter(mut self, f: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static) -> Self {
        self.setter = Some(Arc::new(f));
        self
    }
    pub fn with_rotation(mut self, max_bytes: u64, backup_count: u32) -> Self {
        self.rotation = (max_bytes, backup_count);
        self
    }
    pub fn with_file_logging(mut self, active: bool) -> Self {
        self.file_logging = active;
        self
    }
    pub fn with_initial_level(self, level: &str) -> Self {
        *self.level.lock().unwrap_or_else(|p| p.into_inner()) = level.to_ascii_uppercase();
        self
    }
}

impl LogControl for BasicLogControl {
    fn log_file_path(&self) -> PathBuf {
        self.path.clone()
    }
    fn file_logging_active(&self) -> bool {
        self.file_logging
    }
    fn current_level(&self) -> String {
        self.level.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    fn set_level(&self, level: &str) -> Result<(), String> {
        if let Some(s) = &self.setter {
            s(level)?;
        }
        *self.level.lock().unwrap_or_else(|p| p.into_inner()) = level.to_string();
        Ok(())
    }
    fn rotation(&self) -> (u64, u32) {
        self.rotation
    }
}

pub fn router(ctl: Arc<dyn LogControl>) -> Router {
    Router::new()
        .route("/api/logs", get(get_logs))
        .route("/api/logs/level", get(get_level).put(put_level))
        .route("/api/logs/reveal", post(reveal))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(ctl)
}

type Ctl = State<Arc<dyn LogControl>>;

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

// ---- redaction ------------------------------------------------------------

fn redactions() -> &'static [(Regex, &'static str); 3] {
    static R: OnceLock<[(Regex, &'static str); 3]> = OnceLock::new();
    R.get_or_init(|| {
        [
            (Regex::new(r"\b(sk-(?:ant|or|proj|live|test)-)[A-Za-z0-9_\-]{6,}").unwrap(), "${1}<redacted>"),
            (Regex::new(r"\b(sk-)[A-Za-z0-9_\-]{16,}").unwrap(), "${1}<redacted>"),
            (Regex::new(r"(?i)\b(bearer\s+)[A-Za-z0-9._\-]{12,}").unwrap(), "${1}<redacted>"),
        ]
    })
}

/// Replace secret-shaped substrings with a marker. The prefix is kept so the
/// line still says WHICH kind of key it was.
pub fn redact(line: &str) -> String {
    let mut out = line.to_string();
    for (re, rep) in redactions() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

/// Python `str.splitlines()` for the separators a log can contain.
fn splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push(std::mem::take(&mut cur)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Last `lines` lines of `path`, read BACKWARDS in 64 KiB blocks, plus
/// `(truncated, size_bytes)`. A missing or unreadable file is an empty result.
pub fn tail_file(path: &Path, lines: usize) -> (Vec<String>, bool, u64) {
    let Ok(meta) = std::fs::metadata(path) else { return (vec![], false, 0) };
    let size = meta.len();
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut newlines = 0usize;
    let read = (|| -> std::io::Result<bool> {
        let mut f = std::fs::File::open(path)?;
        let mut pos = size;
        while pos > 0 && newlines <= lines {
            let read_size = BLOCK.min(pos);
            pos -= read_size;
            f.seek(SeekFrom::Start(pos))?;
            let mut buf = vec![0u8; read_size as usize];
            f.read_exact(&mut buf)?;
            newlines += buf.iter().filter(|b| **b == b'\n').count();
            chunks.insert(0, buf);
        }
        Ok(pos == 0)
    })();
    let reached_start = match read {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "studio.server", "Failed to tail log file {}: {e}", path.display());
            return (vec![], false, size);
        }
    };
    let bytes: Vec<u8> = chunks.concat();
    let text = String::from_utf8_lossy(&bytes);
    let mut region = splitlines(&text);
    // The first line of a read region may be partial unless byte 0 was reached.
    if !reached_start && !region.is_empty() {
        region.remove(0);
    }
    let truncated = !reached_start || region.len() > lines;
    let start = region.len().saturating_sub(lines);
    (region[start..].iter().map(|l| redact(l)).collect(), truncated, size)
}

pub struct Retained {
    pub lines: Vec<String>,
    pub truncated: bool,
    pub size_bytes: u64,
    pub files_read: Vec<String>,
    pub read_errors: Vec<String>,
}

/// A bounded, best-effort snapshot of the rotation set, newest files taking
/// the byte budget first and the result ordered oldest to newest.
pub fn retained_logs(path: &Path, max_bytes: u64, backup_count: u32) -> Retained {
    let mut remaining = max_bytes.saturating_mul(backup_count as u64 + 1);
    let mut parts: Vec<(String, Vec<String>)> = Vec::new();
    let mut errors = Vec::new();
    let mut size_total = 0u64;
    let mut truncated = false;
    let base_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    for suffix in 0..=backup_count {
        let candidate = if suffix == 0 { path.to_path_buf() } else { path.with_file_name(format!("{base_name}.{suffix}")) };
        let name = candidate.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let size = match std::fs::metadata(&candidate) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                errors.push(name);
                truncated = true;
                continue;
            }
        };
        size_total += size;
        let take = size.min(remaining);
        if take < size {
            truncated = true;
        }
        if take == 0 && size > 0 {
            continue;
        }
        let read = (|| -> std::io::Result<Vec<u8>> {
            let mut f = std::fs::File::open(&candidate)?;
            f.seek(SeekFrom::Start(size - take))?;
            let mut buf = Vec::new();
            f.take(take).read_to_end(&mut buf)?;
            Ok(buf)
        })();
        match read {
            Ok(data) => {
                remaining -= take;
                if (data.len() as u64) < take {
                    truncated = true;
                }
                let mut region = splitlines(&String::from_utf8_lossy(&data));
                if take < size && !region.is_empty() {
                    region.remove(0);
                }
                parts.push((name, region.iter().map(|l| redact(l)).collect()));
            }
            Err(_) => {
                errors.push(name);
                truncated = true;
            }
        }
    }
    parts.reverse();
    Retained {
        files_read: parts.iter().map(|(n, _)| n.clone()).collect(),
        lines: parts.into_iter().flat_map(|(_, l)| l).collect(),
        truncated,
        size_bytes: size_total,
        read_errors: errors,
    }
}

// ---- routes ---------------------------------------------------------------

#[derive(serde::Deserialize)]
struct LinesQuery {
    lines: Option<String>,
}

/// Python `int(str)`: surrounding whitespace, an optional sign, digits and
/// underscores between digits.
fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, digits) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if !cleaned.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: i64 = cleaned.parse().ok()?;
    Some(if neg { -v } else { v })
}

async fn get_logs(State(ctl): Ctl, Query(q): Query<LinesQuery>) -> Response {
    // `lines` is a raw string so junk falls back to the default instead of a 422.
    let count = match q.lines.as_deref() {
        None => LINES_DEFAULT,
        Some(s) => py_int(s).unwrap_or(LINES_DEFAULT),
    }
    .clamp(1, LINES_MAX) as usize;
    let all = q.lines.as_deref() == Some("all");
    let path = ctl.log_file_path();
    let (max_bytes, backups) = ctl.rotation();
    let p2 = path.clone();
    let out = tokio::task::spawn_blocking(move || {
        if all {
            let r = retained_logs(&p2, max_bytes, backups);
            (r.lines, r.truncated, r.size_bytes, "retained", r.files_read, r.read_errors)
        } else {
            let (tail, truncated, size) = tail_file(&p2, count);
            let name = p2.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            (tail, truncated, size, "active", if size > 0 { vec![name] } else { vec![] }, vec![])
        }
    })
    .await;
    let Ok((lines, truncated, size, scope, files_read, read_errors)) = out else {
        return jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "internal error"}));
    };
    jr(
        StatusCode::OK,
        json!({
            "path": path.display().to_string(),
            "lines": lines,
            "truncated": truncated,
            "size_bytes": size,
            "scope": scope,
            "files_read": files_read,
            "read_errors": read_errors,
            "rotation": {
                "max_bytes": max_bytes,
                "backup_count": backups,
                "max_total_bytes": max_bytes * (backups as u64 + 1),
            },
            "file_logging": ctl.file_logging_active(),
        }),
    )
}

async fn get_level(State(ctl): Ctl) -> Response {
    jr(StatusCode::OK, json!({"level": ctl.current_level(), "levels": LEVELS}))
}

async fn put_level(State(ctl): Ctl, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return jr(StatusCode::BAD_REQUEST, json!({"error": "body must be valid JSON"})),
    };
    let Some(map) = v.as_object() else {
        return jr(StatusCode::BAD_REQUEST, json!({"error": "body must be a JSON object"}));
    };
    let level = map.get("level").and_then(|l| l.as_str()).map(str::to_ascii_uppercase).filter(|l| LEVELS.contains(&l.as_str()));
    let Some(level) = level else {
        return jr(StatusCode::BAD_REQUEST, json!({"error": format!("level must be one of {}", LEVELS.join(", "))}));
    };
    if let Err(e) = ctl.set_level(&level) {
        tracing::error!(target: "studio.server", "Setting the log level to {level} failed: {e}");
        return jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "could not set the log level"}));
    }
    tracing::info!(target: "studio.server", "Log level set to {level}");
    jr(StatusCode::OK, json!({"ok": true, "level": ctl.current_level()}))
}

async fn reveal(State(ctl): Ctl) -> Response {
    let path = ctl.log_file_path();
    let p2 = path.clone();
    let out = tokio::task::spawn_blocking(move || {
        let folder = p2.parent().map(Path::to_path_buf).unwrap_or_default();
        crate::settings_keys::reveal_folder(&folder).map_err(|e| (folder, e))
    })
    .await;
    match out {
        Ok(Ok(())) => jr(StatusCode::OK, json!({"ok": true, "path": path.display().to_string()})),
        Ok(Err((folder, e))) => {
            tracing::warn!(target: "studio.server", "Failed to reveal log folder {}: {e}", folder.display());
            jr(StatusCode::OK, json!({"ok": false, "path": path.display().to_string(), "error": e.to_string()}))
        }
        Err(_) => jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "internal error"})),
    }
}
