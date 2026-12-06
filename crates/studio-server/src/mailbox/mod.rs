//! Mailbox bridge V4 (`web/mailbox_bridge.py`) plus the V1 manual relay route.
//!
//! One append-only `mailbox.jsonl` per bridge. Every participant arms its own
//! Monitor on it; sending is `POST /api/bridge/mb/{id}/post`, and the SERVER is
//! the single writer (assigns the monotonic `seq`, enforces the round cap). After
//! kickoff a relayed turn costs ZERO PTY writes.
//!
//! WIRING: `mailbox::router(Arc::new(MailboxApi::new(mgr.clone())))`, optionally
//! `.with_spend_hook(..)` (see `SpendHook`), and `api.start_background()` once
//! from `main.rs` (it needs a running runtime). On shutdown call
//! `api.manager().shutdown_cleanup()` and `relay::cleanup_relay_dir()`.
//!
//! FORMAT NOTE: lines are written as COMPACT JSON (`"to":"w1"`). Python's
//! `json.dumps` default separators produce `"to": "w1"`, which the documented
//! Monitor filter (`grep -E '"to":"(w1|\*)"|"type":"control"'`) can never match;
//! compact output is the only form that makes the filter in the brief work.

pub mod relay;
#[cfg(test)]
mod tests;

pub(crate) use crate::agents::pyfmt;

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    middleware,
    response::Response,
    routing::{delete, get, post},
    Router,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::agents::{json_resp, BoxFut, IdleFn, PasteFn};
use crate::pty_manager::PtyManager;

const LOG: &str = "studio.bridge";
pub const MIN_ROUNDS: i64 = 1;
pub const MAX_ROUNDS: i64 = 200;
pub const MAILBOX_FILENAME: &str = "mailbox.jsonl";
const TERMINAL_STATES: [&str; 4] = ["ended_agreed", "ended_user", "ended_capped", "errored"];

static SAFE_HANDLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9]{0,15}$").expect("handle regex"));

/// Handles go into a shell grep pattern in the brief, so they are validated on
/// every post: a session is a language model that can and will typo.
pub fn validate_handle(h: &str) -> bool {
    SAFE_HANDLE.is_match(h)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn is_terminal(state: &str) -> bool {
    TERMINAL_STATES.contains(&state)
}

/// Ownership marker (`<pid>\n<exe basename>\n`) so a later startup sweep can PROVE
/// a scratch directory still belongs to a live sidecar of ours.
pub(crate) fn write_owner_marker(dir: &Path) {
    let exe = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
    if let Err(e) = std::fs::write(dir.join(".plexar-owner"), format!("{}\n{}\n", std::process::id(), exe)) {
        tracing::debug!(target: LOG, "Could not write .plexar-owner in {}: {e}", dir.display());
    }
}

// ------------------------------------------------------------------ injected deps

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub name: String,
    pub alive: bool,
    /// `tracker.state` ("idle" | "busy" | ...).
    pub state: String,
}

pub type LookupFn = Arc<dyn Fn(&str) -> Option<SessionInfo> + Send + Sync>;

#[derive(Clone)]
pub struct MbDeps {
    pub lookup: LookupFn,
    pub paste: PasteFn,
    /// Wait for the target idle + typing-quiet (the V1 relay gate).
    pub idle: IdleFn,
}

impl MbDeps {
    pub fn production(mgr: Arc<PtyManager>) -> MbDeps {
        let m = mgr.clone();
        let lookup: LookupFn = Arc::new(move |id| {
            m.get_terminal(id).map(|s| SessionInfo { name: s.name(), alive: s.is_alive(), state: s.activity_state().to_string() })
        });
        let m = mgr.clone();
        let paste: PasteFn = Arc::new(move |id, text| {
            let m = m.clone();
            Box::pin(async move { crate::injection::paste_and_submit(&m, &id, &text).await })
        });
        let m = mgr;
        let idle: IdleFn = Arc::new(move |id, timeout| {
            let m = m.clone();
            Box::pin(async move { crate::injection::wait_for_idle_simple(&m, &id, timeout).await })
        });
        MbDeps { lookup, paste, idle }
    }
}

#[derive(Debug, Clone)]
pub struct MbTuning {
    pub record_ttl: Duration,
    pub human_gate_max: Duration,
    pub nudge_after: Duration,
    pub max_nudges: u32,
    pub watchdog_interval: Duration,
    pub gc_interval: Duration,
}

impl Default for MbTuning {
    fn default() -> Self {
        MbTuning {
            record_ttl: Duration::from_secs(600),
            human_gate_max: Duration::from_secs(1800),
            nudge_after: Duration::from_secs(90),
            max_nudges: 2,
            watchdog_interval: Duration::from_secs(15),
            gc_interval: Duration::from_secs(30),
        }
    }
}

// ------------------------------------------------------------------ records

#[derive(Debug, Clone)]
pub struct Participant {
    pub handle: String,
    pub terminal_id: String,
    pub name: String,
    pub role: String,
    pub done: bool,
    pub posts: u32,
    nudges: u32,
    last_post_at: Option<Instant>,
}

impl Participant {
    fn to_json(&self) -> Value {
        json!({"handle": self.handle, "terminal_id": self.terminal_id, "name": self.name,
               "role": self.role, "done": self.done, "posts": self.posts})
    }
}

