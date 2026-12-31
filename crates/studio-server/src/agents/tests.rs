//! Ports of `web/tests/test_agent_spawn.py` and `test_agent_standing.py`.
//! No CLI is launched: sessions are bare records in a real `PtyManager`, and the
//! four primitives (spawn, paste, idle, write) are recorders.

use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

type Spawned = Arc<Mutex<Vec<(Map<String, Value>, String, BTreeMap<String, String>)>>>;
type Log = Arc<Mutex<Vec<(String, String)>>>;

struct World {
    mgr: Arc<PtyManager>,
    api: Arc<AgentApi>,
    app: Router,
    spawned: Spawned,
    pasted: Log,
    written: Log,
    home: tempfile::TempDir,
    _data: tempfile::TempDir,
}

pub(super) fn session(id: &str, parent: Option<&str>, token: &str, name: &str, harness: &str, state: &'static str, bypass: bool) -> Arc<TerminalSession> {
    let mut s = TerminalSession::bare(id, harness, "C:/repo");
    s.parent_id = std::sync::RwLock::new(parent.map(str::to_string));
    s.spawn_token = token.to_string();
    s.bypass_permissions = bypass;
    {
        let m = s.meta.get_mut().unwrap();
        m.name = name.to_string();
        m.model = "sonnet".into();
    }
    s.tracker.get_mut().unwrap().state = state;
    Arc::new(s)
}

fn world() -> World {
    world_with(|_| {})
}

fn world_with(tweak: impl FnOnce(&mut Tuning)) -> World {
    let data = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(data.path(), 8520).with_home(home.path().to_path_buf()));
    let spawned: Spawned = Arc::new(Mutex::new(Vec::new()));
    let pasted: Log = Arc::new(Mutex::new(Vec::new()));
    let written: Log = Arc::new(Mutex::new(Vec::new()));
    let n = Arc::new(AtomicUsize::new(0));

    let (m, sp, counter) = (mgr.clone(), spawned.clone(), n.clone());
    let spawn: SpawnFn = Arc::new(move |body, parent, orch| {
        let (m, sp, counter) = (m.clone(), sp.clone(), counter.clone());
        Box::pin(async move {
            let i = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("child{i}");
            let s = session(
                &id,
                Some(&parent),
                &format!("tok-{id}"),
                body["name"].as_str().unwrap(),
                body["harness"].as_str().unwrap(),
                "idle",
                false,
            );
            sp.lock().unwrap().push((body, parent, orch));
            m.insert(s.clone());
            Ok(s)
        })
    });
    let pl = pasted.clone();
    let paste: PasteFn = Arc::new(move |id, text| {
        let pl = pl.clone();
        Box::pin(async move {
            pl.lock().unwrap().push((id, text));
            true
        })
    });
    let idle: IdleFn = Arc::new(|_, _| Box::pin(async { true }));
    let wl = written.clone();
    let write: WriteFn = Arc::new(move |id, data| {
        let wl = wl.clone();
        Box::pin(async move {
            wl.lock().unwrap().push((id, data));
            true
        })
    });
    let mut t = Tuning { poll: Duration::from_millis(10), clear_confirm: Duration::from_millis(200), ..Tuning::default() };
    tweak(&mut t);
    let api = Arc::new(AgentApi::with_deps(mgr.clone(), Deps { spawn, paste, idle, write }).with_home(home.path().to_path_buf()).with_tuning(t));
    mgr.insert(session("p1", None, "tok-p1", "Session 3", "claude-code", "idle", false));
    mgr.insert(session("p2", None, "tok-p2", "Other", "claude-code", "idle", false));
    let app = router(api.clone());
    World { mgr, api, app, spawned, pasted, written, home, _data: data }
}

async fn call(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> (u16, Value) {
    call_h(app, method, path, token, body, &[]).await
}

async fn call_h(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>, extra: &[(&str, &str)]) -> (u16, Value) {
    let mut b = Request::builder().method(method).uri(path).header("host", "127.0.0.1:8520");
    if let Some(t) = token {
        b = b.header("x-plexar-session-token", t);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn set_state(s: &Arc<TerminalSession>, state: &'static str) {
    s.tracker.lock().unwrap().state = state;
}

fn get(w: &World, id: &str) -> Arc<TerminalSession> {
    w.mgr.all().into_iter().find(|s| s.id == id).expect("session")
}

fn feed(s: &Arc<TerminalSession>, data: &str) {
    s.history.lock().unwrap().append(data);
}

#[tokio::test]
async fn missing_or_wrong_token_is_401_and_spawns_nothing() {
    let w = world();
    assert_eq!(call(&w.app, "POST", "/api/agent/spawn", None, Some(json!({}))).await.0, 401);
    assert_eq!(call(&w.app, "POST", "/api/agent/spawn", Some("nope"), Some(json!({}))).await.0, 401);
    assert!(w.spawned.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spawn_sets_parent_from_token_and_names_children_n_dot_k() {
    let w = world();
    let r1 = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    let r2 = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"parent_id": "p2"}))).await;
    assert_eq!((r1.0, r2.0), (201, 201));
    let sp = w.spawned.lock().unwrap();
    assert_eq!(sp.iter().map(|s| s.1.as_str()).collect::<Vec<_>>(), ["p1", "p1"]);
    assert_eq!(sp.iter().map(|s| s.0["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Session 3.1", "Session 3.2"]);
    assert_eq!(r1.1["worker"]["parent_id"], "p1");
    assert_eq!(r1.1["prompt_queued"], false);
    assert_eq!(r1.1["orch"], json!({}));
}

#[tokio::test]
async fn worker_never_gets_more_permission_than_parent() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"bypassPermissions": true}))).await;
    assert_eq!(w.spawned.lock().unwrap()[0].0["bypassPermissions"], false);
}

