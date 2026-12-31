//! Ports of `test_cli_points_at_a_shipped_file_and_exits_2_outside_a_pane` and
//! `test_cli_exit_codes`, plus the output format, the request shapes and a real
//! HTTP round trip.

use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Read, Write};

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    method: String,
    path: String,
    body: Option<Value>,
    query: Vec<(String, String)>,
}

struct Fake {
    answers: RefCell<VecDeque<(i32, Value)>>,
    seen: RefCell<Vec<Seen>>,
}

impl Fake {
    fn new(answers: Vec<(i32, Value)>) -> Fake {
        Fake { answers: RefCell::new(answers.into()), seen: RefCell::new(Vec::new()) }
    }
}

impl Transport for Fake {
    fn call(&self, method: &str, path: &str, body: Option<&Value>, query: &[(&str, String)], _t: Duration) -> Result<(i32, Value), NotInPane> {
        self.seen.borrow_mut().push(Seen { method: method.into(), path: path.into(), body: body.cloned(), query: query.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() });
        Ok(self.answers.borrow_mut().pop_front().unwrap_or((0, json!({}))))
    }
}

fn run(args: &[&str], fake: &Fake, stdin: &str) -> (i32, String, String) {
    let parsed = argparse::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).expect("parse");
    let (mut out, mut err) = (String::new(), String::new());
    let input = stdin.to_string();
    let code = dispatch(&parsed, fake, &mut || input.clone(), &mut |s| out.push_str(s), &mut |s| err.push_str(s));
    (code, out, err)
}

#[test]
fn exit_codes() {
    let f = Fake::new(vec![(0, json!({"matched": false, "timed_out": true}))]);
    assert_eq!(run(&["wait-output", "w", "--match", "x"], &f, "").0, 3);
    let f = Fake::new(vec![(1, json!({"error": "no"}))]);
    let (code, out, _) = run(&["close", "w"], &f, "");
    assert_eq!(code, 1);
    assert!(out.contains("\"error\": \"no\""));
    let f = Fake::new(vec![(0, json!({"ok": true}))]);
    assert_eq!(run(&["keys", "w", "esc", "enter"], &f, "").0, 0);
    // wait: a stalled or timed-out wait is 3, a clean one 0; non-wait commands ignore timed_out.
    assert_eq!(run(&["wait", "w"], &Fake::new(vec![(0, json!({"state": "idle", "timed_out": false, "saw_activity": false, "stalled": true}))]), "").0, 3);
    assert_eq!(run(&["wait", "w"], &Fake::new(vec![(0, json!({"state": "idle", "timed_out": false, "saw_activity": true, "stalled": false}))]), "").0, 0);
    assert_eq!(run(&["list"], &Fake::new(vec![(0, json!({"timed_out": true}))]), "").0, 0);
    assert_eq!(run(&["wait-output", "w", "--match", "x"], &Fake::new(vec![(0, json!({"matched": true, "line": "x"}))]), "").0, 0);
    // clear: unconfirmed is 3.
    assert_eq!(run(&["clear", "w"], &Fake::new(vec![(0, json!({"ok": true, "confirmed": false}))]), "").0, 3);
    assert_eq!(run(&["clear", "w"], &Fake::new(vec![(0, json!({"ok": true, "confirmed": true}))]), "").0, 0);
    // approvals: anything but done is 3.
    for (st, want) in [("pending", 3), ("denied", 3), ("expired", 3), ("failed", 3), ("done", 0), ("running", 0)] {
        let f = Fake::new(vec![(0, json!({"approval": {"id": "a", "status": st}}))]);
        assert_eq!(run(&["approval", "a"], &f, "").0, want, "{st}");
    }
}

