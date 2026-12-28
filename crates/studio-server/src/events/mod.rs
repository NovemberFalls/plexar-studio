#[cfg(test)]
mod tests;

use axum::{extract::State, middleware, response::sse::{Event, KeepAlive, Sse}, routing::get, Router};
use futures_util::stream::{unfold, Stream};
use serde_json::Value;
use std::{collections::{HashMap, VecDeque}, convert::Infallible, sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex}, time::Duration};
use studio_protocol::{events::StudioEvent, terminal::TerminalRecord};
use tokio::sync::broadcast::{self, error::RecvError};
use crate::{agents::AgentApi, attention::AttentionApi, pty_manager::PtyManager, terminal_routes::RemoteOriginFn};

#[derive(Default)]
struct DiffState {
    prev_terminals: HashMap<String, TerminalRecord>,
    prev_approvals: Option<Vec<Value>>,
    prev_attention: Option<usize>,
    prev_subagents: Option<Value>,
}

pub struct EventBus {
    tx: broadcast::Sender<StudioEvent>,
    seq: AtomicU64,
    mgr: Arc<PtyManager>,
    agents: Arc<AgentApi>,
    attention: Arc<AttentionApi>,
    remote_origin: Option<RemoteOriginFn>,
    diff: Mutex<DiffState>,
}

impl EventBus {
    pub fn new(mgr: Arc<PtyManager>, agents: Arc<AgentApi>, attention: Arc<AttentionApi>, remote_origin: Option<RemoteOriginFn>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self { tx, seq: AtomicU64::new(0), mgr, agents, attention, remote_origin, diff: Mutex::new(DiffState::default()) })
    }

    pub fn next_seq(&self) -> u64 { self.seq.fetch_add(1, Ordering::Relaxed) + 1 }
    pub fn subscriber_count(&self) -> usize { self.tx.receiver_count() }
    pub fn subscribe(&self) -> broadcast::Receiver<StudioEvent> { self.tx.subscribe() }
    pub fn publish(&self, ev: StudioEvent) { let _ = self.tx.send(ev); }

    pub fn current_terminals(&self) -> Vec<TerminalRecord> {
        let mut rows = self.mgr.list_terminal_records();
        if let Some(f) = &self.remote_origin {
            for row in &mut rows { if f(&row.id) { row.origin = Some("remote".into()); } }
        }
        rows
    }

    pub fn snapshot_events(&self) -> Vec<StudioEvent> {
        vec![
            StudioEvent::Snapshot { seq: self.next_seq(), terminals: self.current_terminals(), agent_approvals: self.agents.pending_approvals() },
            StudioEvent::AttentionChanged { seq: self.next_seq(), count: self.attention.items().len() },
            StudioEvent::SubagentsUpdated { seq: self.next_seq(), subagents: serde_json::json!(crate::subagents::snapshot(&self.mgr)) },
        ]
    }

    pub fn tick_diff(&self) -> usize {
        let terminals = self.current_terminals();
        let approvals = self.agents.pending_approvals();
        let attention = self.attention.items().len();
        let mut d = self.diff.lock().unwrap_or_else(|p| p.into_inner());
        let mut cur = HashMap::new();
        let mut out = Vec::new();
        for row in terminals {
            if d.prev_terminals.get(&row.id) != Some(&row) {
                out.push(StudioEvent::TerminalUpdated { seq: self.next_seq(), terminal: Box::new(row.clone()) });
            }
            cur.insert(row.id.clone(), row);
        }
        for id in d.prev_terminals.keys() {
            if !cur.contains_key(id) {
                out.push(StudioEvent::TerminalRemoved { seq: self.next_seq(), id: id.clone() });
            }
        }
        if d.prev_approvals.as_ref() != Some(&approvals) {
            out.push(StudioEvent::ApprovalsUpdated { seq: self.next_seq(), agent_approvals: approvals.clone() });
            d.prev_approvals = Some(approvals);
        }
        if d.prev_attention != Some(attention) {
            out.push(StudioEvent::AttentionChanged { seq: self.next_seq(), count: attention });
            d.prev_attention = Some(attention);
        }
        d.prev_terminals = cur;
        drop(d);
        let len = out.len();
        for ev in out { self.publish(ev); }
        len
    }

    pub fn tick_subagents(&self) -> bool {
        let sub = serde_json::json!(crate::subagents::snapshot(&self.mgr));
        let mut d = self.diff.lock().unwrap_or_else(|p| p.into_inner());
        if d.prev_subagents.as_ref() != Some(&sub) {
            d.prev_subagents = Some(sub.clone());
            drop(d);
            self.publish(StudioEvent::SubagentsUpdated { seq: self.next_seq(), subagents: sub });
            true
        } else { false }
    }

    pub fn start_background(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let bus = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick: u64 = 0;
            loop {
                interval.tick().await;
                if bus.subscriber_count() == 0 {
                    *bus.diff.lock().unwrap_or_else(|p| p.into_inner()) = DiffState::default();
                    tick = 0;
                    continue;
                }
                tick = tick.wrapping_add(1);
                let b = bus.clone();
                tokio::task::spawn_blocking(move || b.tick_diff()).await.ok();
                if tick.is_multiple_of(4) {
                    let b = bus.clone();
                    tokio::task::spawn_blocking(move || b.tick_subagents()).await.ok();
                }
                if tick.is_multiple_of(5) {
                    let stats = crate::system_routes::sample_system_stats().await;
                    bus.publish(StudioEvent::SystemStatsUpdated { seq: bus.next_seq(), stats });
                }
            }
        })
    }

    pub fn router(bus: Arc<EventBus>) -> Router {
        Router::new().route("/api/events", get(sse_events))
            .layer(middleware::from_fn(crate::api_guard::origin_guard_mw)).with_state(bus)
    }
}

async fn sse_events(State(bus): State<Arc<EventBus>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = bus.subscribe();
    let snap = tokio::task::spawn_blocking({ let bus = bus.clone(); move || bus.snapshot_events() }).await.unwrap_or_default();
    let mut queue = VecDeque::new();
    let mut max_snap_seq = 0;
    for ev in snap { max_snap_seq = max_snap_seq.max(ev.seq()); queue.push_back(ev); }
    Sse::new(unfold((bus, rx, queue, max_snap_seq), |mut st| async move {
        loop {
            let ev = match st.2.pop_front() {
                Some(ev) => ev,
                None => match st.1.recv().await {
                    Ok(ev) if ev.seq() > st.3 => ev,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {
                        let bus = st.0.clone();
                        let fresh = tokio::task::spawn_blocking(move || bus.snapshot_events()).await.unwrap_or_default();
                        st.3 = fresh.iter().map(StudioEvent::seq).max().unwrap_or(st.3);
                        st.2.extend(fresh);
                        continue;
                    }
                    Err(RecvError::Closed) => return None,
                },
            };
            if let Ok(d) = serde_json::to_string(&ev) { return Some((Ok::<_, Infallible>(Event::default().data(d)), st)); }
        }
    })).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("heartbeat"))
}