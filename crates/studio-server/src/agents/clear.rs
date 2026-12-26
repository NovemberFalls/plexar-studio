//! `POST /api/agent/{ref}/clear` and the clear-and-confirm primitive that
//! self-refresh reuses. Claude Code's `/clear` does not repaint; it opens a NEW
//! transcript whose first user records carry `<command-name>/clear</command-name>`,
//! so that file (never one another live session holds) is the confirmation.
//! Codex's `/new` is confirmed by a full repaint (UNVERIFIED against a live Codex).

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::HeaderMap,
    response::Response,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use super::{err, json_body, json_resp, lock, prompt_arg, AgentApi, LOG};
use crate::pty_manager::TerminalSession;

const CLEAR_RECORD: &str = "<command-name>/clear</command-name>";
static CLEAR_SCREEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[23]J|\x1bc").expect("clear screen regex"));

pub(crate) fn clear_command(harness: &str) -> Option<&'static str> {
    match harness {
        "claude-code" => Some("/clear"),
        "codex" => Some("/new"),
        "antigravity" => Some("/clear"),
        _ => None,
    }
}

fn transcripts(dir: Option<&Path>) -> HashSet<String> {
    let Some(dir) = dir else { return HashSet::new() };
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".jsonl")).collect())
        .unwrap_or_default()
}

impl AgentApi {
    /// `~/.claude/projects/<project-id>`, derived exactly as the JSONL discovery does.
    fn transcript_dir(&self, s: &TerminalSession) -> Option<std::path::PathBuf> {
        if s.working_dir.is_empty() {
            return None;
        }
        Some(crate::jsonl_discovery::claude_projects_dir(&self.home, &s.working_dir))
    }

    /// A transcript that appeared after the clear and opens with the /clear
    /// command record, skipping files other live sessions hold (bug #15 family).
    fn cleared_transcript(&self, s: &TerminalSession, dir: Option<&Path>, before: &HashSet<String>) -> Option<String> {
        let held: HashSet<String> = self
            .mgr
            .all()
            .iter()
            .filter(|o| o.id != s.id)
            .filter_map(|o| lock(&o.meta).claude_session_id.clone())
            .filter(|id| !id.is_empty())
            .map(|id| format!("{id}.jsonl"))
            .collect();
        let dir = dir?;
        for f in transcripts(Some(dir)) {
            if before.contains(&f) || held.contains(&f) {
                continue;
            }
            let Ok(mut fh) = std::fs::File::open(dir.join(&f)) else { continue };
            let mut buf = vec![0u8; 16_384];
            let n = fh.read(&mut buf).unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n]).contains(CLEAR_RECORD) {
                return Some(f.trim_end_matches(".jsonl").to_string());
            }
        }
        None
    }

    /// Submit the harness's reset command, CONFIRM it took, then optionally
    /// prompt. Unconfirmed is reported, never assumed.
    pub(crate) async fn clear_session(self: &Arc<Self>, s: &Arc<TerminalSession>, then_prompt: Option<String>) -> Value {
        let Some(command) = clear_command(&s.harness) else {
            return json!({"ok": false, "error": format!("clear is not supported for a {} session", s.harness)});
        };
        if !(self.deps.idle)(s.id.clone(), self.tuning.idle_wait).await {
            return json!({"ok": false, "error": "session did not become idle within 30s"});
        }
        let mark = lock(&s.history).sequence;
        let tdir = if s.harness == "claude-code" { self.transcript_dir(s) } else { None };
        let td = tdir.clone();
        let before = tokio::task::spawn_blocking(move || transcripts(td.as_deref())).await.unwrap_or_default();
        if !(self.deps.paste)(s.id.clone(), command.to_string()).await {
            return json!({"ok": false, "error": format!("{command} write failed")});
        }
        let mut confirmed = false;
        let deadline = Instant::now() + self.tuning.clear_confirm;
        loop {
            if s.harness == "claude-code" {
                let (api, s2, td, b2) = (self.clone(), s.clone(), tdir.clone(), before.clone());
                let found = tokio::task::spawn_blocking(move || api.cleared_transcript(&s2, td.as_deref(), &b2)).await.unwrap_or(None);
                if let Some(new_id) = found {
                    let old = lock(&s.meta).claude_session_id.replace(new_id.clone());
                    tracing::info!(target: LOG, "Session {} cleared: conversation {:?} -> {}", s.id, old, new_id);
                    confirmed = true;
                    break;
                }
            } else {
                let snap = lock(&s.history).snapshot(None);
                let raw: String = snap.chunks.iter().filter(|(seq, _)| *seq > mark).map(|(_, d)| d.as_str()).collect();
                if CLEAR_SCREEN_RE.is_match(&raw) {
                    confirmed = true;
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(self.tuning.poll).await;
        }
        let mut prompted = false;
        if let Some(tp) = then_prompt {
            if !(self.deps.idle)(s.id.clone(), self.tuning.idle_wait).await {
                return json!({"ok": false, "confirmed": confirmed, "error": "cleared, but the session did not become idle for the prompt"});
            }
            prompted = (self.deps.paste)(s.id.clone(), tp).await;
            if !prompted {
                return json!({"ok": false, "confirmed": confirmed, "error": "prompt write failed"});
            }
        }
        json!({"ok": true, "confirmed": confirmed, "command": command, "prompted": prompted})
    }

    pub(crate) fn check_clearable(&self, s: &TerminalSession) -> Option<String> {
        if clear_command(&s.harness).is_none() {
            return Some(format!("clear is not supported for a {} session", s.harness));
        }
        if self.state_of(s) == "waiting" {
            return Some("session is blocked on a question or approval; read it and ask the user".into());
        }
        None
    }
}

pub(super) async fn clear_child(State(api): State<Arc<AgentApi>>, UrlPath(rf): UrlPath<String>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, child) = match api.authed_child(&headers, &rf, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Some(why) = api.check_clearable(&child) {
        return err(409, &why);
    }
    let body: Map<String, Value> = json_body(&body);
    let then_prompt = match prompt_arg(&body, "then_prompt") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut result = api.clear_session(&child, then_prompt).await;
    tracing::info!(target: LOG, "Worker {} cleared (confirmed={:?})", child.id, result.get("confirmed"));
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if let Value::Object(m) = &mut result {
        m.insert("worker".into(), json!(child.id));
    }
    json_resp(if ok { 200 } else { 502 }, result)
}
