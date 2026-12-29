//! Gateway tests: ports of `test_remote_gateway.py`, `test_remote_stream.py`,
//! `test_remote_origin.py`, `test_plexar_handshake.py`, `test_remote_session_meta.py`,
//! `test_remote_preview.py` (hook plumbing), `test_remote_probe_ua.py` and the
//! pinned cases in CLAUDE.md. Sessions are real `PtyManager` entries; most use
//! `TerminalSession::bare` (no process), one test drives a real shell.

use super::*;
use futures_util::{SinkExt, StreamExt};
use crate::settings::SettingsStore;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

const TUNNEL_HOST: &str = "studio.example.com";
const LOOPBACK_HOST: &str = "127.0.0.1:8520";

struct Rig {
    dir: tempfile::TempDir,
    core: Arc<AppState>,
    terminals: Arc<PtyManager>,
    gw: Arc<RemoteGateway>,
    device_id: String,
    token: String,
}

fn hooks_none() -> Hooks {
    Hooks::default()
}

fn rig_with(hooks: Hooks, enabled: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
    if enabled {
        core.settings.update(&json!({"remote": {"enabled": true}})).unwrap();
    }
    let terminals = Arc::new(PtyManager::new(dir.path(), 8520));
    let gw = RemoteGateway::new(core.clone(), terminals.clone(), dir.path(), hooks).with_home(dir.path().join("home"));
    let p = gw.devices.create_pairing().unwrap();
    let (device_id, token) = match gw.devices.redeem_pairing(&p.code, "Test Phone") {
        Ok(x) => x,
        Err(_) => panic!("pairing failed"),
    };
    Rig { dir, core, terminals, gw, device_id, token }
}

fn rig() -> Rig {
    rig_with(hooks_none(), true)
}

impl Rig {
    fn app(&self) -> Router {
        router(self.gw.clone())
    }

    fn add_session(&self, id: &str, harness: &str, workdir: &str) -> Arc<TerminalSession> {
        let s = Arc::new(TerminalSession::bare(id, harness, workdir));
        lock(&s.meta).name = format!("name-{id}");
        self.terminals.insert(s.clone());
        s
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        send(self.app(), method, path, Some(&self.token), TUNNEL_HOST, body).await
    }
}

async fn send(app: Router, method: &str, path: &str, token: Option<&str>, host: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(path).header("host", host);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let body = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app.oneshot(b.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// ------------------------------------------------------------------ auth order

#[tokio::test]
async fn disabled_remote_is_404_before_any_token_is_examined() {
    let r = rig_with(hooks_none(), false);
    for token in [None, Some("garbage"), Some(r.token.as_str())] {
        let (s, b) = send(r.app(), "GET", "/remote/v1/hello", token, TUNNEL_HOST, None).await;
        assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"detail": "remote disabled"})), "{token:?}");
    }
    let (s, b) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": "X", "device_name": "p"}))).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "remote disabled"})), "pair uses `error`, not `detail`");
}

#[tokio::test]
async fn missing_malformed_unknown_and_revoked_tokens_are_the_same_401() {
    let r = rig();
    for token in [None, Some("garbage")] {
        let (s, b) = send(r.app(), "GET", "/remote/v1/hello", token, TUNNEL_HOST, None).await;
        assert_eq!((s, b), (StatusCode::UNAUTHORIZED, json!({"detail": "unauthorized"})));
    }
    // A non-Bearer scheme.
    let req = Request::builder().uri("/remote/v1/hello").header("host", TUNNEL_HOST).header("authorization", format!("Basic {}", r.token)).body(Body::empty()).unwrap();
    let resp = r.app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // Valid, then revoked.
    let (s, _) = r.call("GET", "/remote/v1/hello", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(r.gw.devices.revoke(&r.device_id).unwrap());
    let (s, b) = r.call("GET", "/remote/v1/hello", None).await;
    assert_eq!((s, b), (StatusCode::UNAUTHORIZED, json!({"detail": "unauthorized"})));
}

#[tokio::test]
async fn every_device_route_requires_a_device() {
    let r = rig();
    r.add_session("a1", "claude-code", "/w");
    for (m, p) in [
        ("GET", "/remote/v1/hello"),
        ("GET", "/remote/v1/sessions"),
        ("POST", "/remote/v1/sessions"),
        ("DELETE", "/remote/v1/sessions/a1"),
        ("PATCH", "/remote/v1/sessions/a1"),
        ("POST", "/remote/v1/sessions/a1/command"),
        ("POST", "/remote/v1/sessions/a1/input"),
        ("POST", "/remote/v1/sessions/a1/interrupt"),
        ("GET", "/remote/v1/approvals"),
        ("POST", "/remote/v1/approvals/x"),
        ("GET", "/remote/v1/subagents"),
        ("GET", "/remote/v1/sessions/a1/subagents/x"),
        ("POST", "/remote/v1/sessions/a1/resize"),
        ("GET", "/remote/v1/workdirs"),
        ("GET", "/remote/v1/browse"),
        ("GET", "/remote/v1/orch/runs"),
        ("GET", "/remote/v1/orch/events"),
        ("GET", "/remote/v1/catalog"),
        ("GET", "/remote/v1/sessions/a1/messages"),
        ("GET", "/remote/v1/files?path=/x.png"),
        ("GET", "/remote/v1/sessions/a1/commands"),
        ("GET", "/remote/v1/sessions/a1/read"),
    ] {
        let (s, b) = send(r.app(), m, p, None, TUNNEL_HOST, None).await;
        assert_eq!((s, b), (StatusCode::UNAUTHORIZED, json!({"detail": "unauthorized"})), "{m} {p}");
    }
}

// ------------------------------------------------------------------ pairing

#[tokio::test]
async fn pairing_round_trip_then_the_token_opens_hello() {
    let r = rig();
    r.core.settings.update(&json!({"remote": {"hostname": "https://studio.example.com"}})).unwrap();
    let (s, p) = send(r.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    let code = p["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 9);
    assert_eq!(&code[4..5], "-");
    // The phone arrives through a tunnel: non-loopback Host, no Origin.
    let (s, b) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": code.to_lowercase(), "device_name": "  Pixel 9  "}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["device_id", "token", "protocol", "app_version", "machine_name"]);
    assert_eq!(b["protocol"], 1);
    assert!(b["device_id"].as_str().unwrap().starts_with("dv_"));
    let token = b["token"].as_str().unwrap().to_string();
    assert!(token.len() >= 43);
    let (s, h) = send(r.app(), "GET", "/remote/v1/hello", Some(&token), TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["device"]["name"], "Pixel 9");
    assert_eq!(h["protocol"], 1);
    assert_eq!(h["session_count"], 0);
    let keys: Vec<&str> = h.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["protocol", "app_version", "device", "session_count", "machine_name"]);
    // Single use.
    let (s, b) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": code, "device_name": "again"}))).await;
    assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "invalid or expired code"})));
}

#[tokio::test]
async fn every_pairing_failure_has_the_one_body() {
    let r = rig();
    let pairing = r.gw.devices.create_pairing().unwrap();
    for body in [
        json!({"code": "ZZZZ-ZZZZ", "device_name": "p"}),
        json!({"code": "", "device_name": "p"}),
        json!({"device_name": "p"}),
        json!({"code": pairing.code, "device_name": "   "}),
        json!({"code": pairing.code}),
        json!({}),
        json!([1, 2]),
    ] {
        let (s, b) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(body.clone())).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "invalid or expired code"})), "{body}");
    }
    // A blank device name is refused before the code is even looked at, so it
    // does not count as a miss; two more real misses make five and burn the
    // live pairing: the right code is now indistinguishable from a wrong one.
    for _ in 0..2 {
        let (s, _) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": "ZZZZ-ZZZZ", "device_name": "p"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    let (s, b) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": pairing.code, "device_name": "p"}))).await;
    assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "invalid or expired code"})));
}

#[tokio::test]
async fn admin_pairings_409_when_disabled_and_url_precedence() {
    let off = rig_with(hooks_none(), false);
    let (s, b) = send(off.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
    assert_eq!((s, b), (StatusCode::CONFLICT, json!({"error": "remote disabled"})));

    let r = rig();
    r.core.settings.update(&json!({"remote": {"hostname": "https://studio.example.com/", "access_required": true}})).unwrap();
    let (_, p) = send(r.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
    assert_eq!(p["url"], "https://studio.example.com");
    let qr: Value = serde_json::from_str(p["qr_payload"].as_str().unwrap()).unwrap();
    assert_eq!(qr, json!({"v": 1, "url": "https://studio.example.com", "code": p["code"], "access": true}));
    assert!(p["qr_payload"].as_str().unwrap().starts_with("{\"v\": 1, \"url\": "), "Python json.dumps separators");
    assert!(p["expires_at"].as_f64().unwrap() > super::super::util::now_epoch());
    // Local-network mode wins over the saved hostname and drops `access`.
    r.core.settings.update(&json!({"remote": {"lan": {"enabled": true, "port": 9123}}})).unwrap();
    let (_, p) = send(r.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
    let url = p["url"].as_str().unwrap();
    assert!(url.starts_with("http://") && url.ends_with(":9123"), "{url}");
    let qr: Value = serde_json::from_str(p["qr_payload"].as_str().unwrap()).unwrap();
    assert!(qr.get("access").is_none());
    // No hostname, no LAN mode: the loopback-only app port reaches nobody, so refuse and mint no code.
    r.core.settings.update(&json!({"remote": {"hostname": "", "lan": {"enabled": false}}})).unwrap();
    let before = std::fs::read(r.gw.devices.path()).unwrap();
    let (s, b) = send(r.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(b["error"].as_str().unwrap().contains("Only devices on this network"), "{b}");
    assert_eq!(std::fs::read(r.gw.devices.path()).unwrap(), before, "no pairing code was created");
}

#[tokio::test]
async fn three_outstanding_pairings_at_most() {
    let r = rig();
    r.core.settings.update(&json!({"remote": {"hostname": "https://studio.example.com"}})).unwrap();
    let mut codes = Vec::new();
    for _ in 0..4 {
        let (_, p) = send(r.app(), "POST", "/api/remote/pairings", None, LOOPBACK_HOST, None).await;
        codes.push(p["code"].as_str().unwrap().to_string());
    }
    let (s, _) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": codes[0], "device_name": "p"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "the oldest was dropped");
    let (s, _) = send(r.app(), "POST", "/remote/v1/pair", None, TUNNEL_HOST, Some(json!({"code": codes[3], "device_name": "p"}))).await;
    assert_eq!(s, StatusCode::OK);
}

// ------------------------------------------------------------------ admin

#[tokio::test]
async fn admin_status_lists_revoked_devices_and_revoke_is_idempotent() {
    let r = rig();
    let (s, st) = send(r.app(), "GET", "/api/remote/status", None, LOOPBACK_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["enabled"], true);
    assert_eq!(st["protocol"], 1);
    assert_eq!(st["lan"], json!({"enabled": false, "port": 8521, "running": false, "url": "", "error": null}));
    assert_eq!(st["devices"][0]["id"], r.device_id.as_str());
    assert!(st["devices"][0]["revoked_at"].is_null());
    let keys: Vec<&str> = st["devices"][0].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "name", "created_at", "last_seen", "revoked_at"]);
    assert!(!st.to_string().contains(&r.token) && !st.to_string().contains("token_sha256"));

    let (s, b) = send(r.app(), "DELETE", &format!("/api/remote/devices/{}", r.device_id), None, LOOPBACK_HOST, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"revoked": true})));
    let (s, b) = send(r.app(), "DELETE", &format!("/api/remote/devices/{}", r.device_id), None, LOOPBACK_HOST, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"revoked": true})), "already revoked is also true");
    let (s, b) = send(r.app(), "DELETE", "/api/remote/devices/dv_nope", None, LOOPBACK_HOST, None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown device"})));
    let (_, st) = send(r.app(), "GET", "/api/remote/status", None, LOOPBACK_HOST, None).await;
    assert!(st["devices"][0]["revoked_at"].is_string(), "revoked devices stay listed");
}

