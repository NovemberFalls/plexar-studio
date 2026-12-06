//! Ports of `web/tests/test_mailbox_bridge.py`, `test_mailbox_endpoints.py` and
//! the `/api/bridge/manual` half of `test_bridge_endpoints.py`.

use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

type Sessions = Arc<Mutex<HashMap<String, SessionInfo>>>;
type Writes = Arc<Mutex<Vec<(String, String)>>>;

struct Fx {
    mgr: Arc<MailboxManager>,
    sessions: Sessions,
    writes: Writes,
    fail_for: Arc<Mutex<Option<String>>>,
    idle_ok: Arc<Mutex<bool>>,
    dir: tempfile::TempDir,
}

fn deps(sessions: Sessions, writes: Writes, fail_for: Arc<Mutex<Option<String>>>, idle_ok: Arc<Mutex<bool>>) -> MbDeps {
    let s = sessions;
    let lookup: LookupFn = Arc::new(move |id| s.lock().unwrap().get(id).cloned());
    let w = writes;
    let paste: PasteFn = Arc::new(move |id, text| {
        let ok = fail_for.lock().unwrap().as_deref() != Some(id.as_str());
        w.lock().unwrap().push((id, text));
        Box::pin(async move { ok })
    });
    let idle: IdleFn = Arc::new(move |_, _| {
        let v = *idle_ok.lock().unwrap();
        Box::pin(async move { v })
    });
    MbDeps { lookup, paste, idle }
}

fn fx_with(tuning: MbTuning) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    for (id, name) in [("t-lead", "Alpha"), ("t-w1", "Beta"), ("t-w2", "Gamma")] {
        sessions.lock().unwrap().insert(id.into(), SessionInfo { name: name.into(), alive: true, state: "idle".into() });
    }
    let writes: Writes = Arc::new(Mutex::new(Vec::new()));
    let fail_for = Arc::new(Mutex::new(None));
    let idle_ok = Arc::new(Mutex::new(true));
    let d = deps(sessions.clone(), writes.clone(), fail_for.clone(), idle_ok.clone());
    let mgr = Arc::new(MailboxManager::with_root(d, dir.path().to_path_buf()).with_tuning(tuning));
    Fx { mgr, sessions, writes, fail_for, idle_ok, dir }
}

fn fx() -> Fx {
    fx_with(MbTuning::default())
}

async fn start(f: &Fx, workers: &[&str], rounds: i64) -> String {
    let ws: Vec<String> = workers.iter().map(|s| s.to_string()).collect();
    let r = f.mgr.start("t-lead", &ws, "Ship the thing.", rounds, "http://127.0.0.1:8520").await;
    assert_eq!(r["ok"], true, "{r}");
    r["mailbox_id"].as_str().unwrap().to_string()
}

