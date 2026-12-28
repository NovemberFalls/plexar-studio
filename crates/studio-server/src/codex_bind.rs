//! Per-pane Codex rollout binding (port of `pty_manager.refresh_codex_usage`
//! and `server._get_codex_transcript_blocking`).
//!
//! A Codex pane is bound to the rollout its OWN process writes; an unknown
//! identity stays unknown. Every function here is BLOCKING (directory listing,
//! file reads, SQLite): call from `spawn_blocking`.

use crate::codex::{transcript, usage};
use crate::pty_manager::{PtyManager, TerminalSession};
use crate::usage::UsageTracker;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REFRESH_MIN: Duration = Duration::from_secs(2);
const REDISCOVER_BOUND: Duration = Duration::from_secs(30);
const REDISCOVER_UNBOUND: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Binding {
    path: Option<PathBuf>,
    checked: Option<Instant>,
    discover_checked: Option<Instant>,
    status: String,
    usage: Value,
    reader: usage::CodexUsageReader,
    pending: HashSet<PathBuf>,
}

pub struct CodexBinder {
    states: Mutex<HashMap<String, Arc<Mutex<Binding>>>>,
    bound_by_pane: Mutex<HashMap<String, PathBuf>>,
    /// Every rollout a pane in this process was ever bound to, by pane id.
    /// Survives `prune`: a deleted pane's rollout is still not the next pane's.
    ever_bound: Mutex<HashMap<PathBuf, String>>,
    pricing: usage::ReferencePricing,
    sessions_root: Option<PathBuf>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn unavailable() -> Value {
    json!({"usage_available": false, "total_tokens": null, "est_cost_usd": null,
        "context_percent": null, "context_tokens": null, "context_window": null})
}

impl Default for CodexBinder {
    fn default() -> Self {
        Self::new(None)
    }
}

impl CodexBinder {
    /// `sessions_root` None = `$CODEX_HOME/sessions` or `~/.codex/sessions`.
    pub fn new(sessions_root: Option<PathBuf>) -> Self {
        CodexBinder {
            states: Mutex::new(HashMap::new()),
            bound_by_pane: Mutex::new(HashMap::new()),
            ever_bound: Mutex::new(HashMap::new()),
            pricing: usage::ReferencePricing::from_json_str(include_str!("../data/codex_pricing.json")),
            sessions_root,
        }
    }

    fn state(&self, id: &str) -> Arc<Mutex<Binding>> {
        lock(&self.states).entry(id.to_string()).or_default().clone()
    }

    fn bound_path(&self, id: &str) -> Option<PathBuf> {
        lock(&self.bound_by_pane).get(id).cloned()
    }

    /// Rollouts discovery must skip for pane `id`: every live other pane's
    /// binding (QA M8 F3 adds: plus every rollout a pane that has since ended
    /// in this process was bound to, unless an exact expected id is searched).
    fn claimed_for(&self, mgr: &PtyManager, id: &str, expected: bool) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = mgr
            .all()
            .into_iter()
            .filter(|o| o.id != id && o.is_alive())
            .filter_map(|o| self.bound_path(&o.id))
            .collect();
        if !expected {
            for (p, owner) in lock(&self.ever_bound).iter() {
                if owner != id && !out.contains(p) {
                    out.push(p.clone());
                }
            }
        }
        out
    }

    fn remember(&self, id: &str, path: &std::path::Path) {
        lock(&self.ever_bound).entry(path.to_path_buf()).or_insert_with(|| id.to_string());
    }

    /// Drop state for panes that no longer exist.
    pub fn prune(&self, live: &HashSet<String>) {
        lock(&self.states).retain(|k, _| live.contains(k));
        lock(&self.bound_by_pane).retain(|k, _| live.contains(k));
    }

