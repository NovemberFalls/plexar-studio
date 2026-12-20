//! "Needs you": one queue of everything waiting on the human, across all panes.
//! Built only from state Studio already tracks: agent approvals, sessions whose
//! activity state is "waiting" (the sidebar "!"; a parsed screen prompt gives the
//! kind: folder-trust, question or permission), and mailbox bridges awaiting a human.
//!
//! WIRING: `attention::router(Arc::new(AttentionApi::new(mgr, agents, mailbox)))`.
//! `GET /api/attention` -> `{items: [..]}` newest first; `GET /api/attention/count` -> `{count}`.
//! shortcut: `since` for screen prompts and mailboxes is when Studio first SAW them, not when they began.

#[cfg(test)]
mod tests;

use axum::{extract::State, middleware, response::Response, routing::get, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::agents::{json_resp, AgentApi};
use crate::mailbox::MailboxApi;
use crate::pty_manager::PtyManager;
use crate::remote::util::machine_name;

pub struct AttentionApi {
    mgr: Arc<PtyManager>,
    agents: Arc<AgentApi>,
    mailbox: Arc<MailboxApi>,
    first_seen: Mutex<HashMap<String, f64>>,
}

impl AttentionApi {
    pub fn new(mgr: Arc<PtyManager>, agents: Arc<AgentApi>, mailbox: Arc<MailboxApi>) -> AttentionApi {
        AttentionApi { mgr, agents, mailbox, first_seen: Mutex::new(HashMap::new()) }
    }

    pub fn items(&self) -> Vec<Value> {
        let sessions = self
            .mgr
            .all()
            .iter()
            .filter(|s| s.is_alive())
            .map(|s| {
                let waiting = s.activity_state() == "waiting";
                SessionIn { id: s.id.clone(), title: s.name(), waiting, prompt: if waiting { s.pending() } else { None } }
            })
            .collect();
        let inputs = Inputs {
            machine: machine_name(),
            sessions,
            approvals: self.agents.pending_approvals(),
            mailboxes: self.mailbox.manager().list_active(),
        };
        let now = chrono::Utc::now().timestamp() as f64;
        let mut seen = self.first_seen.lock().unwrap_or_else(|p| p.into_inner());
        build(&inputs, &mut seen, now)
    }
}

pub struct SessionIn {
    pub id: String,
    pub title: String,
    pub waiting: bool,
    /// `pending::parse` output for the screen, when a choice box is showing.
    pub prompt: Option<Value>,
}

pub struct Inputs {
    pub machine: String,
    pub sessions: Vec<SessionIn>,
    /// `AgentApi::pending_approvals()` rows.
    pub approvals: Vec<Value>,
    /// `MailboxManager::list_active()` rows.
    pub mailboxes: Vec<Value>,
}

fn iso(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default()
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Pure: turn the tracked state into the queue, newest first. `first_seen` carries
/// the first-observed time per item id between calls and is pruned to what is current.
pub fn build(inp: &Inputs, first_seen: &mut HashMap<String, f64>, now: f64) -> Vec<Value> {
    let title_of = |id: &str| inp.sessions.iter().find(|x| x.id == id).map(|x| x.title.clone());
    // (since, item)
    let mut out: Vec<(f64, Value)> = Vec::new();
    let mut live: Vec<String> = Vec::new();
    let mut push = |out: &mut Vec<(f64, Value)>, id: String, since: Option<f64>, kind: &str, session_id: String, title: String, summary: String, hint: &str, extra: Option<(&str, Value)>| {
        let since = since.unwrap_or_else(|| *first_seen.entry(id.clone()).or_insert(now));
        live.push(id.clone());
        let mut v = json!({"id": id, "kind": kind, "session_id": session_id, "session_title": title,
            "machine": inp.machine, "summary": summary, "since": iso(since), "action_hint": hint});
        if let Some((k, x)) = extra {
            v[k] = x;
        }
        out.push((since, v));
    };

    for a in &inp.approvals {
        let (caller, target) = (s(a, "caller_name"), s(a, "target_name"));
        let summary = if s(a, "kind") == "adopt" { format!("{caller} wants to take over {target}") } else { format!("{caller} wants to clear its own context") };
        let id = s(a, "id");
        push(&mut out, format!("approval:{id}"), a["created_at"].as_f64(), "approval", s(a, "caller_id"), caller, summary, "Approve or deny", Some(("approval_id", json!(id))));
    }
    for x in inp.sessions.iter().filter(|x| x.waiting) {
        let (kind, summary, hint) = match &x.prompt {
            Some(p) => {
                let q = s(p, "question");
                if q.to_lowercase().contains("trust") {
                    ("trust_prompt", q, "Answer the folder-trust prompt in the pane")
                } else if s(p, "kind") == "permission" || s(p, "kind") == "plan" {
                    ("approval", q, "Answer the permission prompt in the pane")
                } else {
                    ("question", q, "Answer in the pane")
                }
            }
            None => ("question", "Waiting for your input".to_string(), "Go to the session"),
        };
        push(&mut out, format!("session:{}", x.id), None, kind, x.id.clone(), x.title.clone(), summary, hint, None);
    }
    for m in &inp.mailboxes {
        if s(m, "state") != "awaiting_human" {
            continue;
        }
        let lead = m["lead_id"].as_str().unwrap_or("").to_string();
        let title = title_of(&lead).unwrap_or_else(|| s(m, "topic"));
        push(&mut out, format!("mail:{}", s(m, "mailbox_id")), None, "mail", lead, title, format!("Bridge '{}' is waiting for you", s(m, "topic")), "Open the bridge", None);
    }
    first_seen.retain(|k, _| live.contains(k));
    // Newest first; the id breaks ties so the order is stable between polls.
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1["id"].as_str().cmp(&b.1["id"].as_str())));
    out.into_iter().map(|(_, v)| v).collect()
}

pub fn router(api: Arc<AttentionApi>) -> Router {
    Router::new()
        .route("/api/attention", get(list))
        .route("/api/attention/count", get(count))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

async fn list(State(api): State<Arc<AttentionApi>>) -> Response {
    json_resp(200, json!({"items": api.items()}))
}

async fn count(State(api): State<Arc<AttentionApi>>) -> Response {
    json_resp(200, json!({"count": api.items().len()}))
}