#[test]
fn exits_2_outside_a_pane() {
    struct Out;
    impl Transport for Out {
        fn call(&self, _: &str, _: &str, _: Option<&Value>, _: &[(&str, String)], _: Duration) -> Result<(i32, Value), NotInPane> {
            Err(NotInPane)
        }
    }
    let parsed = argparse::parse(&["whoami".to_string()]).unwrap();
    let mut err = String::new();
    let code = dispatch(&parsed, &Out, &mut String::new, &mut |_| {}, &mut |s| err.push_str(s));
    assert_eq!(code, 2);
    assert!(err.contains("not inside a Plexar Studio pane"));
    // The real transport reads the environment.
    let saved = (std::env::var("PLEXAR_STUDIO_URL").ok(), std::env::var("PLEXAR_STUDIO_TOKEN").ok());
    std::env::remove_var("PLEXAR_STUDIO_TOKEN");
    assert!(HttpTransport::from_env().is_err());
    if let Some(t) = saved.1 {
        std::env::set_var("PLEXAR_STUDIO_TOKEN", t);
    }
}

#[test]
fn request_shapes() {
    let f = Fake::new(vec![]);
    run(&["spawn", "--name", "reviewer", "--harness", "plexar", "--worktree", "feat/x", "--orch-run", "r1", "--prompt", "-"], &f, "from stdin");
    run(&["prompt", "Session 3.1", "hi"], &f, "");
    run(&["prompt", "w", "-"], &f, "piped text");
    run(&["run", "tests", "npm test"], &f, "");
    run(&["wait", "w", "--until", "waiting", "--timeout-ms", "5000"], &f, "");
    run(&["wait-output", "w", "--regex", "a|b", "--after", "42", "--timeout-ms", "9"], &f, "");
    run(&["read", "w", "--lines", "10", "--ansi"], &f, "");
    run(&["keys", "w", "esc", "ctrl+c"], &f, "");
    run(&["close", "a/b"], &f, "");
    run(&["clear", "w", "--then-prompt", "Read BOOT.md"], &f, "");
    run(&["clear", "w"], &f, "");
    run(&["self-refresh", "--prompt", "-"], &f, "boot");
    run(&["events", "--after", "7", "--timeout-ms", "100"], &f, "");
    run(&["whoami"], &f, "");
    let seen = f.seen.borrow();
    let find = |p: &str| seen.iter().find(|s| s.path == p).unwrap_or_else(|| panic!("no call to {p}: {seen:?}")).clone();
    assert_eq!(find("/api/agent/spawn").body, Some(json!({"name": "reviewer", "harness": "plexar", "worktree": "feat/x", "orch_run": "r1", "prompt": "from stdin"})));
    assert_eq!(seen[1].path, "/api/agent/Session%203.1/prompt");
    assert_eq!(seen[1].body, Some(json!({"text": "hi"})));
    assert_eq!(seen[2].body, Some(json!({"text": "piped text"})));
    assert_eq!(find("/api/agent/tests/run").body, Some(json!({"command": "npm test"})));
    let w = find("/api/agent/w/wait");
    assert_eq!((w.method.as_str(), w.query.clone()), ("GET", vec![("until".to_string(), "waiting".to_string()), ("timeout_ms".to_string(), "5000".to_string())]));
    assert_eq!(
        find("/api/agent/w/wait-output").query,
        vec![("regex".to_string(), "a|b".to_string()), ("after".to_string(), "42".to_string()), ("timeout_ms".to_string(), "9".to_string())]
    );
    assert_eq!(find("/api/agent/w/read").query, vec![("lines".to_string(), "10".to_string()), ("format".to_string(), "ansi".to_string())]);
    assert_eq!(find("/api/agent/w/keys").body, Some(json!({"keys": ["esc", "ctrl+c"]})));
    assert_eq!(find("/api/agent/a%2Fb").method, "DELETE");
    let clears: Vec<_> = seen.iter().filter(|s| s.path == "/api/agent/w/clear").map(|s| s.body.clone()).collect();
    assert_eq!(clears, [Some(json!({"then_prompt": "Read BOOT.md"})), Some(json!({}))]);
    assert_eq!(find("/api/agent/self/refresh").body, Some(json!({"prompt": "boot"})));
    assert_eq!(find("/api/agent/events").query, vec![("after".to_string(), "7".to_string()), ("timeout_ms".to_string(), "100".to_string())]);
    assert_eq!(find("/api/agent/whoami").method, "GET");
}