fn lines(f: &Fx, id: &str) -> Vec<Value> {
    let rec = f.mgr.get(id).unwrap();
    std::fs::read_to_string(rec.mailbox_path()).unwrap().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

async fn post(f: &Fx, id: &str, from: &str, to: &str, body: &str, ack: Option<i64>, done: bool) -> Outcome {
    f.mgr.post(id, from, to, &json!(body), ack, done).await
}

// ---- start

#[tokio::test]
async fn start_creates_mailbox_and_briefs() {
    let f = fx();
    let id = start(&f, &["t-w1", "t-w2"], 12).await;
    let rec = f.mgr.get(&id).unwrap();
    assert!(rec.mailbox_path().exists());
    let handles: Vec<_> = lock(&rec.st).participants.iter().map(|p| p.handle.clone()).collect();
    assert_eq!(handles, ["lead", "w1", "w2"]);
    for h in ["lead", "w1", "w2"] {
        assert!(rec.directory.join(format!("brief-{h}.md")).exists());
    }
    assert!(rec.directory.starts_with(f.dir.path()));
}

#[tokio::test]
async fn kickoff_is_one_tiny_write_per_session() {
    let f = fx();
    start(&f, &["t-w1", "t-w2"], 12).await;
    let w = f.writes.lock().unwrap();
    assert_eq!(w.len(), 3);
    for (_, text) in w.iter() {
        assert!(text.len() < 512, "{} bytes", text.len());
        assert!(text.contains("PEER BRIDGE"));
    }
}

#[tokio::test]
async fn brief_monitor_filter_matches_broadcast_and_control_and_the_real_lines() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    let rec = f.mgr.get(&id).unwrap();
    let brief = std::fs::read_to_string(rec.directory.join("brief-w1.md")).unwrap();
    let cmd = monitor_command(&rec.mailbox_path(), "w1");
    assert!(brief.contains(&cmd));
    assert!(cmd.contains("--line-buffered"));
    assert!(cmd.contains("\"to\":\"(w1|\\*)\""));
    assert!(cmd.contains("\"type\":\"control\""));
    // The filter must actually match what the server writes (compact JSON).
    post(&f, &id, "lead", "w1", "hello", None, false).await;
    post(&f, &id, "lead", "*", "all", None, false).await;
    f.mgr.stop(&id, None).await;
    let text = std::fs::read_to_string(rec.mailbox_path()).unwrap();
    let re = Regex::new(r#""to":"(w1|\*)"|"type":"control""#).unwrap();
    assert_eq!(text.lines().filter(|l| re.is_match(l)).count(), 3, "{text}");
    // Sections of the brief that the protocol depends on.
    assert!(brief.contains("You are a **WORKER**"));
    assert!(brief.contains("Ship the thing."));
    assert!(brief.contains("curl -sS -X POST http://127.0.0.1:8520/api/bridge/mb/"));
    assert!(brief.contains("0/12 rounds used"));
    assert!(!brief.contains("@HANDLE@") && !brief.contains("@TOPIC@") && !brief.contains("@SNIPPET@"));
}

#[tokio::test]
async fn start_validates_before_touching_disk() {
    let f = fx();
    f.sessions.lock().unwrap().get_mut("t-w1").unwrap().alive = false;
    let r = f.mgr.start("t-lead", &["t-w1".to_string()], "x", 12, "http://h").await;
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("not found or dead"));
    assert_eq!(std::fs::read_dir(f.dir.path()).unwrap().count(), 0, "nothing created on disk");
    let dup = f.mgr.start("t-lead", &["t-lead".to_string()], "x", 12, "http://h").await;
    assert_eq!(dup["error"], "Duplicate terminal IDs among participants");
    let none = f.mgr.start("t-lead", &[], "x", 12, "http://h").await;
    assert_eq!(none["error"], "At least one worker is required");
    let blank = f.mgr.start("t-lead", &["t-w2".to_string()], "  ", 12, "http://h").await;
    assert_eq!(blank["error"], "A topic/objective is required");
    let rounds = f.mgr.start("t-lead", &["t-w2".to_string()], "x", 0, "http://h").await;
    assert_eq!(rounds["error"], "max_rounds must be between 1 and 200");
}

#[tokio::test]
async fn failed_kickoff_ends_the_bridge() {
    let f = fx();
    *f.fail_for.lock().unwrap() = Some("t-w1".into());
    let r = f.mgr.start("t-lead", &["t-w1".to_string()], "x", 12, "http://h").await;
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("Beta"));
    // A half-enrolled bridge must not hold its sessions hostage.
    assert!(f.mgr.member_ids().is_empty());
}

// ---- posting

