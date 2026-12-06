//! Ports of web/tests/test_workflows_endpoint.py, test_workflows_incremental.py,
//! test_subagent_watch.py and the export/history parsing tests.

use super::*;
use std::io::Write;

fn wf_use(uuid: &str, ts: &str, tool_id: &str, name: &str) -> String {
    json!({"type": "assistant", "uuid": uuid, "timestamp": ts, "message": {"content": [
        {"type": "tool_use", "name": "Workflow", "id": tool_id,
         "input": {"name": name, "description": "d", "script": "x".repeat(300), "scriptPath": "/w.js"}}]}})
    .to_string()
}

fn wf_result(uuid: &str, ts: &str, tool_id: &str, err: bool) -> String {
    json!({"type": "user", "uuid": uuid, "timestamp": ts, "message": {"content": [
        {"type": "tool_result", "tool_use_id": tool_id, "content": "ok", "is_error": err}]}})
    .to_string()
}

fn write_lines(p: &Path, lines: &[String]) {
    std::fs::write(p, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
}

#[test]
fn workflows_pair_results_and_filter_other_tools() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("s.jsonl");
    let other = json!({"type": "assistant", "uuid": "o", "message": {"content": [
        {"type": "tool_use", "name": "Bash", "id": "b1", "input": {}}]}})
    .to_string();
    write_lines(&p, &[
        wf_use("u1", "2026-01-01T00:00:01Z", "t1", "first"),
        other,
        wf_result("r1", "2026-01-01T00:00:05Z", "t1", true),
        wf_use("u2", "2026-01-01T00:00:09Z", "t2", "second"),
    ]);
    let w = recent_workflows(&p);
    assert_eq!(w.len(), 2);
    assert_eq!(w[0]["name"], "second", "most recent first");
    assert_eq!(w[0]["status"], "in_progress");
    assert_eq!(w[0]["completed_at"], Value::Null);
    assert_eq!(w[1]["status"], "completed");
    assert_eq!(w[1]["is_error"], true);
    assert_eq!(w[1]["completed_at"], "2026-01-01T00:00:05Z");
    // script_preview is the summarized (200 chars + "...") script
    assert_eq!(w[1]["script_preview"].as_str().unwrap().len(), 203);
    let keys: Vec<&String> = w[1].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["tool_id", "name", "description", "args", "script_preview", "script_path", "started_at", "completed_at", "is_error", "status"]);
}

#[test]
fn workflows_incremental_matches_full_parse_and_handles_partial_and_truncation() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("inc.jsonl");
    write_lines(&p, &[wf_use("u1", "2026-01-01T00:00:01Z", "t1", "a")]);
    assert_eq!(workflow_calls(&p).len(), 1);
    // a final line without a newline is counted but not committed
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    write!(f, "{}", wf_use("u2", "2026-01-01T00:00:02Z", "t2", "b")).unwrap();
    drop(f);
    assert_eq!(workflow_calls(&p).len(), 2);
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    writeln!(f).unwrap();
    writeln!(f, "{}", wf_result("r", "2026-01-01T00:00:03Z", "t2", false)).unwrap();
    drop(f);
    let w = workflow_calls(&p);
    assert_eq!(w.len(), 2, "the committed partial line is not double-counted");
    assert_eq!(w[1]["status"], "completed");
    // replaced (shorter) file is rescanned
    write_lines(&p, &[wf_use("z", "2026-01-01T00:00:01Z", "tz", "z")]);
    let w = workflow_calls(&p);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["name"], "z");
    assert!(workflow_calls(&d.path().join("missing.jsonl")).is_empty());
}