#[test]
fn output_is_python_json_indent_2() {
    let f = Fake::new(vec![(0, json!({"children": [{"id": "c1", "name": "caf\u{e9}"}], "n": 1}))]);
    let (code, out, _) = run(&["list"], &f, "");
    assert_eq!(code, 0);
    assert_eq!(out, "{\n  \"children\": [\n    {\n      \"id\": \"c1\",\n      \"name\": \"caf\\u00e9\"\n    }\n  ],\n  \"n\": 1\n}\n");
}

#[test]
fn adopt_waits_for_the_approval() {
    let f = Fake::new(vec![
        (0, json!({"approval": {"id": "ab12", "status": "pending"}})),
        (0, json!({"approval": {"id": "ab12", "status": "done", "detail": "adopted (previous parent: none)"}})),
    ]);
    let (code, out, _) = run(&["adopt", "FW-World", "--wait-s", "30"], &f, "");
    assert_eq!(code, 0);
    assert!(out.contains("\"status\": \"done\""));
    let seen = f.seen.borrow();
    assert_eq!(seen[0].path, "/api/agent/adopt");
    assert_eq!(seen[0].body, Some(json!({"peer": "FW-World"})));
    assert_eq!(seen[1].path, "/api/agent/approvals/ab12");
    assert_eq!(seen[1].query[0].0, "wait_ms");
    // --wait-s 0 returns at once, pending, exit 3.
    let f = Fake::new(vec![(0, json!({"approval": {"id": "ab12", "status": "pending"}}))]);
    assert_eq!(run(&["adopt", "p", "--wait-s", "0"], &f, "").0, 3);
    assert_eq!(f.seen.borrow().len(), 1);
}

fn roster_file(dir: &Path, doc: &Value) -> String {
    let p = dir.join("agents.json");
    std::fs::write(&p, doc.to_string()).unwrap();
    p.to_string_lossy().to_string()
}

use std::path::Path;

