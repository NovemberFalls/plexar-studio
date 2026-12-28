//! The wiring in `app()`: every M3 route is origin-guarded, the spend guard
//! refuses a session create with 409 BEFORE any spawn, and the new
//! session/system routes answer their contract shapes.

use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::io::Write;
use tower::ServiceExt;

struct Rig {
    _d: tempfile::TempDir,
    _home: tempfile::TempDir,
    dir: std::path::PathBuf,
    svc: Services,
}

fn rig_with_settings(settings: Option<Value>) -> Rig {
    let d = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    if let Some(s) = settings {
        std::fs::write(dir.join("settings.json"), s.to_string()).unwrap();
    }
    let m3 = M3::open(&dir, settings::SettingsStore::new(&dir)).unwrap();
    let uploads_dir = dir.join("uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let svc = Services::new(
        Arc::new(routes::AppState::new(settings::SettingsStore::new(&dir))),
        Arc::new(pty_manager::PtyManager::new(&dir, 8520).with_home(home.path().to_path_buf())),
        Arc::new(uploads::Uploads::at(&uploads_dir)),
        Some(m3),
        home.path().to_path_buf(),
        dir.clone(),
    );
    Rig { _d: d, _home: home, dir, svc }
}

async fn call(app: &Router, method: &str, uri: &str, origin: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn every_m3_route_is_origin_guarded() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    let (s, b) = call(&app, "GET", "/api/usage/report?range=7d", Some("http://evil.example"), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"], "forbidden");
    // positive twin: the real UI (no Origin, loopback Host) is served
    let (s, b) = call(&app, "GET", "/api/usage/report?range=7d", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.get("kpis").is_some());
    for uri in ["/api/usage/daily", "/api/usage/summary", "/api/reporting/models", "/api/pricing", "/api/pricing/models",
        "/api/spend/status", "/api/anthropic/usage", "/api/terminals/x/usage", "/api/history", "/api/system", "/health"] {
        let (s, _) = call(&app, "GET", uri, Some("http://evil.example"), None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri} must be origin-guarded");
    }
    // DNS rebinding: no Origin but a foreign Host
    let req = Request::builder().uri("/api/usage/report").header("host", "studio.example.com").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
}

/// A rig whose spend guard blocks new sessions (real cap exceeded).
fn blocked_rig(extra: Value) -> Rig {
    let mut settings = json!({"spend": {"caps": {"real_usd": 10}, "block": {"real": true},
        "enforce_on": {"bridges": false, "new_sessions": true}}});
    if let (Some(o), Some(e)) = (settings.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    let r = rig_with_settings(Some(settings));
    let m3 = r.svc.m3.get().unwrap();
    m3.tracker.pricing().record_snapshot(
        &[pricing::PriceInput {
            model: "deepseek/v4".into(),
            provider: "deepseek".into(),
            input_per_mtok: Some(1.0),
            output_per_mtok: Some(2.0),
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        }],
        pricing::SOURCE_OPENROUTER,
        Some("2026-01-01T00:00:00+00:00"),
    );
    let ts = m3_support::iso(chrono::Utc::now() - chrono::Duration::hours(1));
    let p = r.dir.join("t.jsonl");
    let mut f = std::fs::File::create(&p).unwrap();
    writeln!(f, "{}", json!({"type": "assistant", "uuid": "c", "timestamp": ts,
        "message": {"model": "deepseek/v4", "usage": {"input_tokens": 20_000_000, "output_tokens": 0}}})).unwrap();
    drop(f);
    m3.tracker.ingest_jsonl("t", p.to_str().unwrap(), None);
    r
}

#[tokio::test]
async fn spend_guard_refuses_create_with_409_before_spawning() {
    let r = blocked_rig(json!({}));
    let app = app(&r.svc);
    let (s, b) = call(&app, "POST", "/api/terminals", None, Some(json!({"name": "x", "workdir": r.dir.to_string_lossy()}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert!(b["error"].as_str().unwrap().starts_with("Spend cap reached"), "{b}");
    assert_eq!(b["spend"]["blocking"], true);
    assert!(r.svc.terminals.is_empty(), "nothing was spawned");
}

#[tokio::test]
async fn session_routes_404_unknown_and_validate() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    for uri in ["/api/terminals/nope/output", "/api/terminals/nope/messages", "/api/terminals/nope/export",
        "/api/terminals/nope/workflows", "/api/terminals/nope/usage", "/api/terminals/nope/subagents/a1",
        "/api/terminals/nope/messages/stream"] {
        let (s, b) = call(&app, "GET", uri, None, None).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("Terminal not found")), "{uri}");
    }
    let (s, b) = call(&app, "GET", "/api/terminals/nope/transcript", None, None).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("Codex terminal not found")));
    let (s, b) = call(&app, "GET", "/api/terminals/nope/transcript?detail=x", None, None).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("detail must be messages or full")));
    let (s, b) = call(&app, "GET", "/api/terminals/nope/output?since=abc", None, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["detail"][0]["loc"], json!(["query", "since"]));
    let (s, b) = call(&app, "GET", "/api/awareness", None, None).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("workdir parameter required")));
    let (s, b) = call(&app, "GET", "/api/history/abc/messages", None, None).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("workdir parameter required")));
    let (s, b) = call(&app, "GET", "/api/history/..%2Fx/messages?workdir=C:/w", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    let (s, b) = call(&app, "GET", "/api/history", None, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"sessions": []})));
    let (s, b) = call(&app, "GET", "/api/subagents", None, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"subagents": {}})));
}