#[tokio::test]
async fn post_appends_and_costs_no_pty_write() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    f.writes.lock().unwrap().clear();
    let o = post(&f, &id, "lead", "w1", "Do the thing.", None, false).await;
    assert_eq!(o.status, 200);
    assert_eq!(o.body["seq"], 1);
    assert_eq!(o.body["state"], "active");
    assert!(f.writes.lock().unwrap().is_empty(), "the entire thesis of this design");
    let last = lines(&f, &id).pop().unwrap();
    assert_eq!((last["from"].as_str(), last["to"].as_str(), last["body"].as_str()), (Some("lead"), Some("w1"), Some("Do the thing.")));
    assert_eq!(last["type"], "msg");
    assert_eq!(last["from_name"], "Alpha");
    assert!(last["ack"].is_null());
    assert_eq!(last["done"], false);
    assert!(last["ts"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn broadcast_owes_every_worker_an_ack() {
    let f = fx();
    let id = start(&f, &["t-w1", "t-w2"], 12).await;
    post(&f, &id, "lead", "*", "Both of you, start.", None, false).await;
    let rec = f.mgr.get(&id).unwrap();
    assert_eq!(rec.unacked_for("w1"), [1]);
    assert_eq!(rec.unacked_for("w2"), [1]);
    assert!(rec.unacked_for("lead").is_empty());
}

#[tokio::test]
async fn ack_clears_only_the_senders_debt() {
    let f = fx();
    let id = start(&f, &["t-w1", "t-w2"], 12).await;
    post(&f, &id, "lead", "*", "Both of you, start.", None, false).await;
    let o = post(&f, &id, "w1", "lead", "On it.", Some(1), false).await;
    let rec = f.mgr.get(&id).unwrap();
    assert!(rec.unacked_for("w1").is_empty());
    assert_eq!(rec.unacked_for("w2"), [1]);
    assert_eq!(o.body["unacked"], json!([]));
    // The reply itself is owed an ack by the lead; the post response lists the SENDER's debts only.
    assert_eq!(rec.unacked_for("lead"), [2]);
}

#[tokio::test]
async fn post_rejects_unknown_and_self_addressed() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    let st = |o: Outcome| o.status;
    assert_eq!(st(post(&f, &id, "nobody", "w1", "hi", None, false).await), 400);
    assert_eq!(st(post(&f, &id, "lead", "w9", "hi", None, false).await), 400);
    assert_eq!(st(post(&f, &id, "lead", "lead", "hi", None, false).await), 400);
    assert_eq!(st(post(&f, &id, "lead", "w1", "   ", None, false).await), 400);
    assert_eq!(st(post(&f, "no-such-bridge", "lead", "w1", "hi", None, false).await), 404);
    let non_str = f.mgr.post(&id, "lead", "w1", &json!(5), None, false).await;
    assert_eq!(non_str.body["error"], "body must be a non-empty string");
    let bad = post(&f, &id, "w1|.*", "lead", "hi", None, false).await;
    assert_eq!(bad.body["error"], "Invalid sender handle 'w1|.*'");
    assert_eq!(post(&f, &id, "nobody", "w1", "hi", None, false).await.body["error"], "Unknown sender handle 'nobody'");
    assert_eq!(post(&f, &id, "lead", "w9", "hi", None, false).await.body["error"], "Unknown recipient 'w9'");
}

// ---- done semantics

#[tokio::test]
async fn one_side_declaring_done_does_not_end_the_bridge() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "Do the thing.", None, false).await;
    let o = post(&f, &id, "w1", "lead", "Finished my part.", Some(1), true).await;
    assert_eq!(o.body["state"], "active");
    assert_eq!(f.mgr.get(&id).unwrap().state(), "active");
}

#[tokio::test]
async fn bridge_ends_when_all_done_and_nothing_unacked() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "Do the thing.", None, false).await;
    post(&f, &id, "w1", "lead", "Done my part.", Some(1), true).await;
    let o = post(&f, &id, "lead", "w1", "Agreed, we're finished.", Some(2), true).await;
    assert_eq!(o.body["state"], "ended_agreed");
    assert_eq!(f.mgr.get(&id).unwrap().state(), "ended_agreed");
    let last = lines(&f, &id).pop().unwrap();
    assert_eq!((last["type"].as_str(), last["event"].as_str()), (Some("control"), Some("end")));
    assert!(last.get("to").is_none());
    assert!(f.mgr.member_ids().is_empty());
}

#[tokio::test]
async fn unacked_message_blocks_completion() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "Do the thing.", None, true).await;
    // w1 says done but never acks seq 1, and its own message is unacked.
    let o = post(&f, &id, "w1", "lead", "One question first...", None, true).await;
    assert_eq!(o.body["state"], "active");
    let rec = f.mgr.get(&id).unwrap();
    assert!(lock(&rec.st).participants.iter().all(|p| p.done));
    assert!(!lock(&rec.st).unacked.is_empty());
}

#[tokio::test]
async fn posting_again_withdraws_a_done_declaration() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "Go.", None, false).await;
    post(&f, &id, "w1", "lead", "Done.", Some(1), true).await;
    let done = |f: &Fx, id: &str| lock(&f.mgr.get(id).unwrap().st).participants[1].done;
    assert!(done(&f, &id));
    post(&f, &id, "w1", "lead", "Actually, one more thing.", None, false).await;
    assert!(!done(&f, &id));
    assert_eq!(f.mgr.get(&id).unwrap().state(), "active");
}

// ---- round cap

#[tokio::test]
async fn round_cap_pauses_instead_of_ending() {
    let f = fx();
    let id = start(&f, &["t-w1"], 2).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    let o = post(&f, &id, "w1", "lead", "Two.", Some(1), false).await;
    assert_eq!(o.body["state"], "awaiting_human");
    let rec = f.mgr.get(&id).unwrap();
    assert_eq!(rec.state(), "awaiting_human");
    assert!(rec.terminal_ids().is_subset(&f.mgr.member_ids()), "still enrolled");
    let control = lines(&f, &id).pop().unwrap();
    assert_eq!((control["type"].as_str(), control["event"].as_str()), (Some("control"), Some("paused")));
    assert!(control.get("to").is_none(), "every watcher sees it, addressed to nobody");
}