#[tokio::test]
async fn depth_is_one() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    let r = call(&w.app, "POST", "/api/agent/spawn", Some("tok-child1"), Some(json!({}))).await;
    assert_eq!(r.0, 403);
    assert_eq!(w.spawned.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn no_child_cap() {
    let w = world();
    for _ in 0..12 {
        assert_eq!(call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await.0, 201);
    }
}

#[tokio::test]
async fn only_the_parent_can_prompt_read_or_close_its_worker() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    for tok in ["tok-p2", "tok-child1"] {
        assert_eq!(call(&w.app, "POST", "/api/agent/child1/prompt", Some(tok), Some(json!({"text": "x"}))).await.0, 404);
        assert_eq!(call(&w.app, "GET", "/api/agent/child1/read", Some(tok), None).await.0, 404);
        assert_eq!(call(&w.app, "DELETE", "/api/agent/child1", Some(tok), None).await.0, 404);
    }
    let ok = call(&w.app, "POST", "/api/agent/Session%203.1/prompt", Some("tok-p1"), Some(json!({"text": "go"}))).await;
    assert_eq!(ok.0, 200);
    assert_eq!(*w.pasted.lock().unwrap(), vec![("child1".to_string(), "go".to_string())]);
    let gone = call(&w.app, "DELETE", "/api/agent/child1", Some("tok-p1"), None).await;
    assert_eq!(gone.0, 200);
    assert_eq!(gone.1, json!({"ok": true, "closed": "child1"}));
    assert!(!w.mgr.all().iter().any(|s| s.id == "child1"), "the child was killed");
}

#[tokio::test]
async fn prompt_refuses_a_blocked_worker() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    set_state(&get(&w, "child1"), "waiting");
    let r = call(&w.app, "POST", "/api/agent/child1/prompt", Some("tok-p1"), Some(json!({"text": "go"}))).await;
    assert_eq!(r.0, 409);
    assert!(w.pasted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn children_lists_only_own_live_workers() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p2"), Some(json!({}))).await;
    let r = call(&w.app, "GET", "/api/agent/children", Some("tok-p1"), None).await;
    let ids: Vec<_> = r.1["children"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, ["child1"]);
}

#[tokio::test]
async fn whoami_reports_depth_and_never_a_token() {
    let w = world();
    let (st, body) = call(&w.app, "GET", "/api/agent/whoami", Some("tok-p1"), None).await;
    assert_eq!(st, 200);
    assert_eq!(body["can_spawn"], true);
    assert!(body["max_children"].is_null());
    assert!(!body.to_string().contains("tok-p1"));
}

#[tokio::test]
async fn wait_returns_waiting_state() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    set_state(&get(&w, "child1"), "waiting");
    let r = call(&w.app, "GET", "/api/agent/child1/wait?until=waiting&timeout_ms=2000", Some("tok-p1"), None).await;
    assert_eq!(r.1, json!({"state": "waiting", "timed_out": false, "saw_activity": true, "stalled": false}));
}

#[tokio::test]
async fn bad_integer_query_is_422_before_auth() {
    let w = world();
    let (st, body) = call(&w.app, "GET", "/api/agent/x/wait?timeout_ms=abc", None, None).await;
    assert_eq!(st, 422);
    assert_eq!(body["detail"][0]["loc"], json!(["query", "timeout_ms"]));
}

#[tokio::test]
async fn browser_origin_is_still_refused() {
    let w = world();
    let r = call_h(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({})), &[("origin", "http://evil.example")]).await;
    assert_eq!(r.0, 403);
    assert!(w.spawned.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spawn_token_is_never_serialized() {
    let w = world();
    let d = w.mgr.session_to_dict(&get(&w, "p1"));
    assert!(!d.to_string().contains("tok-p1"));
    assert!(!w.api.summary(&get(&w, "p1")).to_string().contains("tok-p1"));
}

#[test]
fn constant_time_compare() {
    assert!(ct_eq(b"abc", b"abc"));
    assert!(!ct_eq(b"abc", b"abd"));
    assert!(!ct_eq(b"abc", b"abcd"));
}

// ---- herdr-parity surface

#[tokio::test]
async fn plexar_alias_spawns_the_plexar_harness_with_its_default_model() {
    let w = world();
    let r = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "plexar"}))).await;
    assert_eq!(r.0, 201);
    let sp = w.spawned.lock().unwrap();
    assert_eq!(sp[0].0["harness"], "plexar-harness");
    assert_eq!(sp[0].0["model"], "");
    assert_eq!(sp[0].0["effort"], "");
}

#[tokio::test]
async fn a_foreign_harness_needs_an_explicit_model() {
    let w = world();
    let r = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "codex"}))).await;
    assert_eq!(r.0, 400);
    assert!(r.1["error"].as_str().unwrap().contains("model is required"));
    assert!(w.spawned.lock().unwrap().is_empty());
}