#[tokio::test]
async fn system_routes_shapes() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    let (s, b) = call(&app, "GET", "/health", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["status"].as_str(), b["sessions"].as_u64()), (Some("ok"), Some(0)));
    let (_, b) = call(&app, "GET", "/api/me", None, None).await;
    assert_eq!(b, json!({"authenticated": true, "mode": "local", "email": "local@localhost", "name": "Local User"}));
    let (s, b) = call(&app, "GET", "/api/git/status", None, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    let (_, b) = call(&app, "GET", "/api/git/status?path=Z:/definitely/not/here", None, None).await;
    assert_eq!(b, json!({"git": false}));
    let (_, b) = call(&app, "GET", "/api/browse/git?path=Z:/definitely/not/here", None, None).await;
    assert_eq!(b, json!({"git": false, "branch": null, "dirty": null, "changed": null}));
    let (s, b) = call(&app, "POST", "/api/open-url", None, Some(json!({"url": "file:///c:/x"}))).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("Only HTTP/HTTPS URLs allowed")));
    let (s, b) = call(&app, "DELETE", "/api/upload?keep=x", None, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    let (s, b) = call(&app, "GET", "/api/upload/missing.png", None, None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "not found"})));
    let (s, b) = call(&app, "GET", "/api/pricing/models", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.is_array());
}

#[tokio::test]
async fn multipart_upload_saves_and_reports_rejections() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    let boundary = "XBOUNDARY";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"b.exe\"\r\n\r\nMZ\r\n--{boundary}--\r\n"
    );
    let req = Request::builder()
        .method("POST")
        .uri("/api/upload")
        .header("host", "127.0.0.1:8520")
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let b: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(b["paths"].as_array().unwrap().len(), 2, "any file type is accepted");
    assert!(b.get("errors").is_none());
    let saved = std::path::PathBuf::from(b["paths"][0].as_str().unwrap());
    let name = saved.file_name().unwrap().to_string_lossy().to_string();
    let req = Request::builder().uri(format!("/api/upload/{name}")).header("host", "127.0.0.1:8520").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-disposition"], format!("attachment; filename=\"{name}\"").as_str());
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
}

