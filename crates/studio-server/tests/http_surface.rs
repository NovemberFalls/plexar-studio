//! The guard as wired into the router (mirrors the async half of
//! test_origin_guard.py), plus the settings route.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::Arc;
use studio_server::{routes, settings::SettingsStore};
use tower::ServiceExt;

fn app(dir: &std::path::Path) -> axum::Router {
    routes::router(Arc::new(routes::AppState::new(SettingsStore::new(dir))))
}

async fn send(app: axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

fn get(path: &str, host: &str, origin: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path).header("host", host);
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn drive_by_put_is_refused_before_the_handler_runs() {
    let d = tempfile::tempdir().unwrap();
    let req = Request::put("/api/settings")
        .header("host", "127.0.0.1:8520")
        .header("origin", "https://evil.example")
        .body(Body::from(r#"{"terminal":{"font_size":20}}"#))
        .unwrap();
    let (s, body) = send(app(d.path()), req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");
    assert!(!d.path().join("settings.json").exists(), "handler must not have run");
}

#[tokio::test]
async fn the_real_ui_put_still_works() {
    let d = tempfile::tempdir().unwrap();
    let req = Request::put("/api/settings")
        .header("host", "127.0.0.1:8520")
        .header("origin", "https://tauri.localhost")
        .body(Body::from(r#"{"terminal":{"font_size":20}}"#))
        .unwrap();
    let (s, body) = send(app(d.path()), req).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["terminal"]["font_size"], 20);
}

#[tokio::test]
async fn foreign_origin_cannot_read_a_get() {
    let d = tempfile::tempdir().unwrap();
    let (s, _) = send(app(d.path()), get("/api/version", "127.0.0.1:8520", Some("https://evil.example"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rebinding_host_is_refused_even_when_origin_agrees() {
    let d = tempfile::tempdir().unwrap();
    let (s, _) = send(app(d.path()), get("/api/settings", "evil.example:8520", Some("http://evil.example:8520"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(app(d.path()), get("/api/settings", "evil.example:8520", None)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn same_origin_fetch_without_origin_header_still_works() {
    let d = tempfile::tempdir().unwrap();
    let (s, body) = send(app(d.path()), get("/api/settings", "127.0.0.1:8520", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body["path"].as_str().unwrap().ends_with("settings.json"));
    assert_eq!(body["settings"]["terminal"]["font_size"], 13);
}

#[tokio::test]
async fn handshake_reachable_from_a_tunnel_host_while_api_is_not() {
    let d = tempfile::tempdir().unwrap();
    // The handshake is Studio Remote's router, so it needs the whole app.
    let core = Arc::new(routes::AppState::new(SettingsStore::new(d.path())));
    let mgr = Arc::new(studio_server::pty_manager::PtyManager::new(d.path(), 8520));
    let full = studio_server::app(&studio_server::Services::basic(core, mgr));
    let (s, body) = send(full, get("/.well-known/plexar", "studio.example.com", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["plexar"], 1);
    assert_eq!(body["authenticated"], false);
    assert_eq!(body["detail"]["remote_enabled"], false);
    let text = body.to_string();
    assert!(!text.contains(&d.path().display().to_string().replace('\\', "\\\\")), "no path disclosed");
    let (s, _) = send(app(d.path()), get("/api/settings", "studio.example.com", None)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn cors_preflight_answers_only_allowed_origins() {
    let d = tempfile::tempdir().unwrap();
    let pre = |o: &str| {
        Request::builder()
            .method("OPTIONS")
            .uri("/api/settings")
            .header("host", "127.0.0.1:8520")
            .header("origin", o)
            .header("access-control-request-method", "PUT")
            .body(Body::empty())
            .unwrap()
    };
    let resp = app(d.path()).oneshot(pre("https://tauri.localhost")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(resp.headers()["access-control-allow-origin"], "https://tauri.localhost");
    let resp = app(d.path()).oneshot(pre("https://evil.example")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(resp.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn bad_settings_patch_is_400_and_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let req = Request::put("/api/settings")
        .header("host", "127.0.0.1:8520")
        .body(Body::from(r#"{"terminal":{"font_size":99}}"#))
        .unwrap();
    let (s, body) = send(app(d.path()), req).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("terminal.font_size"));
    assert!(!d.path().join("settings.json").exists());
}

#[tokio::test]
async fn version_has_app_key() {
    let d = tempfile::tempdir().unwrap();
    let (s, body) = send(app(d.path()), get("/api/version", "127.0.0.1:8520", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body["app"].is_string());
    assert_eq!(body["runtime"], "rust");
}

#[tokio::test]
async fn leap_native_routes_enforce_origin_and_validate_inputs() {
    let d = tempfile::tempdir().unwrap();
    let core = Arc::new(routes::AppState::new(SettingsStore::new(d.path())));
    let mgr = Arc::new(studio_server::pty_manager::PtyManager::new(d.path(), 8520));
    let full = studio_server::app(&studio_server::Services::basic(core, mgr));
    let post = |path: &str, origin: Option<&str>, payload: &'static str| {
        let mut b = Request::post(path)
            .header("host", "127.0.0.1:8520")
            .header("content-type", "application/json");
        if let Some(o) = origin {
            b = b.header("origin", o);
        }
        b.body(Body::from(payload)).unwrap()
    };
    let (s, _) = send(full.clone(), post("/api/terminals/missing/focus", None, "{}")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(
        full.clone(),
        post("/api/terminals/missing/focus", Some("https://evil.example"), "{}"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(full.clone(), post("/api/terminals/missing/prompt", None, "{}")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(full.clone(), post("/api/terminals/missing/prompt", None, "not-json")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = send(full, get("/api/terminals/missing/latest-assistant", "127.0.0.1:8520", None)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}