#[tokio::test]
async fn shell_worker_runs_commands_and_refuses_prompts() {
    let w = world();
    let bad = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "shell", "prompt": "x"}))).await;
    let ok = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "shell", "name": "sh"}))).await;
    let run = call(&w.app, "POST", "/api/agent/sh/run", Some("tok-p1"), Some(json!({"command": "npm test"}))).await;
    let multi = call(&w.app, "POST", "/api/agent/sh/run", Some("tok-p1"), Some(json!({"command": "a\nb"}))).await;
    let prompt = call(&w.app, "POST", "/api/agent/sh/prompt", Some("tok-p1"), Some(json!({"text": "hi"}))).await;
    let wait = call(&w.app, "GET", "/api/agent/sh/wait", Some("tok-p1"), None).await;
    assert_eq!(bad.0, 400);
    assert_eq!(ok.0, 201);
    assert_eq!(ok.1["worker"]["state"], "n/a");
    assert_eq!(run.0, 200);
    assert_eq!(run.1["after"], 0);
    assert_eq!(*w.written.lock().unwrap(), vec![("child1".to_string(), "npm test\r".to_string())]);
    assert_eq!((multi.0, prompt.0, wait.0), (400, 409, 409));
}

#[tokio::test]
async fn run_is_refused_on_an_agent_worker() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    let r = call(&w.app, "POST", "/api/agent/child1/run", Some("tok-p1"), Some(json!({"command": "ls"}))).await;
    assert_eq!(r.0, 409);
    assert!(w.written.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keys_are_validated_as_a_whole_before_writing() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    set_state(&get(&w, "child1"), "waiting"); // keys still allowed
    let bad = call(&w.app, "POST", "/api/agent/child1/keys", Some("tok-p1"), Some(json!({"keys": ["esc", "bogus"]}))).await;
    let ok = call(&w.app, "POST", "/api/agent/child1/keys", Some("tok-p1"), Some(json!({"keys": "esc ctrl+c enter"}))).await;
    let foreign = call(&w.app, "POST", "/api/agent/child1/keys", Some("tok-p2"), Some(json!({"keys": ["esc"]}))).await;
    assert_eq!(bad.0, 400);
    assert_eq!(bad.1["error"], "unknown keys: ['bogus']");
    assert_eq!(ok.0, 200);
    assert_eq!(ok.1, json!({"ok": true, "sent": 3}));
    assert_eq!(*w.written.lock().unwrap(), vec![("child1".to_string(), "\x1b\x03\r".to_string())]);
    assert_eq!(foreign.0, 404);
    let too_many = call(&w.app, "POST", "/api/agent/child1/keys", Some("tok-p1"), Some(json!({"keys": vec!["a"; 65]}))).await;
    assert_eq!(too_many.0, 400);
}

#[tokio::test]
async fn wait_output_matches_existing_and_respects_after() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "shell", "name": "sh"}))).await;
    let c = get(&w, "child1");
    feed(&c, "\x1b[32m12 passed\x1b[0m\r\n");
    feed(&c, "$ ");
    let hit = call(&w.app, "GET", "/api/agent/sh/wait-output?regex=(%5Cd%2B)%20passed&timeout_ms=0", Some("tok-p1"), None).await;
    let miss = call(&w.app, "GET", "/api/agent/sh/wait-output?match=passed&after=1&timeout_ms=0", Some("tok-p1"), None).await;
    let both = call(&w.app, "GET", "/api/agent/sh/wait-output?match=a&regex=b", Some("tok-p1"), None).await;
    let badre = call(&w.app, "GET", "/api/agent/sh/wait-output?regex=(", Some("tok-p1"), None).await;
    let neither = call(&w.app, "GET", "/api/agent/sh/wait-output", Some("tok-p1"), None).await;
    assert_eq!(hit.1, json!({"matched": true, "line": "12 passed", "timed_out": false, "ended": false}));
    assert_eq!(miss.1["matched"], false);
    assert_eq!(miss.1["timed_out"], true);
    assert_eq!((both.0, badre.0, neither.0), (400, 400, 400));
}

#[tokio::test]
async fn wait_output_on_a_dead_worker_reports_ended() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"harness": "shell", "name": "sh"}))).await;
    get(&w, "child1").set_alive(false, "test");
    let r = call(&w.app, "GET", "/api/agent/child1/wait-output?match=zzz&timeout_ms=5000", Some("tok-p1"), None).await;
    assert_eq!(r.1, json!({"matched": false, "line": null, "timed_out": false, "ended": true}));
}

#[tokio::test]
async fn read_ansi_keeps_escapes_and_text_strips_them() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    feed(&get(&w, "child1"), "\x1b[31mred\x1b[0m\r\n");
    let text = call(&w.app, "GET", "/api/agent/child1/read", Some("tok-p1"), None).await;
    let ansi = call(&w.app, "GET", "/api/agent/child1/read?format=ansi", Some("tok-p1"), None).await;
    let bad = call(&w.app, "GET", "/api/agent/child1/read?format=html", Some("tok-p1"), None).await;
    assert_eq!(text.1["screen"], "red");
    assert!(ansi.1["screen"].as_str().unwrap().contains("\x1b[31m"));
    assert_eq!(bad.0, 400);
    assert!(text.1["latest_assistant"].is_null());
}