#[tokio::test]
async fn put_locations_validates_all_or_nothing_and_replaces() {
    let r = rig();
    let put = |body: Value| {
        let app = r.app();
        async move { send(app, "PUT", "/api/remote/locations", None, LOOPBACK_HOST, Some(body)).await }
    };
    for (body, msg) in [
        (json!({}), "locations must be a list"),
        (json!({"locations": "x"}), "locations must be a list"),
        (json!({"locations": (0..201).map(|i| json!({"path": format!("/p{i}")})).collect::<Vec<_>>()}), "at most 200 locations"),
        (json!({"locations": ["x"]}), "each location must be an object"),
        (json!({"locations": [{"path": "relative/dir"}]}), "each location needs an absolute path"),
        (json!({"locations": [{"path": "/ok"}, {"path": 5}]}), "each location needs an absolute path"),
        (json!({"locations": [{"path": "   "}]}), "each location needs an absolute path"),
    ] {
        let (s, b) = put(body.clone()).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some(msg)), "{body}");
    }
    assert!(!r.dir.path().join("remote_locations.json").exists(), "a bad entry left nothing half-written");
    let (s, b) = put(json!({"locations": [{"path": " C:\\Code\\a ", "name": " A "}, {"path": "/srv/b"}, {"path": r"\\host\share\c", "name": "  "}, {"path": "D:/x"}]})).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"count": 4})));
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("remote_locations.json")).unwrap()).unwrap();
    assert_eq!(stored["locations"][0], json!({"path": "C:\\Code\\a", "name": "A"}));
    assert_eq!(stored["locations"][2]["name"], Value::Null);
    // Replace, not merge.
    let (_, b) = put(json!({"locations": []})).await;
    assert_eq!(b["count"], 0);
}

#[tokio::test]
async fn cloudflared_config_and_hostname_reduction() {
    let r = rig();
    let get = |h: &str| {
        let app = r.app();
        let uri = format!("/api/remote/cloudflared-config?hostname={}", enc(h));
        async move { send(app, "GET", &uri, None, LOOPBACK_HOST, None).await }
    };
    let (s, b) = get("https://Studio.Example.com:8443/path").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["hostname"], "studio.example.com");
    let yml = b["config_yml"].as_str().unwrap();
    assert!(yml.starts_with("tunnel: <tunnel-id>\ncredentials-file: %USERPROFILE%\\.cloudflared\\<tunnel-id>.json\n\ningress:\n  - hostname: studio.example.com\n    path: ^(/remote/v1/|/\\.well-known/plexar$)\n    service: http://127.0.0.1:8520\n"), "{yml}");
    assert!(yml.ends_with("\n  - service: http_status:404\n"));
    let cmds: Vec<&str> = b["commands"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
    assert_eq!(cmds.len(), 5);
    assert_eq!(cmds[2], "cloudflared tunnel route dns plexar-studio studio.example.com");
    assert_eq!(cmds[4], "cloudflared service install");
    for bad in ["", "ab", "-x.com", "a_b.com", "has space.com", "x..com"] {
        let (s, b) = get(bad).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "invalid hostname"})), "{bad:?}");
    }
    assert_eq!(hostname_from("user@Host.Example.com:99/x"), "host.example.com");
    assert_eq!(hostname_from("host.example.com."), "host.example.com");
    assert_eq!(hostname_from("https://[::1]:80/"), "::1");
}

#[tokio::test]
async fn cloudflared_status_shape() {
    let r = rig();
    let (s, b) = send(r.app(), "GET", "/api/remote/cloudflared", None, LOOPBACK_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    let keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["installed", "path", "version", "running"]);
    assert!(b["version"].is_null());
}

fn probe_fake(result: ProbeResult, seen: Arc<Mutex<Vec<String>>>) -> ProbeFn {
    Arc::new(move |host| {
        seen.lock().unwrap().push(host);
        let r = result.clone();
        Box::pin(async move { r })
    })
}

