//! Studio Remote (M5): the phone gateway, device pairing, the Cloudflare
//! connector, the local-network listener and Studio-to-Studio peers.
//!
//! Wiring (the orchestrator owns `lib.rs` / `main.rs`):
//!
//! ```ignore
//! // lib.rs
//! pub mod remote;
//! // Services gains: pub remote: Arc<remote::Remote>,
//! // app(): sub_routers gets `svc.remote.router()` and `svc.remote.handshake_router()`;
//! //        routes.rs's M1 `/.well-known/plexar` stub route must be REMOVED
//! //        (axum cannot merge two handlers for one path).
//! // main.rs, after `let app = studio_server::app(..)`:
//! //        svc.remote.start(app.clone()).await;      // LAN listener + tunnel sweep/autostart
//! // main.rs, graceful shutdown:  svc.remote.shutdown().await;
//! // put_settings handler: after a successful write, call svc.remote.on_settings_changed(&patch).await
//! ```

pub mod devices;
pub mod gateway;
pub mod lan;
pub mod messages;
pub mod peers;
pub mod slash;
pub mod tunnel;
pub mod util;

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::pty_manager::PtyManager;
use crate::routes::AppState;

pub use gateway::{Hooks, RemoteGateway};

/// Everything Remote owns, constructed once in `main.rs`.
pub struct Remote {
    pub core: Arc<AppState>,
    pub gateway: Arc<RemoteGateway>,
    pub tunnel: Arc<tunnel::TunnelManager>,
    pub peers: Arc<peers::PeerService>,
}

impl Remote {
    pub fn new(core: Arc<AppState>, terminals: Arc<PtyManager>, data_dir: &Path, hooks: Hooks) -> Arc<Remote> {
        Arc::new(Remote {
            gateway: RemoteGateway::new(core.clone(), terminals, data_dir, hooks),
            tunnel: tunnel::TunnelManager::new(core.clone(), data_dir),
            peers: peers::PeerService::new(core.clone(), data_dir),
            core,
        })
    }

    /// `/remote/v1/*` (phone), `/api/remote/*` (admin + tunnel), `/api/peers/*`
    /// and `/ws/peer/*`. Does NOT include `/.well-known/plexar`.
    pub fn router(&self) -> Router {
        gateway::router(self.gateway.clone())
            .merge(tunnel::router(self.tunnel.clone()))
            .merge(peers::router(self.peers.clone()))
            .merge(peer_relay_router(self.peers.clone()))
    }

    pub fn handshake_router(&self) -> Router {
        gateway::handshake_router(self.gateway.clone())
    }

    /// Startup: sweep a provable orphan connector, autostart the connector when
    /// configured, and start the local-network listener when both switches are
    /// on. `app` is the FULL application router the main server serves. Best
    /// effort: nothing here may stop Studio from starting.
    pub async fn start(&self, app: Router) {
        let t = self.tunnel.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let verdict = t.sweep_orphan();
            tracing::info!(target: "studio.tunnel", "Connector sweep: {verdict}");
            t.autostart_if_configured();
        })
        .await;
        let core = self.core.clone();
        self.gateway.lan.configure(app, Arc::new(move || core.settings.read()));
        self.gateway.lan.reconcile().await;
    }

    /// After a settings write: `remote.tunnel` re-reconciles the connector and a
    /// `remote` section re-reconciles the LAN listener.
    pub async fn on_settings_changed(&self, patch: &Value) {
        let Some(remote) = patch.get("remote") else { return };
        if remote.get("tunnel").is_some() {
            let t = self.tunnel.clone();
            let _ = tokio::task::spawn_blocking(move || t.reconcile()).await;
        }
        if remote.is_object() {
            self.gateway.lan.reconcile().await;
        }
    }

    /// Graceful shutdown: stop the connector and the LAN listener.
    pub async fn shutdown(&self) {
        let t = self.tunnel.clone();
        let _ = tokio::task::spawn_blocking(move || t.stop()).await;
        self.gateway.lan.stop().await;
    }
}