#[tokio::test]
async fn settled_wait_without_activity_reports_stalled() {
    let w = world_with(|t| t.activity_grace = Duration::ZERO);
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    let r = call(&w.app, "GET", "/api/agent/child1/wait?timeout_ms=2000", Some("tok-p1"), None).await;
    assert_eq!(r.1["stalled"], true);
    assert_eq!(r.1["saw_activity"], false);
}

#[tokio::test]
async fn peers_are_read_only_and_exclude_self_and_workers() {
    let w = world();
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({}))).await;
    let r = call(&w.app, "GET", "/api/agent/peers", Some("tok-p1"), None).await;
    let ctl = call(&w.app, "POST", "/api/agent/p2/prompt", Some("tok-p1"), Some(json!({"text": "x"}))).await;
    let ids: Vec<_> = r.1["peers"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, ["p2"]);
    assert_eq!(ctl.0, 404);
}

fn git_available() -> bool {
    crate::process::hidden_command("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

#[tokio::test]
async fn worktree_worker_gets_its_own_checkout() {
    if !git_available() {
        eprintln!("git not available; skipping");
        return;
    }
    let w = world();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let g = |args: &[&str]| {
        assert!(crate::process::hidden_command("git").arg("-C").arg(&repo).args(args).output().unwrap().status.success(), "git {args:?}");
    };
    g(&["init", "-q"]);
    g(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"]);
    let mut p1 = TerminalSession::bare("wt", "claude-code", &repo.to_string_lossy());
    p1.spawn_token = "tok-wt".into();
    p1.meta.get_mut().unwrap().name = "WT".into();
    p1.meta.get_mut().unwrap().model = "sonnet".into();
    w.mgr.insert(Arc::new(p1));
    let r = call(&w.app, "POST", "/api/agent/spawn", Some("tok-wt"), Some(json!({"worktree": "feat/x"}))).await;
    let dup = call(&w.app, "POST", "/api/agent/spawn", Some("tok-wt"), Some(json!({"worktree": "feat/x"}))).await;
    let bad = call(&w.app, "POST", "/api/agent/spawn", Some("tok-wt"), Some(json!({"worktree": "../escape"}))).await;
    assert_eq!(r.0, 201, "{r:?}");
    let workdir = w.spawned.lock().unwrap()[0].0["workdir"].as_str().unwrap().to_string();
    let wt = std::path::PathBuf::from(&workdir);
    assert_eq!(wt.file_name().unwrap(), "feat-x");
    assert_eq!(wt.parent().unwrap().file_name().unwrap(), "repo-worktrees");
    let branch = crate::process::hidden_command("git").arg("-C").arg(&wt).args(["branch", "--show-current"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feat/x");
    assert_eq!((dup.0, bad.0), (400, 400));
}

#[tokio::test]
async fn orch_identity_is_echoed_only_when_valid() {
    let w = world();
    let sha = "a".repeat(64);
    let r = call(
        &w.app,
        "POST",
        "/api/agent/spawn",
        Some("tok-p1"),
        Some(json!({"orch_run": "run-1", "orch_node": "bad node!", "brief_sha256": sha})),
    )
    .await;
    assert_eq!(r.1["orch"], json!({"orch_run": "run-1", "brief_sha256": sha}));
    let sp = w.spawned.lock().unwrap();
    assert_eq!(sp[0].2.get("PLEXAR_ORCH_RUN").map(String::as_str), Some("run-1"));
    assert!(!sp[0].2.contains_key("PLEXAR_ORCH_NODE"));
}

#[tokio::test]
async fn a_name_cannot_be_reused_and_a_twin_elsewhere_is_refused() {
    let w = world();
    w.mgr.insert(session("w9", Some("p2"), "tok-w9", "FW-World", "claude-code", "idle", false));
    let twin = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"name": "FW-World"}))).await;
    assert_eq!(twin.0, 409);
    assert_eq!(twin.1["live_elsewhere"]["id"], "w9");
    assert!(w.spawned.lock().unwrap().is_empty());
    call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"name": "mine"}))).await;
    let dup = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"name": "mine"}))).await;
    assert_eq!(dup.0, 409);
    assert_eq!(dup.1["error"], "this session already has a live worker named 'mine'");
}

#[tokio::test]
async fn an_initial_prompt_is_delivered_when_the_worker_is_ready() {
    let w = world();
    let r = call(&w.app, "POST", "/api/agent/spawn", Some("tok-p1"), Some(json!({"prompt": "Review the diff"}))).await;
    assert_eq!(r.1["prompt_queued"], true);
    for _ in 0..100 {
        if !w.pasted.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*w.pasted.lock().unwrap(), vec![("child1".to_string(), "Review the diff".to_string())]);
}

#[tokio::test]
async fn static_routes_beat_the_ref_param() {
    // `/api/agent/self/refresh` and `/api/agent/approvals/{id}` coexist with `/api/agent/{rf}/...`.
    let w = world();
    let r = call(&w.app, "POST", "/api/agent/self/refresh", Some("tok-p1"), Some(json!({"prompt": "boot"}))).await;
    assert_eq!(r.0, 202);
    let s = call(&w.app, "GET", &format!("/api/agent/approvals/{}", r.1["approval"]["id"].as_str().unwrap()), Some("tok-p1"), None).await;
    assert_eq!(s.0, 200);
    assert_eq!(call(&w.app, "GET", "/api/agent/self/wait", Some("tok-p1"), None).await.0, 404);
}

// ---- standing agents

