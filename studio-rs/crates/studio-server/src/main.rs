//! plexar-studio-rust-server: the Plexar Studio Rust sidecar.
//!
//! Exit codes (the Tauri supervisor relies on them):
//!   0 clean shutdown, 1 failure, 3 = a healthy sidecar of ours already serves
//!   the port (attach, do not restart).

// The sidecar is spawned hidden by the app; in release it needs no console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;
use studio_server::{app_paths, instance_guard, logging, origin_guard, routes, settings};

fn main() {
    let data_dir = app_paths::data_dir().to_path_buf();
    let _log_guard = logging::init(&app_paths::logs_dir());

    let env = origin_guard::GuardEnv::from_env();
    let port: u16 = match env.port.parse() {
        Ok(p) => p,
        Err(_) => {
            tracing::error!("{} is not a valid port: {:?}", origin_guard::PORT_ENV, env.port);
            std::process::exit(1);
        }
    };
    let host = env.bind_host.clone();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        tracing::warn!("HOST={host}: binding off-loopback. Every unauthenticated /api route is reachable from the network; the Host clause of the origin guard is stood down.");
    }
    tracing::info!("Plexar Studio Rust server {} starting; data dir {}", routes::APP_VERSION, data_dir.display());

    // Pre-bind decision, before the runtime exists (this is blocking work).
    let verdict = instance_guard::resolve_port(&instance_guard::SystemPortEnv, &host, port);
    tracing::info!("port {port}: {:?} -- {}", verdict.state, verdict.detail);
    match verdict.state {
        instance_guard::PortState::Free => {}
        instance_guard::PortState::Healthy => std::process::exit(instance_guard::ATTACH_EXIT_CODE),
        instance_guard::PortState::Foreign | instance_guard::PortState::Hung => {
            tracing::error!("cannot bind port {port}: {}", verdict.detail);
            std::process::exit(1);
        }
    }

    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("could not start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    let code = rt.block_on(serve(host, port, data_dir));
    tracing::info!("Shutdown complete");
    drop(_log_guard);
    std::process::exit(code);
}

async fn serve(host: String, port: u16, data_dir: std::path::PathBuf) -> i32 {
    let state = Arc::new(routes::AppState::new(settings::SettingsStore::new(&data_dir)));
    let app = routes::router(state);
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("could not bind {host}:{port}: {e}");
            return 1;
        }
    };
    tracing::info!("Startup complete; listening on http://{host}:{port}");
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Ctrl+C received; shutting down");
    };
    match axum::serve(listener, app).with_graceful_shutdown(shutdown).await {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("server error: {e}");
            1
        }
    }
}