#[derive(Debug)]
pub struct RecState {
    pub participants: Vec<Participant>,
    pub max_rounds: i64,
    pub state: String,
    pub end_reason: Option<String>,
    pub seq: i64,
    pub rounds_used: i64,
    /// (seq, handle expected to acknowledge it).
    pub unacked: BTreeSet<(i64, String)>,
    created_at: Instant,
    paused_at: Option<Instant>,
    ended_at: Option<Instant>,
}

pub struct Record {
    pub mailbox_id: String,
    pub directory: PathBuf,
    pub topic: String,
    /// Serialises "check cap, assign seq, update accounting, append the line".
    write: tokio::sync::Mutex<()>,
    pub st: Mutex<RecState>,
}

impl Record {
    pub fn mailbox_path(&self) -> PathBuf {
        self.directory.join(MAILBOX_FILENAME)
    }

    pub fn state(&self) -> String {
        lock(&self.st).state.clone()
    }

    pub fn unacked_for(&self, handle: &str) -> Vec<i64> {
        lock(&self.st).unacked.iter().filter(|(_, h)| h == handle).map(|(s, _)| *s).collect()
    }

    pub fn terminal_ids(&self) -> BTreeSet<String> {
        lock(&self.st).participants.iter().map(|p| p.terminal_id.clone()).collect()
    }

    pub fn to_dict(&self) -> Value {
        let st = lock(&self.st);
        json!({
            "mailbox_id": self.mailbox_id,
            "kind": "mailbox",
            "topic": self.topic,
            "state": st.state,
            "end_reason": st.end_reason,
            "rounds_used": st.rounds_used,
            "max_rounds": st.max_rounds,
            "mailbox_path": self.mailbox_path().to_string_lossy(),
            "participants": st.participants.iter().map(Participant::to_json).collect::<Vec<_>>(),
            "unacked": st.unacked.iter().map(|(s, h)| json!({"seq": s, "handle": h})).collect::<Vec<_>>(),
            "lead_id": st.participants.first().map(|p| p.terminal_id.clone()),
            "worker_ids": st.participants.iter().filter(|p| p.role == "worker").map(|p| p.terminal_id.clone()).collect::<Vec<_>>(),
        })
    }
}

fn now_ts() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Append one JSON object as a single line, newline in the SAME write.
fn append_line(path: &Path, obj: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let mut line = serde_json::to_string(obj).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line.as_bytes())?;
    f.flush()
}

/// Parsed mailbox lines, newest last. Malformed lines are skipped, not fatal.
pub fn read_mailbox(record: &Record, limit: Option<usize>) -> Vec<Value> {
    let path = record.mailbox_path();
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => out.push(v),
            Err(_) => tracing::warn!(target: LOG, "[mailbox {}] Skipping malformed transcript line", record.mailbox_id),
        }
    }
    match limit {
        Some(n) if out.len() > n => out.split_off(out.len() - n),
        _ => out,
    }
}

// ------------------------------------------------------------------ the protocol brief

pub fn monitor_command(mailbox_path: &Path, handle: &str) -> String {
    format!(
        "tail -n 0 -F \"{}\" | grep --line-buffered -E '\"to\":\"({handle}|\\*)\"|\"type\":\"control\"'",
        mailbox_path.display()
    )
}

fn post_snippet(base_url: &str, mailbox_id: &str, handle: &str) -> String {
    r#"  1. Write your message to a scratch file as JSON, e.g. `msg.json`:
       {"from": "@HANDLE@", "to": "<recipient handle or *>", "ack": <seq you are replying to, or null>, "done": false, "body": "<your message>"}
  2. Send it:
       curl -sS -X POST @BASE@/api/bridge/mb/@MID@/post \
         -H "Content-Type: application/json" --data-binary @msg.json
"#
    .replace("@HANDLE@", handle)
    .replace("@BASE@", base_url)
    .replace("@MID@", mailbox_id)
}

const BRIEF_TEMPLATE: &str = r#"# Peer bridge — you are `@HANDLE@`

@ROLE@

## Objective

@TOPIC@

## Participants

@PEERS@

## How this works

You and the other sessions share one append-only file:

    @PATH@

You do NOT poll it and you do NOT read it on a timer. **Arm a watcher once**,
right now, and the file will ping you whenever anyone posts:

    Monitor(
      command: @CMD@,
      description: "peer bridge @MID@ — messages for @HANDLE@",
      persistent: true,
    )

Each new line addressed to you (or broadcast with `"to": "*"`) arrives as an
event. Read its `body`, do the work, then reply.

If your watcher ever exits, re-arm it with the exact command above.

## Sending

@SNIPPET@
The server assigns the `seq`. A successful post returns the new `seq`, the
bridge `state`, and `rounds_used` / `max_rounds`.

## Acknowledging

