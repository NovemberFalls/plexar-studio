//! The chat view's message shaping, image-tag extraction, cursor paging and
//! path-containment helpers (ports of the helper half of `remote_gateway.py`).
//!
//! Pure functions: nothing here touches the network or the app state, so every
//! rule is testable on its own.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

pub const SERVABLE_IMAGE_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];
pub const FILES_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_UPLOAD_FILES: usize = 20;
pub const MESSAGE_LIMIT_DEFAULT: i64 = 50;
pub const MESSAGE_LIMIT_MAX: i64 = 200;
const TOOL_RESULT_MAX: usize = 2000;

pub fn image_media_type(ext: &str) -> &'static str {
    match ext {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

const IMAGE_EXT: &str = "png|jpe?g|gif|webp";

/// Absolute paths ending in an image extension as they appear in message text.
/// Quoted first (a quoted path may contain spaces); bare forms stop at whitespace.
static IMAGE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)"((?:[A-Za-z]:[\\/]|/)[^"\r\n]*?\.(?:{IMAGE_EXT}))"|((?:[A-Za-z]:[\\/]|/)[^\s"\r\n]*?\.(?:{IMAGE_EXT}))"#
    ))
    .unwrap()
});

/// `<image name=[Image #1] path="C:\...">  </image>`: the desktop's attachment
/// tag. THE CLOSING `</image>` IS OPTIONAL (R-187: the bare `>` form is what
/// real data uses).
static IMAGE_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<image\b[^>]*?\bpath="([^"]*)"[^>]*?>(?:\s*</image\s*>)?"#).unwrap());

static MD_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\(\s*<?([^)\s>]+)>?[^)]*\)").unwrap());

static PTY_ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-Z\\-_])").unwrap());

const PTY_ASSISTANT_MAX_CHARS: usize = 16_000;

/// Strip ANSI CSI/OSC/ESC sequences and collapse carriage-return overwrites into readable lines.
pub fn clean_pty_output(raw: &str) -> String {
    let no_ansi = PTY_ANSI_RE.replace_all(raw, "");
    let normalized = no_ansi.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized
        .split('\n')
        .map(|line| {
            let resolved = if line.contains('\r') {
                line.rsplit('\r').find(|seg| !seg.trim().is_empty()).unwrap_or("")
            } else {
                line
            };
            resolved.trim_end()
        })
        .collect();
    let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(lines.len());
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map(|i| i + 1).unwrap_or(start);
    lines[start..end].join("\n")
}

fn strip_echo_first_line(output: &str, user_text: &str) -> String {
    let first_user = user_text.lines().next().unwrap_or("").trim();
    if first_user.is_empty() {
        return output.to_string();
    }
    let mut lines = output.split('\n');
    let Some(first_out) = lines.next() else { return String::new() };
    if first_out.trim() == first_user {
        lines.collect::<Vec<_>>().join("\n").trim_start_matches('\n').to_string()
    } else {
        output.to_string()
    }
}