    /// The usage body for a Codex pane; flushes observed events into `tracker`.
    pub fn refresh(&self, mgr: &PtyManager, s: &TerminalSession, tracker: Option<&UsageTracker>) -> Value {
        let st = self.state(&s.id);
        let mut b = lock(&st);
        let now = Instant::now();
        let prior = b.checked;
        if let Some(p) = prior {
            if now.duration_since(p) < REFRESH_MIN && b.usage.is_object() {
                return b.usage.clone();
            }
        }
        b.checked = Some(now);
        let previous = b.path.clone();
        let mut candidate = previous.clone();
        let mut status = "retained".to_string();
        let live = s.is_alive();
        let interval = if previous.is_some() { REDISCOVER_BOUND } else { REDISCOVER_UNBOUND };
        let due = prior.is_none() || b.discover_checked.is_none_or(|t| now.duration_since(t) >= interval);
        if live && !due && !b.status.is_empty() {
            status = b.status.clone();
        }
        let codex_sid = lock(&s.meta).codex_session_id.clone();
        if live && due {
            b.discover_checked = Some(now);
            let pid = s.pty.as_ref().and_then(|p| p.pid()).map(i64::from).unwrap_or(0);
            if pid > 0 {
                let expected = if previous.is_some() { None } else { codex_sid.as_deref() };
                let claimed = self.claimed_for(mgr, &s.id, expected.is_some());
                match usage::discover_rollout(
                    pid,
                    &s.working_dir,
                    &claimed,
                    self.sessions_root.as_deref(),
                    expected,
                    usage::spawn_epoch_str(&s.created_at),
                ) {
                    Some(p) => {
                        candidate = Some(p);
                        status = "verified".into();
                    }
                    None => status = "last_known".into(),
                }
            }
        }
        let Some(cand) = candidate else { return unavailable() };

        let flush = |b: &mut Binding, path: &PathBuf| {
            let Some(t) = tracker else {
                b.pending.insert(path.clone());
                return;
            };
            let events = b.reader.take_events(path);
            if !events.is_empty() {
                if let Err(e) = t.ingest_codex_events(&s.id, &path.to_string_lossy(), &events, Some(&s.working_dir)) {
                    tracing::warn!(target: "studio.codex_usage", "Codex usage ingest failed for {}: {e}", s.id);
                    b.reader.restore_events(path, events);
                    return;
                }
            }
            b.pending.remove(path);
        };

        let switching = previous.as_ref().is_some_and(|p| *p != cand);
        if switching {
            let prev = previous.clone().unwrap_or_default();
            let _ = b.reader.read(&prev, Some(&self.pricing));
            flush(&mut b, &prev);
        }
        let mut data = b.reader.read(&cand, Some(&self.pricing));
        let sid = data.get("session_id").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
        let mismatch = match (&sid, &codex_sid) {
            (None, _) => true,
            (Some(got), Some(want)) => !switching && got != want,
            _ => false,
        };
        if mismatch {
            b.path = None;
            lock(&self.bound_by_pane).remove(&s.id);
            b.usage = Value::Null;
            tracing::warn!(target: "studio.codex_usage", "Codex transcript identity mismatch for terminal {}", s.id);
            return json!({"usage_available": false, "est_cost_usd": null});
        }
        b.path = Some(cand.clone());
        lock(&self.bound_by_pane).insert(s.id.clone(), cand.clone());
        self.remember(&s.id, &cand);
        if let Some(sid) = sid {
            lock(&s.meta).codex_session_id = Some(sid);
        }
        if let Value::Object(m) = &mut data {
            let cost = m.remove("estimated_cost_usd").unwrap_or(Value::Null);
            m.insert("est_cost_usd".into(), cost);
            let effort = lock(&s.meta).effort.clone();
            m.insert("effort".into(), if effort.is_empty() { Value::Null } else { json!(effort) });
            m.insert("binding_status".into(), json!(status));
        }
        b.status = status;
        b.usage = data.clone();
        flush(&mut b, &cand);
        if tracker.is_some() {
            for p in b.pending.clone() {
                flush(&mut b, &p);
            }
        }
        data
    }

    /// `/api/terminals/{id}/transcript` and the Remote v1 Codex messages.
    pub fn transcript(&self, mgr: &PtyManager, s: &TerminalSession, tracker: Option<&UsageTracker>, before: Option<i64>, limit: i64, detail: &str) -> Value {
        self.refresh(mgr, s, tracker);
        let st = self.state(&s.id);
        let (path, status) = {
            let b = lock(&st);
            (b.path.clone(), b.usage.get("binding_status").cloned().unwrap_or(Value::Null))
        };
        let sid = lock(&s.meta).codex_session_id.clone();
        let Some(path) = path else {
            return json!({"messages": [], "before": null, "has_more": false, "available": false});
        };
        let mut page = transcript::transcript_page(&path, before.map(|b| b.max(0) as u64), limit, detail);
        if let Value::Object(m) = &mut page {
            m.insert("session_id".into(), json!(sid));
            m.insert("binding_status".into(), status);
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QA M8 F3: the previous (deleted) codex pane's rollout stays claimed.
    #[test]
    fn f3_an_ended_panes_rollout_stays_claimed() {
        let data = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new(data.path(), 8598);
        let b = CodexBinder::default();
        let old = PathBuf::from("C:/x/rollout-old.jsonl");
        lock(&b.state("old-pane")).path = Some(old.clone());
        lock(&b.bound_by_pane).insert("old-pane".into(), old.clone());
        b.remember("old-pane", &old);
        b.prune(&HashSet::new()); // the old pane was DELETEd
        assert_eq!(b.claimed_for(&mgr, "new-pane", false), vec![old.clone()]);
        assert!(b.claimed_for(&mgr, "new-pane", true).is_empty(), "an exact expected id may still bind it");
        assert!(b.claimed_for(&mgr, "old-pane", false).is_empty(), "never claimed against itself");
    }

    #[test]
    fn claimed_for_concurrent_panes_does_not_deadlock() {
        let data = tempfile::tempdir().unwrap();
        let mgr = Arc::new(PtyManager::new(data.path(), 8599));
        let pane_a = Arc::new(TerminalSession::bare("codex-a", "codex", "C:/code/codex-a"));
        let pane_b = Arc::new(TerminalSession::bare("codex-b", "codex", "C:/code/codex-b"));
        mgr.insert(pane_a);
        mgr.insert(pane_b);

        let binder = Arc::new(CodexBinder::default());
        let path_a = PathBuf::from("C:/x/rollout-a.jsonl");
        let path_b = PathBuf::from("C:/x/rollout-b.jsonl");
        lock(&binder.state("codex-a")).path = Some(path_a.clone());
        lock(&binder.bound_by_pane).insert("codex-a".into(), path_a.clone());
        lock(&binder.state("codex-b")).path = Some(path_b.clone());
        lock(&binder.bound_by_pane).insert("codex-b".into(), path_b.clone());

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();
        let handles: Vec<_> = [("codex-a", path_b), ("codex-b", path_a)]
            .into_iter()
            .map(|(id, expected_other)| {
                let mgr = mgr.clone();
                let binder = binder.clone();
                let barrier = barrier.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let st = binder.state(id);
                    let _guard = lock(&st);
                    barrier.wait();
                    for _ in 0..100 {
                        let claimed = binder.claimed_for(&mgr, id, false);
                        assert!(claimed.contains(&expected_other));
                    }
                    tx.send(id).unwrap();
                })
            })
            .collect();
        drop(tx);
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(3)).expect("CodexBinder::claimed_for deadlocked");
        }
        for h in handles {
            h.join().unwrap();
        }
    }
}