Every message addressed to you must be acknowledged. Set `"ack": <seq>` on the
reply you send back — a reply IS the acknowledgement, there is no separate
step. If you have nothing to say but must acknowledge (e.g. "understood,
starting"), post a one-line body with the `ack` set.

**An unacknowledged message blocks completion.** The bridge cannot finish while
anyone is still owed a reply.

## Finishing

Set `"done": true` on a post when you believe the objective is met.

- The bridge ends only when **every** participant has `done: true` **and**
  nothing is unacknowledged. One session declaring done does not end it.
- Posting again with `"done": false` withdraws your declaration. If you said
  you were finished and then have more to say, just say it — that is handled.
- When the bridge ends you will receive a `{"type":"control","event":"end"}`
  line. Stop your watcher (`TaskStop`) when you see it.

## Control lines

Lines with `"type":"control"` are from the server, not a peer:

- `paused`  — the round cap was reached. **Stop posting.** A human has been
  asked whether to grant more rounds. Keep your watcher armed and wait.
- `resumed` — more rounds were granted. Continue where you left off.
- `end`     — the bridge is over. Stop your watcher and report to your user.

## Budget

@USED@/@MAX@ rounds used (one round = one posted
message, by anyone). At the cap the bridge pauses and asks the human — it does
not silently die — but be concise so you do not spend the budget on ceremony.
"#;

fn brief(rec: &Record, st: &RecState, me: &Participant, base_url: &str) -> String {
    let lead_name = st.participants.first().map(|p| p.name.clone()).unwrap_or_default();
    let peer_lines = st
        .participants
        .iter()
        .filter(|p| p.handle != me.handle)
        .map(|p| format!("  - `{}` \u{2014} session \"{}\" ({})", p.handle, p.name, p.role))
        .collect::<Vec<_>>()
        .join("\n");
    let role_para = if me.role == "lead" {
        "You are the **LEAD**. You own the objective: break it down, assign\nwork to the workers, review what comes back, and decide when the job\nis actually finished. Address a single worker by its handle, or use\n`\"to\": \"*\"` to broadcast to all of them.".to_string()
    } else {
        format!(
            "You are a **WORKER**. Your lead is `lead` (session \"{lead_name}\").\nDo the work it assigns, then report back. Ask the lead if you are\nblocked or the instruction is ambiguous \u{2014} send to `\"to\": \"lead\"`."
        )
    };
    let path = rec.mailbox_path();
    // Substitute the free-text fields LAST so a topic containing a marker is inert.
    let mut out = BRIEF_TEMPLATE
        .replace("@SNIPPET@", &post_snippet(base_url, &rec.mailbox_id, &me.handle))
        .replace("@CMD@", &monitor_command(&path, &me.handle))
        .replace("@PATH@", &path.display().to_string())
        .replace("@MID@", &rec.mailbox_id)
        .replace("@USED@", &st.rounds_used.to_string())
        .replace("@MAX@", &st.max_rounds.to_string())
        .replace("@HANDLE@", &me.handle);
    out = out.replace("@ROLE@", &role_para).replace("@PEERS@", &peer_lines).replace("@TOPIC@", &rec.topic);
    out
}

fn kickoff_pointer(brief_path: &Path, handle: &str) -> String {
    format!(
        "[PEER BRIDGE] You have been enrolled in a peer bridge as `{handle}`.\n\
         Read {} in full, then follow it exactly \u{2014} the first step is arming the Monitor watcher it specifies.\n\
         Do not reply to this message; reply through the mailbox.",
        brief_path.display()
    )
}

// ------------------------------------------------------------------ manager

/// Result of a manager operation that routes turn into an HTTP answer.
pub struct Outcome {
    pub status: u16,
    pub body: Value,
}

fn fail(status: u16, error: String) -> Outcome {
    Outcome { status, body: json!({"ok": false, "error": error}) }
}

pub struct MailboxManager {
    root: PathBuf,
    _root_guard: Option<tempfile::TempDir>,
    deps: MbDeps,
    pub tuning: MbTuning,
    bridges: Mutex<indexmap::IndexMap<String, Arc<Record>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl MailboxManager {
    pub fn new(deps: MbDeps) -> MailboxManager {
        let td = tempfile::Builder::new().prefix("plexar_rust_mailbox_").tempdir().expect("mailbox scratch dir");
        write_owner_marker(td.path());
        let root = td.path().to_path_buf();
        MailboxManager { root, _root_guard: Some(td), deps, tuning: MbTuning::default(), bridges: Mutex::new(Default::default()), tasks: Mutex::new(Vec::new()) }
    }

    /// For tests: bridges live under `root`, which the caller owns.
    pub fn with_root(deps: MbDeps, root: PathBuf) -> MailboxManager {
        MailboxManager { root, _root_guard: None, deps, tuning: MbTuning::default(), bridges: Mutex::new(Default::default()), tasks: Mutex::new(Vec::new()) }
    }

    pub fn with_tuning(mut self, t: MbTuning) -> Self {
        self.tuning = t;
        self
    }

    pub fn deps(&self) -> &MbDeps {
        &self.deps
    }

    pub fn get(&self, id: &str) -> Option<Arc<Record>> {
        lock(&self.bridges).get(id).cloned()
    }

    pub fn list_active(&self) -> Vec<Value> {
        let recs: Vec<_> = lock(&self.bridges).values().cloned().collect();
        recs.iter().map(|r| r.to_dict()).collect()
    }

    /// Terminal ids enrolled in a bridge that is not finished. `awaiting_human`
    /// counts: the sessions still hold the conversation.
    pub fn member_ids(&self) -> BTreeSet<String> {
        let recs: Vec<_> = lock(&self.bridges).values().cloned().collect();
        let mut ids = BTreeSet::new();
        for r in recs {
            if !is_terminal(&r.state()) {
                ids.extend(r.terminal_ids());
            }
        }
        ids
    }

    /// Remove every mailbox directory (graceful shutdown).
    pub fn shutdown_cleanup(&self) {
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }

    // ---- start

    /// Enrol one lead and N workers. `{ok:true, ...record}` or `{ok:false, error}`.
    pub async fn start(self: &Arc<Self>, lead_id: &str, worker_ids: &[String], topic: &str, max_rounds: i64, base_url: &str) -> Value {
        if worker_ids.is_empty() {
            return json!({"ok": false, "error": "At least one worker is required"});
        }
        if topic.trim().is_empty() {
            return json!({"ok": false, "error": "A topic/objective is required"});
        }
        if !(MIN_ROUNDS..=MAX_ROUNDS).contains(&max_rounds) {
            return json!({"ok": false, "error": format!("max_rounds must be between {MIN_ROUNDS} and {MAX_ROUNDS}")});
        }
        let mut all_ids: Vec<String> = vec![lead_id.to_string()];
        all_ids.extend(worker_ids.iter().cloned());
        let unique: BTreeSet<&String> = all_ids.iter().collect();
        if unique.len() != all_ids.len() {
            return json!({"ok": false, "error": "Duplicate terminal IDs among participants"});
        }
        // Validate every session BEFORE creating anything on disk.
        let mut sessions: HashMap<String, SessionInfo> = HashMap::new();
        for tid in &all_ids {
            match (self.deps.lookup)(tid) {
                Some(s) if s.alive => {
                    sessions.insert(tid.clone(), s);
                }
                _ => return json!({"ok": false, "error": format!("Session {} not found or dead", pyfmt::repr(tid))}),
            }
        }
        let mailbox_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let directory = self.root.join(format!("bridge-{mailbox_id}"));

        let mk = |handle: &str, tid: &str, role: &str| Participant {
            handle: handle.into(),
            terminal_id: tid.into(),
            name: sessions[tid].name.clone(),
            role: role.into(),
            done: false,
            posts: 0,
            nudges: 0,
            last_post_at: None,
        };
        let mut participants = vec![mk("lead", lead_id, "lead")];
        for (i, wid) in worker_ids.iter().enumerate() {
            participants.push(mk(&format!("w{}", i + 1), wid, "worker"));
        }
        let rec = Arc::new(Record {
            mailbox_id: mailbox_id.clone(),
            directory: directory.clone(),
            topic: topic.trim().to_string(),
            write: tokio::sync::Mutex::new(()),
            st: Mutex::new(RecState {
                participants,
                max_rounds,
                state: "active".into(),
                end_reason: None,
                seq: 0,
                rounds_used: 0,
                unacked: BTreeSet::new(),
                created_at: Instant::now(),
                paused_at: None,
                ended_at: None,
            }),
        });

        let (d2, mp) = (directory.clone(), rec.mailbox_path());
        let made = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&d2)?;
            std::fs::OpenOptions::new().create(true).append(true).open(&mp).map(|_| ())
        })
        .await;
        match made {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return json!({"ok": false, "error": format!("Could not create mailbox directory: {e}")}),
            Err(e) => return json!({"ok": false, "error": format!("Could not create mailbox directory: {e}")}),
        }

        // Write each participant's brief, then inject its pointer.
        let mut briefs: Vec<(String, PathBuf)> = Vec::new();
        let plist: Vec<Participant> = lock(&rec.st).participants.clone();
        for p in &plist {
            let path = directory.join(format!("brief-{}.md", p.handle));
            let text = {
                let st = lock(&rec.st);
                brief(&rec, &st, p, base_url)
            };
            let p2 = path.clone();
            let wrote = tokio::task::spawn_blocking(move || std::fs::write(&p2, text)).await;
            if let Ok(Err(e)) | Err(e) = wrote.map_err(std::io::Error::other) {
                self.discard(&rec).await;
                return json!({"ok": false, "error": format!("Could not write brief: {e}")});
            }
            briefs.push((p.handle.clone(), path));
        }
        lock(&self.bridges).insert(mailbox_id.clone(), rec.clone());
        tracing::info!(target: LOG, "[mailbox {mailbox_id}] Starting: lead={lead_id}, workers={:?}, max_rounds={max_rounds}, dir={}", worker_ids, directory.display());

        let results: Vec<bool> = futures_util::future::join_all(plist.iter().zip(&briefs).map(|(p, (h, path))| {
            let fut: BoxFut<bool> = (self.deps.paste)(p.terminal_id.clone(), kickoff_pointer(path, h));
            fut
        }))
        .await;
        for (p, ok) in plist.iter().zip(results) {
            if !ok {
                tracing::warn!(target: LOG, "[mailbox {mailbox_id}] Kickoff write failed for {} ({}) -- aborting", p.handle, p.name);
                let reason = format!("Kickoff write failed for session {}", pyfmt::repr(&p.name));
                self.end(&rec, "errored", Some(reason.clone())).await;
                return json!({"ok": false, "error": reason});
            }
        }
        self.ensure_background();
        let mut d = rec.to_dict();
        if let Value::Object(m) = &mut d {
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            out.append(m);
            return Value::Object(out);
        }
        d
    }

    // ---- post

    pub async fn post(&self, mailbox_id: &str, sender: &str, to: &str, body: &Value, ack: Option<i64>, done: bool) -> Outcome {
        let Some(rec) = self.get(mailbox_id) else { return fail(404, "Bridge not found".into()) };
        if !validate_handle(sender) {
            return fail(400, format!("Invalid sender handle {}", pyfmt::repr(sender)));
        }
        let handles: Vec<String> = lock(&rec.st).participants.iter().map(|p| p.handle.clone()).collect();
        if !handles.iter().any(|h| h == sender) {
            return fail(400, format!("Unknown sender handle {}", pyfmt::repr(sender)));
        }
        if to != "*" && !handles.iter().any(|h| h == to) {
            return fail(400, format!("Unknown recipient {}", pyfmt::repr(to)));
        }
        if to == sender {
            return fail(400, "Cannot address yourself".into());
        }
        let text = match body {
            Value::String(s) if !s.trim().is_empty() => s.clone(),
            _ => return fail(400, "body must be a non-empty string".into()),
        };

        let _w = rec.write.lock().await;
        let (seq, agreed, line, ended_reject) = {
            let mut st = lock(&rec.st);
            if is_terminal(&st.state) {
                let s = st.state.clone();
                (0, false, Value::Null, Some(Outcome { status: 409, body: json!({"ok": false, "error": format!("Bridge has ended ({s})"), "state": s}) }))
            } else if st.state == "awaiting_human" {
                (
                    0,
                    false,
                    Value::Null,
                    Some(Outcome {
                        status: 409,
                        body: json!({"ok": false,
                            "error": "Round cap reached \u{2014} the bridge is paused awaiting a human decision. Keep your watcher armed and wait for a 'resumed' control line.",
                            "state": st.state, "rounds_used": st.rounds_used, "max_rounds": st.max_rounds}),
                    }),
                )
            } else {
                // An ack for a seq the sender was never owed is ignored, not refused.
                if let Some(a) = ack {
                    st.unacked.remove(&(a, sender.to_string()));
                }
                st.seq += 1;
                st.rounds_used += 1;
                let seq = st.seq;
                let me_name;
                {
                    let me = st.participants.iter_mut().find(|p| p.handle == sender).expect("validated");
                    me.done = done; // recomputed per post: a substantive follow-up withdraws a done
                    me.posts += 1;
                    me.last_post_at = Some(Instant::now());
                    me_name = me.name.clone();
                }
                // Agreement is evaluated against what was outstanding BEFORE this post;
                // only a bridge that is still going puts the post's recipients on the hook
                // (otherwise the closing "agreed" message would itself need an ack, forever).
                let agreed = st.participants.iter().all(|p| p.done) && st.unacked.is_empty();
                if !agreed {
                    let recipients: Vec<String> =
                        if to == "*" { handles.iter().filter(|h| h.as_str() != sender).cloned().collect() } else { vec![to.to_string()] };
                    for h in recipients {
                        st.unacked.insert((seq, h));
                    }
                }
                let line = json!({"seq": seq, "ts": now_ts(), "type": "msg", "from": sender, "from_name": me_name,
                    "to": to, "ack": ack, "done": done, "body": text});
                (seq, agreed, line, None)
            }
        };
        if let Some(o) = ended_reject {
            return o;
        }
        let path = rec.mailbox_path();
        let l2 = line.clone();
        let appended = tokio::task::spawn_blocking(move || append_line(&path, &l2)).await;
        if let Ok(Err(e)) | Err(e) = appended.map_err(std::io::Error::other) {
            tracing::warn!(target: LOG, "[mailbox {mailbox_id}] Append failed: {e}");
            return fail(500, format!("Mailbox write failed: {e}"));
        }
        // Completion beats the cap.
        if agreed {
            self.end_locked(&rec, "ended_agreed", None).await;
        } else {
            let capped = {
                let st = lock(&rec.st);
                st.rounds_used >= st.max_rounds
            };
            if capped {
                self.pause(&rec).await;
            }
        }
        let st = lock(&rec.st);
        let owed: Vec<i64> = st.unacked.iter().filter(|(_, h)| h == sender).map(|(s, _)| *s).collect();
        Outcome {
            status: 200,
            body: json!({"ok": true, "seq": seq, "state": st.state, "rounds_used": st.rounds_used, "max_rounds": st.max_rounds, "unacked": owed}),
        }
    }

    // ---- pause / extend / end

    async fn pause(&self, rec: &Arc<Record>) {
        let (used, max) = {
            let mut st = lock(&rec.st);
            if st.state != "active" {
                return;
            }
            st.state = "awaiting_human".into();
            st.paused_at = Some(Instant::now());
            (st.rounds_used, st.max_rounds)
        };
        self.control(
            rec,
            "paused",
            &format!("Round cap reached ({used}/{max}). Stop posting. A human has been asked whether to grant more rounds. Keep your watcher armed."),
        )
        .await;
        tracing::info!(target: LOG, "[mailbox {}] Paused at round cap {max} -- awaiting human", rec.mailbox_id);
    }

    pub async fn extend(&self, mailbox_id: &str, additional: i64) -> Outcome {
        let Some(rec) = self.get(mailbox_id) else { return fail(404, "Bridge not found".into()) };
        if !(MIN_ROUNDS..=MAX_ROUNDS).contains(&additional) {
            return fail(400, format!("additional must be between {MIN_ROUNDS} and {MAX_ROUNDS}"));
        }
        let _w = rec.write.lock().await;
        let (was_paused, used, max) = {
            let mut st = lock(&rec.st);
            if is_terminal(&st.state) {
                let s = st.state.clone();
                return Outcome { status: 409, body: json!({"ok": false, "error": format!("Bridge has ended ({s})"), "state": s}) };
            }
            let was = st.state == "awaiting_human";
            st.max_rounds = (st.max_rounds + additional).min(MAX_ROUNDS);
            st.state = "active".into();
            st.paused_at = None;
            (was, st.rounds_used, st.max_rounds)
        };
        if was_paused {
            self.control(&rec, "resumed", &format!("{additional} more round(s) granted ({used}/{max} used). Continue where you left off.")).await;
        }
        tracing::info!(target: LOG, "[mailbox {mailbox_id}] Extended by {additional} -> max_rounds={max}");
        let mut body = json!({"ok": true});
        if let (Value::Object(b), Value::Object(mut d)) = (&mut body, rec.to_dict()) {
            b.append(&mut d);
        }
        Outcome { status: 200, body }
    }

    /// Append a server control line. NO `to` field on purpose: every watcher's
    /// filter matches `"type":"control"` unconditionally.
    async fn control(&self, rec: &Arc<Record>, event: &str, message: &str) {
        let line = {
            let mut st = lock(&rec.st);
            st.seq += 1;
            json!({"seq": st.seq, "ts": now_ts(), "type": "control", "event": event, "message": message})
        };
        let path = rec.mailbox_path();
        match tokio::task::spawn_blocking(move || append_line(&path, &line)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(target: LOG, "[mailbox {}] Could not append control line {event:?}: {e}", rec.mailbox_id),
            Err(e) => tracing::warn!(target: LOG, "[mailbox {}] control append task failed: {e}", rec.mailbox_id),
        }
    }

    /// Move a bridge to a terminal state, idempotently, holding the write lock.
    async fn end(&self, rec: &Arc<Record>, new_state: &str, reason: Option<String>) {
        let _w = rec.write.lock().await;
        self.end_locked(rec, new_state, reason).await;
    }

    /// The caller already holds `rec.write` (post ends the bridge from inside it).
    async fn end_locked(&self, rec: &Arc<Record>, new_state: &str, reason: Option<String>) {
        let (used, max) = {
            let mut st = lock(&rec.st);
            if is_terminal(&st.state) {
                return;
            }
            st.state = new_state.to_string();
            st.end_reason = reason.clone();
            st.ended_at = Some(Instant::now());
            (st.rounds_used, st.max_rounds)
        };
        let message = reason.clone().unwrap_or_else(|| format!("Bridge ended ({new_state}). Stop your watcher."));
        self.control(rec, "end", &message).await;
        tracing::info!(target: LOG, "[mailbox {}] Ended state={new_state} rounds={used}/{max} reason={reason:?}", rec.mailbox_id);
    }

    /// User-initiated stop. True if the bridge exists.
    pub async fn stop(&self, mailbox_id: &str, reason: Option<String>) -> bool {
        let Some(rec) = self.get(mailbox_id) else { return false };
        self.end(&rec, "ended_user", Some(reason.unwrap_or_else(|| "Stopped by the user.".into()))).await;
        true
    }

    async fn discard(&self, rec: &Arc<Record>) {
        lock(&self.bridges).shift_remove(&rec.mailbox_id);
        let d = rec.directory.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(d)).await;
    }

    // ---- background: watchdog + GC

    /// Start the repair watchdog and the GC loop (idempotent). Needs a runtime.
    pub fn ensure_background(self: &Arc<Self>) {
        let mut tasks = lock(&self.tasks);
        tasks.retain(|t| !t.is_finished());
        if tasks.is_empty() {
            let (a, b) = (self.clone(), self.clone());
            tasks.push(tokio::spawn(async move { a.gc_loop().await }));
            tasks.push(tokio::spawn(async move { b.watchdog_loop().await }));
        }
    }

    pub fn start_background(self: &Arc<Self>) {
        self.ensure_background();
    }

    /// One watchdog pass: enforce the human gate, end on a dead participant,
    /// nudge a stalled one. A REPAIR path, not the delivery path.
    pub async fn watchdog_pass(&self) {
        let now = Instant::now();
        let recs: Vec<_> = lock(&self.bridges).values().cloned().collect();
        for rec in recs {
            let (state, paused_at) = {
                let st = lock(&rec.st);
                (st.state.clone(), st.paused_at)
            };
            if state == "awaiting_human" {
                // >= not >: a zero gate (tests) can measure an elapsed 0.
                if paused_at.map(|p| now.duration_since(p) >= self.tuning.human_gate_max).unwrap_or(false) {
                    let mins = self.tuning.human_gate_max.as_secs() / 60;
                    self.end(&rec, "ended_capped", Some(format!("Round cap reached and no one granted more rounds within {mins} minutes."))).await;
                }
                continue;
            }
            if state != "active" {
                continue;
            }
            let plist: Vec<Participant> = lock(&rec.st).participants.clone();
            let mut dead = None;
            for p in &plist {
                match (self.deps.lookup)(&p.terminal_id) {
                    Some(s) if s.alive => {}
                    _ => {
                        dead = Some(p.name.clone());
                        break;
                    }
                }
            }
            if let Some(name) = dead {
                // A dead participant is fatal: the rest would wait on an ack that can never arrive.
                self.end(&rec, "errored", Some(format!("Session \"{name}\" is no longer running."))).await;
            } else {
                self.nudge_stalled(&rec, now).await;
            }
        }
    }

    async fn nudge_stalled(&self, rec: &Arc<Record>, now: Instant) {
        let plist: Vec<Participant> = lock(&rec.st).participants.clone();
        for p in plist {
            let owed = rec.unacked_for(&p.handle);
            if owed.is_empty() || p.nudges >= self.tuning.max_nudges {
                continue;
            }
            match (self.deps.lookup)(&p.terminal_id) {
                Some(s) if s.state == "idle" => {}
                _ => continue, // busy means it is working on the reply
            }
            let since = now.duration_since(p.last_post_at.unwrap_or_else(|| lock(&rec.st).created_at));
            if since < self.tuning.nudge_after {
                continue;
            }
            let nudges = {
                let mut st = lock(&rec.st);
                let me = st.participants.iter_mut().find(|x| x.handle == p.handle).expect("participant");
                me.nudges += 1;
                me.last_post_at = Some(now);
                me.nudges
            };
            tracing::info!(target: LOG, "[mailbox {}] Nudging {} ({}) -- {} unacked, nudge {}/{}", rec.mailbox_id, p.handle, p.name, owed.len(), nudges, self.tuning.max_nudges);
            let seqs = owed.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
            let text = format!(
                "[PEER BRIDGE] You have unread message(s) (seq {seqs}) in {}. Your watcher may not be armed \u{2014} re-read the brief at {} and re-arm it, then reply.",
                rec.mailbox_path().display(),
                rec.directory.join(format!("brief-{}.md", p.handle)).display()
            );
            (self.deps.paste)(p.terminal_id.clone(), text).await;
        }
    }

    async fn watchdog_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(self.tuning.watchdog_interval).await;
            self.watchdog_pass().await;
        }
    }

    /// One GC pass: drop terminal records and their directories after the TTL.
    pub async fn gc_pass(&self) {
        let now = Instant::now();
        let expired: Vec<Arc<Record>> = lock(&self.bridges)
            .values()
            .filter(|r| {
                let st = lock(&r.st);
                is_terminal(&st.state) && st.ended_at.map(|e| now.duration_since(e) > self.tuning.record_ttl).unwrap_or(false)
            })
            .cloned()
            .collect();
        for r in expired {
            lock(&self.bridges).shift_remove(&r.mailbox_id);
            let d = r.directory.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(d)).await;
            tracing::debug!(target: LOG, "[mailbox GC] Removed expired bridge {}", r.mailbox_id);
        }
    }

    async fn gc_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(self.tuning.gc_interval).await;
            self.gc_pass().await;
        }
    }
}