#[test]
fn parse_entry_shapes() {
    assert!(parse_jsonl_entry(r#"{"type":"queue-operation","uuid":"x"}"#).is_none());
    assert!(parse_jsonl_entry(r#"{"type":"user","message":{"content":"hi"}}"#).is_none(), "no uuid");
    let u = parse_jsonl_entry(r#"{"type":"user","uuid":"a","message":{"content":"hi"}}"#).unwrap();
    assert_eq!(u, json!({"id":"a","type":"user","role":"user","content":[{"type":"text","text":"hi"}],"timestamp":null,"parentId":null}));
    assert!(parse_jsonl_entry(r#"{"type":"user","uuid":"a","message":{"content":[{"type":"text","text":"x"}]}}"#).is_none());
    let tr = parse_jsonl_entry(r#"{"type":"user","uuid":"a","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"l1"},{"type":"text","text":"l2"}]}]}}"#).unwrap();
    assert_eq!(tr["type"], "tool_result");
    assert_eq!(tr["content"][0]["content"], "l1\nl2");
    assert_eq!(tr["content"][0]["is_error"], false);
    let a = parse_jsonl_entry(r#"{"type":"assistant","uuid":"b","message":{"model":"m","content":[{"type":"text","text":""},{"type":"thinking","thinking":"hm"}]}}"#).unwrap();
    assert_eq!(a["content"], json!([{"type":"thinking","text":"hm"}]));
    assert_eq!(a["model"], "m");
    assert_eq!(a["stop_reason"], Value::Null);
    let s = parse_jsonl_entry(r#"{"type":"system","uuid":"c","message":{"content":"sys"}}"#).unwrap();
    assert_eq!(s["content"][0]["text"], "sys");
}

#[test]
fn export_markdown_and_filename() {
    let msgs = vec![
        parse_jsonl_entry(r#"{"type":"user","uuid":"a","message":{"content":"Hello"}}"#).unwrap(),
        parse_jsonl_entry(r#"{"type":"assistant","uuid":"b","message":{"content":[{"type":"text","text":"One"},{"type":"tool_use","name":"Bash","id":"x","input":{}},{"type":"text","text":"Two"}]}}"#).unwrap(),
        parse_jsonl_entry(r#"{"type":"system","uuid":"c","message":{"content":"noise"}}"#).unwrap(),
    ];
    let md = render_markdown_export("My Session", "", "C:/w", &msgs, "2026-01-02 03:04 UTC");
    assert_eq!(md, "# My Session\n\n_Model: unknown · Workdir: C:/w · Exported: 2026-01-02 03:04 UTC_\n\n## User\n\nHello\n\n## Assistant\n\nOne\n\nTwo\n");
    let empty = render_markdown_export("n", "m", "w", &[], "t");
    assert!(empty.ends_with("_\n") && !empty.ends_with("\n\n"));
    assert_eq!(sanitize_export_filename("Café: build/test!"), "Caf-build-test");
    assert_eq!(sanitize_export_filename("///"), "session");
}

fn agent_session(dir: &Path) -> PathBuf {
    let jsonl = dir.join("sess.jsonl");
    std::fs::write(&jsonl, "{}\n").unwrap();
    std::fs::create_dir_all(dir.join("sess").join("subagents")).unwrap();
    jsonl
}

fn add_agent(jsonl: &Path, id: &str, records: &[Value]) {
    let d = subagents_dir(Some(jsonl)).unwrap();
    std::fs::write(d.join(format!("agent-{id}.meta.json")), json!({"agentType": "Explore", "description": "look", "model": ""}).to_string()).unwrap();
    write_lines(&d.join(format!("agent-{id}.jsonl")), &records.iter().map(|r| r.to_string()).collect::<Vec<_>>());
}

#[test]
fn subagents_finished_running_stopped_and_report() {
    let d = tempfile::tempdir().unwrap();
    let jsonl = agent_session(d.path());
    let done = json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "REPORT"}]}});
    let attach = json!({"type": "attachment", "pad": "x".repeat(100_000)});
    let tool = json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": []}});
    add_agent(&jsonl, "aaa", &[done.clone(), attach]);
    add_agent(&jsonl, "bbb", &[tool]);
    let now = epoch(SystemTime::now());
    let rows = list_subagents(Some(&jsonl), Some(now));
    let by: HashMap<String, String> = rows.iter().map(|r| (r["id"].as_str().unwrap().into(), r["status"].as_str().unwrap().into())).collect();
    assert_eq!(by["aaa"], "done", "a >64 KB trailing attachment must not hide a finished agent");
    assert_eq!(by["bbb"], "running");
    assert_eq!(rows[0]["agent_type"], "Explore");
    assert_eq!(rows[0]["model"], Value::Null, "empty model is falsy -> null");
    // silent and unfinished for > 10 min -> stopped; finished > 30 min -> dropped
    let later = list_subagents(Some(&jsonl), Some(now + 700.0));
    let by: HashMap<String, String> = later.iter().map(|r| (r["id"].as_str().unwrap().into(), r["status"].as_str().unwrap().into())).collect();
    assert_eq!(by["bbb"], "stopped");
    assert!(list_subagents(Some(&jsonl), Some(now + 4000.0)).is_empty());
    assert_eq!(subagent_latest_text(Some(&jsonl), "aaa").as_deref(), Some("REPORT"));
    assert_eq!(subagent_latest_text(Some(&jsonl), "../x"), None);
    assert!(list_subagents(None, None).is_empty());
    assert!(list_subagents(Some(&d.path().join("nope.jsonl")), None).is_empty());
}

#[test]
fn history_scan_and_cleaning() {
    let home = tempfile::tempdir().unwrap();
    let wd = "C:/Code/project NC";
    let dir = home.path().join(".claude").join("projects").join(crate::jsonl_discovery::claude_project_id(wd));
    std::fs::create_dir_all(&dir).unwrap();
    write_lines(&dir.join("s1.jsonl"), &[
        json!({"sessionId": "s1", "type": "user", "cwd": wd, "message": {"content": "<command-name>/x</command-name><command-args>do it</command-args>"}}).to_string(),
        json!({"type": "assistant", "message": {"model": "claude-x", "content": []}, "timestamp": "2026-01-02T00:00:00Z"}).to_string(),
    ]);
    write_lines(&dir.join("s2.jsonl"), &[json!({"sessionId": "s2", "type": "user", "message": {"content": "hi"}, "timestamp": "2026-02-01T00:00:00Z"}).to_string()]);
    std::fs::write(dir.join("empty.jsonl"), "").unwrap();
    let v = history_sessions(home.path(), wd);
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["session_id"], "s2", "newest first");
    assert_eq!(v[0]["workdir"], wd, "falls back to the requested dir");
    assert_eq!(v[1]["first_message"], "do it");
    assert_eq!(v[1]["model"], "claude-x");
    assert_eq!(v[1]["message_count"], 2);
    let keys: Vec<&String> = v[1].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["session_id", "first_message", "last_modified", "message_count", "model", "file_size_kb", "workdir"]);
    assert_eq!(history_sessions(home.path(), "").len(), 2);
    assert!(safe_session_id("abc-123"));
    assert!(!safe_session_id("../x") && !safe_session_id("a\\b") && !safe_session_id(".."));
}

#[test]
fn awareness_reads_commands_memory_and_claude_md() {
    let home = tempfile::tempdir().unwrap();
    let wd = tempfile::tempdir().unwrap();
    let wds = wd.path().to_string_lossy().to_string();
    std::fs::create_dir_all(wd.path().join(".claude").join("commands")).unwrap();
    std::fs::write(wd.path().join(".claude").join("commands").join("go.md"), "---\ndescription: \"Go fast\"\n---\n").unwrap();
    std::fs::create_dir_all(home.path().join(".claude").join("commands")).unwrap();
    std::fs::write(home.path().join(".claude").join("commands").join("go.md"), "description: dup").unwrap();
    std::fs::write(wd.path().join(".mcp.json"), r#"{"mcpServers":{"fs":{"command":"npx"}}}"#).unwrap();
    std::fs::write(wd.path().join("CLAUDE.md"), "x".repeat(5000)).unwrap();
    let v = awareness(home.path(), &wds);
    assert_eq!(v["skills"], json!([{"name": "go", "description": "Go fast", "source": "project"}]));
    assert_eq!(v["mcp_servers"], json!([{"name": "fs", "source": "project", "command": "npx"}]));
    assert_eq!(v["memory"], json!({"index": null, "files": []}));
    assert!(v["claude_md"].as_str().unwrap().ends_with("\n...(truncated)"));
}

#[test]
fn read_last_line_reads_a_final_record_longer_than_the_tail_window() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.jsonl");
    let long = format!("{{\"timestamp\":\"2026-01-01T00:00:00Z\",\"pad\":\"{}\"}}", "x".repeat(300_000));
    std::fs::write(&p, format!("{{\"a\":1}}\n{long}\n\n")).unwrap();
    assert_eq!(read_last_line(&p), long);
    std::fs::write(&p, "only\r\n").unwrap();
    assert_eq!(read_last_line(&p), "only");
}

#[test]
fn history_scan_cache_rescans_a_grown_file_and_persists() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".claude").join("projects").join("C--hc-test");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("s1.jsonl");
    std::fs::write(&f, "{\"sessionId\":\"s1\",\"type\":\"user\",\"message\":{\"content\":\"hi\"},\"timestamp\":\"2026-01-01T00:00:00Z\"}\n").unwrap();
    let cache = home.path().join("cache.json");
    init_history_cache(cache.clone());
    warm_history(home.path());
    assert!(std::fs::read_to_string(&cache).unwrap().contains("s1.jsonl"));
    let a = history_sessions(home.path(), "C:/hc/test");
    assert_eq!(a[0]["last_modified"], "2026-01-01T00:00:00Z");
    let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
    std::io::Write::write_all(&mut fh, b"{\"timestamp\":\"2026-02-02T00:00:00Z\"}\n").unwrap();
    drop(fh);
    let b = history_sessions(home.path(), "C:/hc/test");
    assert_eq!(b[0]["last_modified"], "2026-02-02T00:00:00Z", "size change invalidates the entry");
}
