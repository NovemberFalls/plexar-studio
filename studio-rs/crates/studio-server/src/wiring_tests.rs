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
    let svc = Services {
        core: Arc::new(routes::AppState::new(settings::SettingsStore::new(&dir))),
        terminals: Arc::new(pty_manager::PtyManager::new(&dir, 8520).with_home(home.path().to_path_buf())),
        uploads: Arc::new(uploads::Uploads::at(&{
            let u = dir.join("uploads");
            std::fs::create_dir_all(&u).unwrap();
            u
        })),
        m3: Some(m3),
        home: home.path().to_path_buf(),
    };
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

#[tokio::test]
async fn spend_guard_refuses_create_with_409_before_spawning() {
    let r = rig_with_settings(Some(json!({"spend": {"caps": {"real_usd": 10}, "block": {"real": true},
        "enforce_on": {"bridges": false, "new_sessions": true}}})));
    let m3 = r.svc.m3.as_ref().unwrap();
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
    assert_eq!(b["paths"].as_array().unwrap().len(), 1);
    assert_eq!(b["errors"], json!(["Rejected 'b.exe': unsupported file type '.exe'"]));
    let saved = std::path::PathBuf::from(b["paths"][0].as_str().unwrap());
    let name = saved.file_name().unwrap().to_string_lossy().to_string();
    let req = Request::builder().uri(format!("/api/upload/{name}")).header("host", "127.0.0.1:8520").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-disposition"], format!("attachment; filename=\"{name}\"").as_str());
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
}