fn pty_user_message(id: String, text: &str, ts: String, roots: &[String]) -> Option<Value> {
    let (remaining, tag_paths) = extract_image_tags(text);
    let mut blocks: Vec<Value> = Vec::new();
    if !remaining.trim().is_empty() {
        blocks.push(json!({"type": "text", "text": remaining}));
    }
    let mut seen: Vec<String> = Vec::new();
    for p in tag_paths.into_iter().chain(image_paths_in(&remaining, roots)) {
        if !seen.iter().any(|s| s == &p) {
            seen.push(p.clone());
            blocks.push(json!({"type": "image", "path": p}));
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some(json!({
        "id": id,
        "role": "user",
        "timestamp": ts,
        "blocks": blocks,
    }))
}

fn pty_assistant_message(id: String, cleaned: &str, roots: &[String]) -> Option<Value> {
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut text = if trimmed.chars().count() > PTY_ASSISTANT_MAX_CHARS {
        let skip = trimmed.chars().count() - PTY_ASSISTANT_MAX_CHARS;
        format!("…\n{}", trimmed.chars().skip(skip).collect::<String>())
    } else {
        trimmed.to_string()
    };
    let mut blocks: Vec<Value> = Vec::new();
    let mut shown: Vec<String> = Vec::new();
    let refs = referenced_image_paths(&[text.clone()]);
    for p in refs {
        let resolved = real(&p);
        let ok = !resolved.is_empty() && (Path::new(&resolved).is_file() || roots.iter().any(|r| within(&resolved, r)));
        if ok && Path::new(&resolved).is_file() {
            shown.push(p);
        }
    }
    if !shown.is_empty() {
        let replaced = MD_IMAGE_RE.replace_all(&text, |c: &regex::Captures| {
            if shown.iter().any(|s| s == &c[1]) { String::new() } else { c[0].to_string() }
        });
        text = replaced.to_string();
    }
    if !text.trim().is_empty() {
        blocks.push(json!({"type": "text", "text": text.trim()}));
    }
    for p in shown {
        blocks.push(json!({"type": "image", "path": p}));
    }
    if blocks.is_empty() {
        return None;
    }
    Some(json!({
        "id": id,
        "role": "assistant",
        "timestamp": Value::Null,
        "blocks": blocks,
    }))
}

/// Synthesize unified chat messages from `session.history` and `submitted_turns`
/// for non-JSONL harnesses (`plexar-harness`, `shell`, and custom harnesses).
pub fn pty_messages(session: &crate::pty_manager::TerminalSession, roots: &[String]) -> Vec<Value> {
    // Lock order: snapshot history and drop before locking meta.
    let chunks = session.history.lock().unwrap_or_else(|p| p.into_inner()).snapshot(None).chunks;
    let turns: Vec<_> = session
        .meta
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .submitted_turns
        .iter()
        .cloned()
        .collect();
    let slice_chunks = |lo: u64, hi: Option<u64>| -> (String, u64) {
        let mut raw = String::new();
        let mut last = 0u64;
        for (seq, data) in &chunks {
            if *seq > lo && hi.is_none_or(|h| *seq <= h) {
                raw.push_str(data);
                last = *seq;
            }
        }
        (raw, last)
    };
    let mut out = Vec::new();
    if turns.is_empty() {
        let (raw, last) = slice_chunks(0, None);
        if last > 0 {
            let cleaned = clean_pty_output(&raw);
            if let Some(m) = pty_assistant_message(format!("pty-a-init-{last}"), &cleaned, roots) {
                out.push(m);
            }
        }
        return out;
    }
    let (pre_raw, pre_last) = slice_chunks(0, Some(turns[0].seq_before));
    if pre_last > 0 {
        let cleaned = clean_pty_output(&pre_raw);
        if let Some(m) = pty_assistant_message(format!("pty-a-init-{pre_last}"), &cleaned, roots) {
            out.push(m);
        }
    }
    for (i, turn) in turns.iter().enumerate() {
        if let Some(m) = pty_user_message(format!("pty-u-{i}"), &turn.text, turn.timestamp.clone(), roots) {
            out.push(m);
        }
        let hi = turns.get(i + 1).map(|t| t.seq_before);
        let (raw, last) = slice_chunks(turn.seq_before, hi);
        if last > 0 {
            let cleaned = strip_echo_first_line(&clean_pty_output(&raw), &turn.text);
            if let Some(m) = pty_assistant_message(format!("pty-a-{i}-{last}"), &cleaned, roots) {
                out.push(m);
            }
        }
    }
    out
}

// ---------------------------------------------------------------- paths

fn strip_verbatim(s: String) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => s,
    }
}