// ------------------------------------------------------------------ HTTP

/// A spend-guardrail hook: `scope` ("bridges") -> `Some((error text, spend payload))`
/// to refuse. Wire as
/// `Arc::new(move |scope| guard.check_start(scope).map(|s| (spend::spend_error_text(&s), s)))`.
pub type SpendHook = Arc<dyn Fn(&str) -> Option<(String, Value)> + Send + Sync>;

pub struct MailboxApi {
    mgr: Arc<MailboxManager>,
    base_url: String,
    spend: Option<SpendHook>,
}

impl MailboxApi {
    pub fn new(mgr: Arc<PtyManager>) -> MailboxApi {
        let base_url = format!("http://127.0.0.1:{}", mgr.port);
        MailboxApi { mgr: Arc::new(MailboxManager::new(MbDeps::production(mgr))), base_url, spend: None }
    }

    pub fn with_manager(mgr: Arc<MailboxManager>, base_url: &str) -> MailboxApi {
        MailboxApi { mgr, base_url: base_url.to_string(), spend: None }
    }

    pub fn with_spend_hook(mut self, h: SpendHook) -> Self {
        self.spend = Some(h);
        self
    }

    pub fn manager(&self) -> &Arc<MailboxManager> {
        &self.mgr
    }

    pub fn start_background(&self) {
        self.mgr.start_background();
    }