async fn answer(w: &World, aid: &str, approve: bool) -> (u16, Value) {
    call(&w.app, "POST", &format!("/api/agent-approvals/{aid}"), None, Some(json!({"approve": approve}))).await
}

#[tokio::test]
async fn peers_list_another_sessions_workers_with_their_parent() {
    let w = world();
    w.mgr.insert(session("w9", Some("p2"), "tok-w9", "FW-World", "claude-code", "idle", false));
    let peers = call(&w.app, "GET", "/api/agent/peers", Some("tok-p1"), None).await.1;
    let fw = peers["peers"].as_array().unwrap().iter().find(|p| p["id"] == "w9").unwrap().clone();
    assert_eq!(fw["parent_id"], "p2");
    assert_eq!(fw["parent_name"], "Other");
    assert_eq!(fw["orphaned"], false);
    w.mgr.insert(session("w10", Some("ghost"), "tok-w10", "Lost", "claude-code", "idle", false));
    let peers = call(&w.app, "GET", "/api/agent/peers", Some("tok-p1"), None).await.1;
    let lost = peers["peers"].as_array().unwrap().iter().find(|p| p["id"] == "w10").unwrap().clone();
    assert_eq!(lost["orphaned"], true);
    assert!(lost["parent_name"].is_null());
}

#[tokio::test]
async fn adopt_waits_for_the_user_then_reparents() {
    let w = world();
    w.mgr.insert(session("w9", Some("p2"), "tok-w9", "FW-World", "claude-code", "idle", false));
    let r = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "FW-World"}))).await;
    assert_eq!(r.0, 202);
    let aid = r.1["approval"]["id"].as_str().unwrap().to_string();
    assert_eq!(r.1["approval"]["kind"], "adopt");
    // Not yet mine: pending means no control.
    assert_eq!(call(&w.app, "POST", "/api/agent/w9/prompt", Some("tok-p1"), Some(json!({"text": "hi"}))).await.0, 404);
    let listed = call(&w.app, "GET", "/api/agent-approvals", None, None).await.1;
    assert_eq!(listed["approvals"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect::<Vec<_>>(), [aid.as_str()]);
    assert_eq!(answer(&w, &aid, true).await.1["approval"]["status"], "done");
    assert_eq!(w.api.parent_of(&get(&w, "w9")).as_deref(), Some("p1"));
    assert_eq!(call(&w.app, "POST", "/api/agent/w9/prompt", Some("tok-p1"), Some(json!({"text": "hi"}))).await.0, 200);
    let st = call(&w.app, "GET", &format!("/api/agent/approvals/{aid}"), Some("tok-p1"), None).await.1;
    assert_eq!(st["approval"]["status"], "done");
    assert_eq!(st["approval"]["detail"], "adopted (previous parent: p2)");
    // Another session cannot read my request.
    assert_eq!(call(&w.app, "GET", &format!("/api/agent/approvals/{aid}"), Some("tok-p2"), None).await.0, 404);
    // Re-adopting an own worker is a no-op.
    let again = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "w9"}))).await;
    assert_eq!(again.0, 200);
    assert_eq!(again.1["already"], true);
}

#[tokio::test]
async fn denied_adopt_changes_nothing() {
    let w = world();
    let aid = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1["approval"]["id"].as_str().unwrap().to_string();
    let r = answer(&w, &aid, false).await.1;
    assert_eq!(r["approval"]["status"], "denied");
    assert_eq!(r["approval"]["detail"], "the user declined");
    assert_eq!(w.api.parent_of(&get(&w, "p2")), None);
    assert_eq!(answer(&w, &aid, true).await.0, 404, "answered requests are no longer pending");
    assert_eq!(call(&w.app, "POST", "/api/agent-approvals/zzz", None, Some(json!({"approve": "yes"}))).await.0, 400);
}

#[tokio::test]
async fn re_requesting_the_same_adopt_returns_the_same_approval() {
    let w = world();
    let a = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1;
    let b = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1;
    assert_eq!(a["approval"]["id"], b["approval"]["id"]);
    assert_eq!(w.api.pending_approvals().len(), 1);
}

#[tokio::test]
async fn adopt_refuses_escalation_depth_and_rechecks_at_approval() {
    let w = world();
    w.mgr.insert(session("p3", None, "tok-p3", "Root", "claude-code", "idle", true));
    assert_eq!(call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p3"}))).await.0, 403);
    let aid = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1["approval"]["id"].as_str().unwrap().to_string();
    w.mgr.insert(session("w5", Some("p2"), "tok-w5", "late", "claude-code", "idle", false)); // p2 gains a worker
    let r = answer(&w, &aid, true).await;
    assert_eq!(r.0, 409);
    assert_eq!(r.1["approval"]["status"], "failed");
    assert_eq!(w.api.parent_of(&get(&w, "p2")), None);
    // A worker cannot adopt; nobody adopts themselves; unknown peers are 404.
    assert_eq!(call(&w.app, "POST", "/api/agent/adopt", Some("tok-w5"), Some(json!({"peer": "p1"}))).await.0, 403);
    assert_eq!(call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "nobody"}))).await.0, 404);
    assert_eq!(call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": " "}))).await.0, 400);
}