async fn call_h(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn live_bare(id: &str, token: &str, name: &str) -> Arc<pty_manager::TerminalSession> {
    let mut s = pty_manager::TerminalSession::bare(id, "claude-code", "C:/repo");
    s.spawn_token = token.into();
    s.meta.get_mut().unwrap().name = name.into();
    Arc::new(s)
}

// The ONE spawn path: an agent's spawn is spend-gated exactly like POST /api/terminals.
#[tokio::test]
async fn agent_spawn_goes_through_the_shared_spend_gate() {
    let r = blocked_rig(json!({}));
    r.svc.terminals.insert(live_bare("p1", "tok-p1", "Lead"));
    let app = app(&r.svc);
    let (s, b) = call_h(&app, "POST", "/api/agent/spawn", &[("x-plexar-session-token", "tok-p1")],
        Some(json!({"harness": "shell", "name": "w"}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert!(b["error"].as_str().unwrap().starts_with("Spend cap reached"), "{b}");
    assert_eq!(r.svc.terminals.len(), 1, "nothing was spawned");
}

// ...and so is a phone's spawn (Remote v1), through the same function.
#[tokio::test]
async fn remote_spawn_goes_through_the_shared_spend_gate() {
    let r = blocked_rig(json!({"remote": {"enabled": true, "hostname": "https://studio.example.com"}}));
    let app = app(&r.svc);
    let (s, p) = call_h(&app, "POST", "/api/remote/pairings", &[], None).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let (s, pair) = call_h(&app, "POST", "/remote/v1/pair", &[], Some(json!({"code": p["code"], "device_name": "Pixel"}))).await;
    assert_eq!(s, StatusCode::OK, "{pair}");
    let bearer = format!("Bearer {}", pair["token"].as_str().unwrap());
    let (s, list) = call_h(&app, "GET", "/remote/v1/sessions", &[("authorization", &bearer)], None).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let (s, b) = call_h(&app, "POST", "/remote/v1/sessions", &[("authorization", &bearer)], Some(json!({"harness": "shell"}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert!(r.svc.terminals.is_empty(), "nothing was spawned");
}

// GET /api/terminals: pending approvals, mutable lineage and the phone tag.
#[tokio::test]
async fn terminals_list_carries_approvals_lineage_and_remote_origin() {
    let r = rig_with_settings(None);
    r.svc.terminals.insert(live_bare("p1", "tok-p1", "Lead"));
    r.svc.terminals.insert(live_bare("p2", "tok-p2", "Other"));
    let app = app(&r.svc);
    let (s, b) = call_h(&app, "POST", "/api/agent/adopt", &[("x-plexar-session-token", "tok-p1")], Some(json!({"peer": "Other"}))).await;
    assert_eq!(s.as_u16(), 202, "{b}");
    r.svc.agents.set_parent("p2", "p1");
    let (s, b) = call(&app, "GET", "/api/terminals", None, None).await;
    assert_eq!(s, StatusCode::OK);
    let approvals = b["agent_approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1, "{b}");
    assert_eq!(approvals[0]["kind"], "adopt");
    let p2 = b["terminals"].as_array().unwrap().iter().find(|t| t["id"] == "p2").unwrap().clone();
    assert_eq!(p2["parent_id"], "p1", "adoption re-parents the record itself");
    assert!(p2.get("origin").is_none(), "a desktop session carries no origin tag");
}

// (d) The first-start import runs after bind: /api/version answers at once
// and reports {state, done, total} while it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_answers_fast_and_reports_import_progress() {
    let r = rig_with_settings(None);
    let core = r.svc.core.clone();
    let (s, b) = call(&app(&r.svc), "GET", "/api/version", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["import"], json!({"state": "none", "done": 0, "total": 0}));
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let job = spawn_import(core.clone(), 4, move |progress| {
        progress(1);
        rx.recv_timeout(std::time::Duration::from_secs(10)).ok(); // the "copy" blocks until released
        progress(4);
        "copied"
    });
    let app = app(&r.svc);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let started = std::time::Instant::now();
    let (s, b) = call(&app, "GET", "/api/version", None, None).await;
    let took = started.elapsed();
    assert_eq!(s, StatusCode::OK);
    assert!(took < std::time::Duration::from_millis(200), "version took {took:?} during an import");
    assert_eq!(b["import"], json!({"state": "running", "done": 1, "total": 4}));
    tx.send(()).unwrap();
    assert_eq!(job.await.unwrap(), Some("copied"));
    let (_, b) = call(&app, "GET", "/api/version", None, None).await;
    assert_eq!(b["import"], json!({"state": "done", "done": 4, "total": 4}));
}

// The swap router serves whatever router is current.
#[tokio::test]
async fn swap_router_replaces_routes_while_served() {
    use axum::routing::get;
    let swap = SwapRouter::new(Router::new().route("/a", get(|| async { "one" })));
    let served = swap.router();
    let req = || Request::builder().uri("/a").body(Body::empty()).unwrap();
    let body = served.clone().oneshot(req()).await.unwrap().into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"one");
    swap.replace(Router::new().route("/a", get(|| async { "two" })));
    let body = served.clone().oneshot(req()).await.unwrap().into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"two");
}

// Every harness-manager router is mounted: one GET each answers 200.
#[tokio::test]
async fn harness_manager_routers_are_mounted() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    for uri in ["/api/attention", "/api/attention/count", "/api/runlog/settings", "/api/fleet", "/api/harness-config", "/api/profiles", "/api/cli-health", "/api/harnesses"] {
        let (s, b) = call(&app, "GET", uri, None, None).await;
        assert_eq!(s, StatusCode::OK, "{uri}: {b}");
    }
    let (s, _) = call(&app, "GET", "/api/review/nope", None, None).await;
    assert_ne!(s, StatusCode::METHOD_NOT_ALLOWED, "review router");
}

#[tokio::test]
async fn events_sse_is_origin_guarded_and_streams_on_loopback() {
    let r = rig_with_settings(None);
    let app = app(&r.svc);
    assert_eq!(call(&app, "GET", "/api/events", Some("http://evil.example"), None).await.0, StatusCode::FORBIDDEN);
    let foreign = Request::builder().uri("/api/events").header("host", "studio.example.com").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(foreign).await.unwrap().status(), StatusCode::FORBIDDEN);
    let ok = Request::builder().uri("/api/events").header("host", "127.0.0.1:8520").body(Body::empty()).unwrap();
    let resp = app.oneshot(ok).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap().starts_with("text/event-stream"));
}
