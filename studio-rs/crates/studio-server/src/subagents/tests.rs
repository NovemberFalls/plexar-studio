//! Port of `web/tests/test_subagent_watch.py`, plus the two routes.

use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use std::fs;
use std::time::Duration;
use tower::ServiceExt;

fn rec(kind: &str, stop: Option<&str>, text: Option<&str>) -> Value {
    if kind == "assistant" {
        let content = match text {
            Some(t) => json!([{"type": "text", "text": t}]),
            None => json!([{"type": "tool_use", "name": "Read"}]),
        };
        json!({"type": "assistant", "message": {"stop_reason": stop, "content": content}})
    } else {
        json!({"type": kind})
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    jsonl: PathBuf,
    sub: PathBuf,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("abc.jsonl");
    fs::write(&jsonl, "{}\n").unwrap();
    let sub = dir.path().join("abc").join("subagents");
    fs::create_dir_all(&sub).unwrap();
    Fx { _dir: dir, jsonl, sub }
}

fn set_mtime(p: &Path, age: u64) {
    let t = SystemTime::now() - Duration::from_secs(age);
    fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(t).unwrap();
}

impl Fx {
    fn add(&self, id: &str, records: &[Value], age: u64) {
        let meta = json!({"agentType": "general-purpose", "description": format!("W1 N0{} task", &id[id.len() - 1..]), "model": "haiku"});
        let mp = self.sub.join(format!("agent-{id}.meta.json"));
        fs::write(&mp, meta.to_string()).unwrap();
        let tp = self.sub.join(format!("agent-{id}.jsonl"));
        fs::write(&tp, records.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        set_mtime(&tp, age);
        set_mtime(&mp, age + 5);
    }
    fn rows(&self) -> Vec<Value> {
        list_subagents(Some(&self.jsonl), None)
    }
}

fn by_id(rows: &[Value], id: &str) -> Value {
    rows.iter().find(|r| r["id"] == id).unwrap().clone()
}

#[test]
fn finished_running_and_tool_pending() {
    let f = fx();
    f.add("a1", &[rec("user", None, None), rec("assistant", Some("end_turn"), Some("STATUS: DONE")), rec("attachment", None, None)], 0);
    f.add("a2", &[rec("user", None, None), rec("assistant", Some("tool_use"), None)], 0);
    f.add("a3", &[rec("user", None, None), rec("assistant", Some("tool_use"), None), rec("user", None, None)], 0);
    let rows = f.rows();
    assert_eq!(by_id(&rows, "a1")["status"], "done");
    assert_eq!(by_id(&rows, "a2")["status"], "running");
    assert_eq!(by_id(&rows, "a3")["status"], "running");
    let a1 = by_id(&rows, "a1");
    assert_eq!((a1["model"].as_str(), a1["description"].as_str(), a1["agent_type"].as_str()), (Some("haiku"), Some("W1 N01 task"), Some("general-purpose")));
    assert!(a1["started_at"].as_str().unwrap().ends_with("+00:00"));
    assert_eq!(a1.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "agent_type", "description", "model", "status", "started_at", "updated_at"]);
}

#[test]
fn unfinished_and_silent_is_stopped_not_running() {
    let f = fx();
    f.add("b1", &[rec("assistant", Some("tool_use"), None)], STALE_AFTER_S as u64 + 60);
    assert_eq!(f.rows()[0]["status"], "stopped");
}

#[test]
fn old_finished_agents_drop_off_but_running_never_do() {
    let f = fx();
    f.add("c1", &[rec("assistant", Some("end_turn"), Some("x"))], SHOW_FINISHED_FOR_S as u64 + 60);
    f.add("c2", &[rec("assistant", Some("tool_use"), None)], 5);
    let ids: Vec<_> = f.rows().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, ["c2"]);
}

#[test]
fn latest_text_is_the_report() {
    let f = fx();
    f.add("d1", &[rec("assistant", Some("tool_use"), None), rec("assistant", Some("end_turn"), Some("STATUS: DONE\nFILES: x"))], 0);
    assert!(latest_text(Some(&f.jsonl), "d1").unwrap().starts_with("STATUS: DONE"));
    assert_eq!(latest_text(Some(&f.jsonl), "../../etc"), None);
    assert_eq!(latest_text(Some(&f.jsonl), ""), None);
}

#[test]
fn no_dir_or_no_path_is_empty_never_panics() {
    let d = tempfile::tempdir().unwrap();
    assert!(list_subagents(None, None).is_empty());
    assert!(list_subagents(Some(&d.path().join("nope.jsonl")), None).is_empty());
    assert!(list_subagents(Some(&d.path().join("notjsonl.txt")), None).is_empty());
    assert_eq!(latest_text(None, "x"), None);
}