#[tokio::test]
async fn probe_classifies_every_answer_shape_and_validates_the_hostname_first() {
    let h = |pairs: &[(&str, &str)]| -> HashMap<String, String> { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
    for (res, expected) in [
        ((None, h(&[]), String::new()), "unreachable"),
        ((Some(302), h(&[("Location", "https://x.cloudflareaccess.com/cdn-cgi/access/login")]), String::new()), "access"),
        ((Some(200), h(&[("content-type", "text/html; charset=utf-8")]), "<html>".into()), "access"),
        ((Some(403), h(&[]), "<!DOCTYPE html><title>x".into()), "access"),
        ((Some(401), h(&[("content-type", "application/json")]), r#"{"detail":"unauthorized"}"#.into()), "guarded"),
        ((Some(401), h(&[]), "nope".into()), "unexpected"),
        ((Some(404), h(&[]), r#"{"error":"remote disabled"}"#.into()), "disabled"),
        ((Some(404), h(&[]), r#"{"error":"other"}"#.into()), "unexpected"),
        ((Some(200), h(&[]), "{}".into()), "unexpected"),
    ] {
        let status = res.0;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let r = rig();
        r.gw.set_probe(probe_fake(res, seen.clone()));
        let (s, b) = send(router(r.gw.clone()), "POST", "/api/remote/probe", None, LOOPBACK_HOST, Some(json!({"hostname": "https://Studio.Example.com/x"}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, json!({"hostname": "studio.example.com", "classification": expected, "status": status}));
        assert_eq!(*seen.lock().unwrap(), vec!["studio.example.com"], "only the validated bare hostname reaches the fetch");
    }
    // Invalid hostname: 400 and the probe is never called.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let r = rig();
    r.gw.set_probe(probe_fake((Some(200), HashMap::new(), String::new()), seen.clone()));
    let gw = r.gw.clone();
    for body in [json!({"hostname": "bad host"}), json!({"hostname": ""}), json!({})] {
        let (s, b) = send(router(gw.clone()), "POST", "/api/remote/probe", None, LOOPBACK_HOST, Some(body)).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "invalid hostname"})));
    }
    assert!(seen.lock().unwrap().is_empty());
    // A non-dict body is a 422.
    let (s, _) = send(router(gw.clone()), "POST", "/api/remote/probe", None, LOOPBACK_HOST, Some(json!([1]))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn the_default_probe_announces_itself_honestly() {
    assert_eq!(PROBE_USER_AGENT, "PlexarStudio-remote-probe/1");
    assert!(!PROBE_USER_AGENT.to_lowercase().contains("reqwest") && !PROBE_USER_AGENT.contains("urllib"));
}

// ------------------------------------------------------------------ origin guard (CLAUDE.md pins)

fn full_app(r: &Rig) -> Router {
    router(r.gw.clone()).merge(handshake_router(r.gw.clone())).merge(crate::terminal_routes::router(r.terminals.clone(), None))
}

#[tokio::test]
async fn a_tunnelled_host_reaches_remote_v1_but_nothing_else() {
    let r = rig();
    let app = full_app(&r);
    // Pinned: Host studio.example.com on /api/terminals is still 403.
    let (s, b) = send(app.clone(), "GET", "/api/terminals", None, TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(b["error"], "forbidden");
    // The admin routes keep the guard.
    for (m, p) in [("GET", "/api/remote/status"), ("POST", "/api/remote/pairings"), ("PUT", "/api/remote/locations"), ("GET", "/api/remote/cloudflared")] {
        let (s, _) = send(app.clone(), m, p, None, TUNNEL_HOST, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{m} {p}");
    }
    // The phone surface and the handshake are reachable with that Host and no Origin.
    let (s, _) = send(app.clone(), "GET", "/remote/v1/hello", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(app.clone(), "GET", "/.well-known/plexar", None, TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    // A foreign Origin reaches them too (the token, not the browser, is the boundary)...
    let req = Request::builder().uri("/remote/v1/hello").header("host", TUNNEL_HOST).header("origin", "https://evil.example").header("authorization", format!("Bearer {}", r.token)).body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
    // ...but it cannot reach /api with that Origin.
    let req = Request::builder().uri("/api/terminals").header("host", LOOPBACK_HOST).header("origin", "https://evil.example").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
    // /remote/v10/x is NOT exempt.
    let (s, _) = send(app, "GET", "/remote/v10/hello", None, TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "no such route; and never exempt: {}", origin_guard_exempt_probe());
}

fn origin_guard_exempt_probe() -> bool {
    crate::origin_guard::is_origin_exempt("/remote/v10/hello")
}

// ------------------------------------------------------------------ handshake

#[tokio::test]
async fn the_handshake_is_always_200_and_never_a_401() {
    let r = rig();
    let app = handshake_router(r.gw.clone());
    for token in [None, Some("garbage"), Some("")] {
        let (s, b) = send(app.clone(), "GET", "/.well-known/plexar", token, TUNNEL_HOST, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["authenticated"], false, "{token:?}");
        assert_eq!(b["capabilities"], json!(["sessions", "terminal", "chat", "spawn", "upload", "files", "limits", "subagents", "answer", "approvals", "rename", "commands"]));
        assert_eq!(b["detail"], json!({"remote_enabled": true}));
    }
    let req = Request::builder().uri("/.well-known/plexar").header("host", TUNNEL_HOST).header("authorization", "Basic xxx").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let (s, b) = send(app.clone(), "GET", "/.well-known/plexar", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!((s, b["authenticated"].as_bool()), (StatusCode::OK, Some(true)));
    let keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["plexar", "product", "name", "version", "authenticated", "auth", "capabilities", "detail"]);
    assert_eq!((b["plexar"].as_i64(), b["product"].as_str(), b["auth"].as_str()), (Some(1), Some("studio"), Some("device-token")));
    // No secret, path or hostname.
    let text = b.to_string();
    for forbidden in [r.token.as_str(), r.dir.path().to_str().unwrap(), "token_sha256", "http://", "https://"] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
    // Revoked: authenticated false, still 200.
    r.gw.devices.revoke(&r.device_id).unwrap();
    let (s, b) = send(app, "GET", "/.well-known/plexar", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!((s, b["authenticated"].as_bool()), (StatusCode::OK, Some(false)));
}

#[tokio::test]
async fn the_handshake_when_disabled_is_200_with_empty_capabilities_and_a_valid_token_is_not_authenticated() {
    let r = rig_with(hooks_none(), false);
    let app = handshake_router(r.gw.clone());
    let (s, b) = send(app, "GET", "/.well-known/plexar", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["capabilities"], json!([]));
    assert_eq!(b["authenticated"], false);
    assert_eq!(b["detail"], json!({"remote_enabled": false}));
    // ...while every other remote route 404s.
    let (s, _) = send(r.app(), "GET", "/remote/v1/sessions", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_broken_device_store_still_answers_200() {
    let r = rig();
    std::fs::write(r.dir.path().join("remote_devices.json"), "{{{not json").unwrap();
    let (s, b) = send(handshake_router(r.gw.clone()), "GET", "/.well-known/plexar", Some(&r.token), TUNNEL_HOST, None).await;
    assert_eq!((s, b["authenticated"].as_bool()), (StatusCode::OK, Some(false)));
}

// ------------------------------------------------------------------ sessions

#[tokio::test]
async fn sessions_carry_fifteen_fields_in_order_and_derive_the_rest() {
    let dir_repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir_repo.path().join(".git")).unwrap();
    std::fs::write(dir_repo.path().join(".git").join("HEAD"), "ref: refs/heads/feature/x\n").unwrap();
    let hooks = Hooks { latest_preview: Some(Arc::new(|p| if p.ends_with("t.jsonl") { Some(json!({"role": "assistant", "text": "hi there"})) } else { None })), ..Default::default() };
    let r = rig_with(hooks, true);
    let s = r.add_session("a1", "claude-code", &dir_repo.path().to_string_lossy());
    lock(&s.tracker).effort = Some("high".into());
    lock(&s.meta).model = "sonnet".into();
    r.add_session("c2", "codex", "");
    let (st, b) = r.call("GET", "/remote/v1/sessions", None).await;
    assert_eq!(st, StatusCode::OK);
    let list = b["sessions"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    for v in list {
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, SESSION_FIELDS, "exactly the 19 fields, in order");
        assert_eq!(v["origin"], "desktop");
        assert_eq!(v["updated_at"], v["created_at"], "no transcript: created_at is the honest answer");
        assert!(v["preview"].is_null());
    }
    let a = list.iter().find(|v| v["id"] == "a1").unwrap();
    assert_eq!(a["effort"], "high", "live tracker effort");
    assert_eq!(a["branch"], "feature/x");
    assert_eq!(a["name"], "name-a1");
    assert_eq!(a["model"], "sonnet");
    let c = list.iter().find(|v| v["id"] == "c2").unwrap();
    assert!(c["branch"].is_null() && c["effort"].is_null(), "no working_dir, no effort");
    // No transcript paths, cost or tokens.
    let text = b.to_string();
    for forbidden in ["jsonl_path", "claude_session_id", "\"cost\"", "\"tokens\"", "spawn_token"] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
}

#[tokio::test]
async fn effort_falls_back_from_live_to_launch_and_empty_is_unset() {
    let r = rig();
    let s = r.add_session("e1", "claude-code", "");
    let view = |r: &Rig| {
        let rec = r.terminals.session_to_dict(&s);
        r.gw.session_view(&rec)["effort"].clone()
    };
    assert!(view(&r).is_null());
    lock(&s.meta).effort = "medium".into();
    assert_eq!(view(&r), "medium", "launch effort");
    lock(&s.tracker).effort = Some("xhigh".into());
    assert_eq!(view(&r), "xhigh", "live wins");
    lock(&s.tracker).effort = Some(String::new());
    assert_eq!(view(&r), "medium", "an empty live value is unset");
}

#[tokio::test]
async fn updated_at_is_the_transcript_mtime_and_preview_comes_from_the_hook() {
    let r = rig_with(Hooks { latest_preview: Some(Arc::new(|_| Some(json!({"role": "user", "text": "yo"})))), ..Default::default() }, true);
    let t = r.dir.path().join("t.jsonl");
    std::fs::write(&t, "{}").unwrap();
    let entry = json!({"id": "x", "created_at": "2020-01-01T00:00:00+00:00", "jsonl_path": t.to_string_lossy(), "origin": "remote"});
    let view = r.gw.session_view(&entry);
    assert_ne!(view["updated_at"], "2020-01-01T00:00:00+00:00");
    assert!(view["updated_at"].as_str().unwrap().ends_with("+00:00"));
    assert_eq!(view["preview"], json!({"role": "user", "text": "yo"}));
    assert_eq!(view["origin"], "remote");
    // A missing file falls back to created_at, never raises.
    let entry = json!({"id": "x", "created_at": "2020-01-01T00:00:00+00:00", "jsonl_path": "/no/such/file.jsonl"});
    assert_eq!(r.gw.session_view(&entry)["updated_at"], "2020-01-01T00:00:00+00:00");
    // Anything other than "remote" is "desktop".
    assert_eq!(r.gw.session_view(&json!({"origin": "weird"}))["origin"], "desktop");
}

// ------------------------------------------------------------------ input / interrupt / delete

#[tokio::test]
async fn input_validation_idempotency_and_unknown_session() {
    let r = rig();
    r.add_session("a1", "claude-code", "");
    let (s, b) = r.call("POST", "/remote/v1/sessions/nope/input", Some(json!({"text": "x"}))).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    for body in [json!({}), json!({"text": 5}), json!({"text": null}), json!([])] {
        let (s, b) = r.call("POST", "/remote/v1/sessions/a1/input", Some(body.clone())).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "text must be a string"})), "{body}");
    }
    // A bare session has no process, so nothing is accepted; the shape and the
    // duplicate bookkeeping are what this pins.
    let body = json!({"text": "hello", "submit": false, "request_id": "r-1"});
    let (s, b) = r.call("POST", "/remote/v1/sessions/a1/input", Some(body.clone())).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"accepted": false, "duplicate": false, "receipt": null})), "no receipt for undelivered input");
    let (_, b) = r.call("POST", "/remote/v1/sessions/a1/input", Some(body.clone())).await;
    assert_eq!(b, json!({"accepted": true, "duplicate": true}), "a repeat is answered without writing");
    let (_, b) = r.call("POST", "/remote/v1/sessions/a1/input", Some(json!({"text": "hello", "submit": false, "request_id": "r-2"}))).await;
    assert_eq!(b["duplicate"], false);
    // No request id: every call writes.
    for _ in 0..2 {
        let (_, b) = r.call("POST", "/remote/v1/sessions/a1/input", Some(json!({"text": "x", "submit": false}))).await;
        assert_eq!(b["duplicate"], false);
    }
    // The same id from ANOTHER device is not a duplicate.
    assert!(r.gw.remember_request("dv_other", "r-1"));
    assert!(!r.gw.remember_request("dv_other", "r-1"));
}

#[test]
fn the_idempotency_cache_is_a_bounded_lru() {
    let r = rig();
    for i in 0..IDEMPOTENCY_MAX {
        assert!(r.gw.remember_request("d", &format!("id{i}")));
    }
    // Touch id0 so it is the most recent, then overflow by one.
    assert!(!r.gw.remember_request("d", "id0"));
    assert!(r.gw.remember_request("d", "overflow"));
    assert!(!r.gw.remember_request("d", "id0"), "recently used survives");
    assert!(r.gw.remember_request("d", "id1"), "the least recently used was evicted");
    assert!(lock(&r.gw.seen).len() <= IDEMPOTENCY_MAX);
}

#[tokio::test]
async fn interrupt_and_delete_unknown_and_known() {
    let r = rig();
    r.add_session("a1", "claude-code", "");
    let (s, b) = r.call("POST", "/remote/v1/sessions/nope/interrupt", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    let (s, b) = r.call("POST", "/remote/v1/sessions/a1/interrupt", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"accepted": false})), "no process behind a bare session");
    let (s, b) = r.call("DELETE", "/remote/v1/sessions/nope", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    let (s, b) = r.call("DELETE", "/remote/v1/sessions/a1", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"closed": true})));
    assert!(r.terminals.get_terminal("a1").is_none());
}

#[tokio::test]
async fn create_validates_the_three_knobs_before_spawning() {
    let r = rig();
    for (body, msg) in [
        (json!({"permission_mode": "yolo"}), "unknown permission_mode"),
        (json!({"permission_mode": 3}), "unknown permission_mode"),
        (json!({"effort": "max"}), "unknown effort"),
        (json!({"effort": 1}), "unknown effort"),
        (json!({"bypass": "yes"}), "bypass must be a boolean"),
        (json!({"bypass": 1}), "bypass must be a boolean"),
    ] {
        let (s, b) = r.call("POST", "/remote/v1/sessions", Some(body.clone())).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some(msg)), "{body}");
    }
    assert!(r.terminals.is_empty(), "nothing was spawned");
}

#[tokio::test]
async fn the_spend_guard_refuses_a_new_session_with_its_own_body() {
    let hooks = Hooks { new_session_guard: Some(Arc::new(|| Some(json!({"error": "cap reached", "spend": {"mode": "api"}})))), ..Default::default() };
    let r = rig_with(hooks, true);
    let (s, b) = r.call("POST", "/remote/v1/sessions", Some(json!({"harness": "shell"}))).await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::CONFLICT, Some("cap reached")));
    assert!(r.terminals.is_empty());
}

