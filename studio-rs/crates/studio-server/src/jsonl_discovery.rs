//! The minimal transcript reads the terminal core needs: Claude's project-folder
//! rule, the newest assistant text (latest-assistant route) and the last
//! `custom-title` record (rename-follow). The full `jsonl_watcher` port
//! (messages, workflows, usage) belongs to later milestones.

use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// `~/.claude/projects/<id>`: every non-alphanumeric char becomes `-`, then
/// leading dashes are stripped. THE one place this rule lives.
pub fn claude_project_id(workdir: &str) -> String {
    let mapped: String = workdir.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    mapped.trim_start_matches('-').to_string()
}

pub fn claude_projects_dir(home: &Path, workdir: &str) -> PathBuf {
    home.join(".claude").join("projects").join(claude_project_id(workdir))
}

/// The newest assistant turn with non-empty joined text: `(text, uuid, timestamp)`.
/// Mirrors `read_all_messages` + the route's reverse scan: only records with a
/// `uuid` and a list `message.content` count; text blocks are joined by "\n".
pub fn latest_assistant_text(path: &Path) -> Option<(String, Option<String>, Option<String>)> {
    let data = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&data);
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(line) else { continue };
        if obj.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(uuid) = obj.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty()) else { continue };
        let Some(content) = obj.pointer("/message/content").and_then(Value::as_array) else { continue };
        let parts: Vec<&str> = content
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .filter(|t| !t.is_empty())
            .collect();
        let joined = parts.join("\n").trim().to_string();
        if !joined.is_empty() {
            let ts = obj.get("timestamp").and_then(Value::as_str).map(str::to_string);
            found = Some((joined, Some(uuid.to_string()), ts));
        }
    }
    found
}

pub const MAX_CUSTOM_TITLE_LEN: usize = 120;

/// The LAST `custom-title` record in the transcript's final `tail_bytes`.
pub fn latest_custom_title(path: &Path, tail_bytes: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.seek(SeekFrom::End(0)).ok()?;
    let start = size.saturating_sub(tail_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let mut title = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"custom-title\"") {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(line) else { continue };
        if obj.get("type").and_then(Value::as_str) != Some("custom-title") {
            continue;
        }
        if let Some(v) = obj.get("customTitle").and_then(Value::as_str) {
            let v = v.trim();
            if !v.is_empty() {
                title = Some(v.chars().take(MAX_CUSTOM_TITLE_LEN).collect());
            }
        }
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_id_rule() {
        assert_eq!(claude_project_id("C:/Code/Personal/project NC"), "C--Code-Personal-project-NC");
        assert_eq!(claude_project_id(r"C:\Code\Personal\plexar-studio"), "C--Code-Personal-plexar-studio");
        assert_eq!(claude_project_id("/home/u/.claude"), "home-u--claude");
    }

    #[test]
    fn latest_assistant_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.jsonl");
        let lines = [
            r#"{"type":"assistant","uuid":"a1","timestamp":"t1","message":{"content":[{"type":"text","text":"first"}]}}"#,
            r#"{"type":"custom-title","customTitle":"  Renamed  "}"#,
            r#"{"type":"assistant","uuid":"a2","timestamp":"t2","message":{"content":[{"type":"text","text":"one"},{"type":"tool_use","name":"x"},{"type":"text","text":"two"}]}}"#,
            r#"{"type":"assistant","uuid":"a3","message":{"content":[{"type":"tool_use","name":"x"}]}}"#,
            r#"{"type":"ai-title","aiTitle":"nope"}"#,
        ];
        std::fs::write(&p, lines.join("\n")).unwrap();
        let (t, id, ts) = latest_assistant_text(&p).unwrap();
        assert_eq!((t.as_str(), id.as_deref(), ts.as_deref()), ("one\ntwo", Some("a2"), Some("t2")));
        assert_eq!(latest_custom_title(&p, 65536).as_deref(), Some("Renamed"));
    }
}