#[test]
fn roster_up_spawns_down_rows_and_never_twins_a_live_name() {
    let d = tempfile_dir();
    let file = roster_file(
        &d,
        &json!({"agents": [
            {"session_name": "FW-QA", "boot_file": "BOOT.md", "spawn": "up", "harness": "claude-code"},
            {"name": "plain"},
            {"session_name": "FW-Live", "spawn": "up"},
            {"session_name": "FW-Else", "spawn": "up", "legacy_names": ["Old-Else"]},
            {"session_name": "FW-Ext", "spawn": "external"},
            {"session_name": "FW-Demand", "spawn": "on_demand"},
            {"nothing": true}
        ]}),
    );
    let f = Fake::new(vec![
        (0, json!({"children": [{"id": "c1", "name": "FW-Live"}]})),
        (0, json!({"peers": [{"id": "p9", "name": "Old-Else", "parent_name": "Other"}]})),
        (0, json!({"worker": {"id": "n1"}})),
        (0, json!({"worker": {"id": "n2"}})),
        (0, json!({"approval": {"id": "ap", "status": "pending"}})),
    ]);
    let (code, out, _) = run(&["roster", "up", "--file", &file, "--adopt"], &f, "");
    assert_eq!(code, 0, "{out}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let rows = report["roster"].as_array().unwrap();
    let by = |n: &str| rows.iter().find(|r| r["name"] == n).unwrap().clone();
    assert_eq!(by("FW-QA")["status"], "spawned");
    assert_eq!(by("plain")["status"], "spawned");
    assert_eq!(by("FW-Live")["status"], "live");
    assert_eq!(by("FW-Live")["worker"], "c1");
    assert_eq!(by("FW-Else")["status"], "live_elsewhere");
    assert_eq!(by("FW-Else")["live_as"], "Old-Else");
    assert_eq!(by("FW-Else")["adopt"]["status"], "pending");
    assert_eq!(by("FW-Ext")["status"], "down");
    assert!(by("FW-Ext").get("result").is_none(), "external rows are never spawned");
    assert!(by("FW-Demand").get("result").is_none(), "on_demand is not started by a bare `up`");
    assert_eq!(rows.len(), 6);
    let seen = f.seen.borrow();
    let spawn = seen.iter().find(|s| s.path == "/api/agent/spawn").unwrap();
    assert_eq!(spawn.body, Some(json!({"name": "FW-QA", "harness": "claude-code", "prompt": "Read BOOT.md and follow it as your standing instructions."})));
    // status never spawns; --dry-run reports the would-be body.
    let f = Fake::new(vec![(0, json!({"children": []})), (0, json!({"peers": []}))]);
    let (_, out, _) = run(&["roster", "up", "--file", &file, "--only", "plain,FW-Ext", "--dry-run"], &f, "");
    let report: Value = serde_json::from_str(&out).unwrap();
    let plain = report["roster"].as_array().unwrap().iter().find(|r| r["name"] == "plain").unwrap().clone();
    assert_eq!(plain["would_spawn"], json!({"name": "plain"}));
    assert_eq!(f.seen.borrow().len(), 2);
    let f = Fake::new(vec![(0, json!({"children": []})), (0, json!({"peers": []}))]);
    run(&["roster", "status", "--file", &file], &f, "");
    assert_eq!(f.seen.borrow().len(), 2);
}

fn tempfile_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("studio-cli-test-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')', ' '], ""));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_failed_spawn_in_a_roster_is_exit_1() {
    let d = tempfile_dir();
    let file = roster_file(&d, &json!({"agents": [{"name": "a"}]}));
    let f = Fake::new(vec![(0, json!({"children": []})), (0, json!({"peers": []})), (1, json!({"error": "nope"}))]);
    let (code, out, _) = run(&["roster", "up", "--file", &file], &f, "");
    assert_eq!(code, 1);
    assert!(out.contains("spawn_failed"));
}

#[test]
fn quoting_matches_urllib() {
    assert_eq!(quote("Session 3.1"), "Session%203.1");
    assert_eq!(quote("a/b?c"), "a%2Fb%3Fc");
    assert_eq!(quote("caf\u{e9}"), "caf%C3%A9");
    assert_eq!(build_url("http://h:1/", "/x", &[("q", "a b&c".to_string())]), "http://h:1/x?q=a+b%26c");
}

/// A one-shot HTTP server on loopback: returns the raw request text it received.
fn serve_once(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reply = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let h = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = vec![0u8; 8192];
        let mut got = Vec::new();
        loop {
            let n = s.read(&mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&got).to_string();
            if let Some(i) = text.find("\r\n\r\n") {
                let len = text.to_lowercase().split("content-length:").nth(1).and_then(|r| r.split("\r\n").next()).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                if got.len() >= i + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        s.write_all(reply.as_bytes()).unwrap();
        String::from_utf8_lossy(&got).to_string()
    });
    (url, h)
}

#[test]
fn http_round_trip_sends_the_token_and_decodes_errors() {
    let (url, h) = serve_once("200 OK", r#"{"children": []}"#);
    let t = HttpTransport { base: url, token: "tok-123".into() };
    let r = t.call("POST", "/api/agent/spawn", Some(&json!({"name": "a"})), &[("x", "1".into())], Duration::from_secs(10)).unwrap();
    assert_eq!(r, (0, json!({"children": []})));
    let req = h.join().unwrap();
    assert!(req.starts_with("POST /api/agent/spawn?x=1 HTTP/1.1\r\n"), "{req}");
    assert!(req.to_lowercase().contains("x-plexar-session-token: tok-123"));
    assert!(req.ends_with(r#"{"name":"a"}"#));

    let (url, h) = serve_once("403 Forbidden", r#"{"error": "a worker cannot spawn workers (depth is limited to 1)"}"#);
    let t = HttpTransport { base: url, token: "t".into() };
    let r = t.call("GET", "/api/agent/children", None, &[], Duration::from_secs(10)).unwrap();
    assert_eq!(r, (1, json!({"error": "a worker cannot spawn workers (depth is limited to 1)"})));
    h.join().unwrap();

    let (url, h) = serve_once("502 Bad Gateway", "<html>nope</html>");
    let t = HttpTransport { base: url, token: "t".into() };
    assert_eq!(t.call("GET", "/x", None, &[], Duration::from_secs(10)).unwrap(), (1, json!({"error": "HTTP 502"})));
    h.join().unwrap();

    let t = HttpTransport { base: "http://127.0.0.1:1".into(), token: "t".into() };
    let (code, payload) = t.call("GET", "/x", None, &[], Duration::from_secs(5)).unwrap();
    assert_eq!(code, 1);
    assert!(payload["error"].as_str().unwrap().starts_with("Studio unreachable: "), "{payload}");
}

#[test]
fn machine_routes_spawn_list_read_send_close_through_the_peer_relay() {
    let seen = |args: &[&str]| {
        let f = Fake::new(vec![]);
        assert_eq!(run(args, &f, "from stdin").0, 0, "{args:?}");
        let got = f.seen.borrow()[0].clone();
        got
    };
    let s = seen(&["--machine", "pr_1", "list"]);
    assert_eq!((s.method.as_str(), s.path.as_str()), ("GET", "/api/peers/pr_1/sessions"));
    let s = seen(&["--machine=pr_1", "spawn", "--name", "w", "--harness", "claude-code", "--cwd", "C:/x"]);
    assert_eq!((s.method.as_str(), s.path.as_str()), ("POST", "/api/peers/pr_1/sessions"));
    assert_eq!(s.body, Some(json!({"name": "w", "harness": "claude-code", "workdir": "C:/x"})));
    let s = seen(&["--machine", "pr_1", "read", "t 1", "--lines", "5"]);
    assert_eq!((s.path.as_str(), s.query.clone()), ("/api/peers/pr_1/sessions/t%201/read", vec![("lines".to_string(), "5".to_string())]));
    let s = seen(&["--machine", "pr_1", "send", "t1", "-"]);
    assert_eq!((s.method.as_str(), s.path.as_str()), ("POST", "/api/peers/pr_1/sessions/t1/input"));
    assert_eq!(s.body, Some(json!({"text": "from stdin", "submit": true})));
    let s = seen(&["--machine", "pr_1", "close", "t1"]);
    assert_eq!((s.method.as_str(), s.path.as_str()), ("DELETE", "/api/peers/pr_1/sessions/t1"));
    // Without --machine, send is the local prompt.
    let s = seen(&["send", "w", "hi"]);
    assert_eq!((s.path.as_str(), s.body.clone()), ("/api/agent/w/prompt", Some(json!({"text": "hi"}))));
    // A spawn option the relay cannot carry is refused before any request.
    let f = Fake::new(vec![]);
    assert_eq!(run(&["--machine", "pr_1", "spawn", "--prompt", "x"], &f, "").0, 1);
    assert!(f.seen.borrow().is_empty());
}

#[test]
fn machine_argument_parsing() {
    let p = |a: &[&str]| argparse::parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(p(&["--machine", "pr_1", "read", "w"]).unwrap().s("machine"), Some("pr_1"));
    assert_eq!(p(&["read", "w"]).unwrap().s("machine"), None);
    for bad in [&["--machine"][..], &["--machine", "--x", "list"], &["--machine=", "list"], &["--machine", "pr_1", "wait", "w"]] {
        assert_eq!(p(bad).unwrap_err().code, 2, "{bad:?}");
    }
}

#[test]
fn relay_request_shapes() {
    let f = Fake::new(vec![]);
    assert_eq!(run(&["relay", "branchive", "hello"], &f, "").0, 0);
    assert_eq!(run(&["relay", "9f8f5fbc", "-", "--prefix", "[FROM X]", "--timeout-ms", "15000"], &f, "piped body").0, 0);
    assert_eq!(run(&["relay", "branchive", "raw", "--prefix", ""], &f, "").0, 0);
    let seen = f.seen.borrow();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/api/agent/relay");
    assert_eq!(seen[0].body, Some(json!({"peer": "branchive", "text": "hello", "timeout_ms": 60_000})));
    assert_eq!(seen[1].body, Some(json!({"peer": "9f8f5fbc", "text": "piped body", "timeout_ms": 15_000, "prefix": "[FROM X]"})));
    assert_eq!(seen[2].body, Some(json!({"peer": "branchive", "text": "raw", "timeout_ms": 60_000, "prefix": ""})));
    assert_eq!(argparse::parse(&["--machine", "pr_1", "relay", "w", "hi"].iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap_err().code, 2);
}