#[test]
fn huge_trailing_attachment_does_not_hide_a_finished_agent() {
    // Measured 2026-10-01: a ~65 KB trailing attachment made a 64 KB tail start
    // mid-line; the finished agent read as running and its report as missing.
    let f = fx();
    let big = json!({"type": "attachment", "attachment": {"content": "x".repeat(TAIL_BYTES as usize + 5000)}});
    f.add("e1", &[rec("user", None, None), rec("assistant", Some("end_turn"), Some("PROBE-OK")), big], 0);
    assert_eq!(f.rows()[0]["status"], "done");
    assert_eq!(latest_text(Some(&f.jsonl), "e1").as_deref(), Some("PROBE-OK"));
}

#[test]
fn a_record_larger_than_every_window_still_resolves() {
    let f = fx();
    let huge = json!({"type": "attachment", "attachment": {"content": "y".repeat(5 * 1024 * 1024)}});
    f.add("g1", &[rec("assistant", Some("end_turn"), Some("DEEP")), huge], 0);
    assert_eq!(f.rows()[0]["status"], "done");
    assert_eq!(latest_text(Some(&f.jsonl), "g1").as_deref(), Some("DEEP"));
}

#[test]
fn a_changed_transcript_is_re_read_not_served_from_the_cache() {
    let f = fx();
    f.add("h1", &[rec("assistant", Some("tool_use"), None)], 0);
    assert_eq!(f.rows()[0]["status"], "running");
    let tp = f.sub.join("agent-h1.jsonl");
    let mut text = fs::read_to_string(&tp).unwrap();
    text.push_str(&(rec("assistant", Some("end_turn"), Some("fin")).to_string() + "\n"));
    fs::write(&tp, text).unwrap();
    assert_eq!(f.rows()[0]["status"], "done");
}

#[test]
fn rows_are_oldest_first_and_capped_at_twelve() {
    let f = fx();
    for i in 0..15 {
        f.add(&format!("r{i:02}"), &[rec("assistant", Some("tool_use"), None)], 100 - i as u64);
    }
    let rows = f.rows();
    assert_eq!(rows.len(), MAX_PER_SESSION);
    assert_eq!(rows.last().unwrap()["id"], "r14");
    assert_eq!(rows[0]["id"], "r03");
}

#[test]
fn the_module_never_writes() {
    let src = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/subagents/mod.rs")).unwrap();
    for verb in ["remove_file", "File::create", "fs::write(", "OpenOptions", ".write_all("] {
        assert!(!src.contains(verb), "observe-only module must not contain {verb}");
    }
}

// ---- routes

async fn call(app: &Router, path: &str) -> (u16, Value) {
    let req = Request::builder().uri(path).header("host", "127.0.0.1:8520").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn routes_answer_200_with_an_empty_map_and_404_for_an_unknown_terminal() {
    let data = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8520));
    mgr.insert(Arc::new(crate::pty_manager::TerminalSession::bare("t1", "claude-code", "C:/nowhere")));
    mgr.insert(Arc::new(crate::pty_manager::TerminalSession::bare("t2", "codex", "C:/nowhere")));
    let app = router(mgr);
    assert_eq!(call(&app, "/api/subagents").await, (200, json!({"subagents": {}})));
    let (st, b) = call(&app, "/api/terminals/nope/subagents/a1").await;
    assert_eq!((st, b), (404, json!({"error": "Terminal not found"})));
    // A known terminal with no transcript is 200-with-null on the desktop route.
    assert_eq!(call(&app, "/api/terminals/t1/subagents/a1").await, (200, json!({"id": "a1", "text": null})));
    let origin = Request::builder().uri("/api/subagents").header("host", "127.0.0.1:8520").header("origin", "http://evil.example").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(origin).await.unwrap().status().as_u16(), 403);
}

#[test]
fn the_remote_variant_is_stricter() {
    let data = tempfile::tempdir().unwrap();
    let mgr = PtyManager::new(data.path(), 8520);
    mgr.insert(Arc::new(crate::pty_manager::TerminalSession::bare("t1", "claude-code", "C:/nowhere")));
    assert_eq!(subagent_report(&mgr, "t1", "a1", false), Some(json!({"id": "a1", "text": null})));
    assert_eq!(subagent_report(&mgr, "t1", "a1", true), None, "no transcript");
    assert_eq!(subagent_report(&mgr, "t1", "../x", true), None, "traversal guard");
    assert_eq!(subagent_report(&mgr, "nope", "a1", true), None);
}