/// Lexical normalisation (`.` and `..` collapsed) without touching the disk.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `os.path.realpath` that never raises and tolerates a missing leaf: the
/// longest existing ancestor is resolved, the rest appended. "" when unresolvable.
pub fn real(path: &str) -> String {
    let t = path.trim();
    if t.is_empty() {
        return String::new();
    }
    let p = PathBuf::from(t);
    let abs = if p.is_absolute() { p } else { std::env::current_dir().map(|c| c.join(&p)).unwrap_or(p) };
    let abs = lexical_normalize(&abs);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.clone();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(&cur) {
            let mut out = resolved;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return strip_verbatim(out.to_string_lossy().to_string());
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent().map(Path::to_path_buf)) {
            (Some(name), Some(parent)) if parent != cur => {
                tail.push(name);
                cur = parent;
            }
            _ => return abs.to_string_lossy().to_string(),
        }
    }
}

/// True when `candidate` is `root` itself or lies beneath it: a
/// separator-terminated prefix, case-folded on Windows only.
pub fn within(candidate: &str, root: &str) -> bool {
    if candidate.is_empty() || root.is_empty() {
        return false;
    }
    let (left, right) = if cfg!(windows) { (candidate.to_lowercase(), root.to_lowercase()) } else { (candidate.to_string(), root.to_string()) };
    if left == right {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = format!("{}{sep}", right.trim_end_matches(['\\', '/']));
    left.starts_with(&prefix)
}

/// A Windows absolute path, checked textually (the phone's paths come from the
/// desktop, not from this process's filesystem): POSIX root, `X:\`/`X:/`, UNC.
pub fn is_absolute_path(value: &str) -> bool {
    let t = value.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('/') {
        return true;
    }
    let b = t.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        return true;
    }
    if let Some(rest) = t.strip_prefix(r"\\") {
        // UNC needs at least one non-separator host character.
        return rest.chars().next().is_some_and(|c| c != '\\' && c != '/');
    }
    Path::new(t).is_absolute()
}

/// `is_absolute_path` plus a refusal of any `..` segment.
pub fn is_browsable_path(value: &str) -> bool {
    if value.trim().split(['\\', '/']).any(|p| p == "..") {
        return false;
    }
    is_absolute_path(value)
}

/// The key two spellings of one folder must share: trailing separators
/// stripped everywhere, case folded on Windows only.
pub fn dedupe_key(path: &str) -> String {
    let t = path.trim().trim_end_matches(['\\', '/']);
    if cfg!(windows) { t.to_lowercase() } else { t.to_string() }
}

// ---------------------------------------------------------------- tags

/// Strip every `<image ... path="...">` tag: the text with whitespace collapsed
/// at the join, plus the ordered paths the tags carried.
pub fn extract_image_tags(text: &str) -> (String, Vec<String>) {
    if text.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut paths = Vec::new();
    let remaining = IMAGE_TAG_RE.replace_all(text, |c: &regex::Captures| {
        paths.push(c[1].to_string());
        " ".to_string()
    });
    if paths.is_empty() {
        return (text.to_string(), paths);
    }
    (remaining.split_whitespace().collect::<Vec<_>>().join(" "), paths)
}

/// Absolute image paths in `text` that resolve inside one of `roots`.
pub fn image_paths_in(text: &str, roots: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for m in IMAGE_PATH_RE.captures_iter(text) {
        let raw = m.get(1).or_else(|| m.get(2)).map(|x| x.as_str()).unwrap_or("");
        if raw.is_empty() {
            continue;
        }
        let resolved = real(raw);
        if resolved.is_empty() || !roots.iter().any(|r| within(&resolved, r)) {
            continue;
        }
        if !found.iter().any(|f| f == raw) {
            found.push(raw.to_string());
        }
    }
    found
}

