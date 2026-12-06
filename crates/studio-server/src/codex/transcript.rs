//! Port of `web/codex_transcript.py`: read-only, bounded-memory pages of native
//! Codex conversation messages.
//!
//! A per-file index stores byte OFFSETS of message rows, never conversation
//! text. Warm pages therefore parse only the rows they return; a cold file is
//! indexed once and appended to incrementally. Deep pages outside the bounded
//! index fall back to the original bounded-memory reader rather than losing old
//! history. All of this is BLOCKING file IO: call from `spawn_blocking`.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

const TEXT_PARTS: [&str; 3] = ["input_text", "output_text", "text"];
/// A tool body can be megabytes. The reader shows what Codex did, not a second
/// copy of the file; the cap is stated in the entry, never silent.
pub const TOOL_TEXT_MAX: usize = 12000;
const LINE_CAP: u64 = 16 * 1024 * 1024;

static EXEC_CMD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bcmd\s*:\s*("(?:[^"\\]|\\.)*")"#).unwrap());

fn clip(text: &str) -> (String, bool) {
    if text.chars().count() <= TOOL_TEXT_MAX {
        return (text.to_string(), false);
    }
    (text.chars().take(TOOL_TEXT_MAX).collect(), true)
}

fn message_text(payload: &Value) -> String {
    let Some(content) = payload.get("content").and_then(Value::as_array) else { return String::new() };
    content
        .iter()
        .filter(|p| p.is_object() && TEXT_PARTS.contains(&p.get("type").and_then(Value::as_str).unwrap_or("")))
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The shell commands inside a Codex `exec` script, else the script itself.
fn exec_commands(source: &str) -> String {
    let commands: Vec<String> = EXEC_CMD
        .captures_iter(source)
        .filter_map(|c| serde_json::from_str::<Value>(&c[1]).ok())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if commands.is_empty() {
        source.trim().to_string()
    } else {
        commands.join("\n")
    }
}

fn output_text(output: Option<&Value>) -> String {
    match output {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut pieces = String::new();
            for part in parts {
                let Some(text) = part.get("text").and_then(Value::as_str) else { continue };
                let chunk = serde_json::from_str::<Value>(text).ok();
                match chunk.as_ref().and_then(|c| c.get("output").and_then(Value::as_str).map(|o| (c, o))) {
                    Some((c, o)) => {
                        pieces.push_str(o);
                        match c.get("exit_code") {
                            None | Some(Value::Null) => {}
                            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => {}
                            Some(Value::String(s)) => pieces.push_str(&format!("\n[exit code {s}]")),
                            Some(other) => pieces.push_str(&format!("\n[exit code {other}]")),
                        }
                    }
                    None => pieces.push_str(text),
                }
            }
            pieces
        }
        _ => String::new(),
    }
}

fn is_native(row: &Value) -> bool {
    let Some(payload) = row.get("payload") else { return false };
    row.get("type").and_then(Value::as_str) == Some("response_item")
        && payload.get("type").and_then(Value::as_str) == Some("message")
        && matches!(payload.get("role").and_then(Value::as_str), Some("user") | Some("assistant"))
}