#[tokio::test]
async fn posting_while_paused_is_refused_with_409() {
    let f = fx();
    let id = start(&f, &["t-w1"], 1).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    let o = post(&f, &id, "w1", "lead", "Two.", Some(1), false).await;
    assert_eq!(o.status, 409);
    assert_eq!(o.body["ok"], false);
    assert!(o.body["error"].as_str().unwrap().contains("awaiting a human"));
    assert_eq!(o.body["state"], "awaiting_human");
    assert_eq!((o.body["rounds_used"].as_i64(), o.body["max_rounds"].as_i64()), (Some(1), Some(1)));
    assert!(o.body.get("status").is_none(), "popped, not leaked into the body");
}

#[tokio::test]
async fn extend_resumes_the_same_conversation() {
    let f = fx();
    let id = start(&f, &["t-w1"], 1).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    assert_eq!(f.mgr.get(&id).unwrap().state(), "awaiting_human");
    let r = f.mgr.extend(&id, 4).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["ok"], true);
    assert_eq!(r.body["state"], "active");
    assert_eq!(r.body["max_rounds"], 5);
    assert_eq!(lines(&f, &id).pop().unwrap()["event"], "resumed");
    let posted = post(&f, &id, "w1", "lead", "Two.", Some(1), false).await;
    assert_eq!(posted.status, 200);
    assert!(posted.body["seq"].as_i64().unwrap() > 1, "same mailbox, seq continues");
}

#[tokio::test]
async fn completion_beats_the_cap() {
    let f = fx();
    let id = start(&f, &["t-w1"], 2).await;
    post(&f, &id, "lead", "w1", "Go.", None, true).await;
    let o = post(&f, &id, "w1", "lead", "Done.", Some(1), true).await;
    assert_eq!(o.body["state"], "ended_agreed");
}

#[tokio::test]
async fn extend_refused_after_end_and_validated() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    assert_eq!(f.mgr.extend(&id, 0).await.status, 400);
    assert_eq!(f.mgr.extend(&id, 10_000).await.status, 400);
    assert_eq!(f.mgr.extend("nope", 4).await.status, 404);
    // Extending while active only raises the ceiling and writes no control line.
    let before = lines(&f, &id).len();
    let r = f.mgr.extend(&id, 300 - 100).await;
    assert_eq!(r.body["max_rounds"], 200, "capped at MAX_ROUNDS");
    assert_eq!(lines(&f, &id).len(), before);
    f.mgr.stop(&id, None).await;
    let r = f.mgr.extend(&id, 4).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.body["error"], "Bridge has ended (ended_user)");
}

#[tokio::test]
async fn cap_is_not_overshot_by_simultaneous_posts() {
    let f = fx();
    let id = start(&f, &["t-w1", "t-w2"], 3).await;
    let bodies: Vec<String> = (0..8).map(|i| format!("burst {i}")).collect();
    let futs: Vec<_> = bodies.iter().map(|b| post(&f, &id, "lead", "*", b, None, false)).collect();
    let results = futures_util::future::join_all(futs).await;
    let accepted: Vec<_> = results.iter().filter(|o| o.status == 200).collect();
    assert_eq!(accepted.len(), 3);
    assert_eq!(lock(&f.mgr.get(&id).unwrap().st).rounds_used, 3);
    let mut seqs: Vec<i64> = accepted.iter().map(|o| o.body["seq"].as_i64().unwrap()).collect();
    seqs.sort();
    assert_eq!(seqs, [1, 2, 3]);
}

// ---- stop / lifecycle

#[tokio::test]
async fn stop_ends_and_releases_the_sessions() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    assert_eq!(f.mgr.member_ids(), BTreeSet::from(["t-lead".to_string(), "t-w1".to_string()]));
    assert!(f.mgr.stop(&id, None).await);
    assert_eq!(f.mgr.get(&id).unwrap().state(), "ended_user");
    assert!(f.mgr.member_ids().is_empty());
    let last = lines(&f, &id).pop().unwrap();
    assert_eq!(last["event"], "end");
    assert_eq!(last["message"], "Stopped by the user.");
    assert_eq!(lock(&f.mgr.get(&id).unwrap().st).end_reason.as_deref(), Some("Stopped by the user."));
}

