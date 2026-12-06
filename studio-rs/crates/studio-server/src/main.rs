//! plexar-studio-rust-server: the Plexar Studio Rust sidecar.
//!
//! Exit codes (the Tauri supervisor relies on them):
//!   0 clean shutdown, 1 failure, 3 = a healthy sidecar of ours already serves
//!   the port (attach, do not restart).

// The sidecar is spawned hidden by the app; in release it needs no console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;
use studio_server::{app_paths, importer, instance_guard, logging, origin_guard, pty_manager::PtyManager, routes, settings, uploads, Services, M3};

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
    // First start only: a READ-ONLY copy of Python Studio's history and
    // settings (never its secrets). Blocking, before the stores open.
    let src = importer::resolve_python_data_dir(&|k| std::env::var(k).ok(), dirs::home_dir().as_deref());
    importer::run(&data_dir, src);
    let m3 = match M3::open(&data_dir, settings::SettingsStore::new(&data_dir)) {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::error!("usage/pricing stores could not be opened ({e}); reports, spend and pricing routes are disabled");
            None
        }
    };
    let code = rt.block_on(serve(host, port, data_dir, m3));
    tracing::info!("Shutdown complete");
    drop(_log_guard);
    std::process::exit(code);
}

async fn serve(host: String, port: u16, data_dir: std::path::PathBuf, m3: Option<M3>) -> i32 {
    let core = Arc::new(routes::AppState::new(settings::SettingsStore::new(&data_dir)));
    let terminals = Arc::new(PtyManager::new(&data_dir, port));

    // Startup, before bind: reap children a crashed run of THIS port left behind,
    // then record our PID (port-scoped; informational, never used to kill).
    {
        let t = terminals.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || t.cleanup_orphans()).await {
            tracing::warn!("orphan cleanup failed: {e}");
        }
    }
    let pid_file = data_dir.join(format!(".plexar-studio-rust-{port}.pid"));
    record_pid_file(&pid_file);
    let ticker = terminals.start_state_ticker();
    let mut background = vec![ticker];
    if let Some(m) = &m3 {
        background.push(tokio::spawn(studio_server::pricing::refresh_loop(m.pricing.clone())));
        background.push(usage_ingest_loop(terminals.clone(), m.tracker.clone()));
    }
    let uploads = match uploads::Uploads::new_temp() {
        Ok(u) => Arc::new(u),
        Err(e) => {
            tracing::error!("could not create the upload directory: {e}");
            return 1;
        }
    };

    let app = studio_server::app(&Services {
        core,
        terminals: terminals.clone(),
        uploads: uploads.clone(),
        m3,
        home: dirs::home_dir().unwrap_or_default(),
    });
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("could not bind {host}:{port}: {e}");
            background.iter().for_each(|t| t.abort());
            let _ = std::fs::remove_file(&pid_file);
            return 1;
        }
    };
    tracing::info!("Startup complete; listening on http://{host}:{port}");
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Ctrl+C received; shutting down");
    };
    let code = match axum::serve(listener, app).with_graceful_shutdown(shutdown).await {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("server error: {e}");
            1
        }
    };
    // Graceful shutdown: terminate sessions, clean uploads, delete the PID file.
    background.iter().for_each(|t| t.abort());
    let t = terminals.clone();
    let _ = tokio::task::spawn_blocking(move || t.shutdown()).await;
    drop(uploads); // removes the per-process upload temp dir
    let _ = std::fs::remove_file(&pid_file);
    code
}

/// Every 5 s, ingest each live Claude session's transcript into the usage
/// store (survives transcript deletion). Codex usage awaits the codex_usage
/// port. All SQLite/disk work runs on the blocking pool.
fn usage_ingest_loop(
    mgr: Arc<PtyManager>,
    tracker: Arc<studio_server::usage::UsageTracker>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let (m, t) = (mgr.clone(), tracker.clone());
            let res = tokio::task::spawn_blocking(move || {
                for s in m.all() {
                    if !s.is_alive() || s.harness != "claude-code" {
                        continue;
                    }
                    if let Some(path) = m.get_jsonl_path(&s) {
                        t.ingest_jsonl(&s.id, &path.to_string_lossy(), Some(&s.working_dir));
                    }
                }
            })
            .await;
            if let Err(e) = res {
                tracing::error!("Usage ingestion pass failed: {e}");
            }
        }
    })
}

fn record_pid_file(pid_file: &std::path::Path) {
    if let Ok(old) = std::fs::read_to_string(pid_file) {
        if let Ok(old_pid) = old.trim().parse::<u32>() {
            let mut sys = sysinfo::System::new();
            let pid = sysinfo::Pid::from_u32(old_pid);
            sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
            if sys.process(pid).is_some() {
                tracing::warn!("Another Plexar Studio Rust instance may be running (PID {old_pid})");
            } else {
                tracing::info!("Previous instance (PID {old_pid}) crashed — cleaned up");
            }
        }
    }
    if let Err(e) = std::fs::write(pid_file, std::process::id().to_string()) {
        tracing::warn!("could not write PID file {}: {e}", pid_file.display());
    }
}
