//! Approvals: what an agent may do only once the human says so. Two acts are
//! gated: ADOPTING a session the agent did not spawn, and SELF-REFRESH.
//!
//! HONEST LIMIT (as in Python): the answering routes are loopback and
//! unauthenticated like Studio's others, so a process set on approving its own
//! request could call them. The gate stops an agent acting on its own initiative
//! through this API; it is not a sandbox.

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    http::HeaderMap,
    response::Response,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use super::{err, json_body, json_resp, lock, now_epoch, prompt_arg, pyfmt::repr, q_int, AgentApi, LOG, UNAUTH, WAIT_MAX_MS};
use crate::pty_manager::TerminalSession;

pub(crate) const APPROVAL_TTL_S: f64 = 900.0;
const KEEP_FINISHED_S: f64 = 3600.0;

#[derive(Debug, Clone)]
pub(crate) struct Approval {
    pub id: String,
    pub kind: String,
    pub caller_id: String,
    pub caller_name: String,
    pub target_id: String,
    pub target_name: String,
    pub prompt: Option<String>,
    pub status: String,
    pub detail: Option<String>,
    pub created_at: f64,
}

impl Approval {
    pub fn public(&self) -> Value {
        json!({
            "id": self.id, "kind": self.kind, "caller_id": self.caller_id, "caller_name": self.caller_name,
            "target_id": self.target_id, "target_name": self.target_name, "prompt": self.prompt,
            "status": self.status, "detail": self.detail, "created_at": self.created_at,
        })
    }
}

type Table = indexmap::IndexMap<String, Approval>;

fn expire(table: &mut Table) {
    let now = now_epoch();
    for a in table.values_mut() {
        if a.status == "pending" && now - a.created_at > APPROVAL_TTL_S {
            a.status = "expired".into();
            a.detail = Some("no answer within 15 minutes".into());
        }
    }
    // Finished records stay an hour so a waiting agent can still read its verdict.
    table.retain(|_, a| a.status == "pending" || now - a.created_at <= KEEP_FINISHED_S);
}

fn token_hex(n: usize) -> String {
    (0..n).map(|_| format!("{:02x}", rand::random::<u8>())).collect()
}

impl AgentApi {
    /// For the `/api/terminals` poll: what the user still has to answer.
    pub fn pending_approvals(&self) -> Vec<Value> {
        let mut t = lock(&self.approvals);
        expire(&mut t);
        t.values().filter(|a| a.status == "pending").map(Approval::public).collect()
    }

    fn file_approval(&self, kind: &str, caller: &TerminalSession, target: &TerminalSession, prompt: Option<String>) -> Approval {
        let mut t = lock(&self.approvals);
        expire(&mut t);
        for a in t.values_mut() {
            if a.status == "pending" && a.kind == kind && a.caller_id == caller.id && a.target_id == target.id {
                a.prompt = prompt; // a re-request replaces the boot line, not the queue slot
                return a.clone();
            }
        }
        let a = Approval {
            id: token_hex(6),
            kind: kind.into(),
            caller_id: caller.id.clone(),
            caller_name: caller.name(),
            target_id: target.id.clone(),
            target_name: target.name(),
            prompt,
            status: "pending".into(),
            detail: None,
            created_at: now_epoch(),
        };
        t.insert(a.id.clone(), a.clone());
        tracing::info!(target: LOG, "Session {} requested {} of {} (approval {})", caller.id, kind, target.id, a.id);
        a
    }

    fn set_status(&self, id: &str, status: &str, detail: Option<String>) {
        if let Some(a) = lock(&self.approvals).get_mut(id) {
            a.status = status.into();
            a.detail = detail;
        }
    }