#[tokio::test]
async fn stop_is_idempotent_and_reports_unknown() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    assert!(f.mgr.stop(&id, None).await);
    let n = lines(&f, &id).len();
    assert!(f.mgr.stop(&id, None).await);
    assert_eq!(lines(&f, &id).len(), n, "no second end line");
    assert!(!f.mgr.stop("no-such-bridge", None).await);
}

#[tokio::test]
async fn paused_bridge_still_holds_its_sessions() {
    let f = fx();
    let id = start(&f, &["t-w1"], 1).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    assert_eq!(f.mgr.get(&id).unwrap().state(), "awaiting_human");
    assert_eq!(f.mgr.member_ids(), BTreeSet::from(["t-lead".to_string(), "t-w1".to_string()]));
}

#[tokio::test]
async fn dead_participant_ends_the_bridge() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    f.sessions.lock().unwrap().get_mut("t-w1").unwrap().alive = false;
    f.mgr.watchdog_pass().await;
    let rec = f.mgr.get(&id).unwrap();
    assert_eq!(rec.state(), "errored");
    assert!(lock(&rec.st).end_reason.clone().unwrap().contains("Beta"));
}

#[tokio::test]
async fn human_gate_expires_a_pause_that_nobody_answers() {
    let f = fx_with(MbTuning { human_gate_max: Duration::ZERO, ..MbTuning::default() });
    let id = start(&f, &["t-w1"], 1).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    assert_eq!(f.mgr.get(&id).unwrap().state(), "awaiting_human");
    f.mgr.watchdog_pass().await;
    assert_eq!(f.mgr.get(&id).unwrap().state(), "ended_capped");
}

#[tokio::test]
async fn watchdog_nudges_an_idle_participant_with_debt_at_most_twice() {
    let f = fx_with(MbTuning { nudge_after: Duration::ZERO, ..MbTuning::default() });
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "Please do it.", None, false).await;
    f.writes.lock().unwrap().clear();
    // A busy session is left alone.
    f.sessions.lock().unwrap().get_mut("t-w1").unwrap().state = "busy".into();
    f.mgr.watchdog_pass().await;
    assert!(f.writes.lock().unwrap().is_empty());
    f.sessions.lock().unwrap().get_mut("t-w1").unwrap().state = "idle".into();
    for _ in 0..4 {
        f.mgr.watchdog_pass().await;
    }
    let w = f.writes.lock().unwrap();
    assert_eq!(w.len(), 2, "capped at max_nudges");
    assert!(w.iter().all(|(t, text)| t == "t-w1" && text.contains("seq 1") && text.contains("brief-w1.md")));
}

#[tokio::test]
async fn gc_drops_expired_records_and_their_directory() {
    let f = fx_with(MbTuning { record_ttl: Duration::ZERO, ..MbTuning::default() });
    let id = start(&f, &["t-w1"], 12).await;
    let dir = f.mgr.get(&id).unwrap().directory.clone();
    f.mgr.gc_pass().await;
    assert!(f.mgr.get(&id).is_some(), "a live bridge is never collected");
    f.mgr.stop(&id, None).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    f.mgr.gc_pass().await;
    assert!(f.mgr.get(&id).is_none());
    assert!(!dir.exists());
}

// ---- transcript

#[tokio::test]
async fn transcript_skips_a_malformed_line_rather_than_failing() {
    use std::io::Write;
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "One.", None, false).await;
    let rec = f.mgr.get(&id).unwrap();
    writeln!(std::fs::OpenOptions::new().append(true).open(rec.mailbox_path()).unwrap(), "{{not json").unwrap();
    post(&f, &id, "w1", "lead", "Two.", Some(1), false).await;
    let bodies: Vec<_> = read_mailbox(&rec, None).iter().filter(|m| m["type"] == "msg").map(|m| m["body"].as_str().unwrap().to_string()).collect();
    assert_eq!(bodies, ["One.", "Two."]);
    assert_eq!(read_mailbox(&rec, Some(1)).len(), 1);
}

#[test]
fn handle_validation_rejects_regex_metacharacters() {
    for ok in ["w1", "lead"] {
        assert!(validate_handle(ok));
    }
    for bad in ["w1|.*", "w1\"", "", "1w", "W1", "abcdefghijklmnopq"] {
        assert!(!validate_handle(bad), "{bad}");
    }
}