/// Every string in a transcript entry a path could be written in.
pub fn entry_strings(entry: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(content) = entry.get("content").and_then(Value::as_array) else { return out };
    for block in content {
        let Some(b) = block.as_object() else { continue };
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    out.push(t.to_string());
                }
            }
            Some("tool_use") => {
                if let Some(input) = b.get("input").and_then(Value::as_object) {
                    out.extend(input.values().filter_map(Value::as_str).map(str::to_string));
                }
            }
            Some("tool_result") => {
                if let Some(t) = b.get("content").and_then(Value::as_str) {
                    out.push(t.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// Absolute image paths written verbatim in `strings`, in order, unique.
pub fn referenced_image_paths(strings: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for text in strings {
        for m in IMAGE_PATH_RE.captures_iter(text) {
            let raw = m.get(1).or_else(|| m.get(2)).map(|x| x.as_str()).unwrap_or("");
            if !raw.is_empty() && !found.iter().any(|f| f == raw) {
                found.push(raw.to_string());
            }
        }
    }
    found
}

fn truthy_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

// ---------------------------------------------------------------- messages

/// One transcript entry (`jsonl_watcher` shape) -> the unified message, or None.
pub fn claude_message(entry: &Value, roots: &[String]) -> Option<Value> {
    let e = entry.as_object()?;
    let mut role = e.get("role").and_then(Value::as_str).map(str::to_string);
    // A tool_result entry is written with role "user"; on the phone it is "tool".
    if e.get("type").and_then(Value::as_str) == Some("tool_result") {
        role = Some("tool".into());
    }
    let role = role.filter(|r| matches!(r.as_str(), "user" | "assistant" | "system" | "tool"))?;
    let mut blocks: Vec<Map<String, Value>> = Vec::new();
    let mk = |pairs: &[(&str, Value)]| -> Map<String, Value> {
        let mut m = Map::new();
        for (k, v) in pairs {
            m.insert((*k).to_string(), v.clone());
        }
        m
    };
    if let Some(raw) = e.get("content").and_then(Value::as_array) {
        for block in raw {
            let Some(b) = block.as_object() else { continue };
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = truthy_str(b.get("text")) {
                        blocks.push(mk(&[("type", json!("text")), ("text", json!(t))]));
                    }
                }
                Some("thinking") => {
                    if let Some(t) = truthy_str(b.get("text")) {
                        blocks.push(mk(&[("type", json!("thinking")), ("text", json!(t))]));
                    }
                }
                Some("tool_use") => {
                    let name = truthy_str(b.get("tool_name")).unwrap_or_else(|| "unknown".into());
                    blocks.push(mk(&[("type", json!("tool_use")), ("name", json!(name))]));
                }
                Some("tool_result") => {
                    let text: String = py_str(b.get("content")).chars().take(TOOL_RESULT_MAX).collect();
                    blocks.push(mk(&[("type", json!("tool_result")), ("text", json!(text))]));
                }
                _ => {}
            }
        }
    }
    if role == "user" {
        let mut extra: Vec<Map<String, Value>> = Vec::new();
        for b in blocks.iter_mut() {
            if b.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let text = b.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let (remaining, tag_paths) = extract_image_tags(&text);
            if !tag_paths.is_empty() {
                b.insert("text".into(), json!(remaining));
                for p in tag_paths {
                    extra.push(mk(&[("type", json!("image")), ("path", json!(p))]));
                }
            }
        }
        blocks.extend(extra);
        // A text block that was ONLY image tags is now empty: drop it.
        blocks.retain(|b| b.get("type").and_then(Value::as_str) != Some("text") || !b.get("text").and_then(Value::as_str).unwrap_or("").is_empty());
        let mut extra: Vec<Map<String, Value>> = Vec::new();
        for b in blocks.iter() {
            if b.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            for p in image_paths_in(b.get("text").and_then(Value::as_str).unwrap_or(""), roots) {
                extra.push(mk(&[("type", json!("image")), ("path", json!(p))]));
            }
        }
        blocks.extend(extra);
    }
    if role == "assistant" {
        // The CLI naming an image is shown inline, but only files that exist.
        let mut shown: Vec<String> = Vec::new();
        for p in referenced_image_paths(&entry_strings(entry)) {
            let resolved = real(&p);
            if !resolved.is_empty() && Path::new(&resolved).is_file() {
                shown.push(p.clone());
                blocks.push(mk(&[("type", json!("image")), ("path", json!(p))]));
            }
        }
        if !shown.is_empty() {
            for b in blocks.iter_mut() {
                if b.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let text = b.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                let replaced = MD_IMAGE_RE.replace_all(&text, |c: &regex::Captures| {
                    if shown.iter().any(|s| s == &c[1]) { String::new() } else { c[0].to_string() }
                });
                b.insert("text".into(), json!(replaced.to_string()));
            }
            blocks.retain(|b| b.get("type").and_then(Value::as_str) != Some("text") || !b.get("text").and_then(Value::as_str).unwrap_or("").trim().is_empty());
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some(json!({
        "id": py_str(e.get("id")),
        "role": role,
        "timestamp": truthy_str(e.get("timestamp")),
        "blocks": blocks.into_iter().map(Value::Object).collect::<Vec<_>>(),
    }))
}

/// One Codex `transcript_page` row -> the unified shape.
pub fn codex_message(row: &Value) -> Option<Value> {
    let r = row.as_object()?;
    let role = r.get("role").and_then(Value::as_str).filter(|x| matches!(*x, "user" | "assistant"))?;
    let text = truthy_str(r.get("text"))?;
    let mut blocks: Vec<Value> = vec![json!({"type": "text", "text": text})];
    if role == "user" {
        let (remaining, tag_paths) = extract_image_tags(&text);
        if !tag_paths.is_empty() {
            blocks = if remaining.is_empty() { Vec::new() } else { vec![json!({"type": "text", "text": remaining})] };
            blocks.extend(tag_paths.into_iter().map(|p| json!({"type": "image", "path": p})));
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some(json!({
        "id": py_str(r.get("index")),
        "role": role,
        "timestamp": truthy_str(r.get("timestamp")),
        "blocks": blocks,
    }))
}

/// Slice `items` around an opaque cursor: `(page, complete, cursor_reset)`.
/// An UNKNOWN cursor is treated as absent (the tail, plus `cursor_reset`).
pub fn page_by_id(items: &[Value], after: Option<&str>, before: Option<&str>, limit: usize) -> (Vec<Value>, bool, bool) {
    let ids: Vec<&str> = items.iter().map(|m| m.get("id").and_then(Value::as_str).unwrap_or("")).collect();
    let tail = |reset: bool| {
        let start = items.len().saturating_sub(limit);
        (items[start..].to_vec(), items.len() <= limit, reset)
    };
    if let Some(a) = after {
        return match ids.iter().position(|i| *i == a) {
            Some(pos) => {
                let start = pos + 1;
                let end = (start + limit).min(items.len());
                (items[start..end].to_vec(), true, false)
            }
            None => tail(true),
        };
    }
    if let Some(b) = before {
        return match ids.iter().position(|i| *i == b) {
            Some(end) => {
                let start = end.saturating_sub(limit);
                (items[start..end].to_vec(), start == 0, false)
            }
            None => tail(true),
        };
    }
    let (page, complete, _) = tail(false);
    (page, complete, false)
}

pub fn clamp_limit(limit: i64) -> usize {
    limit.clamp(1, MESSAGE_LIMIT_MAX) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_image_tag_is_extracted_and_whitespace_collapsed() {
        let (t, p) = extract_image_tags(r#"look <image name=[Image #1] path="C:\x\a.png"> here"#);
        assert_eq!(t, "look here");
        assert_eq!(p, vec![r"C:\x\a.png"]);
    }

    #[test]
    fn open_close_and_self_closing_tags() {
        let (t, p) = extract_image_tags(r#"<image path="/a.png">  </image> <image path="/b.jpg"/>"#);
        assert_eq!(t, "");
        assert_eq!(p, vec!["/a.png", "/b.jpg"]);
    }

    #[test]
    fn all_tag_text_block_is_dropped_and_images_follow() {
        let entry = json!({"id":"u1","role":"user","type":"user","timestamp":"t","content":[{"type":"text","text":"<image path=\"/a.png\">"}]});
        let m = claude_message(&entry, &[]).unwrap();
        assert_eq!(m["blocks"], json!([{"type":"image","path":"/a.png"}]));
    }

    #[test]
    fn tool_result_entry_is_role_tool_and_clipped() {
        let big = "x".repeat(5000);
        let entry = json!({"id":"t1","role":"user","type":"tool_result","content":[{"type":"tool_result","content":big}]});
        let m = claude_message(&entry, &[]).unwrap();
        assert_eq!(m["role"], "tool");
        assert_eq!(m["blocks"][0]["text"].as_str().unwrap().len(), 2000);
    }

    #[test]
    fn entries_with_no_blocks_are_dropped_and_unknown_roles_too() {
        assert!(claude_message(&json!({"id":"a","role":"assistant","content":[]}), &[]).is_none());
        assert!(claude_message(&json!({"id":"a","role":"robot","content":[{"type":"text","text":"x"}]}), &[]).is_none());
    }

    fn items(n: usize) -> Vec<Value> {
        (0..n).map(|i| json!({"id": i.to_string()})).collect()
    }

    #[test]
    fn paging_tail_after_before_and_unknown_cursor() {
        let it = items(10);
        let (p, complete, reset) = page_by_id(&it, None, None, 4);
        assert_eq!(p.len(), 4);
        assert!(!complete && !reset);
        assert_eq!(p[0]["id"], "6");
        let (p, complete, reset) = page_by_id(&it, Some("7"), None, 50);
        assert_eq!(p.iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["8", "9"]);
        assert!(complete && !reset);
        let (p, complete, _) = page_by_id(&it, None, Some("3"), 50);
        assert_eq!(p.len(), 3);
        assert!(complete);
        let (p, complete, reset) = page_by_id(&it, Some("nope"), None, 3);
        assert_eq!(p.len(), 3);
        assert!(!complete && reset);
    }

    #[test]
    fn within_is_separator_terminated() {
        let sep = std::path::MAIN_SEPARATOR;
        let root = format!("{sep}srv{sep}uploads");
        assert!(within(&root, &root));
        assert!(within(&format!("{root}{sep}a.png"), &root));
        assert!(!within(&format!("{root}2{sep}a.png"), &root));
    }

    #[test]
    fn absolute_path_is_checked_textually() {
        assert!(is_absolute_path("/srv/x"));
        assert!(is_absolute_path(r"C:\Code"));
        assert!(is_absolute_path("D:/Code"));
        assert!(is_absolute_path(r"\\host\share\x"));
        assert!(!is_absolute_path("relative/x"));
        assert!(!is_absolute_path(r"\\"));
        assert!(!is_absolute_path("   "));
        assert!(!is_browsable_path("/a/../b"));
        assert!(is_browsable_path("/a/b"));
    }

    #[test]
    fn image_paths_in_prose_need_a_root() {
        let d = tempfile::tempdir().unwrap();
        let root = real(d.path().to_str().unwrap());
        let inside = d.path().join("shot.png");
        let text = format!("see {} and /etc/logo.png", inside.display());
        let found = image_paths_in(&text, std::slice::from_ref(&root));
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("shot.png"));
        assert!(image_paths_in("/etc/logo.png", &[root]).is_empty());
    }

    #[test]
    fn assistant_markdown_image_is_stripped_when_file_exists() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("out.png");
        std::fs::write(&p, b"x").unwrap();
        let ps = p.to_string_lossy().to_string();
        let entry = json!({"id":"a","role":"assistant","content":[{"type":"text","text": format!("hi ![x]({ps})")}]});
        let m = claude_message(&entry, &[]).unwrap();
        let blocks = m["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["text"], "hi ");
        assert_eq!(blocks[1], json!({"type":"image","path": ps}));
    }

    #[test]
    fn codex_rows_extract_tags_and_use_index_as_id() {
        let m = codex_message(&json!({"role":"user","text":"<image path=\"/a.png\">","index":42,"timestamp":"t"})).unwrap();
        assert_eq!(m["id"], "42");
        assert_eq!(m["blocks"], json!([{"type":"image","path":"/a.png"}]));
        assert!(codex_message(&json!({"role":"system","text":"x"})).is_none());
    }
}