    /// Checked when the request is filed AND again when it is approved.
    fn adopt_refusal(&self, caller: &TerminalSession, target: &TerminalSession) -> Option<(u16, String)> {
        let known = self.mgr.all().iter().any(|s| s.id == target.id);
        if !(caller.is_alive() && target.is_alive() && known) {
            return Some((404, "session is gone".into()));
        }
        if self.parent_of(caller).is_some() {
            return Some((403, "a worker cannot adopt workers (depth is limited to 1)".into()));
        }
        if target.id == caller.id {
            return Some((400, "a session cannot adopt itself".into()));
        }
        if !self.children(&target.id).is_empty() {
            return Some((
                409,
                format!("{} has live workers of its own; depth is limited to 1, so it cannot become a worker", repr(&target.name())),
            ));
        }
        if target.bypass_permissions && !caller.bypass_permissions {
            return Some((
                403,
                format!("{} runs with bypassed permissions and this session does not; adopting it would escalate", repr(&target.name())),
            ));
        }
        None
    }

    /// Any live session but the caller, by id or exact unique name.
    pub(crate) fn resolve_peer(&self, caller: &TerminalSession, rf: &str) -> Result<Arc<TerminalSession>, (u16, String)> {
        if let Some(s) = self.mgr.get_terminal(rf) {
            if s.is_alive() && s.id != caller.id {
                return Ok(s);
            }
        }
        let named: Vec<_> = self.mgr.all().into_iter().filter(|s| s.is_alive() && s.name() == rf && s.id != caller.id).collect();
        match named.len() {
            0 => Err((404, "no such live session".into())),
            1 => Ok(named.into_iter().next().expect("one")),
            n => Err((409, format!("{n} live sessions are named {}; use an id from peers", repr(rf)))),
        }
    }

    /// After approval: wait for the requester's own turn to end (it is still
    /// running the tool call that filed the request), then clear it.
    pub(crate) async fn run_self_refresh(self: Arc<Self>, approval_id: String) {
        let (caller_id, prompt) = {
            let t = lock(&self.approvals);
            match t.get(&approval_id) {
                Some(a) => (a.caller_id.clone(), a.prompt.clone()),
                None => return,
            }
        };
        let session = self.mgr.get_terminal(&caller_id).filter(|s| s.is_alive());
        let Some(s) = session else {
            self.set_status(&approval_id, "failed", Some("session is gone".into()));
            return;
        };
        self.set_status(&approval_id, "running", None);
        if !(self.deps.idle)(s.id.clone(), self.tuning.self_refresh_idle).await {
            self.set_status(&approval_id, "failed", Some("session never became idle (30 min)".into()));
            return;
        }
        let result = self.clear_session(&s, prompt).await;
        let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let detail = result.get("error").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| {
            if result.get("confirmed").and_then(Value::as_bool).unwrap_or(false) {
                "confirmed".into()
            } else {
                "clear submitted but NOT confirmed".into()
            }
        });
        self.set_status(&approval_id, if ok { "done" } else { "failed" }, Some(detail));
    }
}

pub(super) async fn adopt(State(api): State<Arc<AgentApi>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let rf = match json_body(&body).get("peer") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return err(400, "peer must be a session id or name"),
    };
    if let Some(mine) = api.resolve_child(&caller, &rf) {
        return json_resp(200, json!({"already": true, "worker": api.summary(&mine)}));
    }
    let target = match api.resolve_peer(&caller, &rf) {
        Ok(t) => t,
        Err((st, msg)) => return err(st, &msg),
    };
    if let Some((st, msg)) = api.adopt_refusal(&caller, &target) {
        return err(st, &msg);
    }
    let a = api.file_approval("adopt", &caller, &target, None);
    json_resp(202, json!({"approval": a.public()}))
}

pub(super) async fn self_refresh(State(api): State<Arc<AgentApi>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let prompt = match prompt_arg(&json_body(&body), "prompt") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(prompt) = prompt else { return err(400, "prompt (the boot line to restart on) is required") };
    if super::clear::clear_command(&caller.harness).is_none() {
        return err(409, &format!("clear is not supported for a {} session", caller.harness));
    }
    let a = api.file_approval("self_refresh", &caller, &caller, Some(prompt));
    json_resp(202, json!({"approval": a.public()}))
}