#[tokio::test]
async fn unicode_bodies_are_written_raw_not_escaped() {
    let f = fx();
    let id = start(&f, &["t-w1"], 12).await;
    post(&f, &id, "lead", "w1", "caf\u{e9} \u{2014} ok", None, false).await;
    let text = std::fs::read_to_string(f.mgr.get(&id).unwrap().mailbox_path()).unwrap();
    assert!(text.contains("caf\u{e9} \u{2014} ok"), "ensure_ascii=False");
    assert!(text.ends_with('\n'));
}

// ---- endpoints (real manager behind the router)

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    call_raw(app, method, path, body.map(|v| v.to_string().into_bytes())).await
}

async fn call_raw(app: &Router, method: &str, path: &str, body: Option<Vec<u8>>) -> (u16, Value) {
    let b = Request::builder().method(method).uri(path).header("host", "127.0.0.1:8520");
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v)).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn app(f: &Fx) -> Router {
    router(Arc::new(MailboxApi::with_manager(f.mgr.clone(), "http://127.0.0.1:8520")))
}

#[tokio::test]
async fn endpoint_start_happy_path_and_validation() {
    let f = fx();
    let a = app(&f);
    let (st, body) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t-lead", "worker_ids": ["t-w1", "t-w2"], "topic": "Refactor", "max_rounds": 20}))).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["kind"], "mailbox");
    assert_eq!(body["max_rounds"], 20);
    assert_eq!(body["lead_id"], "t-lead");
    assert_eq!(body["worker_ids"], json!(["t-w1", "t-w2"]));
    assert_eq!(body["participants"][1]["handle"], "w1");
    let first_key = body.as_object().unwrap().keys().next().unwrap().clone();
    assert_eq!(first_key, "ok");
    for payload in [
        json!({"worker_ids": ["t-w1"], "topic": "x"}),
        json!({"lead_id": "t-lead", "topic": "x"}),
        json!({"lead_id": "t-lead", "worker_ids": ["t-w1"]}),
        json!({"lead_id": "t-lead", "worker_ids": [], "topic": "x"}),
    ] {
        // These all overlap nothing busy (the first bridge holds t-lead only for the last 2).
        let (st, _) = call(&a, "POST", "/api/bridge/mailbox", Some(payload)).await;
        assert_eq!(st, 400);
    }
}

#[tokio::test]
async fn endpoint_start_rejects_non_string_workers_bad_rounds_and_big_bridges() {
    let f = fx();
    let a = app(&f);
    let (st, b) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t1", "worker_ids": [1, 2], "topic": "x"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("worker_ids must be a list of strings")));
    let (st, b) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t1", "worker_ids": ["t2"], "topic": "x", "max_rounds": "many"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("max_rounds must be an integer")));
    let many: Vec<String> = (2..11).map(|i| format!("t{i}")).collect();
    let (st, b) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t1", "worker_ids": many, "topic": "x"}))).await;
    assert_eq!(st, 400);
    assert!(b["error"].as_str().unwrap().contains("Maximum 7"));
    let (st, b) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t-lead", "worker_ids": ["t-w1"], "kickoff_prompt": "legacy topic", "max_rounds": "9"}))).await;
    assert_eq!((st, b["max_rounds"].as_i64()), (200, Some(9)), "legacy kickoff_prompt and numeric-string rounds are accepted");
    let (st, b) = call_raw(&a, "POST", "/api/bridge/mailbox", Some(b"not json".to_vec())).await;
    assert_eq!((st, b["ok"].as_bool()), (400, Some(false)));
}

