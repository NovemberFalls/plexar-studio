//! Local-network listener for Studio Remote: a SECOND port that serves only the
//! device-authenticated surface. Port of `web/remote_lan.py`.
//!
//! Studio's main listener binds 127.0.0.1 and authenticates none of its `/api`
//! routes, so it can never be opened to a network. With `remote.enabled` AND
//! `remote.lan.enabled` a second server binds every interface on
//! `remote.lan.port` and forwards to the same app ONLY what
//! `origin_guard::is_origin_exempt` names. Everything else is answered 404
//! HERE, before the app is reached.
//!
//! **Do not "simplify" this to `HOST=0.0.0.0`**: that would open every
//! unauthenticated `/api` route to the network.
//!
//! Three rules, each load-bearing:
//! * the allowlist is the origin guard's own predicate, not a second list;
//! * only private-range clients are served (RFC 1918, link-local, loopback,
//!   CGNAT 100.64/10, IPv6 ULA); a missing client address is refused;
//! * pairing is throttled per client (4 per 300 s) and must send JSON;
//! * a bind failure is a reported state, never an exit: the socket is bound by
//!   this module and its failure never touches the process.
//!
//! Traffic on this port is plain HTTP by design.

use axum::{
    extract::{ConnectInfo, Request},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::origin_guard;

const LOG: &str = "studio.server";
/// This app's own default (`remote.lan.port` in the settings defaults): the
/// Python Studio keeps 8421, so both can run on one machine.
pub const DEFAULT_PORT: u16 = 8521;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const PAIR_PATH: &str = "/remote/v1/pair";
const PAIR_WINDOW: Duration = Duration::from_secs(300);
const PAIR_MAX_PER_WINDOW: usize = 4;
const PAIR_TRACKED_CLIENTS: usize = 256;

fn v4_in(a: Ipv4Addr, net: [u8; 4], bits: u32) -> bool {
    let (a, n) = (u32::from(a), u32::from(Ipv4Addr::from(net)));
    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
    a & mask == n & mask
}

fn parse_ip(host: &str) -> Option<IpAddr> {
    let h = host.split('%').next().unwrap_or("");
    if h.is_empty() {
        return None;
    }
    let addr: IpAddr = h.parse().ok()?;
    Some(match addr {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    })
}

fn is_private(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => {
            v4_in(a, [10, 0, 0, 0], 8) || v4_in(a, [172, 16, 0, 0], 12) || v4_in(a, [192, 168, 0, 0], 16) || v4_in(a, [100, 64, 0, 0], 10)
        }
        // fc00::/7 (unique local)
        IpAddr::V6(a) => a.octets()[0] & 0xfe == 0xfc,
    }
}