#[tokio::test]
async fn adopt_refuses_an_ambiguous_name() {
    let w = world();
    w.mgr.insert(session("a1", None, "t-a1", "Twin", "claude-code", "idle", false));
    w.mgr.insert(session("a2", None, "t-a2", "Twin", "claude-code", "idle", false));
    let r = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "Twin"}))).await;
    assert_eq!(r.0, 409);
    assert_eq!(r.1["error"], "2 live sessions are named 'Twin'; use an id from peers");
}

const CLEARED: &str = "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/clear</command-name>\"}}\n";

fn transcripts_dir(w: &World) -> std::path::PathBuf {
    let d = crate::jsonl_discovery::claude_projects_dir(w.home.path(), "C:/repo");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("old-conv.jsonl"), "{\"type\":\"user\"}\n").unwrap();
    d
}

/// A paste recorder that also drops a new transcript when `/clear` arrives.
fn world_with_paste(on_paste: impl Fn(&str, &str) + Send + Sync + 'static) -> World {
    let mut w = world();
    let pl = w.pasted.clone();
    let paste: PasteFn = Arc::new(move |id, text| {
        on_paste(&id, &text);
        pl.lock().unwrap().push((id, text));
        Box::pin(async { true })
    });
    let deps = Deps { paste, ..w.api.deps.clone() };
    let api = Arc::new(AgentApi::with_deps(w.mgr.clone(), deps).with_home(w.home.path().to_path_buf()).with_tuning(w.api.tuning.clone()));
    w.app = router(api.clone());
    w.api = api;
    w
}

#[tokio::test]
async fn clear_is_confirmed_by_the_new_transcript_and_follows_it() {
    // A recorder that creates the transcript once `/clear` is pasted.
    let slot: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    let w = world_with_paste(move |_, text| {
        if text == "/clear" {
            if let Some(d) = s2.lock().unwrap().clone() {
                std::fs::write(d.join("new-conv.jsonl"), CLEARED).unwrap();
            }
        }
    });
    *slot.lock().unwrap() = Some(transcripts_dir(&w));
    w.mgr.insert(session("w1", Some("p1"), "tok-w1", "FW-QA", "claude-code", "idle", false));
    get(&w, "w1").meta.lock().unwrap().claude_session_id = Some("old-conv".into());
    let r = call(&w.app, "POST", "/api/agent/FW-QA/clear", Some("tok-p1"), Some(json!({"then_prompt": "Read BOOT.md"}))).await;
    assert_eq!(r.0, 200, "{r:?}");
    assert_eq!(r.1["confirmed"], true);
    assert_eq!(r.1["prompted"], true);
    assert_eq!(r.1["worker"], "w1");
    assert_eq!(get(&w, "w1").meta.lock().unwrap().claude_session_id.as_deref(), Some("new-conv"));
    assert_eq!(
        *w.pasted.lock().unwrap(),
        vec![("w1".to_string(), "/clear".to_string()), ("w1".to_string(), "Read BOOT.md".to_string())]
    );
}

#[tokio::test]
async fn a_repaint_does_not_confirm_a_claude_clear() {
    let slot: Arc<Mutex<Option<Arc<TerminalSession>>>> = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    let w = world_with_paste(move |_, _| {
        if let Some(s) = s2.lock().unwrap().as_ref() {
            feed(s, "\x1b[2J");
        }
    });
    transcripts_dir(&w);
    let child = session("w1", Some("p1"), "tok-w1", "FW-QA", "claude-code", "idle", false);
    w.mgr.insert(child.clone());
    *slot.lock().unwrap() = Some(child);
    let r = call(&w.app, "POST", "/api/agent/w1/clear", Some("tok-p1"), Some(json!({}))).await;
    assert_eq!(r.0, 200);
    assert_eq!(r.1["confirmed"], false);
}

#[tokio::test]
async fn a_transcript_another_session_holds_is_never_claimed() {
    let slot: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    let w = world_with_paste(move |_, _| {
        if let Some(d) = s2.lock().unwrap().clone() {
            std::fs::write(d.join("theirs.jsonl"), CLEARED).unwrap();
        }
    });
    *slot.lock().unwrap() = Some(transcripts_dir(&w));
    get(&w, "p2").meta.lock().unwrap().claude_session_id = Some("theirs".into());
    w.mgr.insert(session("w1", Some("p1"), "tok-w1", "FW-QA", "claude-code", "idle", false));
    let r = call(&w.app, "POST", "/api/agent/w1/clear", Some("tok-p1"), Some(json!({}))).await;
    assert_eq!(r.1["confirmed"], false);
    assert!(get(&w, "w1").meta.lock().unwrap().claude_session_id.is_none());
}

#[tokio::test]
async fn codex_clear_sends_new_and_is_confirmed_by_a_repaint() {
    let slot: Arc<Mutex<Option<Arc<TerminalSession>>>> = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    let w = world_with_paste(move |_, _| {
        if let Some(s) = s2.lock().unwrap().as_ref() {
            feed(s, "\x1b[2J");
        }
    });
    let child = session("w1", Some("p1"), "tok-w1", "cx", "codex", "idle", false);
    w.mgr.insert(child.clone());
    *slot.lock().unwrap() = Some(child);
    let r = call(&w.app, "POST", "/api/agent/w1/clear", Some("tok-p1"), Some(json!({}))).await;
    assert_eq!(r.1["confirmed"], true);
    assert_eq!(r.1["command"], "/new");
    assert_eq!(*w.pasted.lock().unwrap(), vec![("w1".to_string(), "/new".to_string())]);
}

