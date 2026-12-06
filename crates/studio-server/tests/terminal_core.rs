//! Terminal core against REAL PTYs (no model process): large-paste receipt
//! through the production paced writer, non-lossy reads into history, the WS
//! origin rule before accept, replay framing, and a shell round trip.
//! Mirrors web/tests/test_pty_large_paste.py, test_pty_read_nonlossy.py,
//! test_terminal_replay_ws.py and the WS half of test_origin_guard.py.
//!
//! Child fixtures re-exec THIS test binary into a `*_child` test that does
//! nothing unless its env var is set, so no interpreter is needed.

#[cfg_attr(not(windows), allow(unused_imports))] // SinkExt is used only by the Windows-only tests
use futures_util::{SinkExt, StreamExt};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use studio_server::{pty_manager::PtyManager, routes, settings::SettingsStore, Services};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};

// ------------------------------------------------------------------ child fixtures

#[cfg(windows)]
mod con {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetStdHandle(n: u32) -> *mut c_void;
        pub fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
    }
    pub const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x200;
}

/// Raw stdin, the way a TUI reads it (VT input, no line buffering, no echo).
fn raw_stdin() -> std::fs::File {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::FromRawHandle;
        let h = con::GetStdHandle(con::STD_INPUT_HANDLE);
        assert!(con::SetConsoleMode(h, con::ENABLE_VIRTUAL_TERMINAL_INPUT) != 0, "VT input unavailable");
        std::fs::File::from_raw_handle(h)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::io::FromRawFd;
        unsafe { std::fs::File::from_raw_fd(0) }
    }
}

