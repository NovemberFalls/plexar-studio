//! `GET /api/agent/events`: a long-poll over the caller's workers' state
//! transitions (idle / asking / ended / gone). Transitions are detected while
//! someone listens; a gap between calls is diffed against the last state seen,
//! so a finished turn is merged, not missed.

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use super::{deadline_after, err, json_resp, lock, now_epoch, q_int, AgentApi, UNAUTH};

const LOG_MAX: usize = 500;

#[derive(Debug, Default)]
pub(crate) struct EventState {
    pub seq: i64,
    /// None until the first look (then a baseline of worker states).
    pub last: Option<IndexMap<String, String>>,
    pub log: VecDeque<Value>,
}

fn kind_of(state: &str) -> Option<&'static str> {
    match state {
        "idle" => Some("idle"),
        "waiting" => Some("asking"),
        "ended" => Some("ended"),
        _ => None,
    }
}

impl AgentApi {
    /// Diff the caller's workers against the last look; returns `(seq, log)`.
    fn collect_events(&self, caller_id: &str) -> (i64, Vec<Value>) {
        let all = self.mgr.all();
        let mut current: IndexMap<String, String> = IndexMap::new();
        for s in all.iter().filter(|s| self.parent_of(s).as_deref() == Some(caller_id) && s.harness != "shell") {
            let st = if s.is_alive() { self.state_of(s) } else { "ended".to_string() };
            current.insert(s.id.clone(), st);
        }
        let name_of = |wid: &str| all.iter().find(|s| s.id == wid).map(|s| s.name()).unwrap_or_else(|| wid.to_string());
        let mut table = lock(&self.events);
        let st = table.entry(caller_id.to_string()).or_default();
        let seeding = st.last.is_none();
        let last = st.last.clone().unwrap_or_default();
        let emit = |st: &mut EventState, wid: &str, event: &str, state: &str, prev: Option<&String>| {
            st.seq += 1;
            if st.log.len() == LOG_MAX {
                st.log.pop_front();
            }
            st.log.push_back(json!({"seq": st.seq, "event": event, "worker": wid, "name": name_of(wid),
                "state": state, "previous": prev, "at": now_epoch()}));
        };
        for (wid, state) in &current {
            let prev = last.get(wid);
            if prev == Some(state) {
                continue;
            }
            let Some(kind) = kind_of(state) else { continue };
            // On the first look only a blocked worker is news; the rest is a baseline.
            if seeding && state != "waiting" {
                continue;
            }
            emit(st, wid, kind, state, prev);
        }
        for (wid, prev) in &last {
            if !current.contains_key(wid) && prev != "ended" {
                emit(st, wid, "gone", "gone", Some(prev));
            }
        }
        st.last = Some(current);
        (st.seq, st.log.iter().cloned().collect())
    }
}

pub(super) async fn events(State(api): State<Arc<AgentApi>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let after = match q_int(&q, "after", None) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let timeout_ms = match q_int(&q, "timeout_ms", Some(60_000)) {
        Ok(v) => v.unwrap_or(60_000),
        Err(r) => return r,
    };
    let Some(caller) = api.caller(&headers) else { return err(401, UNAUTH) };
    let after = after.unwrap_or_else(|| lock(&api.events).get(&caller.id).map(|s| s.seq).unwrap_or(0));
    let deadline: Instant = deadline_after(timeout_ms);
    loop {
        let (seq, log) = api.collect_events(&caller.id);
        let found: Vec<Value> = log.into_iter().filter(|e| e["seq"].as_i64().unwrap_or(0) > after).collect();
        if !found.is_empty() || Instant::now() >= deadline || !caller.is_alive() {
            return json_resp(200, json!({"events": found, "next": seq}));
        }
        tokio::time::sleep(api.tuning.poll).await;
    }
}
