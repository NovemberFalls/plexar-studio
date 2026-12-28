//! plexar-studio-rust-server: the Plexar Studio Rust sidecar.
//!
//! Exit codes (the Tauri supervisor relies on them):
//!   0 clean shutdown, 1 failure, 3 = a healthy sidecar of ours already serves
//!   the port (attach, do not restart).

// The sidecar is spawned hidden by the app; in release it needs no console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;
use studio_server::{app_paths, importer, instance_guard, logging, origin_guard, pty_manager::PtyManager, routes, settings, temp_sweep, uploads, Services, SwapRouter, M3};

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
        instance_guard::PortState::Foreign | instance_guard::PortState::Hung | instance_guard::PortState::Stale => {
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
    // settings (never its secrets). Deciding is cheap; the copy itself runs in
    // the BACKGROUND after bind, and the stores open once it is done.
    let src = importer::resolve_python_data_dir(&|k| std::env::var(k).ok(), dirs::home_dir().as_deref());
    // Before any store opens: the remote stores read these files at startup.
    importer::import_remote(&data_dir, src.as_deref());
    let pending_import = importer::pending(&data_dir, src);
    let m3 = if pending_import.is_none() { open_m3(&data_dir) } else { None };
    let code = rt.block_on(serve(host, port, data_dir, m3, pending_import));
    tracing::info!("Shutdown complete");
    drop(_log_guard);
    std::process::exit(code);
}

fn open_m3(data_dir: &std::path::Path) -> Option<M3> {
    match M3::open(data_dir, settings::SettingsStore::new(data_dir)) {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::error!("usage/pricing stores could not be opened ({e}); reports, spend and pricing routes are disabled");
            None
        }
    }
}

fn start_m3_loops(svc: &Services, background: &mut Vec<tokio::task::JoinHandle<()>>) {
    if let Some(m) = svc.m3.get() {
        background.push(tokio::spawn(studio_server::pricing::refresh_loop(m.pricing.clone())));
        background.push(usage_ingest_loop(svc.terminals.clone(), m.tracker.clone(), svc.codex.clone(), svc.antigravity.clone()));
    }
}

