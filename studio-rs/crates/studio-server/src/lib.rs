//! Plexar Studio Rust sidecar.

pub mod api_guard;
pub mod app_paths;
pub mod injection;
pub mod instance_guard;
pub mod jsonl_discovery;
pub mod launch;
pub mod logging;
pub mod origin_guard;
pub mod process;
pub mod pty;
pub mod pty_manager;
pub mod routes;
pub mod settings;
pub mod state_tracker;
pub mod terminal_history;
pub mod terminal_routes;

use axum::Router;
use std::sync::Arc;

/// Long-lived services the sub-routers share. Add a field per milestone module
/// (usage store, agent API, remote gateway, ...) and construct it in `main.rs`.
pub struct Services {
    pub core: Arc<routes::AppState>,
    pub terminals: Arc<pty_manager::PtyManager>,
}

/// The whole HTTP/WS surface.
///
/// EXTENSION POINT: every module's routes are one entry in `sub_routers`. Each
/// sub-router carries its own state (`.with_state(...)` already applied) and
/// its own origin-guard layer (`api_guard::origin_guard_mw`) on HTTP routes;
/// WebSocket routes check `origin_guard::check_websocket` before the upgrade.
/// The M1 core router (`routes::router`) goes LAST because it owns the
/// fallback (embedded frontend), and axum allows only one fallback.
pub fn app(svc: &Services) -> Router {
    // ROUTERS: add new sub-routers here, one line each.
    let sub_routers: Vec<Router> = vec![
        terminal_routes::router(svc.terminals.clone()),
    ];
    let mut app = Router::new();
    for r in sub_routers {
        app = app.merge(r);
    }
    app.merge(routes::router(svc.core.clone()))
}