/// One page entry for a rollout row, or None. `native` selects between the
/// `response_item` message format and the legacy `event_msg` format.
fn entry_for(row: &Value, offset: u64, native: bool, full: bool) -> Option<Value> {
    row.as_object()?;
    let payload = match row.get("payload") {
        None => return None, // python: {} has no type -> every branch falls through to None
        Some(p) if p.is_object() => p,
        Some(_) => return None,
    };
    let kind = payload.get("type").and_then(Value::as_str);
    let ts = row.get("timestamp").cloned().unwrap_or(Value::Null);
    let mut base = Map::new();
    base.insert("index".into(), json!(offset));
    base.insert("timestamp".into(), ts);
    if is_native(row) {
        let text = message_text(payload);
        if text.is_empty() {
            return None;
        }
        let mut e = base;
        e.insert("role".into(), payload["role"].clone());
        e.insert("text".into(), json!(text));
        if full {
            if let Some(phase) = payload.get("phase").filter(|p| p.is_string()) {
                e.insert("phase".into(), phase.clone());
            }
        }
        return Some(Value::Object(e));
    }
    let row_type = row.get("type").and_then(Value::as_str);
    if !native && row_type == Some("event_msg") && matches!(kind, Some("user_message") | Some("agent_message")) {
        if let Some(m) = payload.get("message").and_then(Value::as_str) {
            let mut e = base;
            e.insert("role".into(), json!(if kind == Some("user_message") { "user" } else { "assistant" }));
            e.insert("text".into(), json!(m));
            return Some(Value::Object(e));
        }
    }
    if !full || row_type != Some("response_item") {
        return None;
    }
    let mut name: Option<String> = Some(payload.get("name").and_then(Value::as_str).unwrap_or("tool").to_string());
    let (text, tool_kind): (String, &str);
    match kind {
        Some("custom_tool_call") if payload.get("input").map(Value::is_string).unwrap_or(false) => {
            let input = payload["input"].as_str().unwrap();
            text = if name.as_deref() == Some("exec") { exec_commands(input) } else { input.to_string() };
            tool_kind = "call";
        }
        Some("function_call") if payload.get("arguments").map(Value::is_string).unwrap_or(false) => {
            let args = payload["arguments"].as_str().unwrap();
            if payload.get("namespace").and_then(Value::as_str) == Some("collaboration") {
                // Sub-agent messages are encrypted; only the routing is readable.
                let parsed = serde_json::from_str::<Value>(args).unwrap_or(Value::Null);
                text = match parsed.get("target").and_then(Value::as_str) {
                    Some(t) => format!("-> {t}"),
                    None => String::new(),
                };
            } else {
                text = args.to_string();
            }
            tool_kind = "call";
        }
        Some("custom_tool_call_output") | Some("function_call_output") => {
            let t = output_text(payload.get("output"));
            if t.trim().is_empty() {
                return None;
            }
            text = t;
            name = None;
            tool_kind = "output";
        }
        _ => return None,
    }
    let (text, truncated) = clip(&text);
    let mut e = base;
    e.insert("role".into(), json!("tool"));
    e.insert("kind".into(), json!(tool_kind));
    e.insert("text".into(), json!(text));
    e.insert("call_id".into(), payload.get("call_id").filter(|c| c.is_string()).cloned().unwrap_or(Value::Null));
    if let Some(n) = name {
        if !n.is_empty() {
            e.insert("name".into(), json!(n));
        }
    }
    if truncated {
        e.insert("truncated".into(), json!(true));
    }
    Some(Value::Object(e))
}

/// Read one line of at most `cap` bytes. `Complete` ends in `\n`; anything else
/// (an unfinished append, or an oversized record) is consumed up to the next
/// newline in capped slices and reported `Skipped`, so it is never parsed.
enum Line {
    Eof,
    Complete(Vec<u8>),
    /// Consumed but not parseable. `true` when the drain found its newline
    /// (an oversized record); `false` when it hit EOF first (unfinished append).
    Skipped(bool),
}

fn read_capped_line<R: BufRead>(r: &mut R, cap: u64, consumed: &mut u64) -> std::io::Result<Line> {
    let mut buf = Vec::new();
    let n = r.by_ref().take(cap).read_until(b'\n', &mut buf)?;
    *consumed += n as u64;
    if n == 0 {
        return Ok(Line::Eof);
    }
    if buf.ends_with(b"\n") {
        return Ok(Line::Complete(buf));
    }
    // Not newline-terminated: oversized or incomplete. Drain to the newline.
    loop {
        let mut more = Vec::new();
        let m = r.by_ref().take(cap).read_until(b'\n', &mut more)?;
        *consumed += m as u64;
        if m == 0 {
            return Ok(Line::Skipped(false));
        }
        if more.ends_with(b"\n") {
            return Ok(Line::Skipped(true));
        }
    }
}

fn unavailable() -> Value {
    json!({"messages": [], "before": null, "has_more": false, "available": false})
}