    /// `_bridge_busy_ids`: the ONE conflict guard across bridge generations.
    pub fn busy_ids(&self) -> BTreeSet<String> {
        self.mgr.member_ids()
    }
}

pub fn router(api: Arc<MailboxApi>) -> Router {
    Router::new()
        .route("/api/bridge/manual", post(bridge_manual))
        .route("/api/bridge/mailbox", post(mailbox_start))
        .route("/api/bridge/mb", get(mailbox_list))
        .route("/api/bridge/mb/{mailbox_id}", delete(mailbox_stop))
        .route("/api/bridge/mb/{mailbox_id}/post", post(mailbox_post))
        .route("/api/bridge/mb/{mailbox_id}/extend", post(mailbox_extend))
        .route("/api/bridge/mb/{mailbox_id}/transcript", get(mailbox_transcript))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

type Api = State<Arc<MailboxApi>>;

fn ok_false(status: u16, msg: &str) -> Response {
    json_resp(status, json!({"ok": false, "error": msg}))
}

/// Python's bare `await request.json()` 500s on a bad body; this answers a deliberate 400.
fn object_body(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(ok_false(400, "request body must be a JSON object")),
    }
}

fn s_or(m: &Map<String, Value>, k: &str) -> String {
    match m.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(v) => pyfmt::to_str(v),
    }
}