pub(super) async fn approval_status(
    State(api): State<Arc<AgentApi>>,
    UrlPath(approval_id): UrlPath<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let wait_ms = match q_int(&q, "wait_ms", Some(0)) {
        Ok(v) => v.unwrap_or(0),
        Err(r) => return r,
    };
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let deadline = Instant::now() + std::time::Duration::from_millis(wait_ms.clamp(0, WAIT_MAX_MS) as u64);
    loop {
        let snapshot = {
            let mut t = lock(&api.approvals);
            expire(&mut t);
            t.get(&approval_id).cloned()
        };
        match snapshot {
            Some(a) if a.caller_id == caller.id => {
                if a.status != "pending" || Instant::now() >= deadline {
                    return json_resp(200, json!({"approval": a.public()}));
                }
            }
            _ => return err(404, "no such approval request of this session"),
        }
        tokio::time::sleep(api.tuning.poll).await;
    }
}

pub(super) async fn list_approvals(State(api): State<Arc<AgentApi>>) -> Response {
    json_resp(200, json!({"approvals": api.pending_approvals()}))
}

impl AgentApi {
    /// Approve or deny a pending request. Shared by `/api/agent-approvals/{id}` and Remote v1.
    pub async fn decide_approval(self: &Arc<Self>, approval_id: &str, approve: bool) -> Result<Value, (u16, Value)> {
        let a = {
            let mut t = lock(&self.approvals);
            expire(&mut t);
            match t.get(approval_id) {
                Some(a) if a.status == "pending" => a.clone(),
                _ => return Err((404, json!({"error": "no such pending request"}))),
            }
        };
        if !approve {
            self.set_status(&a.id, "denied", Some("the user declined".into()));
            tracing::info!(target: LOG, "Approval {} ({}) denied", a.id, a.kind);
            return Ok(approval_payload(self, &a.id));
        }
        let all = self.mgr.all();
        let caller = all.iter().find(|s| s.id == a.caller_id).cloned();
        let target = all.iter().find(|s| s.id == a.target_id).cloned();
        let (Some(caller), Some(target)) = (caller, target) else {
            self.set_status(&a.id, "failed", Some("session is gone".into()));
            return Err((409, approval_payload(self, &a.id)));
        };
        if a.kind == "adopt" {
            if let Some((_, why)) = self.adopt_refusal(&caller, &target) {
                self.set_status(&a.id, "failed", Some(why));
                return Err((409, approval_payload(self, &a.id)));
            }
            let previous = self.parent_of(&target);
            self.set_parent(&target.id, &caller.id);
            self.set_status(&a.id, "done", Some(format!("adopted (previous parent: {})", previous.as_deref().unwrap_or("none"))));
            tracing::info!(target: LOG, "Session {} adopted {} (previous parent {:?})", caller.id, target.id, previous);
        } else {
            self.set_status(&a.id, "approved", None);
            tokio::spawn(self.clone().run_self_refresh(a.id.clone()));
        }
        Ok(approval_payload(self, &a.id))
    }
}

pub(super) async fn answer_approval(State(api): State<Arc<AgentApi>>, UrlPath(approval_id): UrlPath<String>, body: Bytes) -> Response {
    let approve = match json_body(&body).get("approve") {
        Some(Value::Bool(b)) => *b,
        _ => return err(400, "approve must be true or false"),
    };
    match api.decide_approval(&approval_id, approve).await {
        Ok(payload) => json_resp(200, payload),
        Err((status, payload)) => json_resp(status, payload),
    }
}

fn approval_payload(api: &AgentApi, id: &str) -> Value {
    let a = lock(&api.approvals).get(id).cloned();
    json!({"approval": a.map(|a| a.public()).unwrap_or(Value::Null)})
}