// ---------------------------------------------------------------- O3/O4 peer relay

/// `GET /api/peers/{peer}/sessions/{id}/read` and `POST .../input`: the CLI's
/// `--machine` path (O5). Same rules as `peers.rs`'s relay: stored url only, the
/// fixed `/remote/v1` prefix, quoted segments, the token never leaves this side.
/// Ordinary `/api` routes behind the same origin guard as `peers::router`.
pub fn peer_relay_router(svc: Arc<peers::PeerService>) -> Router {
    Router::new()
        .route("/api/peers/{peer_id}/sessions/{session_id}/read", get(peer_read))
        .route("/api/peers/{peer_id}/sessions/{session_id}/input", post(peer_input))
        .layer(axum::middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(svc)
}

type Svc = State<Arc<peers::PeerService>>;

async fn peer_read(State(svc): Svc, UrlPath((peer_id, session_id)): UrlPath<(String, String)>, Query(q): Query<HashMap<String, String>>) -> Response {
    let lines = match q.get("lines").map(|l| l.parse::<i64>()) {
        None => 80,
        Some(Ok(n)) => n,
        Some(Err(_)) => return util::error(400, "lines must be an integer"),
    };
    relay(&svc, &peer_id, &session_id, "GET", &format!("read?lines={lines}"), None).await
}

async fn peer_input(State(svc): Svc, UrlPath((peer_id, session_id)): UrlPath<(String, String)>, body: Bytes) -> Response {
    let b: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(text) = b.get("text").and_then(Value::as_str) else { return util::error(400, "text must be a string") };
    let mut payload = json!({"text": text, "submit": b.get("submit").and_then(Value::as_bool).unwrap_or(true)});
    if let Some(rid) = b.get("request_id").and_then(Value::as_str) {
        payload["request_id"] = json!(rid);
    }
    relay(&svc, &peer_id, &session_id, "POST", "input", Some(payload)).await
}

async fn relay(svc: &Arc<peers::PeerService>, peer_id: &str, session_id: &str, method: &str, tail: &str, body: Option<Value>) -> Response {
    if peers::bad_segment(peer_id) {
        return util::error(404, "unknown peer");
    }
    if peers::bad_segment(session_id) {
        return util::error(404, "unknown session");
    }
    let (s, pid) = (svc.clone(), peer_id.to_string());
    let found = tokio::task::spawn_blocking(move || Some((s.store.get(&pid)?, s.store.token(&pid), s.store.access(&pid)))).await.ok().flatten();
    let Some((peer, token, access)) = found else { return util::error(404, "unknown peer") };
    let Some(token) = token else { return util::error(401, "no token stored for this peer; pair again") };
    let url = format!("{}{}/sessions/{}/{tail}", peer.url, peers::REMOTE_PREFIX, peers::seg(session_id));
    let mut headers: peers::Headers =
        vec![("User-Agent".into(), peers::USER_AGENT.into()), ("Accept".into(), "application/json".into()), ("Authorization".into(), format!("Bearer {token}"))];
    headers.extend(peers::access_headers(access.as_ref()));
    let data = body.map(|b| {
        headers.push(("Content-Type".into(), "application/json".into()));
        serde_json::to_vec(&b).unwrap_or_default()
    });
    let resp = svc.http.call(method, &url, headers, data).await;
    match peers::classify(&resp, access.is_some()) {
        Some("unauthorized") => return util::error(401, "peer refused this Studio's token; pair again"),
        Some(reason) => return util::error(502, &format!("peer could not answer: {reason}")),
        None => {}
    }
    match resp.json() {
        Some(v @ Value::Object(_)) => (StatusCode::from_u16(resp.status.unwrap_or(502)).unwrap_or(StatusCode::BAD_GATEWAY), Json(v)).into_response(),
        _ => util::error(502, "peer answered with something other than JSON"),
    }
}