async fn serve(host: String, port: u16, data_dir: std::path::PathBuf, m3: Option<M3>, pending_import: Option<std::path::PathBuf>) -> i32 {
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
    let uploads = match uploads::Uploads::new_temp() {
        Ok(u) => Arc::new(u),
        Err(e) => {
            tracing::error!("could not create the upload directory: {e}");
            return 1;
        }
    };
    // Services::new reads small files (provider registry, persisted endpoints):
    // build it on the blocking pool.
    let svc = {
        let (c, t, u, d) = (core.clone(), terminals.clone(), uploads.clone(), data_dir.clone());
        match tokio::task::spawn_blocking(move || Services::new(c, t, u, m3, dirs::home_dir().unwrap_or_default(), d)).await {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::error!("could not build the services: {e}");
                return 1;
            }
        }
    };

    // Scratch dirs a dead previous process left behind (our own now exist and
    // are excluded by path and by their live owner marker).
    {
        let ours = vec![uploads.dir().to_path_buf()];
        let _ = tokio::task::spawn_blocking(move || {
            temp_sweep::sweep_stale(None, &ours, std::time::SystemTime::now(), temp_sweep::DEFAULT_BUDGET, &temp_sweep::system_proc_name)
        })
        .await;
    }

    // /api/history: load the persisted per-file scan cache, then warm it in the
    // background so the first call after start is stats only (it took 26 s
    // cold on a 15 GB ~/.claude/projects).
    {
        let (file, home) = (data_dir.join("history-scan-cache.json"), dirs::home_dir().unwrap_or_default());
        tokio::task::spawn_blocking(move || {
            let t0 = std::time::Instant::now();
            studio_server::transcripts::init_history_cache(file);
            studio_server::transcripts::warm_history(&home);
            tracing::info!("history scan cache warm in {:?}", t0.elapsed());
        });
    }
    let ticker = terminals.start_state_ticker();
    let mut background = vec![ticker, svc.events.start_background()];
    start_m3_loops(&svc, &mut background);
    svc.mailbox.start_background();
    // Providers: managed vLLM (opt-in, best-effort) and the samplers.
    svc.providers.startup().await;
    background.extend(svc.providers.spawn_background());
    // Studio publishes its own session names to the framework.
    {
        let mgr = terminals.clone();
        let rows = Arc::new(move || {
            mgr.all()
                .into_iter()
                .filter(|s| s.is_alive())
                .map(|s| serde_json::json!({"id": s.id, "name": s.name(), "cwd": s.working_dir, "parent_id": s.parent_id()}))
                .collect::<Vec<_>>()
        });
        background.push(tokio::spawn(svc.framework.clone().session_names_loop(rows)));
    }
    if let Some(w) = studio_server::window_watchdog::start(app_paths::logs_dir().join("dumps")) {
        background.push(w);
    }
    core.prime_cli_version();

    let account = studio_server::account::Account::new(data_dir.clone(), studio_server::remote::util::machine_name());
    // Holds the relay tunnel for this process: accepted pairs become ordinary remote peers.
    let _tunnel = studio_server::account::tunnel::Tunnel::start(account.clone(), svc.remote.gateway.clone(), svc.remote.peers.clone());
    background.push(account.start());
    let swap = SwapRouter::new(studio_server::app(&svc).merge(studio_server::account::router(account.clone())));
    let served = swap.router();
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
    svc.remote.start(served.clone()).await;

    // First-start import AFTER bind: /api/version reports its progress, and the
    // usage routes appear (router swap) once the stores open on the copy.
    let import_task = pending_import.map(|src| {
        let (svc2, swap2, dd, acct2) = (svc.clone(), swap.clone(), data_dir.clone(), account.clone());
        tokio::spawn(async move {
            let dd2 = dd.clone();
            let job = studio_server::spawn_import(svc2.core.clone(), importer::TOTAL_STEPS, move |progress| {
                importer::run_with_progress(&dd2, Some(src), progress);
                open_m3(&dd2)
            });
            if let Ok(Some(Some(m))) = job.await {
                if svc2.m3.set(m).is_ok() {
                    swap2.replace(studio_server::app(&svc2).merge(studio_server::account::router(acct2)));
                    let mut loops = Vec::new();
                    start_m3_loops(&svc2, &mut loops);
                    tracing::info!("Usage stores open after the first-start import; reports, spend and pricing routes enabled");
                    return loops;
                }
            }
            Vec::new()
        })
    });

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Ctrl+C received; shutting down");
    };
    let code = match axum::serve(listener, served).with_graceful_shutdown(shutdown).await {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("server error: {e}");
            1
        }
    };
    // Graceful shutdown: remote, sessions, bridges, uploads, the PID file.
    if let Some(t) = import_task {
        if t.is_finished() {
            if let Ok(loops) = t.await {
                background.extend(loops);
            }
        } else {
            t.abort();
        }
    }
    background.iter().for_each(|t| t.abort());
    svc.remote.shutdown().await;
    svc.providers.shutdown().await;
    svc.mailbox.manager().shutdown_cleanup();
    studio_server::mailbox::relay::cleanup_relay_dir();
    let t = terminals.clone();
    let _ = tokio::task::spawn_blocking(move || t.shutdown()).await;
    drop(svc);
    drop(uploads); // removes the per-process upload temp dir once the last holder drops
    let _ = std::fs::remove_file(&pid_file);
    code
}

/// Every 5 s, ingest each live Claude session's transcript into the usage
/// store (survives transcript deletion), and each live Codex pane's rollout
/// events. All SQLite/disk work runs on the blocking pool.
fn usage_ingest_loop(
    mgr: Arc<PtyManager>,
    tracker: Arc<studio_server::usage::UsageTracker>,
    codex: Arc<studio_server::codex_bind::CodexBinder>,
    antigravity: Arc<studio_server::antigravity::AntigravityBinder>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let (m, t, cx, agy) = (mgr.clone(), tracker.clone(), codex.clone(), antigravity.clone());
            let res = tokio::task::spawn_blocking(move || {
                let all = m.all();
                let live_ids = all.iter().map(|s| s.id.clone()).collect();
                cx.prune(&live_ids);
                agy.prune(&live_ids);
                for s in all {
                    if !s.is_alive() {
                        continue;
                    }
                    if s.harness == "codex" {
                        cx.refresh(&m, &s, Some(&t));
                        continue;
                    }
                    if s.harness == "antigravity" {
                        agy.refresh(&m, &s, Some(&t));
                        continue;
                    }
                    if s.harness != "claude-code" {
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