/// The original bounded-memory reader (also the deep-page fallback).
pub fn uncached_page(path: &Path, before: Option<u64>, limit: i64, full: bool) -> Value {
    let cap = limit.clamp(1, 200) as usize;
    let maxlen = cap + 1;
    let mut messages: VecDeque<Value> = VecDeque::new();
    let mut legacy: VecDeque<Value> = VecDeque::new();
    let mut has_native = false;
    let push = |d: &mut VecDeque<Value>, v: Value| {
        d.push_back(v);
        if d.len() > maxlen {
            d.pop_front();
        }
    };
    let Ok(f) = std::fs::File::open(path) else { return unavailable() };
    let mut r = BufReader::new(f);
    let mut pos = 0u64;
    loop {
        let offset = pos;
        let line = match read_capped_line(&mut r, LINE_CAP, &mut pos) {
            Ok(l) => l,
            Err(_) => return unavailable(),
        };
        let line = match line {
            Line::Eof => break,
            Line::Skipped(_) => continue,
            Line::Complete(l) => l,
        };
        if before.map(|b| offset >= b).unwrap_or(false) {
            break;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { continue };
        if is_native(&row) {
            has_native = true;
        }
        let Some(entry) = entry_for(&row, offset, false, full) else { continue };
        let native_entry = is_native(&row) || entry["role"] == "tool";
        if native_entry {
            push(&mut messages, entry.clone());
            if full {
                push(&mut legacy, entry);
            }
        } else {
            push(&mut legacy, entry);
        }
    }
    let mut messages = if has_native { messages } else { legacy };
    let has_more = messages.len() > cap;
    if has_more {
        messages.pop_front();
    }
    let result: Vec<Value> = messages.into_iter().collect();
    let first = result.first().map(|m| m["index"].clone());
    json!({"messages": result, "before": if has_more { first.unwrap_or(Value::Null) } else { Value::Null },
           "has_more": has_more, "available": true})
}

// ---------------------------------------------------------------- index cache

/// Store offsets, never conversation text. Tests shrink these.
pub static MAX_FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(8);
pub static MAX_OFFSETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(50_000);

fn max_files() -> usize {
    MAX_FILES.load(std::sync::atomic::Ordering::Relaxed)
}
fn max_offsets() -> usize {
    MAX_OFFSETS.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Default)]
struct Index {
    initialised: bool,
    identity: Option<(u64, u64)>,
    size: u64,
    mtime: Option<SystemTime>,
    position: u64,
    native: bool,
    full: bool,
    offsets: VecDeque<u64>,
    tools: VecDeque<bool>,
    dropped: bool,
    guard: (Vec<u8>, Vec<u8>),
}

type Slot = Arc<Mutex<Index>>;
type CacheKey = (PathBuf, bool);
/// Insertion/recency ordered, oldest first.
static CACHE: LazyLock<Mutex<Vec<(CacheKey, Slot)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

#[cfg(test)]
pub(crate) fn cache_len() -> usize {
    CACHE.lock().unwrap().len()
}
#[cfg(test)]
pub(crate) fn cache_clear() {
    CACHE.lock().unwrap().clear();
}
#[cfg(test)]
pub(crate) fn cache_max_offset_len() -> usize {
    CACHE.lock().unwrap().iter().map(|(_, s)| s.lock().unwrap().offsets.len()).max().unwrap_or(0)
}

fn identity_of(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return Some((meta.dev(), meta.ino()));
    }
    // std exposes no stable file index on Windows; the size/mtime/boundary
    // guard below still catches replacement and truncate-and-regrow.
    #[allow(unreachable_code)]
    {
        let _ = meta;
        None
    }
}

/// Detect truncate-and-regrow at the same inode without hashing tool bodies.
fn boundary_guard(f: &mut std::fs::File, position: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let size = position.min(128);
    f.seek(SeekFrom::Start(0))?;
    let mut head = vec![0u8; size as usize];
    let n = read_fully(f, &mut head)?;
    head.truncate(n);
    f.seek(SeekFrom::Start(position - size))?;
    let mut tail = vec![0u8; size as usize];
    let n = read_fully(f, &mut tail)?;
    tail.truncate(n);
    Ok((head, tail))
}