#[tokio::test]
async fn clear_refuses_blocked_shell_and_foreign_workers() {
    let w = world();
    w.mgr.insert(session("w1", Some("p1"), "t1", "asks", "claude-code", "waiting", false));
    w.mgr.insert(session("w2", Some("p1"), "t2", "sh", "shell", "idle", false));
    w.mgr.insert(session("w3", Some("p2"), "t3", "theirs", "claude-code", "idle", false));
    assert_eq!(call(&w.app, "POST", "/api/agent/w1/clear", Some("tok-p1"), None).await.0, 409);
    assert_eq!(call(&w.app, "POST", "/api/agent/w2/clear", Some("tok-p1"), None).await.0, 409);
    assert_eq!(call(&w.app, "POST", "/api/agent/w3/clear", Some("tok-p1"), None).await.0, 404);
    assert!(w.pasted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn self_refresh_runs_only_after_approval() {
    let slot: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    let w = world_with_paste(move |_, text| {
        if text == "/clear" {
            if let Some(d) = s2.lock().unwrap().clone() {
                std::fs::write(d.join("fresh.jsonl"), CLEARED).unwrap();
            }
        }
    });
    *slot.lock().unwrap() = Some(transcripts_dir(&w));
    let r = call(&w.app, "POST", "/api/agent/self/refresh", Some("tok-p1"), Some(json!({"prompt": "Read HANDOFF.md"}))).await;
    assert_eq!(r.0, 202);
    assert!(w.pasted.lock().unwrap().is_empty());
    let aid = r.1["approval"]["id"].as_str().unwrap().to_string();
    assert_eq!(r.1["approval"]["kind"], "self_refresh");
    assert_eq!(r.1["approval"]["target_id"], "p1");
    assert_eq!(answer(&w, &aid, true).await.1["approval"]["status"], "approved");
    let mut st = Value::Null;
    for _ in 0..200 {
        st = call(&w.app, "GET", &format!("/api/agent/approvals/{aid}"), Some("tok-p1"), None).await.1["approval"].clone();
        if matches!(st["status"].as_str(), Some("done" | "failed")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(st["status"], "done", "{st}");
    assert_eq!(st["detail"], "confirmed");
    assert_eq!(
        *w.pasted.lock().unwrap(),
        vec![("p1".to_string(), "/clear".to_string()), ("p1".to_string(), "Read HANDOFF.md".to_string())]
    );
    assert_eq!(get(&w, "p1").meta.lock().unwrap().claude_session_id.as_deref(), Some("fresh"));
}

#[tokio::test]
async fn self_refresh_needs_a_prompt_and_a_clearable_harness() {
    let w = world();
    assert_eq!(call(&w.app, "POST", "/api/agent/self/refresh", Some("tok-p1"), Some(json!({}))).await.0, 400);
    w.mgr.insert(session("sh", None, "tok-sh", "term", "shell", "idle", false));
    assert_eq!(call(&w.app, "POST", "/api/agent/self/refresh", Some("tok-sh"), Some(json!({"prompt": "x"}))).await.0, 409);
}

#[tokio::test]
async fn events_report_a_blocked_worker_then_transitions() {
    let w = world();
    let w1 = session("w1", Some("p1"), "t1", "a", "claude-code", "busy", false);
    w.mgr.insert(w1.clone());
    w.mgr.insert(session("w2", Some("p1"), "t2", "b", "claude-code", "waiting", false));
    let first = call(&w.app, "GET", "/api/agent/events?timeout_ms=0", Some("tok-p1"), None).await.1;
    let pairs: Vec<_> = first["events"].as_array().unwrap().iter().map(|e| (e["name"].as_str().unwrap(), e["event"].as_str().unwrap())).collect();
    assert_eq!(pairs, [("b", "asking")]);
    set_state(&w1, "idle");
    let nxt = call(&w.app, "GET", &format!("/api/agent/events?after={}&timeout_ms=500", first["next"]), Some("tok-p1"), None).await.1;
    let e = &nxt["events"][0];
    assert_eq!((e["name"].as_str(), e["event"].as_str(), e["previous"].as_str()), (Some("a"), Some("idle"), Some("busy")));
    let quiet = call(&w.app, "GET", &format!("/api/agent/events?after={}&timeout_ms=0", nxt["next"]), Some("tok-p1"), None).await.1;
    assert_eq!(quiet["events"], json!([]));
    // A purged worker is reported gone.
    w.mgr.kill_terminal("w2");
    let gone = call(&w.app, "GET", &format!("/api/agent/events?after={}&timeout_ms=0", quiet["next"]), Some("tok-p1"), None).await.1;
    assert_eq!(gone["events"][0]["event"], "gone");
    assert_eq!(gone["events"][0]["previous"], "waiting");
}

#[tokio::test]
async fn pending_approvals_are_listed_for_the_terminals_poll() {
    let w = world();
    let aid = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1["approval"]["id"].as_str().unwrap().to_string();
    let pending = w.api.pending_approvals();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["id"], aid.as_str());
    assert_eq!(pending[0]["caller_name"], "Session 3");
    assert!(pending[0]["detail"].is_null());
}

#[tokio::test]
async fn approvals_expire_after_the_ttl() {
    let w = world();
    let aid = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1["approval"]["id"].as_str().unwrap().to_string();
    w.api.approvals.lock().unwrap().get_mut(&aid).unwrap().created_at -= approvals::APPROVAL_TTL_S + 1.0;
    assert!(w.api.pending_approvals().is_empty());
    let st = call(&w.app, "GET", &format!("/api/agent/approvals/{aid}"), Some("tok-p1"), None).await.1;
    assert_eq!(st["approval"]["status"], "expired");
    assert_eq!(st["approval"]["detail"], "no answer within 15 minutes");
}

#[tokio::test]
async fn approval_long_poll_returns_when_answered() {
    let w = world();
    let aid = call(&w.app, "POST", "/api/agent/adopt", Some("tok-p1"), Some(json!({"peer": "p2"}))).await.1["approval"]["id"].as_str().unwrap().to_string();
    let app = w.app.clone();
    let aid2 = aid.clone();
    let waiter = tokio::spawn(async move { call(&app, "GET", &format!("/api/agent/approvals/{aid2}?wait_ms=5000"), Some("tok-p1"), None).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    answer(&w, &aid, false).await;
    let (st, body) = waiter.await.unwrap();
    assert_eq!(st, 200);
    assert_eq!(body["approval"]["status"], "denied");
}

#[tokio::test]
async fn relay_delivers_cross_harness_and_enforces_boundaries() {
    let w = world();
    w.mgr.insert(session("ag1", None, "tok-ag1", "branchive", "antigravity", "idle", false));
    w.mgr.insert(session("sh1", None, "tok-sh1", "shellpane", "shell", "idle", false));
    w.mgr.insert(session("bp1", None, "tok-bp1", "power", "antigravity", "idle", true));
    w.mgr.insert(session("bp2", None, "tok-bp2", "power2", "claude-code", "idle", true));
    w.mgr.insert(session("wait1", None, "tok-w1", "asker", "codex", "waiting", false));

    let (st, body) = call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "branchive", "text": "ping"}))).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["file_handoff"], false);
    assert_eq!(body["from"], json!({"id": "p1", "name": "Session 3", "harness": "claude-code"}));
    assert_eq!(body["to"], json!({"id": "ag1", "name": "branchive", "harness": "antigravity"}));

    let (st, body) = call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "ag1", "text": "hi", "prefix": "[CUSTOM]"}))).await;
    assert_eq!(st, 200, "{body}");
    let (st, body) = call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "ag1", "text": "raw", "prefix": ""}))).await;
    assert_eq!(st, 200, "{body}");

    let big = "x".repeat(crate::mailbox::relay::RELAY_INLINE_MAX + 50);
    let (st, body) = call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "branchive", "text": big}))).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["file_handoff"], true);

    {
        let pasted = w.pasted.lock().unwrap();
        assert_eq!(pasted[0], ("ag1".to_string(), "[PEER MESSAGE from 'Session 3' (p1, claude-code)]\nping".to_string()));
        assert_eq!(pasted[1], ("ag1".to_string(), "[CUSTOM]\nhi".to_string()));
        assert_eq!(pasted[2], ("ag1".to_string(), "raw".to_string()));
        assert!(pasted[3].1.contains("saved to:"), "expected file handoff prompt, got: {}", pasted[3].1);
    }

    assert_eq!(call(&w.app, "POST", "/api/agent/relay", None, Some(json!({"peer": "ag1", "text": "x"}))).await.0, 401);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "p1", "text": "x"}))).await.0, 400);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "Session 3", "text": "x"}))).await.0, 400);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "shellpane", "text": "x"}))).await.0, 409);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "asker", "text": "x"}))).await.0, 409);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "power", "text": "x"}))).await.0, 403);
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-bp2"), Some(json!({"peer": "power", "text": "allowed"}))).await.0, 200);

    w.mgr.insert(session("dup1", None, "tok-d1", "twin", "claude-code", "idle", false));
    w.mgr.insert(session("dup2", None, "tok-d2", "twin", "antigravity", "idle", false));
    assert_eq!(call(&w.app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "twin", "text": "x"}))).await.0, 409);
}

