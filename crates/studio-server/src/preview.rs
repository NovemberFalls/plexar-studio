//! `jsonl_watcher.latest_preview`: the last user/assistant TEXT turn of a
//! Claude Code transcript, for the phone's sessions list (`preview`).
//!
//! Walks BACKWARD from EOF in `tail_bytes` windows (a busy session's tail can be
//! megabytes of tool records), dropping each window's first (partial) line,
//! and stops at the first window holding a qualifying record or after
//! `max_bytes` scanned. Cached per (path, mtime, size). BLOCKING.

use fancy_regex::Regex;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

pub const MAX_PREVIEW_TEXT_LEN: usize = 160;
pub const DEFAULT_TAIL_BYTES: u64 = 65536;
pub const DEFAULT_PREVIEW_MAX_BYTES: u64 = 2 * 1024 * 1024;
const CACHE_MAX: usize = 128;

const SYSTEM_INJECTED_TAGS: [&str; 8] = [
    "task-notification",
    "system-reminder",
    "local-command-stdout",
    "local-command-stderr",
    "command-name",
    "command-message",
    "command-args",
    "bash-input",
];

fn re(p: &str) -> Regex {
    Regex::new(p).expect("preview regex")
}

static LEADING_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?s)^\s*<({})(?:\s[^>]*)?>.*?</\1>", SYSTEM_INJECTED_TAGS.join("|"))));
static TRAILING_SYSTEM_REMINDER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<system-reminder(?:\s[^>]*)?>.*?</system-reminder>\s*$"));
static TAG_ONLY_RESIDUE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*<[^>]+>\s*(?:</[^>]+>)?\s*$"));
static MD_STAR_BOLD_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\*\*(?!\s)(.+?)(?<!\s)\*\*"));
static MD_STAR_ITALIC_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\*(?!\s)(.+?)(?<!\s)\*"));
static MD_UNDERSCORE_BOLD_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?<!\w)__(?!\s)(.+?)(?<!\s)__(?!\w)"));
static MD_UNDERSCORE_ITALIC_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?<!\w)_(?!\s)(.+?)(?<!\s)_(?!\w)"));
static MD_INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"`([^`\n]+)`"));
static MD_LEADING_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s*(?:#{1,6}|>|[-*])\s+"));

type CacheKey = (Option<SystemTime>, u64);
type Cache = indexmap::IndexMap<String, (CacheKey, Option<Value>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Default::default()));

/// Strip leading system-injected wrapper blocks and a trailing
/// `<system-reminder>`; None when nothing remains.
pub fn strip_system_injected(text: &str) -> Option<String> {
    let mut t = text.to_string();
    while let Ok(Some(m)) = LEADING_TAG_RE.find(&t) {
        t = t[m.end()..].to_string();
    }
    let t = TRAILING_SYSTEM_REMINDER_RE.replace(&t, "").to_string();
    let s = t.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Emphasis markers, inline-code backticks and leading heading/quote/list markers.
pub fn strip_markdown(text: &str) -> String {
    let mut t = MD_LEADING_MARKER_RE.replace_all(text, "").to_string();
    for r in [&*MD_INLINE_CODE_RE, &*MD_STAR_BOLD_RE, &*MD_STAR_ITALIC_RE, &*MD_UNDERSCORE_BOLD_RE, &*MD_UNDERSCORE_ITALIC_RE] {
        t = r.replace_all(&t, "$1").to_string();
    }
    t
}

fn extract_text(entry_type: &str, content: &Value) -> Option<String> {
    if entry_type == "user" {
        if let Value::String(s) = content {
            return Some(s.clone());
        }
    }
    content.as_array()?.iter().find_map(|b| {
        (b.get("type").and_then(Value::as_str) == Some("text")).then(|| b.get("text").and_then(Value::as_str).map(str::to_string)).flatten()
    })
}

/// The LAST qualifying record among `lines` (oldest first).
pub fn preview_from_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<Value> {
    let mut preview = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(line) else { continue };
        let entry_type = match obj.get("type").and_then(Value::as_str) {
            Some(t @ ("user" | "assistant")) => t.to_string(),
            _ => continue,
        };
        if crate::transcripts::truthy(obj.get("isMeta")) {
            continue;
        }
        let Some(msg) = obj.get("message").and_then(Value::as_object) else { continue };
        let content = msg.get("content").cloned().unwrap_or(Value::String(String::new()));
        let Some(mut text) = extract_text(&entry_type, &content).filter(|t| !t.is_empty()) else { continue };
        if entry_type == "user" {
            match strip_system_injected(&text) {
                Some(t) => text = t,
                None => continue,
            }
        }
        if TAG_ONLY_RESIDUE_RE.is_match(&text).unwrap_or(false) {
            continue;
        }
        let collapsed = strip_markdown(&text).split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        let out = if collapsed.chars().count() > MAX_PREVIEW_TEXT_LEN {
            let cut: String = collapsed.chars().take(MAX_PREVIEW_TEXT_LEN).collect();
            format!("{}…", cut.trim_end())
        } else {
            collapsed
        };
        preview = Some(json!({"role": entry_type, "text": out, "timestamp": obj.get("timestamp").cloned().unwrap_or(Value::Null)}));
    }
    preview
}