#[tokio::test]
async fn endpoint_start_refuses_a_session_already_in_a_bridge_and_honours_spend() {
    let f = fx();
    let a = app(&f);
    start(&f, &["t-w2"], 12).await;
    let (st, b) = call(&a, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t-w1", "worker_ids": ["t-w2"], "topic": "x"}))).await;
    assert_eq!(st, 409);
    assert_eq!(b["error"], "Sessions already in an active bridge: ['t-w2']");

    let f2 = fx();
    let hook: SpendHook = Arc::new(|scope| {
        assert_eq!(scope, "bridges");
        Some(("cap tripped".to_string(), json!({"blocked": true})))
    });
    let a2 = router(Arc::new(MailboxApi::with_manager(f2.mgr.clone(), "http://h").with_spend_hook(hook)));
    let (st, b) = call(&a2, "POST", "/api/bridge/mailbox", Some(json!({"lead_id": "t-lead", "worker_ids": ["t-w1"], "topic": "x"}))).await;
    assert_eq!(st, 409);
    assert_eq!(b["error"], "cap tripped");
    assert_eq!(b["spend"], json!({"blocked": true}));
    assert!(f2.mgr.member_ids().is_empty(), "nothing started");
}

#[tokio::test]
async fn endpoint_post_forwards_and_propagates_status() {
    let f = fx();
    let a = app(&f);
    let id = start(&f, &["t-w1"], 1).await;
    let (st, b) = call(&a, "POST", &format!("/api/bridge/mb/{id}/post"), Some(json!({"from": "lead", "to": "w1", "body": "hi", "ack": "3", "done": true}))).await;
    assert_eq!(st, 200, "{b}");
    assert_eq!((b["ok"].as_bool(), b["seq"].as_i64(), b["state"].as_str()), (Some(true), Some(1), Some("awaiting_human")));
    let (st, b) = call(&a, "POST", &format!("/api/bridge/mb/{id}/post"), Some(json!({"from": "w1", "to": "lead", "body": "hi"}))).await;
    assert_eq!(st, 409);
    assert_eq!(b["state"], "awaiting_human");
    assert!(b.get("status").is_none());
    let (st, _) = call(&a, "POST", "/api/bridge/mb/nope/post", Some(json!({"from": "w1", "to": "lead", "body": "hi"}))).await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn endpoint_post_rejects_bad_ack_and_malformed_bodies() {
    let f = fx();
    let a = app(&f);
    let id = start(&f, &["t-w1"], 12).await;
    let p = format!("/api/bridge/mb/{id}/post");
    let (st, b) = call(&a, "POST", &p, Some(json!({"from": "lead", "to": "w1", "body": "hi", "ack": "three"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("ack must be an integer or null")));
    let (st, b) = call_raw(&a, "POST", &p, Some(b"not json".to_vec())).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Body must be valid JSON")));
    let (st, b) = call(&a, "POST", &p, Some(json!(["a", "list"]))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Body must be a JSON object")));
    // ack null and done defaults.
    let (st, _) = call(&a, "POST", &p, Some(json!({"from": "lead", "to": "w1", "body": "hi", "ack": null}))).await;
    assert_eq!(st, 200);
    assert_eq!(lines(&f, &id)[0]["done"], false);
}

#[tokio::test]
async fn endpoint_extend_stop_list_and_transcript() {
    let f = fx();
    let a = app(&f);
    let id = start(&f, &["t-w1"], 12).await;
    let (st, b) = call(&a, "POST", &format!("/api/bridge/mb/{id}/extend"), Some(json!({"additional": 4}))).await;
    assert_eq!((st, b["max_rounds"].as_i64()), (200, Some(16)));
    let (st, b) = call(&a, "POST", &format!("/api/bridge/mb/{id}/extend"), Some(json!({"additional": "lots"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("additional must be an integer")));
    let (st, _) = call(&a, "POST", &format!("/api/bridge/mb/{id}/extend"), Some(json!({}))).await;
    assert_eq!(st, 400, "missing additional is 0, which the manager refuses");

    post(&f, &id, "lead", "w1", "hello", None, false).await;
    let (st, b) = call(&a, "GET", &format!("/api/bridge/mb/{id}/transcript?limit=1"), None).await;
    assert_eq!(st, 200);
    assert_eq!(b["ok"], true);
    assert_eq!(b["state"], "active");
    assert_eq!(b["messages"].as_array().unwrap().len(), 1);
    assert_eq!(b["messages"][0]["body"], "hello");
    let (st, _) = call(&a, "GET", "/api/bridge/mb/nope/transcript", None).await;
    assert_eq!(st, 404);
    let (st, b) = call(&a, "GET", &format!("/api/bridge/mb/{id}/transcript?limit=x"), None).await;
    assert_eq!((st, b["detail"][0]["loc"].clone()), (422, json!(["query", "limit"])));

    let (st, b) = call(&a, "GET", "/api/bridge/mb", None).await;
    assert_eq!(st, 200);
    assert_eq!(b["bridges"].as_array().unwrap().len(), 1);
    assert_eq!(b["bridges"][0]["mailbox_id"], id.as_str());

    assert_eq!(call(&a, "DELETE", &format!("/api/bridge/mb/{id}"), None).await, (200, json!({"ok": true})));
    let (st, b) = call(&a, "DELETE", "/api/bridge/mb/nope", None).await;
    assert_eq!((st, b), (404, json!({"ok": false, "error": "Bridge not found"})));
}

#[tokio::test]
async fn endpoint_browser_origin_is_refused() {
    let f = fx();
    let req = Request::builder().method("POST").uri("/api/bridge/mailbox").header("host", "127.0.0.1:8520").header("origin", "http://evil.example").body(Body::from("{}")).unwrap();
    let resp = app(&f).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---- V1 manual relay

#[tokio::test]
async fn manual_relay_validation_conflict_success_and_failure() {
    let f = fx();
    let a = app(&f);
    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-lead", "to_terminal_id": "t-w1"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("from_terminal_id, to_terminal_id, message required")));
    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-w1", "to_terminal_id": "t-w1", "message": "m"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Cannot bridge a session to itself")));

    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-lead", "to_terminal_id": "t-w1", "message": "hello", "prefix": "[From session \"Alpha\"]:"}))).await;
    assert_eq!((st, b), (200, json!({"ok": true})));
    assert_eq!(*f.writes.lock().unwrap(), vec![("t-w1".to_string(), "[From session \"Alpha\"]:\nhello".to_string())]);

    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "nope", "to_terminal_id": "t-w1", "message": "m"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Source session 'nope' not found or dead")));
    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-lead", "to_terminal_id": "nope", "message": "m"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Target session 'nope' not found or dead")));

    *f.idle_ok.lock().unwrap() = false;
    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-lead", "to_terminal_id": "t-w1", "message": "m"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("Target session is busy \u{2014} try again when it is idle")));
    *f.idle_ok.lock().unwrap() = true;
    *f.fail_for.lock().unwrap() = Some("t-w1".into());
    let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-lead", "to_terminal_id": "t-w1", "message": "m"}))).await;
    assert_eq!((st, b["error"].as_str()), (400, Some("PTY write failed for target session")));
}