fn is_local(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => v4_in(a, [127, 0, 0, 0], 8) || v4_in(a, [169, 254, 0, 0], 16),
        IpAddr::V6(a) => a == Ipv6Addr::LOCALHOST || (a.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// A literal address on a private network (not loopback, not link-local).
pub fn is_private_address(host: &str) -> bool {
    parse_ip(host).is_some_and(is_private)
}

/// True when `host` is an address on a private or local network.
pub fn client_allowed(host: &str) -> bool {
    parse_ip(host).is_some_and(|a| is_private(a) || is_local(a))
}

/// True only for the remote surface, spelled exactly.
pub fn path_allowed(path: &str) -> bool {
    if path.contains("..") || path.contains("//") || path.contains('\\') {
        return false;
    }
    origin_guard::is_origin_exempt(path)
}

/// `(wanted, port)` from a settings value. Wanted needs BOTH switches on.
pub fn lan_settings(settings: &Value) -> (bool, u16) {
    let Some(remote) = settings.get("remote").and_then(Value::as_object) else { return (false, DEFAULT_PORT) };
    let Some(lan) = remote.get("lan").and_then(Value::as_object) else { return (false, DEFAULT_PORT) };
    let port = match lan.get("port") {
        Some(Value::Number(n)) => n.as_f64().map(|f| f as i64).filter(|p| (1024..=65535).contains(p)).map(|p| p as u16).unwrap_or(DEFAULT_PORT),
        _ => DEFAULT_PORT,
    };
    let truthy = |v: Option<&Value>| matches!(v, Some(Value::Bool(true)));
    (truthy(remote.get("enabled")) && truthy(lan.get("enabled")), port)
}

/// Pairing attempts per client address on this port. In memory, bounded.
#[derive(Default)]
pub struct PairThrottle {
    seen: HashMap<String, VecDeque<Instant>>,
    order: VecDeque<String>,
}

impl PairThrottle {
    pub fn allow(&mut self, client: &str, now: Instant) -> bool {
        let recent: VecDeque<Instant> = self
            .seen
            .get(client)
            .map(|v| v.iter().copied().filter(|t| now.saturating_duration_since(*t) < PAIR_WINDOW).collect())
            .unwrap_or_default();
        if recent.len() >= PAIR_MAX_PER_WINDOW {
            self.seen.insert(client.to_string(), recent);
            return false;
        }
        let mut recent = recent;
        recent.push_back(now);
        self.order.retain(|c| c != client);
        self.order.push_back(client.to_string());
        self.seen.insert(client.to_string(), recent);
        while self.seen.len() > PAIR_TRACKED_CLIENTS {
            match self.order.pop_front() {
                Some(oldest) => {
                    self.seen.remove(&oldest);
                }
                None => break,
            }
        }
        true
    }

    pub fn tracked(&self) -> usize {
        self.seen.len()
    }
}

fn respond(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn is_upgrade(req: &Request) -> bool {
    req.headers().get(header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

fn is_json_content_type(req: &Request) -> bool {
    req.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false)
}

/// Wrap `app` so this port serves the remote surface and nothing else.
///
/// The client address is read from the `ConnectInfo<SocketAddr>` request
/// extension (installed by `into_make_service_with_connect_info`); a request
/// without one is refused.
pub fn restricted_router(app: Router) -> Router {
    let throttle = Arc::new(Mutex::new(PairThrottle::default()));
    Router::new().fallback_service(app).layer(middleware::from_fn(move |req: Request, next: Next| {
        let throttle = throttle.clone();
        async move {
            let client = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
            let allowed = client.as_deref().is_some_and(client_allowed) && path_allowed(req.uri().path());
            if !allowed {
                // A refused handshake holds no socket: 403, never an upgrade.
                if is_upgrade(&req) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                return respond(StatusCode::NOT_FOUND, "not found");
            }
            if req.uri().path() == PAIR_PATH && req.method() == Method::POST {
                if !is_json_content_type(&req) {
                    return respond(StatusCode::UNSUPPORTED_MEDIA_TYPE, "pairing needs a JSON body");
                }
                let ok = throttle.lock().unwrap_or_else(|p| p.into_inner()).allow(client.as_deref().unwrap_or(""), Instant::now());
                if !ok {
                    return respond(StatusCode::TOO_MANY_REQUESTS, "too many pairing attempts; wait a few minutes");
                }
            }
            next.run(req).await
        }
    }))
}

// ------------------------------------------------------------------- listener

struct Running {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    error: Option<String>,
}

type SettingsReader = Arc<dyn Fn() -> Value + Send + Sync>;

/// Owns the second server. `reconcile` is serialised by an async gate.
pub struct LanListener {
    config: Mutex<Option<(Router, SettingsReader)>>,
    gate: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

impl Default for LanListener {
    fn default() -> Self {
        Self::new()
    }
}

impl LanListener {
    pub fn new() -> Self {
        LanListener { config: Mutex::new(None), gate: tokio::sync::Mutex::new(()), state: Mutex::new(State::default()) }
    }

    /// `app` is the FULL application router (the one the main server serves);
    /// `read_settings` is a BLOCKING settings read.
    pub fn configure(&self, app: Router, read_settings: SettingsReader) {
        *self.config.lock().unwrap_or_else(|p| p.into_inner()) = Some((app, read_settings));
    }

    /// In-memory only: `{running, port, error}`.
    pub fn status(&self) -> (bool, Option<u16>, Option<String>) {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let running = st.running.as_ref().is_some_and(|r| !r.task.is_finished());
        let mut error = st.error.clone();
        if let Some(r) = &st.running {
            if r.task.is_finished() && error.is_none() {
                error = Some("The local-network listener stopped unexpectedly. Save the Remote settings again to restart it.".into());
            }
        }
        (running, if running { st.running.as_ref().map(|r| r.port) } else { None }, error)
    }

    /// The `lan` status as the route reports it, without the saved fields.
    pub fn status_json(&self) -> Value {
        let (running, port, error) = self.status();
        json!({"running": running, "port": port, "error": error})
    }

    /// Make the listener match the saved settings. Never fails.
    pub async fn reconcile(&self) -> Value {
        let cfg = self.config.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Some((app, read)) = cfg else { return self.status_json() };
        let _gate = self.gate.lock().await;
        let settings = match tokio::task::spawn_blocking(move || read()).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(target: LOG, "Local-network listener reconcile failed: {e}");
                self.set_error(Some("The local-network listener could not be started. See the log.".into()));
                return self.status_json();
            }
        };
        let (wanted, port) = lan_settings(&settings);
        let (running, cur_port, _) = self.status();
        if wanted && running && cur_port == Some(port) {
            return self.status_json();
        }
        self.stop_inner().await;
        self.set_error(None);
        if wanted {
            self.start(app, port);
        }
        self.status_json()
    }

    pub async fn stop(&self) {
        let _gate = self.gate.lock().await;
        self.stop_inner().await;
    }

    fn set_error(&self, e: Option<String>) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).error = e;
    }

    fn start(&self, app: Router, port: u16) {
        // No SO_REUSEADDR on Windows (std's bind sets none there): a second
        // process must not be able to take a port that is already in use.
        let std_listener = match std::net::TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => {
                self.set_error(Some(format!("Port {port} is not available on this computer ({e}).")));
                tracing::warn!(target: LOG, "Local-network listener could not bind port {port}: {e}");
                return;
            }
        };
        if let Err(e) = std_listener.set_nonblocking(true) {
            self.set_error(Some(format!("The local-network listener did not start on port {port}.")));
            tracing::error!(target: LOG, "Local-network listener set_nonblocking failed: {e}");
            return;
        }
        let listener = match tokio::net::TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                self.set_error(Some(format!("The local-network listener did not start on port {port}.")));
                tracing::error!(target: LOG, "Local-network listener from_std failed: {e}");
                return;
            }
        };
        let router = restricted_router(app);
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let svc = router.into_make_service_with_connect_info::<SocketAddr>();
            let res = axum::serve(listener, svc)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
            if let Err(e) = res {
                tracing::error!(target: LOG, "Local-network listener ended with an error: {e}");
            }
        });
        tracing::warn!(target: LOG, "Local-network listener is serving the remote surface on 0.0.0.0:{port} (device-token routes only; plain HTTP)");
        self.state.lock().unwrap_or_else(|p| p.into_inner()).running = Some(Running { port, shutdown: Some(tx), task });
    }

    async fn stop_inner(&self) {
        let running = self.state.lock().unwrap_or_else(|p| p.into_inner()).running.take();
        let Some(mut r) = running else { return };
        if let Some(tx) = r.shutdown.take() {
            let _ = tx.send(());
        }
        // An open remote stream holds graceful shutdown; do not wait on it.
        if tokio::time::timeout(STOP_TIMEOUT, &mut r.task).await.is_err() {
            r.task.abort();
        }
        tracing::info!(target: LOG, "Local-network listener stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::{get, post};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn only_private_range_clients_are_served() {
        for (host, expected) in [
            ("192.168.1.20", true),
            ("10.0.0.5", true),
            ("172.16.4.4", true),
            ("172.31.255.255", true),
            ("172.32.0.1", false),
            ("100.64.0.9", true),
            ("100.128.0.1", false),
            ("127.0.0.1", true),
            ("169.254.1.1", true),
            ("::1", true),
            ("fe80::1%eth0", true),
            ("fd12:3456::1", true),
            ("::ffff:192.168.1.5", true),
            ("::ffff:8.8.8.8", false),
            ("8.8.8.8", false),
            ("2001:db8::1", false),
            ("", false),
            ("not-an-ip", false),
        ] {
            assert_eq!(client_allowed(host), expected, "{host}");
        }
    }

    #[test]
    fn private_address_excludes_loopback_and_link_local() {
        assert!(is_private_address("192.168.0.4"));
        assert!(!is_private_address("127.0.0.1"));
        assert!(!is_private_address("169.254.169.254"));
        assert!(!is_private_address("localhost"));
    }

    #[test]
    fn only_the_remote_surface_is_a_path_here() {
        for (path, expected) in [
            ("/remote/v1/hello", true),
            ("/remote/v1", true),
            ("/remote/v1/sessions/ab/stream", true),
            ("/.well-known/plexar", true),
            ("/api/terminals", false),
            ("/ws/terminal/abc", false),
            ("/", false),
            ("/remote/v10/x", false),
            ("/remote/v1/../api/terminals", false),
            ("/remote/v1//x", false),
            ("/remote/v1\\x", false),
            ("/api/remote/status", false),
        ] {
            assert_eq!(path_allowed(path), expected, "{path}");
        }
    }

    fn inner() -> Router {
        Router::new()
            .route("/remote/v1/hello", get(|| async { "hello" }))
            .route("/remote/v1/pair", post(|| async { "paired" }))
            .route("/api/terminals", get(|| async { "SECRET" }))
            .route("/remote/v1/sessions/{id}/stream", get(|| async { "stream" }))
    }

    async fn call(method: &str, path: &str, ip: Option<&str>, headers: &[(&str, &str)]) -> (StatusCode, String) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::empty()).unwrap();
        if let Some(ip) = ip {
            let sa = SocketAddr::new(ip.parse().unwrap(), 5555);
            req.extensions_mut().insert(ConnectInfo(sa));
        }
        let resp = restricted_router(inner()).oneshot(req).await.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    #[tokio::test]
    async fn a_remote_path_from_the_network_reaches_the_app() {
        let (s, b) = call("GET", "/remote/v1/hello", Some("192.168.1.20"), &[]).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "hello"));
    }

    #[tokio::test]
    async fn everything_else_is_404_before_the_app() {
        for path in ["/api/terminals", "/", "/remote/v10/x", "/remote/v1/../api/terminals"] {
            let (s, b) = call("GET", path, Some("192.168.1.20"), &[]).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(b, r#"{"error":"not found"}"#);
        }
    }

    #[tokio::test]
    async fn a_public_client_or_no_address_is_refused_even_on_a_remote_path() {
        let (s, _) = call("GET", "/remote/v1/hello", Some("8.8.8.8"), &[]).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call("GET", "/remote/v1/hello", None, &[]).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_websocket_to_a_refused_path_is_403_and_to_the_stream_is_forwarded() {
        let up = [("upgrade", "websocket"), ("connection", "upgrade")];
        let (s, _) = call("GET", "/ws/terminal/abc", Some("192.168.1.20"), &up).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, b) = call("GET", "/remote/v1/sessions/ab/stream", Some("192.168.1.20"), &up).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "stream"));
        let (s, _) = call("GET", "/remote/v1/sessions/ab/stream", Some("8.8.8.8"), &up).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn pairing_on_this_port_needs_json() {
        let (s, b) = call("POST", "/remote/v1/pair", Some("192.168.1.20"), &[("content-type", "text/plain")]).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(b.contains("pairing needs a JSON body"));
        let (s, _) = call("POST", "/remote/v1/pair", Some("192.168.1.20"), &[]).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let (s, b) = call("POST", "/remote/v1/pair", Some("192.168.1.20"), &[("content-type", "application/json; charset=utf-8")]).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "paired"));
    }

    #[tokio::test]
    async fn one_address_cannot_send_the_five_misses_that_burn_a_code() {
        // One router, so the throttle is shared across calls.
        let app = restricted_router(inner());
        let send = |ip: &'static str| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().method("POST").uri("/remote/v1/pair").header("content-type", "application/json").body(Body::empty()).unwrap();
                req.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip.parse().unwrap(), 1)));
                app.oneshot(req).await.unwrap().status()
            }
        };
        for _ in 0..4 {
            assert_eq!(send("192.168.1.20").await, StatusCode::OK);
        }
        assert_eq!(send("192.168.1.20").await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(send("192.168.1.21").await, StatusCode::OK, "another client is unaffected");
    }

    #[test]
    fn the_pairing_window_reopens_and_the_table_stays_bounded() {
        let mut t = PairThrottle::default();
        let t0 = Instant::now();
        for _ in 0..4 {
            assert!(t.allow("a", t0));
        }
        assert!(!t.allow("a", t0 + Duration::from_secs(299)));
        assert!(t.allow("a", t0 + Duration::from_secs(301)));
        for i in 0..(PAIR_TRACKED_CLIENTS + 50) {
            t.allow(&format!("c{i}"), t0);
        }
        assert!(t.tracked() <= PAIR_TRACKED_CLIENTS);
    }

    #[test]
    fn the_listener_needs_both_switches() {
        for (settings, expected) in [
            (json!({}), (false, DEFAULT_PORT)),
            (json!({"remote": {"enabled": true}}), (false, DEFAULT_PORT)),
            (json!({"remote": {"enabled": true, "lan": {"enabled": true}}}), (true, DEFAULT_PORT)),
            (json!({"remote": {"enabled": false, "lan": {"enabled": true}}}), (false, DEFAULT_PORT)),
            (json!({"remote": {"enabled": true, "lan": {"enabled": false, "port": 9000}}}), (false, 9000)),
            (json!({"remote": {"enabled": true, "lan": {"enabled": true, "port": 80}}}), (true, DEFAULT_PORT)),
            (json!({"remote": {"enabled": true, "lan": {"enabled": true, "port": true}}}), (true, DEFAULT_PORT)),
            (json!({"remote": {"enabled": true, "lan": {"enabled": true, "port": 70000}}}), (true, DEFAULT_PORT)),
        ] {
            assert_eq!(lan_settings(&settings), expected, "{settings}");
        }
    }

    fn free_port() -> u16 {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    }

    async fn raw_get(port: u16, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn a_real_listener_starts_serves_stops_and_follows_the_switches() {
        let port = free_port();
        let settings = Arc::new(Mutex::new(json!({"remote": {"enabled": true, "lan": {"enabled": true, "port": port}}})));
        let lan = LanListener::new();
        let s2 = settings.clone();
        lan.configure(inner(), Arc::new(move || s2.lock().unwrap().clone()));
        let st = lan.reconcile().await;
        assert_eq!(st["running"], true, "{st}");
        assert_eq!(st["port"], port);
        let hello = raw_get(port, "/remote/v1/hello").await;
        assert!(hello.starts_with("HTTP/1.1 200"), "{hello}");
        let api = raw_get(port, "/api/terminals").await;
        assert!(api.starts_with("HTTP/1.1 404") && !api.contains("SECRET"), "{api}");
        // Turning remote off stops the listener.
        *settings.lock().unwrap() = json!({"remote": {"enabled": false, "lan": {"enabled": true, "port": port}}});
        let st = lan.reconcile().await;
        assert_eq!(st["running"], false);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn a_taken_port_is_a_reported_state_not_an_exit() {
        let blocker = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = blocker.local_addr().unwrap().port();
        let lan = LanListener::new();
        lan.configure(inner(), Arc::new(move || json!({"remote": {"enabled": true, "lan": {"enabled": true, "port": port}}})));
        let st = lan.reconcile().await;
        assert_eq!(st["running"], false);
        assert!(st["error"].as_str().unwrap().contains(&port.to_string()), "{st}");
    }

    #[tokio::test]
    async fn an_unconfigured_listener_does_nothing() {
        let lan = LanListener::new();
        let st = lan.reconcile().await;
        assert_eq!(st["running"], false);
        assert!(st["error"].is_null());
    }
}