async fn bridge_manual(State(api): Api, body: Bytes) -> Response {
    let b = match object_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (from_id, to_id, message) = (s_or(&b, "from_terminal_id"), s_or(&b, "to_terminal_id"), s_or(&b, "message"));
    let prefix = match b.get("prefix") {
        None | Some(Value::Null) => None,
        Some(v) => Some(pyfmt::to_str(v)),
    };
    if from_id.is_empty() || to_id.is_empty() || message.is_empty() {
        return ok_false(400, "from_terminal_id, to_terminal_id, message required");
    }
    if from_id == to_id {
        return ok_false(400, "Cannot bridge a session to itself");
    }
    let busy = api.busy_ids();
    if busy.contains(&from_id) || busy.contains(&to_id) {
        return ok_false(409, "One or both sessions already in an active bridge");
    }
    let result = relay::start_manual(api.mgr.deps(), &from_id, &to_id, &message, prefix.as_deref()).await;
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    json_resp(if ok { 200 } else { 400 }, result)
}

async fn mailbox_start(State(api): Api, body: Bytes) -> Response {
    let b = match object_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let lead_v = b.get("lead_id").cloned().unwrap_or_else(|| json!(""));
    let workers_v = b.get("worker_ids").cloned().unwrap_or_else(|| json!([]));
    let topic_v = if pyfmt::truthy(b.get("topic")) { b.get("topic").cloned() } else { b.get("kickoff_prompt").cloned() };
    let max_rounds = match b.get("max_rounds") {
        None => 12,
        Some(v) => match pyfmt::to_int(v) {
            Some(n) => n,
            None => return ok_false(400, "max_rounds must be an integer"),
        },
    };
    let topic = match &topic_v {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    if !pyfmt::truthy(Some(&lead_v)) || !pyfmt::truthy(Some(&workers_v)) || topic.is_empty() {
        return ok_false(400, "lead_id, worker_ids, topic required");
    }
    let worker_ids: Vec<String> = match &workers_v {
        Value::Array(a) if a.iter().all(Value::is_string) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => return ok_false(400, "worker_ids must be a list of strings"),
    };
    if worker_ids.len() > 7 {
        return ok_false(400, "Maximum 7 workers per bridge");
    }
    let lead_id = pyfmt::to_str(&lead_v);
    let busy = api.busy_ids();
    let mut requested: BTreeSet<String> = worker_ids.iter().cloned().collect();
    requested.insert(lead_id.clone());
    let overlap: Vec<String> = requested.intersection(&busy).cloned().collect();
    if !overlap.is_empty() {
        return ok_false(409, &format!("Sessions already in an active bridge: {}", pyfmt::repr_list(&overlap)));
    }
    if let Some(hook) = &api.spend {
        if let Some((text, spend)) = hook("bridges") {
            return json_resp(409, json!({"ok": false, "error": text, "spend": spend}));
        }
    }
    let result = api.mgr.start(&lead_id, &worker_ids, &topic, max_rounds, &api.base_url).await;
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    json_resp(if ok { 200 } else { 400 }, result)
}

async fn mailbox_post(State(api): Api, UrlPath(mailbox_id): UrlPath<String>, body: Bytes) -> Response {
    let b = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return ok_false(400, "Body must be a JSON object"),
        Err(_) => return ok_false(400, "Body must be valid JSON"),
    };
    let ack = match b.get("ack") {
        None | Some(Value::Null) => None,
        Some(v) => match pyfmt::to_int(v) {
            Some(n) => Some(n),
            None => return ok_false(400, "ack must be an integer or null"),
        },
    };
    let sender = b.get("from").map(pyfmt::to_str).unwrap_or_default();
    let to = b.get("to").map(pyfmt::to_str).unwrap_or_default();
    let text = b.get("body").cloned().unwrap_or_else(|| json!(""));
    let done = pyfmt::truthy(b.get("done"));
    let o = api.mgr.post(&mailbox_id, &sender, &to, &text, ack, done).await;
    json_resp(o.status, o.body)
}