pub fn compute_latest_preview(path: &str, tail_bytes: u64, max_bytes: u64) -> Option<Value> {
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.seek(SeekFrom::End(0)).ok()?;
    let (mut end, mut scanned) = (size, 0u64);
    while end > 0 && scanned < max_bytes {
        let start = end.saturating_sub(tail_bytes.max(1));
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; (end - start) as usize];
        f.read_exact(&mut buf).ok()?;
        scanned += end - start;
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0);
        }
        if let Some(p) = preview_from_lines(lines) {
            return Some(p);
        }
        end = start;
    }
    None
}

/// Cached `latest_preview(path)`; None for an unreadable file or nothing to show.
pub fn latest_preview(path: &str) -> Option<Value> {
    let md = std::fs::metadata(path).ok()?;
    let key: CacheKey = (md.modified().ok(), md.len());
    if let Some((k, v)) = CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(path) {
        if *k == key {
            return v.clone();
        }
    }
    let result = compute_latest_preview(path, DEFAULT_TAIL_BYTES, DEFAULT_PREVIEW_MAX_BYTES);
    let mut c = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !c.contains_key(path) && c.len() >= CACHE_MAX {
        c.shift_remove_index(0);
    }
    c.insert(path.to_string(), (key, result.clone()));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write(lines: &[Value]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        f
    }

    fn user(text: &str) -> Value {
        json!({"type": "user", "message": {"role": "user", "content": text}, "timestamp": "2026-01-01T00:00:00Z"})
    }

    fn asst(text: &str) -> Value {
        json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}, "timestamp": "t2"})
    }

    // test_remote_preview.py: the last text record wins; tool-only turns skipped.
    #[test]
    fn last_text_turn_wins_and_tool_only_turns_are_skipped() {
        let tool = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash", "input": {}}]}});
        let f = write(&[user("hello"), asst("hi there"), tool]);
        let p = compute_latest_preview(f.path().to_str().unwrap(), DEFAULT_TAIL_BYTES, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        assert_eq!(p["role"], "assistant");
        assert_eq!(p["text"], "hi there");
        assert_eq!(p["timestamp"], "t2");
    }

    #[test]
    fn meta_and_system_injected_user_records_are_skipped() {
        let meta = json!({"type": "user", "isMeta": true, "message": {"content": "meta"}});
        let f = write(&[asst("real"), meta, user("<command-name>/clear</command-name>\n<command-args></command-args>"),
            user("<system-reminder>x</system-reminder>")]);
        let p = compute_latest_preview(f.path().to_str().unwrap(), DEFAULT_TAIL_BYTES, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        assert_eq!(p["text"], "real");
    }

    #[test]
    fn partially_injected_user_text_is_stripped() {
        assert_eq!(strip_system_injected("<task-notification>x</task-notification> do it <system-reminder>y</system-reminder>").as_deref(), Some("do it"));
    }

    #[test]
    fn markdown_is_stripped_but_identifiers_survive() {
        assert_eq!(strip_markdown("# Title"), "Title");
        assert_eq!(strip_markdown("**bold** and *it* and `code`"), "bold and it and code");
        assert_eq!(strip_markdown("my_file_name.py"), "my_file_name.py");
        assert_eq!(strip_markdown("__b__ _i_"), "b i");
    }

    #[test]
    fn long_text_is_collapsed_and_truncated_with_ellipsis() {
        let long = format!("a  b\n{}", "x".repeat(400));
        let f = write(&[asst(&long)]);
        let p = compute_latest_preview(f.path().to_str().unwrap(), DEFAULT_TAIL_BYTES, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        let t = p["text"].as_str().unwrap();
        assert!(t.starts_with("a b x"));
        assert!(t.ends_with('…'));
        assert_eq!(t.chars().count(), MAX_PREVIEW_TEXT_LEN + 1);
    }

    #[test]
    fn walks_backward_past_a_window_of_tool_records() {
        let tool = json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "z".repeat(200)}]}});
        let mut lines = vec![user("the question")];
        lines.extend(std::iter::repeat_n(tool, 50));
        let f = write(&lines);
        let path = f.path().to_str().unwrap();
        // One window holds every tool record; the user turn sits in the next one back.
        let size = std::fs::metadata(path).unwrap().len();
        let first = lines[0].to_string().len() as u64 + 1;
        let p = compute_latest_preview(path, size - first, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        assert_eq!(p["text"], "the question");
        assert!(compute_latest_preview(path, size - first, size - first).is_none(), "max_bytes caps the walk");
    }

    #[test]
    fn missing_or_empty_file_is_none() {
        assert!(latest_preview("Z:/definitely/not/here.jsonl").is_none());
        let f = write(&[]);
        assert!(latest_preview(f.path().to_str().unwrap()).is_none());
    }
}