#[tokio::test]
async fn manual_relay_is_refused_for_a_session_in_a_mailbox_bridge_from_either_end() {
    let f = fx();
    let a = app(&f);
    start(&f, &["t-w1"], 12).await;
    for (from, to) in [("t-w1", "t-w2"), ("t-w2", "t-w1"), ("t-lead", "t-w2")] {
        let (st, b) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": from, "to_terminal_id": to, "message": "m"}))).await;
        assert_eq!((st, b["error"].as_str()), (409, Some("One or both sessions already in an active bridge")), "{from}->{to}");
    }
    // After the bridge ends the sessions are free again.
    let id = f.mgr.list_active()[0]["mailbox_id"].as_str().unwrap().to_string();
    f.mgr.stop(&id, None).await;
    let (st, _) = call(&a, "POST", "/api/bridge/manual", Some(json!({"from_terminal_id": "t-w1", "to_terminal_id": "t-w2", "message": "m"}))).await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn large_relays_go_through_a_file_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let small = relay::maybe_file_handoff_in(dir.path(), "tiny", Some("Alpha")).await.unwrap();
    assert_eq!(small, "tiny");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let big = "x".repeat(relay::RELAY_INLINE_MAX + 1);
    let prompt = relay::maybe_file_handoff_in(dir.path(), &big, Some("Alpha")).await.unwrap();
    assert!(prompt.starts_with("[PEER REPLY from session \"Alpha\"]\nThe full message was large, so it was saved to:\n"));
    assert!(prompt.ends_with("Read that file to see the complete message, then respond."));
    let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read_to_string(files[0].path()).unwrap(), big);
    assert!(prompt.len() < 512);
    let anon = relay::maybe_file_handoff_in(dir.path(), &big, None).await.unwrap();
    assert!(anon.starts_with("A large message was saved to:\n"));
    // Exactly at the threshold stays inline.
    let edge = "y".repeat(relay::RELAY_INLINE_MAX);
    assert_eq!(relay::maybe_file_handoff_in(dir.path(), &edge, None).await.unwrap(), edge);
}

#[test]
fn owner_marker_names_this_process() {
    let d = tempfile::tempdir().unwrap();
    write_owner_marker(d.path());
    let text = std::fs::read_to_string(d.path().join(".plexar-owner")).unwrap();
    let mut it = text.lines();
    assert_eq!(it.next().unwrap(), std::process::id().to_string());
    assert!(!it.next().unwrap().is_empty());
}