fn read_fully(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn push_capped<T>(d: &mut VecDeque<T>, v: T, cap: usize) {
    d.push_back(v);
    while d.len() > cap {
        d.pop_front();
    }
}

fn index_append(f: &mut std::fs::File, index: &mut Index, end: u64) -> std::io::Result<()> {
    f.seek(SeekFrom::Start(index.position))?;
    let mut r = BufReader::new(f.take(end.saturating_sub(index.position)));
    let cap = max_offsets();
    loop {
        let offset = index.position;
        let mut consumed = 0u64;
        let line = match read_capped_line(&mut r, LINE_CAP, &mut consumed)? {
            Line::Eof => break,
            Line::Skipped(terminated) => {
                // An unfinished append stays unconsumed so it is retried when the
                // writer finishes it; an oversized record has its newline.
                if terminated {
                    index.position += consumed;
                    continue;
                }
                break;
            }
            Line::Complete(l) => l,
        };
        index.position += consumed;
        // Most of a rollout is token counts and item_completed events; the row
        // type sits in the first bytes, so skip those without a JSON parse.
        let head = &line[..line.len().min(160)];
        let l400 = &line[..line.len().min(400)];
        if !contains(head, b"\"response_item\"")
            && (index.native
                || !contains(head, b"\"event_msg\"")
                || (!contains(l400, b"\"user_message\"") && !contains(l400, b"\"agent_message\"")))
        {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { continue };
        if is_native(&row) && !index.native {
            index.native = true;
            if !index.full {
                index.offsets.clear();
            } else {
                // Tool rows stay; only the legacy message rows are superseded.
                let kept: VecDeque<u64> =
                    index.offsets.iter().zip(index.tools.iter()).filter(|(_, t)| **t).map(|(n, _)| *n).collect();
                index.offsets = kept;
            }
            index.tools = index.offsets.iter().map(|_| true).collect();
            index.dropped = false;
        }
        if let Some(entry) = entry_for(&row, offset, index.native, index.full) {
            if index.offsets.len() == cap {
                index.dropped = true;
            }
            push_capped(&mut index.offsets, offset, cap);
            push_capped(&mut index.tools, entry["role"] == "tool", cap);
        }
    }
    Ok(())
}

/// One page of `path`'s conversation. `detail` is `"messages"` or `"full"`.
/// `before` is a byte offset cursor (an entry's `index`). BLOCKING.
pub fn transcript_page(path: &Path, before: Option<u64>, limit: i64, detail: &str) -> Value {
    let limit = limit.clamp(1, 200);
    let full = detail == "full";
    // The two details index different rows, so they are different cache entries.
    let key = (resolve_key(path), full);
    let slot: Slot = {
        let mut cache = CACHE.lock().unwrap();
        let pos = cache.iter().position(|(k, _)| *k == key);
        let item = match pos {
            Some(i) => cache.remove(i),
            None => (key.clone(), Arc::new(Mutex::new(Index::default()))),
        };
        let slot = item.1.clone();
        cache.push(item);
        while cache.len() > max_files() {
            cache.remove(0);
        }
        slot
    };
    // The cache lock protects only membership; a cold file must not hold up an
    // already indexed conversation belonging to another terminal.
    let result = (|| -> Result<Value, ()> {
        let mut index = slot.lock().unwrap();
        let mut f = std::fs::File::open(path).map_err(|_| ())?;
        let meta = f.metadata().map_err(|_| ())?;
        let size = meta.len();
        let mt = meta.modified().ok();
        let identity = identity_of(&meta);
        let stale = !index.initialised
            || index.identity != identity
            || size < index.size
            || (size == index.size && mt != index.mtime)
            || boundary_guard(&mut f, index.position).map_err(|_| ())? != index.guard;
        if stale {
            *index = Index { initialised: true, identity, full, ..Index::default() };
        }
        index_append(&mut f, &mut index, size).map_err(|_| ())?;
        index.size = size;
        index.mtime = mt;
        index.guard = boundary_guard(&mut f, index.position).map_err(|_| ())?;
        let offsets: Vec<u64> = index.offsets.iter().copied().filter(|n| before.map(|b| *n < b).unwrap_or(true)).collect();
        if index.dropped && offsets.len() as i64 <= limit {
            drop(index);
            return Ok(uncached_page(path, before, limit, full));
        }
        let start = offsets.len().saturating_sub(limit as usize + 1);
        let mut messages: Vec<Value> = Vec::new();
        for offset in &offsets[start..] {
            f.seek(SeekFrom::Start(*offset)).map_err(|_| ())?;
            let mut r = BufReader::new(&mut f);
            let mut consumed = 0;
            let line = match read_capped_line(&mut r, LINE_CAP, &mut consumed).map_err(|_| ())? {
                Line::Complete(l) => l,
                _ => return Err(()),
            };
            let row: Value = serde_json::from_slice(&line).map_err(|_| ())?;
            let e = entry_for(&row, *offset, index.native, full).ok_or(())?;
            messages.push(e);
        }
        let has_more = messages.len() as i64 > limit;
        if has_more {
            messages.remove(0);
        }
        let before_v = if has_more { messages[0]["index"].clone() } else { Value::Null };
        Ok(json!({"messages": messages, "before": before_v, "has_more": has_more, "available": true}))
    })();
    match result {
        Ok(v) => v,
        Err(()) => {
            // The file may have been replaced/truncated while we read it.
            let mut cache = CACHE.lock().unwrap();
            if let Some(i) = cache.iter().position(|(k, s)| *k == key && Arc::ptr_eq(s, &slot)) {
                cache.remove(i);
            }
            unavailable()
        }
    }
}

fn resolve_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}
