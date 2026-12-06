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

use axum::Router;
use serde_json::Value;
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
        gateway::router(self.gateway.clone()).merge(tunnel::router(self.tunnel.clone())).merge(peers::router(self.peers.clone()))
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