#[tokio::test]
async fn relay_refuses_when_session_is_in_active_bridge() {
    use crate::mailbox::{MailboxApi, MailboxManager, MbDeps, SessionInfo};
    let w = world();
    let m = w.mgr.clone();
    let mb_deps = MbDeps {
        lookup: Arc::new(move |id| m.get_terminal(id).map(|s| SessionInfo { name: s.name(), alive: s.is_alive(), state: "idle".into() })),
        paste: Arc::new(|_, _| Box::pin(async { true })),
        idle: Arc::new(|_, _| Box::pin(async { true })),
    };
    let mb = Arc::new(MailboxApi::with_manager(Arc::new(MailboxManager::new(mb_deps)), "http://127.0.0.1:8520"));
    let api = Arc::new(
        AgentApi::with_deps(w.mgr.clone(), w.api.deps.clone())
            .with_home(w.home.path().to_path_buf())
            .with_tuning(w.api.tuning.clone())
            .with_mailbox(mb.clone()),
    );
    let app = router(api);
    let started = mb.manager().start("p1", &["p2".into()], "topic", 4, "http://127.0.0.1:8520").await;
    assert_eq!(started["ok"], true, "{started}");
    let (st, body) = call(&app, "POST", "/api/agent/relay", Some("tok-p1"), Some(json!({"peer": "p2", "text": "hi"}))).await;
    assert_eq!(st, 409, "{body}");
    mb.manager().shutdown_cleanup();
}