async fn mailbox_extend(State(api): Api, UrlPath(mailbox_id): UrlPath<String>, body: Bytes) -> Response {
    let b = match object_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let additional = match b.get("additional") {
        None => 0,
        Some(v) => match pyfmt::to_int(v) {
            Some(n) => n,
            None => return ok_false(400, "additional must be an integer"),
        },
    };
    let o = api.mgr.extend(&mailbox_id, additional).await;
    json_resp(o.status, o.body)
}

async fn mailbox_transcript(State(api): Api, UrlPath(mailbox_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let limit = match crate::agents::q_int(&q, "limit", Some(200)) {
        Ok(v) => v.unwrap_or(200),
        Err(r) => return r,
    };
    let Some(rec) = api.mgr.get(&mailbox_id) else { return ok_false(404, "Bridge not found") };
    let limit = limit.clamp(1, 1000) as usize;
    let r2 = rec.clone();
    let messages = tokio::task::spawn_blocking(move || read_mailbox(&r2, Some(limit))).await.unwrap_or_default();
    let mut body = json!({"ok": true});
    if let (Value::Object(b), Value::Object(mut d)) = (&mut body, rec.to_dict()) {
        b.append(&mut d);
        b.insert("messages".into(), Value::Array(messages));
    }
    json_resp(200, body)
}

async fn mailbox_stop(State(api): Api, UrlPath(mailbox_id): UrlPath<String>) -> Response {
    if api.mgr.stop(&mailbox_id, None).await {
        json_resp(200, json!({"ok": true}))
    } else {
        ok_false(404, "Bridge not found")
    }
}

async fn mailbox_list(State(api): Api) -> Response {
    json_resp(200, json!({"bridges": api.mgr.list_active()}))
}