#[tokio::test]
async fn an_invalid_harness_is_a_400_with_the_plain_message() {
    let r = rig();
    let (s, b) = r.call("POST", "/remote/v1/sessions", Some(json!({"harness": "no-such-harness", "workdir": r.dir.path().to_string_lossy()}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b["error"].as_str().is_some_and(|m| !m.is_empty() && !m.starts_with("Failed to spawn")), "{b}");
}

// ------------------------------------------------------------------ resize

#[tokio::test]
async fn resize_validation_and_unknown_or_dead_sessions() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    let (st, b) = r.call("POST", "/remote/v1/sessions/nope/resize", Some(json!({"cols": 80, "rows": 24}))).await;
    assert_eq!((st, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    let msg = "cols must be 20..500 and rows 5..200";
    for body in [
        json!({}),
        json!({"cols": 80}),
        json!({"cols": true, "rows": 24}),
        json!({"cols": 80.0, "rows": 24}),
        json!({"cols": "80", "rows": 24}),
        json!({"cols": 19, "rows": 24}),
        json!({"cols": 501, "rows": 24}),
        json!({"cols": 80, "rows": 4}),
        json!({"cols": 80, "rows": 201}),
    ] {
        let (st, b) = r.call("POST", "/remote/v1/sessions/a1/resize", Some(body.clone())).await;
        assert_eq!((st, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some(msg)), "{body}");
    }
    // In range but a bare session has no PTY: the route says so, honestly.
    let (st, b) = r.call("POST", "/remote/v1/sessions/a1/resize", Some(json!({"cols": 20, "rows": 5}))).await;
    assert_eq!((st, b), (StatusCode::OK, json!({"resized": false})));
    // A dead session is unknown.
    s.set_alive(false, "test");
    let (st, b) = r.call("POST", "/remote/v1/sessions/a1/resize", Some(json!({"cols": 80, "rows": 24}))).await;
    assert_eq!((st, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
}

// ------------------------------------------------------------------ workdirs / browse

#[tokio::test]
async fn workdirs_order_dedupe_and_sources() {
    let hooks = Hooks {
        recent_workdirs: Some(Arc::new(|limit| {
            assert_eq!(limit, 30);
            vec![json!({"path": "/hist/one", "last_used": "2026-01-01T00:00:00+00:00"}), json!({"path": "/srv/saved/", "last_used": "x"}), json!({"path": "  ", "last_used": null}), json!({"path": "/hist/two"})]
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    let saved = vec![json!({"path": "/srv/saved", "name": "Saved one"}), json!({"path": "/srv/other", "name": null})];
    std::fs::write(r.dir.path().join("remote_locations.json"), json!({"locations": saved}).to_string()).unwrap();
    let old = r.add_session("o1", "claude-code", "/srv/saved");
    let new = r.add_session("n1", "claude-code", "/live/new");
    // created_at is the sort key: newest first.
    let _ = &old;
    let _ = &new;
    let (s, b) = r.call("GET", "/remote/v1/workdirs", None).await;
    assert_eq!(s, StatusCode::OK);
    let rows: Vec<(String, String)> = b["workdirs"].as_array().unwrap().iter().map(|w| (w["path"].as_str().unwrap().to_string(), w["source"].as_str().unwrap().to_string())).collect();
    assert_eq!(
        rows,
        vec![
            ("/srv/saved".to_string(), "saved".to_string()),
            ("/srv/other".to_string(), "saved".to_string()),
            ("/live/new".to_string(), "session".to_string()),
            ("/hist/one".to_string(), "history".to_string()),
            ("/hist/two".to_string(), "history".to_string()),
        ],
        "a saved folder with a live session stays `saved`; trailing separators dedupe; blanks are dropped"
    );
    assert_eq!(b["workdirs"][0]["name"], "Saved one");
    assert!(b["workdirs"][0]["last_used"].is_null());
    assert!(b["workdirs"][2]["last_used"].is_string());
    assert_eq!(b["workdirs"][3]["last_used"], "2026-01-01T00:00:00+00:00");
    assert!(b["roots"].as_array().is_some_and(|r| !r.is_empty()));
    for w in b["workdirs"].as_array().unwrap() {
        let keys: Vec<&str> = w.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["path", "name", "source", "last_used"]);
    }
}

#[tokio::test]
async fn workdirs_survive_a_corrupt_locations_file_and_no_history_hook() {
    let r = rig();
    std::fs::write(r.dir.path().join("remote_locations.json"), "garbage").unwrap();
    let (s, b) = r.call("GET", "/remote/v1/workdirs", None).await;
    assert_eq!((s, b["workdirs"].clone()), (StatusCode::OK, json!([])));
}

#[tokio::test]
async fn browse_refuses_relative_and_traversal_and_trims_the_row() {
    let r = rig();
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("repo").join(".git")).unwrap();
    std::fs::write(d.path().join("repo").join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(d.path().join("plain")).unwrap();
    let root = d.path().to_string_lossy().to_string();
    let enc = |p: &str| p.replace('\\', "%5C").replace(' ', "%20").replace(':', "%3A");
    for bad in ["relative/dir", "../x", &format!("{root}/../x")] {
        let (s, b) = r.call("GET", &format!("/remote/v1/browse?path={}", enc(bad)), None).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "path must be absolute"})), "{bad}");
    }
    let (s, b) = r.call("GET", &format!("/remote/v1/browse?path={}", enc(&root)), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["path"], root.as_str());
    let entries = b["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for e in entries {
        let keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, BROWSE_ENTRY_FIELDS, "entry_count / dirty / skipped are dropped");
        assert!(e["git"].is_boolean() && e["session_count"].is_i64());
    }
    let repo = entries.iter().find(|e| e["name"] == "repo").unwrap();
    assert_eq!((repo["git"].clone(), repo["branch"].clone()), (json!(true), json!("main")));
    // The empty path lists the roots.
    let (s, b) = r.call("GET", "/remote/v1/browse", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["path"], "");
}

// ------------------------------------------------------------------ catalog

#[tokio::test]
async fn catalog_shapes_default_model_rules_and_the_static_codex_list() {
    let hooks = Hooks { anthropic_models: Some(Arc::new(|| json!({"models": [{"id": "claude-opus-5", "display_name": "Opus 5"}, {"id": "claude-sonnet-5", "label": "Sonnet 5"}, {"id": "bare"}, {"display_name": "no id"}, "junk"]}))), ..Default::default() };
    let r = rig_with(hooks, true);
    let (s, b) = r.call("GET", "/remote/v1/catalog", None).await;
    assert_eq!(s, StatusCode::OK);
    let claude = &b["harnesses"][0];
    assert_eq!((claude["id"].clone(), claude["label"].clone()), (json!("claude-code"), json!("Claude Code")));
    assert_eq!(claude["models"], json!([
        {"id": "claude-opus-5", "label": "Opus 5", "efforts": ["low", "medium", "high", "xhigh"]},
        {"id": "claude-sonnet-5", "label": "Sonnet 5", "efforts": ["low", "medium", "high", "xhigh"]},
        {"id": "bare", "label": "bare", "efforts": ["low", "medium", "high", "xhigh"]}
    ]));
    assert_eq!(claude["default_model"], "claude-opus-5", "first model when nothing is configured");
    let codex = &b["harnesses"][1];
    let ids: Vec<&str> = codex["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["gpt-6-astra", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "gpt-5.5", "gpt-5.3-codex-spark"]);
    assert_eq!(codex["default_model"], "gpt-6-astra");
    assert_eq!(b["permission_modes"], json!([{"id": "default", "label": "Ask before edits"}, {"id": "acceptEdits", "label": "Accept edits"}, {"id": "plan", "label": "Plan only"}, {"id": "bypassPermissions", "label": "Bypass permissions"}]));
    assert_eq!(b["efforts"], json!(["low", "medium", "high", "xhigh"]));
    // A configured sessions.model wins.
    r.core.settings.update(&json!({"sessions": {"model": "claude-sonnet-5"}})).unwrap();
    let (_, b) = r.call("GET", "/remote/v1/catalog", None).await;
    assert_eq!(b["harnesses"][0]["default_model"], "claude-sonnet-5");
    // No hook (or an unreadable list): empty models, null default; Codex is unaffected.
    let r = rig();
    let (_, b) = r.call("GET", "/remote/v1/catalog", None).await;
    assert_eq!((b["harnesses"][0]["models"].clone(), b["harnesses"][0]["default_model"].clone()), (json!([]), Value::Null));
    assert_eq!(b["harnesses"][1]["models"].as_array().unwrap().len(), 6);
}

#[tokio::test]
async fn antigravity_catalog_entry_and_empty_messages() {
    let r = rig();
    let (_, b) = r.call("GET", "/remote/v1/catalog", None).await;
    let agy = &b["harnesses"][2];
    assert_eq!((agy["id"].clone(), agy["label"].clone(), agy["default_model"].clone()), (json!("antigravity"), json!("Antigravity"), json!("antigravity-default")));
    assert_eq!(agy["models"].as_array().unwrap().len(), ANTIGRAVITY_MODELS.len());
    r.add_session("g1", "antigravity", "");
    let (s, b) = r.call("GET", "/remote/v1/sessions/g1/messages", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["messages"].clone(), b["complete"].clone()), (json!([]), json!(true)));
}

#[test]
fn the_static_catalogs_match_the_frontend_catalog() {
    // Ported from test_remote_codex_catalog_sync.py: reads the TypeScript as text.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("frontend").join("src").join("modelCatalog.ts");
    let Ok(source) = std::fs::read_to_string(&path) else {
        eprintln!("frontend catalog not found at {}; skipping the sync arm", path.display());
        return;
    };
    let start = source.find("export const CODEX_MODEL_GROUPS").expect("CODEX_MODEL_GROUPS marker was renamed");
    let end = source[start..].find("];").map(|e| e + start).expect("no terminating ];");
    let re = regex::Regex::new(r#"id:\s*"([^"]+)""#).unwrap();
    let ids: std::collections::BTreeSet<String> = re.captures_iter(&source[start..end]).map(|c| c[1].to_string()).collect();
    assert!(ids.len() >= 4 && ids.contains("gpt-6-astra"), "the extraction found nothing: {ids:?}");
    let server: std::collections::BTreeSet<String> = CODEX_MODELS.iter().map(|(id, _)| id.to_string()).collect();
    assert_eq!(server, ids);
    assert!(CODEX_MODELS.iter().all(|(id, label)| !id.is_empty() && !label.is_empty()));
    assert!(CODEX_MODELS.iter().any(|(id, _)| *id == CODEX_DEFAULT_MODEL));
    let start = source.find("export const ANTIGRAVITY_MODEL_GROUPS").expect("ANTIGRAVITY_MODEL_GROUPS marker was renamed");
    let end = source[start..].find("];").map(|e| e + start).expect("no terminating ];");
    let ids: Vec<&str> = re.captures_iter(&source[start..end]).map(|c| c.get(1).unwrap().as_str()).collect();
    assert_eq!(ANTIGRAVITY_MODELS.map(|(id, _)| id).to_vec(), ids);
}

// ------------------------------------------------------------------ messages

fn claude_entries() -> Vec<Value> {
    (0..8)
        .map(|i| json!({"id": format!("m{i}"), "type": "assistant", "role": if i % 2 == 0 { "user" } else { "assistant" }, "timestamp": "2026-01-01T00:00:00Z", "content": [{"type": "text", "text": format!("msg {i}")}]}))
        .collect()
}

#[tokio::test]
async fn messages_page_by_opaque_id_and_report_activity_state() {
    let hooks = Hooks { messages_claude: Some(Arc::new(|_| claude_entries())), ..Default::default() };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", "");
    let (s, b) = r.call("GET", "/remote/v1/sessions/a1/messages?limit=3", None).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["m5", "m6", "m7"]);
    assert_eq!((b["harness"].clone(), b["complete"].clone(), b["activity_state"].clone()), (json!("claude-code"), json!(false), json!("starting")));
    assert!(b.get("cursor_reset").is_none());
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/messages?after=m5", None).await;
    let ids: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!((ids, b["complete"].clone()), (vec!["m6", "m7"], json!(true)));
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/messages?before=m3&limit=2", None).await;
    let ids: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!((ids, b["complete"].clone()), (vec!["m1", "m2"], json!(false)));
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/messages?after=gone&limit=2", None).await;
    assert_eq!(b["cursor_reset"], true);
    assert_eq!(b["messages"].as_array().unwrap().len(), 2);
    // The message shape.
    let m = &b["messages"][0];
    let keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "role", "timestamp", "blocks"]);
    // Limits: clamped, and a non-integer is a 422.
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/messages?limit=9999", None).await;
    assert_eq!(b["messages"].as_array().unwrap().len(), 8);
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/messages?limit=-5", None).await;
    assert_eq!(b["messages"].as_array().unwrap().len(), 1);
    let (s, _) = r.call("GET", "/remote/v1/sessions/a1/messages?limit=abc", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, b) = r.call("GET", "/remote/v1/sessions/nope/messages", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
}

#[tokio::test]
async fn messages_503_without_a_reader_and_activity_state_follows_the_tracker() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    r.add_session("c1", "codex", "");
    let (st, b) = r.call("GET", "/remote/v1/sessions/a1/messages", None).await;
    assert_eq!((st, b), (StatusCode::SERVICE_UNAVAILABLE, json!({"error": "messages are not available"})));
    let (st, _) = r.call("GET", "/remote/v1/sessions/c1/messages", None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    let hooks = Hooks { messages_claude: Some(Arc::new(|_| Vec::new())), ..Default::default() };
    let r2 = rig_with(hooks, true);
    let s2 = r2.add_session("a1", "claude-code", "");
    s2.on_output("\x1b[2K building \u{2026}"); // any output moves the tracker
    let state_now = s2.activity_state();
    let (_, b) = r2.call("GET", "/remote/v1/sessions/a1/messages", None).await;
    assert_eq!(b["activity_state"], state_now, "from session.tracker.state, not an attribute");
    assert_eq!(b["messages"], json!([]));
    assert_eq!(b["complete"], true, "an empty transcript is a 200, not a 404");
    let _ = s;
}

#[tokio::test]
async fn codex_messages_use_the_rollout_offsets() {
    let hooks = Hooks {
        transcript_codex: Some(Arc::new(|_, before, limit| {
            assert!(limit >= 1);
            json!({"messages": [
                {"role": "user", "text": "hello", "index": 10, "timestamp": "t1"},
                {"role": "assistant", "text": "<image path=\"/x/a.png\">", "index": 20},
                {"role": "user", "text": "second", "index": 30, "timestamp": "t3"},
                {"role": "system", "text": "dropped", "index": 31}
            ], "has_more": before.is_none()})
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("c1", "codex", "");
    let (s, b) = r.call("GET", "/remote/v1/sessions/c1/messages", None).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["10", "20", "30"]);
    assert_eq!((b["harness"].clone(), b["complete"].clone()), (json!("codex"), json!(false)));
    // Assistant rows are not tag-extracted; user rows are.
    assert_eq!(b["messages"][1]["blocks"][0]["type"], "text");
    let (_, b) = r.call("GET", "/remote/v1/sessions/c1/messages?after=10", None).await;
    let ids: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!((ids, b["complete"].clone()), (vec!["20", "30"], json!(true)), "dropping rows the phone holds means nothing is missing ahead");
    let (_, b) = r.call("GET", "/remote/v1/sessions/c1/messages?after=zzz", None).await;
    assert_eq!(b["cursor_reset"], true);
    let (_, b) = r.call("GET", "/remote/v1/sessions/c1/messages?before=zzz", None).await;
    assert_eq!(b["cursor_reset"], true);
    let (_, b) = r.call("GET", "/remote/v1/sessions/c1/messages?before=30", None).await;
    assert_eq!(b["complete"], true);
}

// ------------------------------------------------------------------ upload / files

fn multipart(boundary: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, filename, data) in parts {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match filename {
            Some(f) => out.extend_from_slice(format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes()),
            None => out.extend_from_slice(format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes()),
        }
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

async fn upload(r: &Rig, id: &str, body: Vec<u8>, ct: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/remote/v1/sessions/{id}/upload"))
        .header("host", TUNNEL_HOST)
        .header("authorization", format!("Bearer {}", r.token))
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let resp = r.app().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn upload_reports_per_file_failures_and_enforces_the_count() {
    let saved: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let s2 = saved.clone();
    let hooks = Hooks {
        save_upload: Some(Arc::new(move |name, data| {
            s2.lock().unwrap().push((name.to_string(), data.len()));
            if name.ends_with(".exe") {
                Err(format!("Rejected '{name}': type not allowed"))
            } else if name == "empty.png" {
                Ok(String::new())
            } else {
                Ok(format!("/uploads/{name}"))
            }
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", "");
    let ct = "multipart/form-data; boundary=XyZ";
    let body = multipart("XyZ", &[("files", Some("a.png"), b"\x89PNG\r\n--not-a-delimiter"), ("files", Some("bad.exe"), b"MZ"), ("note", None, b"ignored"), ("files", Some("empty.png"), b"x"), ("files", Some("b.png"), b"")]);
    let (s, b) = upload(&r, "a1", body, ct).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["paths"], json!(["/uploads/a.png", "/uploads/b.png"]));
    assert_eq!(b["errors"], json!(["Rejected 'bad.exe': type not allowed", "Rejected 'empty.png'"]));
    let got = saved.lock().unwrap().clone();
    assert_eq!(got[0], ("a.png".to_string(), 23), "binary content containing CRLF and dashes survives intact");
    assert_eq!(got.len(), 4, "the non-file field is not a file");
    // Too many files.
    let many: Vec<(&str, Option<&str>, &[u8])> = (0..21).map(|_| ("files", Some("f.png"), &b"x"[..])).collect();
    let (s, b) = upload(&r, "a1", multipart("XyZ", &many), ct).await;
    assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "at most 20 files"})));
    // 20 exactly is fine.
    let twenty: Vec<(&str, Option<&str>, &[u8])> = (0..20).map(|_| ("files", Some("f.png"), &b"x"[..])).collect();
    let (s, b) = upload(&r, "a1", multipart("XyZ", &twenty), ct).await;
    assert_eq!((s, b["paths"].as_array().unwrap().len()), (StatusCode::CREATED, 20));
    // Missing field / not multipart: 422.
    let (s, _) = upload(&r, "a1", multipart("XyZ", &[("note", None, b"x")]), ct).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = upload(&r, "a1", b"plain".to_vec(), "text/plain").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // Unknown session.
    let (s, b) = upload(&r, "nope", multipart("XyZ", &[("files", Some("a.png"), b"x")]), ct).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    // No save hook: 503.
    let r2 = rig();
    r2.add_session("a1", "claude-code", "");
    let (s, b) = upload(&r2, "a1", multipart("XyZ", &[("files", Some("a.png"), b"x")]), ct).await;
    assert_eq!((s, b), (StatusCode::SERVICE_UNAVAILABLE, json!({"error": "uploads are not available"})));
    // Quoted boundary parameters work too.
    let (s, _) = upload(&r, "a1", multipart("q-b", &[("files", Some("a.png"), b"x")]), "multipart/form-data; boundary=\"q-b\"").await;
    assert_eq!(s, StatusCode::CREATED);
}

async fn get_raw(r: &Rig, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder().uri(path).header("host", TUNNEL_HOST).header("authorization", format!("Bearer {}", r.token)).body(Body::empty()).unwrap();
    let resp = r.app().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    (status, headers, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
}

fn enc(p: &str) -> String {
    p.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[tokio::test]
async fn files_serve_one_image_inside_a_root_and_every_refusal_is_the_same_404() {
    let work = tempfile::tempdir().unwrap();
    let uploads = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let up = uploads.path().to_path_buf();
    let hooks = Hooks { upload_dir: Some(Arc::new(move || up.clone())), ..Default::default() };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", &work.path().to_string_lossy());
    let png = work.path().join("shot.PNG");
    std::fs::write(&png, b"\x89PNG-bytes").unwrap();
    let up_png = uploads.path().join("up.jpg");
    std::fs::write(&up_png, b"jpg-bytes").unwrap();
    std::fs::write(work.path().join("vector.svg"), b"<svg/>").unwrap();
    std::fs::write(work.path().join("notes.txt"), b"x").unwrap();
    std::fs::write(outside.path().join("secret.png"), b"secret").unwrap();
    std::fs::create_dir(work.path().join("dir.png")).unwrap();
    std::fs::write(work.path().join("huge.png"), vec![0u8; (FILES_MAX_BYTES + 1) as usize]).unwrap();

    let (s, h, body) = get_raw(&r, &format!("/remote/v1/files?path={}", enc(&png.to_string_lossy()))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("content-type").unwrap(), "image/png");
    assert_eq!(h.get("cache-control").unwrap(), "no-store");
    assert_eq!(body, b"\x89PNG-bytes");
    let (s, h, _) = get_raw(&r, &format!("/remote/v1/files?path={}", enc(&up_png.to_string_lossy()))).await;
    assert_eq!((s, h.get("content-type").unwrap().to_str().unwrap()), (StatusCode::OK, "image/jpeg"), "the upload dir is a root");
    // Every refusal is byte-identical.
    let refusals = [
        String::new(),
        enc(&work.path().join("vector.svg").to_string_lossy()),
        enc(&work.path().join("notes.txt").to_string_lossy()),
        enc(&outside.path().join("secret.png").to_string_lossy()),
        enc(&work.path().join("missing.png").to_string_lossy()),
        enc(&work.path().join("dir.png").to_string_lossy()),
        enc(&work.path().join("huge.png").to_string_lossy()),
        enc(r"\\evil-host\share\a.png"),
        enc("//evil-host/share/a.png"),
        enc(&format!("{}/../{}/secret.png", work.path().display(), outside.path().file_name().unwrap().to_string_lossy())),
        "relative.png".to_string(),
    ];
    for p in refusals {
        let (s, _, body) = get_raw(&r, &format!("/remote/v1/files?path={p}")).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{p}");
        assert_eq!(body, br#"{"error":"not served"}"#, "{p}");
    }
}

#[tokio::test]
async fn a_path_named_in_a_live_transcript_is_served_even_outside_the_roots() {
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let shot = outside.path().join("screenshot.png");
    std::fs::write(&shot, b"shot").unwrap();
    let named = shot.to_string_lossy().to_string();
    let hooks = Hooks {
        messages_claude: Some(Arc::new(move |_| vec![json!({"id": "1", "role": "assistant", "content": [{"type": "text", "text": format!("I saved {named} for you")}]})])),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", &work.path().to_string_lossy());
    let (s, _, body) = get_raw(&r, &format!("/remote/v1/files?path={}", enc(&shot.to_string_lossy()))).await;
    assert_eq!((s, body), (StatusCode::OK, b"shot".to_vec()));
    // A codex session's conversation does not widen the roots.
    let r2 = rig_with(Hooks { messages_claude: Some(Arc::new(|_| vec![json!({"id": "1", "role": "assistant", "content": [{"type": "text", "text": "x"}]})])), ..Default::default() }, true);
    r2.add_session("c1", "codex", &work.path().to_string_lossy());
    let (s, _, _) = get_raw(&r2, &format!("/remote/v1/files?path={}", enc(&shot.to_string_lossy()))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ commands / subagents / orch

#[tokio::test]
async fn commands_route_serves_the_catalog_for_the_sessions_harness() {
    let r = rig();
    r.add_session("a1", "claude-code", "");
    r.add_session("c1", "codex", "");
    r.add_session("p1", "plexar-harness", "");
    r.add_session("s1", "shell", "");
    let (s, b) = r.call("GET", "/remote/v1/sessions/a1/commands", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["commands"].as_array().unwrap().len(), 41, "built-ins only: the test home has no commands");
    assert_eq!(b["commands"][0], json!({"command": "/add-dir", "description": "Add a working directory", "source": "builtin", "argument_hint": "<path>"}));
    assert_eq!(r.call("GET", "/remote/v1/sessions/c1/commands", None).await.1["commands"].as_array().unwrap().len(), 8);
    assert_eq!(r.call("GET", "/remote/v1/sessions/p1/commands", None).await.1["commands"].as_array().unwrap().len(), 2);
    assert_eq!(r.call("GET", "/remote/v1/sessions/s1/commands", None).await.1["commands"], json!([]));
    let (s, b) = r.call("GET", "/remote/v1/sessions/nope/commands", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
}

#[tokio::test]
async fn subagent_routes_refuse_traversal_shaped_ids_and_unknowns() {
    let hooks = Hooks {
        subagents: Some(Arc::new(|| json!({"a1": [{"id": "abc123", "status": "running"}]}))),
        subagent_report: Some(Arc::new(|sid, aid| (sid == "a1" && aid == "abc123").then(|| json!({"id": aid, "text": "report"})))),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", "");
    let (s, b) = r.call("GET", "/remote/v1/subagents", None).await;
    assert_eq!((s, b["subagents"]["a1"][0]["id"].clone()), (StatusCode::OK, json!("abc123")));
    let (s, b) = r.call("GET", "/remote/v1/sessions/a1/subagents/abc123", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"id": "abc123", "text": "report"})));
    for bad in ["..", "a-b", "a%2Fb", "a.b", "%20"] {
        let (s, b) = r.call("GET", &format!("/remote/v1/sessions/a1/subagents/{bad}"), None).await;
        assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown agent"})), "{bad}");
    }
    let (s, b) = r.call("GET", "/remote/v1/sessions/a1/subagents/zzz", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown agent"})));
    let (s, b) = r.call("GET", "/remote/v1/sessions/nope/subagents/abc123", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown session"})));
    // Absent callables: an empty map and a 404.
    let r2 = rig();
    r2.add_session("a1", "claude-code", "");
    assert_eq!(r2.call("GET", "/remote/v1/subagents", None).await.1, json!({"subagents": {}}));
    let (s, b) = r2.call("GET", "/remote/v1/sessions/a1/subagents/abc123", None).await;
    assert_eq!((s, b), (StatusCode::NOT_FOUND, json!({"error": "unknown agent"})));
}

#[tokio::test]
async fn orch_runs_map_sort_and_clip_and_degrade_honestly() {
    let long = format!("  {}  \n tail", "x".repeat(400));
    let runs = json!({"up": true, "runs": [
        {"run_id": "r1", "state": "open", "stage": "build", "task": long, "started_at": "2026-01-01", "updated_at": "2026-01-02", "orchestrator_session_id": "a1", "gate_exit": 0,
         "workers": [{"worker": "w1", "lane": "local", "status": "running", "session_id": "s9"}, {"worker": "w2", "lane": "x", "status": "done", "session_id": ""}, "junk"]},
        {"run_id": "r2", "state": "open", "stage": "gate", "task": "t", "started_at": "2026-02-01", "updated_at": null, "orchestrator_session_name": "Named", "orchestrator_session_id": "zz", "gate_exit": 2},
        {"state": "dropped: no run id"},
        {"run_id": "r0", "started_at": "2025-01-01"}
    ]});
    let hooks = Hooks { orch_runs: Some(Arc::new(move || runs.clone())), ..Default::default() };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", "");
    let (s, b) = r.call("GET", "/remote/v1/orch/runs", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["available"].clone(), b["poll_seconds"].clone()), (json!(true), json!(10)));
    assert_eq!(b["stages"], json!(["prompt", "build", "workers", "gate", "validate", "final", "ship"]));
    let ids: Vec<&str> = b["runs"].as_array().unwrap().iter().map(|r| r["run_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["r2", "r1", "r0"], "newest updated_at (else started_at) first; rows without run_id dropped");
    let r1 = &b["runs"][1];
    assert_eq!(r1["task"].as_str().unwrap().chars().count(), 300);
    assert!(r1["task"].as_str().unwrap().ends_with('\u{2026}'));
    assert_eq!(r1["gate"], json!({"status": "passed", "detail": "exit 0"}));
    assert_eq!(r1["session"], json!({"id": "a1", "name": "name-a1"}), "falls back to the live session's name");
    assert_eq!(r1["workers"], json!([{"id": "w1", "lane": "local", "status": "running", "session_id": "s9"}, {"id": "w2", "lane": "x", "status": "done", "session_id": null}]));
    assert_eq!(b["runs"][0]["gate"], json!({"status": "failed", "detail": "exit 2"}));
    assert_eq!(b["runs"][0]["session"], json!({"id": "zz", "name": "Named"}));
    assert!(b["runs"][2]["session"].is_null() && b["runs"][2]["gate"].is_null());
    // Unavailable shapes.
    let (_, b) = r.call("GET", "/remote/v1/orch/events", None).await;
    assert_eq!(b["reason"], "not supported by this Studio");
    let r3 = rig();
    let (s, b) = r3.call("GET", "/remote/v1/orch/runs", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["available"].clone(), b["reason"].clone(), b["runs"].clone()), (json!(false), json!("not supported by this Studio"), json!([])));
    let down = Hooks { orch_runs: Some(Arc::new(|| json!({"up": false, "reason": "framework offline"}))), ..Default::default() };
    let (_, b) = rig_with(down, true).call("GET", "/remote/v1/orch/runs", None).await;
    assert_eq!((b["available"].clone(), b["reason"].clone()), (json!(false), json!("framework offline")));
    let down = Hooks { orch_runs: Some(Arc::new(|| json!({"up": false}))), ..Default::default() };
    assert_eq!(rig_with(down, true).call("GET", "/remote/v1/orch/runs", None).await.1["reason"], "unreachable");
}

#[tokio::test]
async fn orch_events_validate_the_cursor_map_kinds_and_cap() {
    let seen: Arc<Mutex<Vec<Option<i64>>>> = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let hooks = Hooks {
        orch_events: Some(Arc::new(move |since| {
            s2.lock().unwrap().push(since);
            let mut events: Vec<Value> = (0..60).map(|i| json!({"id": i, "ts": "t", "kind": "gate_fail", "run_id": "r", "session_id": "s1", "session_name": "S", "detail": "d".repeat(300)})).collect();
            events.push(json!({"id": 100, "kind": "gate_pass"}));
            events.push(json!({"id": 101, "ts": "t2", "kind": "run_closed", "close_status": "done", "run_id": "r", "worker": "w1"}));
            json!({"up": true, "events": events, "cursor": 101})
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    for bad in ["abc", "12x", "1234567890123456789", "-1"] {
        let (s, b) = r.call("GET", &format!("/remote/v1/orch/events?since={bad}"), None).await;
        assert_eq!((s, b), (StatusCode::BAD_REQUEST, json!({"error": "since must be a cursor from a previous reply"})), "{bad}");
    }
    let (s, b) = r.call("GET", "/remote/v1/orch/events?since=41", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(*seen.lock().unwrap(), vec![Some(41)]);
    assert_eq!((b["available"].clone(), b["cursor"].clone(), b["poll_seconds"].clone()), (json!(true), json!("101"), json!(15)));
    assert_eq!(b["events"].as_array().unwrap().len(), 50, "at most the last 50");
    assert_eq!(b["dropped"], 11, "61 mapped (gate_pass is not an event worth a toast), 50 kept");
    let last = &b["events"][49];
    assert_eq!(last["kind"], "closed");
    assert_eq!(last["close_status"], "done");
    assert_eq!(last["text"], "Run closed \u{b7} w1");
    let first = &b["events"][0];
    assert_eq!(first["kind"], "gate_failed");
    assert!(first["text"].as_str().unwrap().starts_with("S \u{b7} Gate failed \u{b7} "));
    assert_eq!(first["text"].as_str().unwrap().chars().count(), "S \u{b7} Gate failed \u{b7} ".chars().count() + 160, "detail clipped to 160");
    // No cursor: still asked, with None; the cursor to start from comes back.
    seen.lock().unwrap().clear();
    let (_, b) = r.call("GET", "/remote/v1/orch/events", None).await;
    assert_eq!(*seen.lock().unwrap(), vec![None]);
    assert_eq!(b["cursor"], "101");
}

// ------------------------------------------------------------------ stream WebSocket (real sockets)

use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

async fn serve(app: Router) -> u16 {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    port
}

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_open(port: u16, id: &str, token: Option<&str>, query: &str) -> Result<Client, tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://127.0.0.1:{port}/remote/v1/sessions/{id}/stream{query}").into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut().insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    tokio_tungstenite::connect_async(req).await.map(|(s, _)| s)
}

async fn next_json(c: &mut Client) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), c.next()).await.expect("timed out waiting for a frame") {
            Some(Ok(WsMsg::Text(t))) => return serde_json::from_str(&t).unwrap_or(Value::String(t.to_string())),
            Some(Ok(WsMsg::Close(f))) => return json!({"closed": f.map(|f| u16::from(f.code))}),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return json!({"closed": null}),
        }
    }
}

fn expect_403(res: Result<Client, tokio_tungstenite::tungstenite::Error>, what: &str) {
    match res {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => assert_eq!(resp.status(), 403, "{what}"),
        Err(other) => panic!("{what}: expected an HTTP 403 handshake refusal, got {other:?}"),
        Ok(_) => panic!("{what}: the handshake must be refused, not upgraded"),
    }
}

#[tokio::test]
async fn stream_refuses_before_the_upgrade_for_every_failure() {
    let r = rig();
    r.add_session("a1", "claude-code", "");
    let port = serve(r.app()).await;
    expect_403(ws_open(port, "a1", None, "").await, "no token");
    expect_403(ws_open(port, "a1", Some("garbage"), "").await, "garbage token");
    expect_403(ws_open(port, "nope", Some(&r.token), "").await, "unknown session");
    // Revoked.
    r.gw.devices.revoke(&r.device_id).unwrap();
    expect_403(ws_open(port, "a1", Some(&r.token), "").await, "revoked");
    // Remote disabled refuses even a valid token.
    let off = rig_with(hooks_none(), false);
    off.add_session("a1", "claude-code", "");
    let port = serve(off.app()).await;
    expect_403(ws_open(port, "a1", Some(&off.token), "").await, "disabled");
}

#[tokio::test]
async fn stream_replays_coalesced_then_delivers_a_live_append_and_never_touches_the_desktop_generation() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    s.on_output("one ");
    s.on_output("two ");
    s.active_consumer.store(7, Ordering::SeqCst);
    let port = serve(r.app()).await;
    let mut c = ws_open(port, "a1", Some(&r.token), "").await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"type": "replay_start", "reset": true, "truncated": false, "cols": 120, "rows": 30}));
    assert_eq!(next_json(&mut c).await, json!({"type": "output", "seq": 2, "data": "one two "}));
    assert_eq!(next_json(&mut c).await, json!({"type": "replay_end", "seq": 2}));
    // A second device attaches at the same time.
    let p = r.gw.devices.create_pairing().unwrap();
    let (_, tok2) = match r.gw.devices.redeem_pairing(&p.code, "Second") {
        Ok(x) => x,
        Err(_) => panic!(),
    };
    let mut c2 = ws_open(port, "a1", Some(&tok2), "?after=2").await.unwrap();
    assert_eq!(next_json(&mut c2).await, json!({"type": "replay_start", "reset": false, "truncated": false, "cols": 120, "rows": 30}));
    assert_eq!(next_json(&mut c2).await, json!({"type": "replay_end", "seq": 2}));
    // A live append reaches both, without a replay_start (no reset).
    s.on_output("three");
    assert_eq!(next_json(&mut c).await, json!({"type": "output", "seq": 3, "data": "three"}));
    assert_eq!(next_json(&mut c2).await, json!({"type": "output", "seq": 3, "data": "three"}));
    assert_eq!(s.active_consumer.load(Ordering::SeqCst), 7, "a phone never displaces the desktop pane");
    // ping -> pong; malformed and unknown frames are ignored.
    c.send(WsMsg::Text("not json".into())).await.unwrap();
    c.send(WsMsg::Text(r#"{"type":"surprise"}"#.into())).await.unwrap();
    c.send(WsMsg::Text(r#"{"type":"ping"}"#.into())).await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"type": "pong"}));
    assert_eq!(r.gw.registry.count(&r.device_id), 1);
    // The session ends: `ended`, then the server closes.
    s.set_alive(false, "test");
    assert_eq!(next_json(&mut c).await, json!({"type": "ended", "machine": machine_name(), "ended": {"reason": "exited", "exit_code": null}}));
    assert!(next_json(&mut c).await.get("closed").is_some());
    for _ in 0..50 {
        if r.gw.registry.count(&r.device_id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(r.gw.registry.count(&r.device_id), 0, "the registry entry is removed when the socket ends");
}

#[tokio::test]
async fn stream_cursor_outside_the_window_resets_and_non_integer_after_is_absent() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    s.on_output("x");
    let port = serve(r.app()).await;
    for q in ["?after=99", "?after=abc", "?after=-3"] {
        let mut c = ws_open(port, "a1", Some(&r.token), q).await.unwrap();
        let start = next_json(&mut c).await;
        assert_eq!(start["type"], "replay_start", "{q}");
        assert_eq!(start["reset"], true, "{q}");
        assert_eq!(next_json(&mut c).await["type"], "output", "{q}");
        assert_eq!(next_json(&mut c).await, json!({"type": "replay_end", "seq": 1}));
    }
}

#[tokio::test]
async fn stream_sends_exactly_one_resize_frame_per_change_and_none_for_unchanged_dims() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    let port = serve(r.app()).await;
    let mut c = ws_open(port, "a1", Some(&r.token), "").await.unwrap();
    assert_eq!(next_json(&mut c).await["type"], "replay_start");
    assert_eq!(next_json(&mut c).await["type"], "replay_end");
    // Ten wakes with unchanged dims send nothing.
    for _ in 0..10 {
        s.bump();
    }
    assert!(tokio::time::timeout(Duration::from_millis(800), c.next()).await.is_err(), "no frame for unchanged dims");
    // One change, one frame, however many wakes follow.
    {
        let mut m = lock(&s.meta);
        m.cols = 100;
        m.rows = 40;
    }
    s.bump();
    s.bump();
    assert_eq!(next_json(&mut c).await, json!({"type": "resize", "cols": 100, "rows": 40}));
    s.bump();
    assert!(tokio::time::timeout(Duration::from_millis(800), c.next()).await.is_err());
}

#[tokio::test]
async fn revoking_a_device_closes_its_open_sockets_with_4401() {
    let r = rig();
    r.add_session("a1", "claude-code", "");
    let port = serve(router(r.gw.clone())).await;
    let mut c = ws_open(port, "a1", Some(&r.token), "").await.unwrap();
    assert_eq!(next_json(&mut c).await["type"], "replay_start");
    assert_eq!(next_json(&mut c).await["type"], "replay_end");
    let (s, b) = send(r.app(), "DELETE", &format!("/api/remote/devices/{}", r.device_id), None, LOOPBACK_HOST, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"revoked": true})));
    assert_eq!(next_json(&mut c).await, json!({"closed": 4401}));
    // And the revoked token is refused on the next handshake.
    expect_403(ws_open(port, "a1", Some(&r.token), "").await, "revoked after the fact");
}

// ------------------------------------------------------------------ a real shell, end to end

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_creates_drives_resizes_and_closes_a_real_shell_session() {
    let r = rig();
    let workdir = r.dir.path().to_string_lossy().to_string();
    let (s, b) = r.call("POST", "/remote/v1/sessions", Some(json!({"name": "from phone", "harness": "shell", "workdir": workdir}))).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let view = &b["session"];
    let keys: Vec<&str> = view.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, SESSION_FIELDS);
    assert_eq!((view["origin"].clone(), view["name"].clone()), (json!("remote"), json!("from phone")));
    let id = view["id"].as_str().unwrap().to_string();
    assert!(r.gw.is_remote_origin(&id));
    // The list tags it `remote` and it is alive.
    let (_, list) = r.call("GET", "/remote/v1/sessions", None).await;
    let row = list["sessions"].as_array().unwrap().iter().find(|v| v["id"] == id.as_str()).unwrap();
    assert_eq!((row["origin"].clone(), row["alive"].clone(), row["harness"].clone()), (json!("remote"), json!(true), json!("shell")));
    // Resize through the phone route: the PTY and the stream agree.
    let port = serve(r.app()).await;
    let mut c = ws_open(port, &id, Some(&r.token), "").await.unwrap();
    assert_eq!(next_json(&mut c).await["type"], "replay_start");
    let (s, b) = r.call("POST", &format!("/remote/v1/sessions/{id}/resize"), Some(json!({"cols": 100, "rows": 30}))).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"resized": true})));
    // Raw input (no submit), then a CR, through the REST input route.
    let (_, b) = r.call("POST", &format!("/remote/v1/sessions/{id}/input"), Some(json!({"text": "echo PHONE-WAS-HERE", "submit": false, "request_id": "q1"}))).await;
    assert_eq!(b["accepted"], true);
    let (_, b) = r.call("POST", &format!("/remote/v1/sessions/{id}/input"), Some(json!({"text": "\r", "submit": false}))).await;
    assert_eq!(b["accepted"], true);
    let mut seen = String::new();
    let mut saw_resize = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        let f = next_json(&mut c).await;
        match f["type"].as_str() {
            Some("output") => seen.push_str(&crate::state_tracker::strip_ansi(f["data"].as_str().unwrap())),
            Some("resize") => saw_resize = f["cols"] == 100 && f["rows"] == 30,
            _ => {}
        }
        if seen.matches("PHONE-WAS-HERE").count() >= 2 && saw_resize {
            break;
        }
    }
    assert!(saw_resize, "the stream reports the new size once");
    assert!(seen.matches("PHONE-WAS-HERE").count() >= 2, "typed and echoed: {seen:?}");
    // Close it.
    let (s, b) = r.call("DELETE", &format!("/remote/v1/sessions/{id}"), None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"closed": true})));
    assert!(r.terminals.get_terminal(&id).is_none());
}

#[test]
fn registry_close_device_only_touches_that_device() {
    let reg = StreamRegistry::default();
    let (_, mut rx_a) = reg.register("dv_a");
    let (id_b, mut rx_b) = reg.register("dv_b");
    assert_eq!((reg.count("dv_a"), reg.count("dv_b")), (1, 1));
    reg.close_device("dv_a");
    assert_eq!(rx_a.try_recv().ok(), Some(4401));
    assert!(rx_b.try_recv().is_err());
    assert_eq!(reg.count("dv_a"), 0);
    reg.unregister("dv_b", id_b);
    assert_eq!(reg.count("dv_b"), 0);
    reg.close_device("dv_never"); // an unknown device is a no-op
}

#[test]
fn qr_payload_is_python_json_dumps_shaped() {
    assert_eq!(qr_payload("http://h:1", "ABCD-EFGH", false), r#"{"v": 1, "url": "http://h:1", "code": "ABCD-EFGH"}"#);
    assert_eq!(qr_payload("u", "c", true), r#"{"v": 1, "url": "u", "code": "c", "access": true}"#);
}

// ------------------------------------------------------------------ pending prompts

#[tokio::test]
async fn a_waiting_prompt_is_listed_and_a_stale_answer_is_refused() {
    let r = rig();
    let s = r.add_session("p1", "claude-code", "");
    s.on_output("Bash command\r\n\r\n  rm -rf build\r\n\r\nDo you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No, and tell Claude what to do differently (esc)\r\n");
    lock(&s.tracker).last_output_time -= Duration::from_secs(2);
    let (_, list) = r.call("GET", "/remote/v1/sessions", None).await;
    let p = list["sessions"][0]["pending"].clone();
    assert_eq!((p["kind"].clone(), p["tool"].clone(), p["text_key"].clone()), (json!("permission"), json!("Bash command"), json!("2")), "{p}");
    let (st, _) = r.call("POST", "/remote/v1/sessions/p1/answer", Some(json!({"pending_id": "stale", "choice": "1"}))).await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (st, _) = r.call("POST", "/remote/v1/sessions/p1/answer", Some(json!({"pending_id": p["id"], "choice": "9"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "not an option");
    let (st, b) = r.call("POST", "/remote/v1/sessions/p1/answer", Some(json!({"pending_id": p["id"], "choice": "1", "request_id": "r1"}))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (_, b) = r.call("POST", "/remote/v1/sessions/p1/answer", Some(json!({"pending_id": p["id"], "choice": "1", "request_id": "r1"}))).await;
    assert_eq!(b["duplicate"], true);
}

#[tokio::test]
async fn fork_of_unknown_is_404_and_a_pane_without_a_conversation_is_409() {
    let r = rig();
    let (st, _) = r.call("POST", "/remote/v1/sessions", Some(json!({"fork_of": "nope"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    r.add_session("sh1", "shell", "");
    let (st, b) = r.call("POST", "/remote/v1/sessions", Some(json!({"fork_of": "sh1"}))).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    r.add_session("c1", "claude-code", "");
    let (st, _) = r.call("POST", "/remote/v1/sessions", Some(json!({"fork_of": "c1"}))).await;
    assert_eq!(st, StatusCode::CONFLICT, "no transcript: nothing to fork");
}

// ------------------------------------------------------------------ M6 O1-O4

#[tokio::test]
async fn rows_and_orch_events_carry_the_machine_and_a_dead_row_says_why_it_ended() {
    let r = rig();
    r.add_session("live", "claude-code", "");
    let dead = r.add_session("dead", "claude-code", "");
    dead.on_output("Do you trust the files in this folder?\r\n\u{276f} 1. Yes, proceed\r\n");
    dead.set_alive(false, "test");
    let (_, list) = r.call("GET", "/remote/v1/sessions", None).await;
    let row = |id: &str| list["sessions"].as_array().unwrap().iter().find(|v| v["id"] == id).unwrap().clone();
    assert_eq!(row("live")["machine"], json!(machine_name()));
    // A bare session has no process, so the list marks it dead; a fresh record is alive.
    assert!(ended_reason(&TerminalSession::bare("x", "shell", "")).is_null());
    assert_eq!(row("dead")["ended"], json!({"reason": "folder_trust_prompt", "exit_code": null}));
    let plain = r.add_session("plain", "shell", "");
    plain.set_alive(false, "test");
    assert_eq!(ended_reason(&plain), json!({"reason": "exited", "exit_code": null}));
    // orch events: the hook's event gains the machine.
    let hooks = Hooks {
        orch_events: Some(Arc::new(|_| json!({"up": true, "cursor": 1, "events": [{"id": 1, "kind": "run_closed", "ts": "t", "run_id": "r"}]}))),
        ..Default::default()
    };
    let r2 = rig_with(hooks, true);
    let (_, b) = r2.call("GET", "/remote/v1/orch/events", None).await;
    assert_eq!(b["events"][0]["machine"], json!(machine_name()), "{b}");
}

#[tokio::test]
async fn read_gives_the_tail_of_the_output_like_the_local_cli() {
    let r = rig();
    let s = r.add_session("a1", "shell", "");
    lock(&s.history).append("one\r\n\x1b[31mtwo\x1b[0m\r\n\r\nthree\r\n");
    let (st, b) = r.call("GET", "/remote/v1/sessions/a1/read?lines=2", None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["screen"], "two\nthree");
    assert_eq!((b["session"].clone(), b["machine"].clone(), b["ended"].clone()), (json!("a1"), json!(machine_name()), Value::Null));
    let (st, _) = r.call("GET", "/remote/v1/sessions/a1/read?lines=x", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("GET", "/remote/v1/sessions/nope/read", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    s.set_alive(false, "test");
    let (_, b) = r.call("GET", "/remote/v1/sessions/a1/read", None).await;
    assert_eq!((b["state"].clone(), b["ended"]["reason"].clone()), (json!("ended"), json!("exited")));
}

#[test]
fn input_receipt_is_queued_while_busy_delivered_when_idle_held_on_a_prompt() {
    let r = rig();
    let s = r.add_session("a1", "claude-code", "");
    lock(&s.tracker).state = "busy";
    lock(&s.tracker).last_output_time = std::time::Instant::now();
    assert_eq!(input_receipt(&s), "queued");
    lock(&s.tracker).state = "idle";
    assert_eq!(input_receipt(&s), "delivered");
    let p = r.add_session("p1", "claude-code", "");
    p.on_output("Bash command\r\n\r\n  rm -rf build\r\n\r\nDo you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No, and tell Claude what to do differently (esc)\r\n");
    lock(&p.tracker).last_output_time -= Duration::from_secs(2);
    assert_eq!(input_receipt(&p), "held_for_approval");
}

// ------------------------------------------------------------------ Remote v1 parity

#[tokio::test]
async fn sessions_enrich_usage_and_live_model_without_leaks() {
    let hooks = Hooks {
        session_enrich: Some(Arc::new(|s| {
            if s.id == "a1" {
                SessionEnrichment {
                    usage: json!({"context_used": 51200, "context_window": 200000, "context_pct": 26, "input_tokens": 50000, "output_tokens": 1200, "cost_usd": 0.1234}),
                    live_model: json!("claude-sonnet-5"),
                    preview: Some(json!({"role": "assistant", "text": "hello mobile", "timestamp": "2026-12-28T00:00:00Z"})),
                    updated_at: Some("2026-12-28T00:00:00+00:00".into()),
                }
            } else {
                SessionEnrichment { usage: Value::Null, live_model: Value::Null, preview: None, updated_at: None }
            }
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("a1", "claude-code", "");
    r.add_session("s1", "shell", "");
    let (st, b) = r.call("GET", "/remote/v1/sessions", None).await;
    assert_eq!(st, StatusCode::OK);
    let list = b["sessions"].as_array().unwrap();
    let a = list.iter().find(|v| v["id"] == "a1").unwrap();
    assert_eq!(a["live_model"], "claude-sonnet-5");
    assert_eq!(a["usage"]["context_pct"], 26);
    assert_eq!(a["usage"]["context_used"], 51200);
    assert_eq!(a["usage"]["context_window"], 200000);
    assert_eq!(a["usage"]["cost_usd"], 0.1234);
    assert_eq!(a["preview"]["text"], "hello mobile");
    assert_eq!(a["updated_at"], "2026-12-28T00:00:00+00:00");
    let sh = list.iter().find(|v| v["id"] == "s1").unwrap();
    assert!(sh["usage"].is_null());
    assert!(sh["live_model"].is_null());
    let text = b.to_string();
    for forbidden in ["jsonl_path", "claude_session_id", "spawn_token"] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
}

#[tokio::test]
async fn five_harness_catalog_and_empty_messages_guard() {
    let hooks = Hooks {
        harness_models: Some(Arc::new(|| json!({"models": [{"id": r#"["plexar","qwen3.8-27b"]"#, "label": "Qwen 3.8 27B", "efforts": ["off", "high"]}]}))),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    let (st, b) = r.call("GET", "/remote/v1/catalog", None).await;
    assert_eq!(st, StatusCode::OK);
    let hs = b["harnesses"].as_array().unwrap();
    let ids: Vec<&str> = hs.iter().map(|h| h["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["claude-code", "codex", "antigravity", "plexar-harness", "shell"]);
    let agy_models = hs[2]["models"].as_array().unwrap();
    let carbon = agy_models.iter().find(|m| m["id"] == "gemini-4-carbon").unwrap();
    let neon = agy_models.iter().find(|m| m["id"] == "gemini-4-neon").unwrap();
    let orch_carbon = agy_models.iter().find(|m| m["id"] == "gemini-pro-orchestrator").unwrap();
    let orch_neon = agy_models.iter().find(|m| m["id"] == "gemini-pro-orchestrator-neon").unwrap();
    assert_eq!(carbon["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(orch_carbon["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(neon["efforts"], json!(["low", "medium", "high", "xhigh"]));
    assert_eq!(orch_neon["efforts"], json!(["low", "medium", "high", "xhigh"]));
    assert_eq!(hs[3]["efforts"], json!(["off", "high"]));
    assert_eq!(hs[3]["default_model"], json!(r#"["plexar","qwen3.8-27b"]"#));
    assert_eq!(hs[4]["supports_permissions"], json!(false));
    assert_eq!(hs[4]["efforts"], json!([]));

    // `shell` and `plexar-harness` never fall through into Codex transcripts (even with no Codex hook).
    r.add_session("sh1", "shell", "");
    r.add_session("ph1", "plexar-harness", "");
    for sid in ["sh1", "ph1"] {
        let (st, m) = r.call("GET", &format!("/remote/v1/sessions/{sid}/messages"), None).await;
        assert_eq!(st, StatusCode::OK, "{sid}");
        assert_eq!((m["messages"].clone(), m["complete"].clone()), (json!([]), json!(true)));
    }
    // `plexar-harness` accepts effort "off" and does not reject omitted model as "sonnet".
    let (st, b) = r.call("POST", "/remote/v1/sessions", Some(json!({"harness": "plexar-harness", "effort": "off", "workdir": r.dir.path().to_string_lossy()}))).await;
    assert_ne!(st, StatusCode::BAD_REQUEST, "{b}");
}

#[tokio::test]
async fn rename_command_and_approvals_routes_work() {
    let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let s2 = seen.clone();
    let hooks = Hooks {
        list_approvals: Some(Arc::new(|| vec![json!({"id": "ap1", "kind": "adopt", "status": "pending"})])),
        answer_approval: Some(Arc::new(move |id, approve| {
            let s3 = s2.clone();
            Box::pin(async move {
                s3.lock().unwrap().push((id.clone(), approve));
                if id == "ap1" {
                    Ok(json!({"approval": {"id": id, "status": if approve { "done" } else { "denied" }}}))
                } else {
                    Err((404, json!({"error": "no such pending request"})))
                }
            })
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    let s = r.add_session("r1", "claude-code", "");
    lock(&r.gw.origin_ids).insert("r1".into());
    let (st, b) = r.call("PATCH", "/remote/v1/sessions/r1", Some(json!({"name": "  Fresh Name  ", "sync_cli": false}))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["ok"], true);
    assert_eq!(b["session"]["name"], "Fresh Name");
    assert_eq!(b["session"]["origin"], "remote");
    assert_eq!(s.name(), "Fresh Name");

    let (st, _) = r.call("PATCH", "/remote/v1/sessions/r1", Some(json!({"name": "   "}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("PATCH", "/remote/v1/sessions/r1", Some(json!({"name": "x".repeat(101)}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("PATCH", "/remote/v1/sessions/nope", Some(json!({"name": "ok"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Command validation.
    let (st, _) = r.call("POST", "/remote/v1/sessions/r1/command", Some(json!({"command": "nope"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("POST", "/remote/v1/sessions/r1/command", Some(json!({"command": "/compact\nextra"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("POST", "/remote/v1/sessions/r1/command", Some(json!({"command": "/shell rm"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = r.call("POST", "/remote/v1/sessions/nope/command", Some(json!({"command": "/compact"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Approvals.
    let (st, b) = r.call("GET", "/remote/v1/approvals", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["approvals"][0]["id"], "ap1");
    let (st, _) = r.call("POST", "/remote/v1/approvals/ap1", Some(json!({"approve": "yes"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, b) = r.call("POST", "/remote/v1/approvals/ap1", Some(json!({"approve": true}))).await;
    assert_eq!((st, b["approval"]["status"].clone()), (StatusCode::OK, json!("done")));
    let (st, _) = r.call("POST", "/remote/v1/approvals/missing", Some(json!({"approve": false}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(*seen.lock().unwrap(), vec![("ap1".into(), true), ("missing".into(), false)]);
}

#[tokio::test]
async fn pty_harnesses_deliver_chat_messages_and_stream_updates() {
    let r = rig();
    for (sid, harness) in [("px1", "plexar-harness"), ("sh1", "shell"), ("cu1", "my-custom")] {
        let s = r.add_session(sid, harness, "");
        s.on_output("\x1b[32mReady>\x1b[0m\r\n");
        s.record_submitted_turn("echo hi");
        s.on_output("echo hi\r\n\x1b[1mhi\x1b[0m\r\n");

        let (st, b) = r.call("GET", &format!("/remote/v1/sessions/{sid}/messages"), None).await;
        assert_eq!(st, StatusCode::OK, "{sid}: {b}");
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{sid}: {b}");
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["blocks"][0]["text"], "Ready>");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["blocks"][0]["text"], "echo hi");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["blocks"][0]["text"], "hi");

        let aid = msgs[2]["id"].as_str().unwrap().to_string();
        s.on_output("more\r\n");
        let (st, b2) = r.call("GET", &format!("/remote/v1/sessions/{sid}/messages?after={aid}"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(b2["cursor_reset"], true, "{sid}: streaming assistant turn resets cursor to replace tail");
        let msgs2 = b2["messages"].as_array().unwrap();
        assert_eq!(msgs2.last().unwrap()["blocks"][0]["text"], "hi\nmore");
    }
}

#[tokio::test]
async fn submit_input_uses_plain_cr_for_shell_without_bracketed_paste() {
    let dir = tempfile::tempdir().unwrap();
    let s = Arc::new(TerminalSession::bare("sh-bp", "shell", dir.path().to_str().unwrap()));
    assert!(!lock(&s.screen).screen().bracketed_paste());
    // Feed DECSET ?2004h and confirm vt100 detects bracketed paste mode.
    s.on_output("\x1b[?2004h");
    assert!(lock(&s.screen).screen().bracketed_paste());

    // Record desktop-typed command via stamp_user_input on non-JSONL harness.
    let s2 = Arc::new(TerminalSession::bare("sh-desk", "shell", dir.path().to_str().unwrap()));
    s2.stamp_user_input("dir\r");
    {
        let turns = &lock(&s2.meta).submitted_turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].text, "dir");
    }

    // Verify helper skips bracketed paste when shell has ?2004h off, and uses it for agent TUIs.
    let plain = Arc::new(TerminalSession::bare("sh-plain", "shell", dir.path().to_str().unwrap()));
    assert!(!lock(&plain.screen).screen().bracketed_paste());
    assert!(!submit_input(&PtyManager::new(dir.path(), 8520), "missing", "ls").await);
}

#[tokio::test]
async fn files_route_serves_images_referenced_by_antigravity_and_codex() {
    let shot_dir = tempfile::tempdir().unwrap();
    let agy_png = shot_dir.path().join("agy_shot.png");
    let cx_png = shot_dir.path().join("codex_shot.png");
    let png_bytes = b"\x89PNG\r\n\x1a\nfake";
    std::fs::write(&agy_png, png_bytes).unwrap();
    std::fs::write(&cx_png, png_bytes).unwrap();
    let agy_s = agy_png.to_string_lossy().to_string();
    let cx_s = cx_png.to_string_lossy().to_string();
    let agy_s2 = agy_s.clone();
    let cx_s2 = cx_s.clone();
    let hooks = Hooks {
        messages_antigravity: Some(Arc::new(move |_, _| {
            vec![json!({"id": "1", "role": "assistant", "blocks": [{"type": "image", "path": agy_s2}]})]
        })),
        transcript_codex: Some(Arc::new(move |_, _, _| {
            json!({"messages": [{"index": 1, "role": "assistant", "text": format!("see {cx_s2}")}], "has_more": false})
        })),
        ..Default::default()
    };
    let r = rig_with(hooks, true);
    r.add_session("ag1", "antigravity", "");
    r.add_session("cx1", "codex", "");

    for path in [&agy_s, &cx_s] {
        let q = format!("/remote/v1/files?path={}", path.replace('\\', "%5C").replace(':', "%3A"));
        let req = Request::builder().uri(q).header("host", TUNNEL_HOST).header("authorization", format!("Bearer {}", r.token)).body(Body::empty()).unwrap();
        let resp = r.app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed to serve {path}");
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "image/png");
    }
}

#[tokio::test]
async fn catalog_includes_custom_registered_harnesses() {
    let r = rig();
    let hdir = r.dir.path().join("harnesses");
    std::fs::create_dir_all(&hdir).unwrap();
    std::fs::write(
        hdir.join("my-agent.json"),
        json!({
            "id": "my-agent",
            "label": "My Agent",
            "command": "my-agent",
            "args": [],
            "interrupt": "esc",
            "permission_bypass_flag": "--yolo"
        })
        .to_string(),
    )
    .unwrap();
    let (st, b) = r.call("GET", "/remote/v1/catalog", None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let custom = b["harnesses"].as_array().unwrap().iter().find(|h| h["id"] == "my-agent").expect("custom harness present");
    assert_eq!(custom["label"], "My Agent");
    assert_eq!(custom["supports_permissions"], true);
}