#[test]
fn paste_sink_child() {
    let Ok(dir) = std::env::var("PASTE_SINK_DIR") else { return };
    use std::io::{Read, Write};
    let dir = PathBuf::from(dir);
    let mut remaining: usize = std::env::var("PASTE_SINK_LEN").unwrap().parse().unwrap();
    let mut stdin = raw_stdin();
    std::fs::write(dir.join("ready"), "ready").unwrap();
    let mut out = std::fs::File::create(dir.join("partial")).unwrap();
    let mut buf = [0u8; 1024];
    while remaining > 0 {
        let n = stdin.read(&mut buf[..remaining.min(1024)]).unwrap();
        assert!(n > 0, "unexpected stdin EOF");
        out.write_all(&buf[..n]).unwrap();
        out.flush().unwrap();
        remaining -= n;
    }
    drop(out);
    std::fs::rename(dir.join("partial"), dir.join("received")).unwrap();
    std::mem::forget(stdin);
    let t = Instant::now();
    while !dir.join("done").exists() && t.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn print_lines_child() {
    let Ok(n) = std::env::var("PRINT_LINES") else { return };
    use std::io::Write;
    let n: usize = n.parse().unwrap();
    let mut o = std::io::stdout().lock();
    for i in 0..n {
        writeln!(o, "L{i:05}").unwrap();
    }
    writeln!(o, "END-OF-LINES").unwrap();
    o.flush().unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

fn child_argv(test: &str) -> Vec<String> {
    let exe = std::env::current_exe().unwrap().to_string_lossy().to_string();
    vec![exe, test.into(), "--exact".into(), "--nocapture".into(), "--test-threads=1".into()]
}

fn base_env(extra: &[(&str, String)]) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    for (k, v) in extra {
        env.insert((*k).into(), v.clone());
    }
    env
}

#[cfg_attr(not(windows), allow(dead_code))] // used only by the Windows-only tests
async fn wait_for(p: &Path, secs: u64) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if p.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn history_text(s: &studio_server::pty_manager::TerminalSession) -> String {
    let h = s.history.lock().unwrap();
    h.snapshot(None).chunks.into_iter().map(|c| c.1).collect()
}

// ------------------------------------------------------------------ PTY tests

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_paste_reaches_child_complete() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let payload = format!("HEAD-{}-TAIL", "line 0123456789 abcdef\r".repeat(600));
    let env = base_env(&[
        ("PASTE_SINK_DIR", tmp.path().to_string_lossy().to_string()),
        ("PASTE_SINK_LEN", payload.len().to_string()),
    ]);
    let mgr = Arc::new(PtyManager::new(data.path(), 8597));
    let s = mgr.spawn_argv("paste-fixture", &child_argv("paste_sink_child"), tmp.path(), &env, 30, 120).unwrap();
    assert!(wait_for(&tmp.path().join("ready"), 20).await, "fixture never became ready: {:?}", history_text(&s));
    assert!(mgr.resize_terminal(&s.id, &serde_json::json!(140), &serde_json::json!(40)));
    assert!(s.process_alive(), "resizing must preserve the process");
    assert!(mgr.write_pty_async(&s.id, &payload).await, "paced write failed");
    let got = wait_for(&tmp.path().join("received"), 30).await;
    let partial = std::fs::read(tmp.path().join("partial")).unwrap_or_default();
    assert!(got, "receiver got {} of {} bytes; head={:?}", partial.len(), payload.len(), String::from_utf8_lossy(&partial[..partial.len().min(30)]));
    let actual = std::fs::read(tmp.path().join("received")).unwrap();
    assert_eq!(actual.len(), payload.len());
    assert_eq!(actual, payload.as_bytes(), "bytes differ");
    assert!(s.process_alive(), "receiver must still be alive");
    std::fs::write(tmp.path().join("done"), "").unwrap();
    assert!(mgr.kill_terminal(&s.id));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!s.process_alive());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_pty_read_lands_in_history_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8596));
    let env = base_env(&[("PRINT_LINES", "20000".into())]);
    let s = mgr.spawn_argv("lines", &child_argv("print_lines_child"), tmp.path(), &env, 30, 120).unwrap();
    let t = Instant::now();
    while !history_text(&s).contains("END-OF-LINES") {
        assert!(t.elapsed() < Duration::from_secs(60), "never saw the end marker");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = history_text(&s).replace("\r\n", "\n");
    let mut last = -1i64;
    let mut count = 0;
    for line in text.lines() {
        // ConPTY may repaint, so lines can carry escapes; pick the numbered token.
        if let Some(i) = line.find('L') {
            if let Ok(n) = line[i + 1..].chars().take(5).collect::<String>().parse::<i64>() {
                if line[i + 1..].len() >= 5 && n == last + 1 {
                    last = n;
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 20000, "lines were lost between the PTY and history (last seen L{last:05})");
    mgr.kill_terminal(&s.id);
}

// ------------------------------------------------------------------ server helpers

async fn serve(mgr: Arc<PtyManager>, data: &Path) -> std::net::SocketAddr {
    let core = Arc::new(routes::AppState::new(SettingsStore::new(data)));
    let app = studio_server::app(&Services::basic(core, mgr));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn ws_req(addr: std::net::SocketAddr, path: &str, origin: Option<&str>) -> tungstenite::handshake::client::Request {
    let mut r = format!("ws://{addr}{path}").into_client_request().unwrap();
    if let Some(o) = origin {
        r.headers_mut().insert("origin", o.parse().unwrap());
    }
    r
}

fn status_of(e: tungstenite::Error) -> u16 {
    match e {
        tungstenite::Error::Http(resp) => resp.status().as_u16(),
        other => panic!("expected an HTTP rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_origin_rule_runs_before_accept() {
    let data = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8595));
    let addr = serve(mgr, data.path()).await;
    // absent Origin: refused on the WS (allowed on HTTP)
    let e = tokio_tungstenite::connect_async(ws_req(addr, "/ws/terminal/nope?replay=1", None)).await.unwrap_err();
    assert_eq!(status_of(e), 403);
    let e = tokio_tungstenite::connect_async(ws_req(addr, "/ws/terminal/nope", Some("https://evil.example"))).await.unwrap_err();
    assert_eq!(status_of(e), 403);
    let e = tokio_tungstenite::connect_async(ws_req(addr, "/ws/terminal/nope", Some("null"))).await.unwrap_err();
    assert_eq!(status_of(e), 403);
    // positive twin: allowed origin + unknown id = 101 then close 4004
    let (mut ws, resp) = tokio_tungstenite::connect_async(ws_req(addr, "/ws/terminal/nope", Some("tauri://localhost"))).await.unwrap();
    assert_eq!(resp.status().as_u16(), 101);
    match ws.next().await {
        Some(Ok(Message::Close(Some(f)))) => {
            assert_eq!(u16::from(f.code), 4004);
            assert_eq!(f.reason.as_str(), "Terminal not found");
        }
        other => panic!("expected close 4004, got {other:?}"),
    }
}

async fn next_json(ws: &mut (impl StreamExt<Item = Result<Message, tungstenite::Error>> + Unpin)) -> serde_json::Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(60), ws.next()).await.expect("ws timeout") /* CI runners start the shell slowly */ {
            Some(Ok(Message::Text(t))) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                    return v;
                }
                return serde_json::json!({"raw": t.as_str()});
            }
            Some(Ok(_)) => continue,
            other => panic!("socket ended: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_frames_cursor_and_latest_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8594));
    let env = base_env(&[("PRINT_LINES", "3000".into())]);
    let s = mgr.spawn_argv("replay", &child_argv("print_lines_child"), tmp.path(), &env, 30, 120).unwrap();
    let t = Instant::now();
    while !history_text(&s).contains("END-OF-LINES") {
        assert!(t.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let seq_now = s.history.lock().unwrap().sequence;
    let addr = serve(mgr.clone(), data.path()).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req(addr, "/ws/terminal/replay?replay=1", Some("tauri://localhost")))
        .await
        .unwrap();
    let start = next_json(&mut ws).await;
    assert_eq!(start, serde_json::json!({"type": "replay_start", "reset": true, "truncated": false}));
    let mut text = String::new();
    let mut last_seq = 0u64;
    loop {
        let f = next_json(&mut ws).await;
        match f["type"].as_str() {
            Some("output") => {
                let seq = f["seq"].as_u64().unwrap();
                assert!(seq > last_seq, "seq must increase");
                last_seq = seq;
                assert!(f["data"].as_str().unwrap().len() <= 64 * 1024 || seq == last_seq);
                text.push_str(f["data"].as_str().unwrap());
            }
            Some("replay_end") => {
                assert_eq!(f["seq"].as_u64().unwrap(), last_seq);
                break;
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert!(last_seq >= seq_now, "replay must reach the sequence at connect");
    assert!(text.contains("END-OF-LINES"));
    // a cursor that is up to date: replay_start reset=false, no output, replay_end
    let (mut ws2, _) = tokio_tungstenite::connect_async(ws_req(
        addr,
        &format!("/ws/terminal/replay?replay=1&after={last_seq}"),
        Some("tauri://localhost"),
    ))
    .await
    .unwrap();
    assert_eq!(next_json(&mut ws2).await, serde_json::json!({"type": "replay_start", "reset": false, "truncated": false}));
    assert_eq!(next_json(&mut ws2).await, serde_json::json!({"type": "replay_end", "seq": last_seq}));
    // ws2 superseded ws: a resize now is reported to ws2 only
    assert!(mgr.resize_terminal("replay", &serde_json::json!(100), &serde_json::json!(20)));
    assert_eq!(next_json(&mut ws2).await, serde_json::json!({"type": "resize", "cols": 100, "rows": 20}));
    let stale = tokio::time::timeout(Duration::from_millis(1500), ws.next()).await;
    assert!(stale.is_err(), "a superseded socket must not receive frames: {stale:?}");
    let _ = ws2.close(None).await;
    mgr.kill_terminal("replay");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shell_session_round_trip_over_rest_and_ws() {
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let data = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8593));
    let core = Arc::new(routes::AppState::new(SettingsStore::new(data.path())));
    let app = studio_server::app(&Services::basic(core, mgr.clone()));
    let body = serde_json::json!({"name": "sh", "harness": "shell", "workdir": data.path().to_string_lossy()});
    let req = axum::http::Request::post("/api/terminals")
        .header("host", "127.0.0.1:8520")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let v: serde_json::Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["model"], "shell");
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "name", "model", "provider", "created_at"]);

    let addr = serve(mgr.clone(), data.path()).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req(addr, &format!("/ws/terminal/{id}?replay=1"), Some("tauri://localhost")))
        .await
        .unwrap();
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut typed = false;
    let re = regex::Regex::new(r"(?m)^hi\s*$").unwrap();
    loop {
        assert!(Instant::now() < deadline, "never saw 'hi'; output: {seen:?}");
        let f = next_json(&mut ws).await;
        if f["type"] == "output" {
            seen.push_str(&studio_server::state_tracker::strip_ansi(f["data"].as_str().unwrap()));
        }
        if !typed && seen.contains("PS ") {
            ws.send(Message::Text("echo hi\r".into())).await.unwrap();
            typed = true;
        }
        if typed && re.is_match(&seen.replace('\r', "")) {
            break;
        }
    }
    let list = app
        .clone()
        .oneshot(axum::http::Request::get("/api/terminals").header("host", "127.0.0.1:8520").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let lv: serde_json::Value = serde_json::from_slice(&list.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let rec = &lv["terminals"][0];
    let keys: Vec<&str> = rec.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "id", "name", "name_source", "cli_title", "model", "live_model", "provider", "harness", "created_at", "working_dir",
            "parent_id", "codex_session_id", "jsonl_path", "claude_session_id", "bypass_permissions", "cols", "rows", "alive",
            "activity_state", "tokens", "cost", "context_percent"
        ]
    );
    assert_eq!(lv["agent_approvals"], serde_json::json!([]));
    let del = app
        .clone()
        .oneshot(
            axum::http::Request::delete(format!("/api/terminals/{id}")).header("host", "127.0.0.1:8520").body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
    let dv: serde_json::Value = serde_json::from_slice(&del.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dv, serde_json::json!({"status": "killed", "id": id}));
}
