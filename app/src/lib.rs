//! Plexar Studio Rust desktop shell.
//!
//! Adapted from `web/frontend/src-tauri/src/lib.rs` (read its comments for the
//! measured history behind every rule kept here). Differences, all deliberate:
//!
//! * The frontend is EMBEDDED in the bundle (`frontendDist: ../frontend/dist`),
//!   not loaded from the sidecar's HTTP server, so a launch can never show
//!   WebView2's "server could not be reached" page. The page reaches the
//!   sidecar at http://127.0.0.1:8520 (see frontend/src/apiBase.ts).
//! * Sidecar `plexar-studio-rust-server`, port 8520, data/log dir
//!   `~/.plexar-studio-rust` (or `PLEXAR_STUDIO_RUST_DATA_DIR`).
//! * Updater plugin: signed releases on GitHub (see scripts/release.ps1).
//!
//! Kept as-is: single-instance plugin registered FIRST; the sidecar outlives
//! the window on purpose; exit 3 = attach (do not restart); exit 4 = stopped
//! for an update; restart budget of 3 consecutive rapid failures with 2/4/8 s
//! backoff, reset after a 60 s healthy run; hung-sidecar watchdog (24 x 5 s)
//! with the expected-termination flag and spawn generations so one hang yields
//! exactly one replacement.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tauri::Manager;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_shell::ShellExt;
mod clipboard;

const SERVER_PORT: u16 = 8520;
const SIDECAR_NAME: &str = "plexar-studio-rust-server";

/// True only when the sidecar ANSWERS `GET /api/version` with 200.
fn server_responds() -> bool {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], SERVER_PORT));
    let t = std::time::Duration::from_millis(1500);
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, t) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(t));
    let _ = stream.set_write_timeout(Some(t));
    let req = format!("GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{SERVER_PORT}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    match stream.read(&mut buf) {
        Ok(n) => buf[..n].starts_with(b"HTTP/1.1 200"),
        Err(_) => false,
    }
}

const HEALTHY_RUN_SECS: u64 = 60;
const MAX_CONSECUTIVE_RESTARTS: u32 = 3;

fn backoff_for(attempts: u32) -> std::time::Duration {
    std::time::Duration::from_secs(2u64 << attempts.min(2))
}

type ChildSlot = Arc<Mutex<Option<tauri_plugin_shell::process::CommandChild>>>;
type ExpectedTermination = Arc<AtomicBool>;
type SpawnGen = Arc<AtomicU32>;

#[derive(Clone)]
struct Supervisor {
    restart_count: Arc<AtomicU32>,
    child_slot: ChildSlot,
    expected_termination: ExpectedTermination,
    spawn_gen: SpawnGen,
}

fn data_dir() -> Option<std::path::PathBuf> {
    if let Some(v) = std::env::var_os("PLEXAR_STUDIO_RUST_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(v.into());
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(std::path::PathBuf::from(home).join(".plexar-studio-rust"))
}

/// Append one line to `<data>/logs/supervisor.log` and stderr. Stderr is not a
/// log in a packaged build; this file records what happened while the sidecar
/// could not write anything.
fn supervisor_log(line: &str) {
    eprintln!("[tauri] {line}");
    let Some(dir) = data_dir().map(|d| d.join("logs")) else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("supervisor.log")) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // One write_all per line: writeln! issues several writes, and the
        // watchdog thread and setup thread interleaved them mid-line.
        let _ = f.write_all(format!("[epoch {secs}] {line}\n").as_bytes());
    }
}

const HEALTH_POLL_SECS: u64 = 5;
/// 24 x 5 s = 2 minutes of total silence before the kill (R-193: a false
/// positive takes every session with it).
const HEALTH_FAILURES_BEFORE_KILL: u32 = 24;
const RECOVERY_GRACE_SECS: u64 = 25;

fn spawn_health_watchdog(app: tauri::AppHandle, sup: Supervisor) {
    std::thread::spawn(move || {
        supervisor_log("watchdog started");
        let mut consecutive_failures: u32 = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(HEALTH_POLL_SECS));
            if server_responds() {
                if consecutive_failures > 0 {
                    supervisor_log(&format!("sidecar answered again after {consecutive_failures} failed probe(s)"));
                }
                consecutive_failures = 0;
                continue;
            }
            consecutive_failures += 1;
            supervisor_log(&format!("no answer from /api/version ({consecutive_failures}/{HEALTH_FAILURES_BEFORE_KILL})"));
            if consecutive_failures < HEALTH_FAILURES_BEFORE_KILL {
                continue;
            }

            // 1. End the child we own. The flag goes up BEFORE the kill so the
            //    Terminated event it causes is classified as ours.
            let child = sup.child_slot.lock().ok().and_then(|mut slot| slot.take());
            match child {
                Some(c) => {
                    sup.expected_termination.store(true, Ordering::SeqCst);
                    match c.kill() {
                        Ok(()) => supervisor_log("ended the sidecar we spawned"),
                        Err(e) => {
                            sup.expected_termination.store(false, Ordering::SeqCst);
                            supervisor_log(&format!("could not end the sidecar: {e}"));
                        }
                    }
                }
                None => supervisor_log("no live sidecar handle to end"),
            }

            // 2. Spawn the replacement ourselves; its instance guard arbitrates
            //    the port (hung holder of OUR name -> terminated; healthy -> exit 3).
            sup.restart_count.store(0, Ordering::SeqCst);
            supervisor_log("spawning a replacement sidecar (instance guard will arbitrate the port)");
            spawn_sidecar(&app, sup.clone());

            std::thread::sleep(std::time::Duration::from_secs(RECOVERY_GRACE_SECS));
            supervisor_log(if server_responds() {
                "recovered: the replacement sidecar is serving"
            } else {
                "still not serving after the grace period; will keep watching"
            });
            consecutive_failures = 0;
        }
    });
}

fn report_give_up(app: &tauri::AppHandle, sup: Supervisor) {
    let app_handle = app.clone();
    app.dialog()
        .message(
            "The local Plexar Studio Rust server stopped 3 times in a row and the app can no longer \
             reach it. Your sessions are not running.\n\nTry again restarts the server. Quit \
             closes Plexar Studio Rust.",
        )
        .title("Plexar Studio Rust server stopped")
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCancelCustom("Try again".to_string(), "Quit".to_string()))
        .show(move |try_again| {
            if try_again {
                sup.restart_count.store(0, Ordering::SeqCst);
                supervisor_log("user chose Try again; resetting the restart budget and respawning");
                spawn_sidecar(&app_handle, sup);
            } else {
                supervisor_log("user chose Quit after the sidecar gave up");
                app_handle.exit(0);
            }
        });
}

fn spawn_sidecar(app: &tauri::AppHandle, sup: Supervisor) {
    let cmd = match app.shell().sidecar(SIDECAR_NAME) {
        Ok(c) => c,
        Err(e) => {
            supervisor_log(&format!("could not find the {SIDECAR_NAME} sidecar: {e}"));
            return;
        }
    };
    let (mut rx, child) = match cmd.spawn() {
        Ok(pair) => pair,
        Err(e) => {
            supervisor_log(&format!("could not spawn {SIDECAR_NAME}: {e}"));
            return;
        }
    };
    if let Ok(mut slot) = sup.child_slot.lock() {
        *slot = Some(child);
    }
    let my_gen = sup.spawn_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let app_handle = app.clone();
    let spawned_at = std::time::Instant::now();

    tauri::async_runtime::spawn(async move {
        use tauri_plugin_shell::process::CommandEvent;
        while let Some(event) = rx.recv().await {
            match event {
                CommandEvent::Stdout(line) => println!("[server] {}", String::from_utf8_lossy(&line)),
                CommandEvent::Stderr(line) => eprintln!("[server] {}", String::from_utf8_lossy(&line)),
                CommandEvent::Terminated(status) => {
                    supervisor_log(&format!("sidecar terminated with {status:?}"));
                    if status.code == Some(3) {
                        supervisor_log(&format!(
                            "sidecar exited 3: another Plexar Studio Rust already serves 127.0.0.1:{SERVER_PORT}; attaching, not restarting"
                        ));
                        break;
                    }
                    if status.code == Some(4) {
                        supervisor_log("sidecar exited 4: stopped for an update; not restarting");
                        break;
                    }
                    if sup.expected_termination.swap(false, Ordering::SeqCst) {
                        supervisor_log("sidecar ended by the watchdog; the watchdog owns recovery");
                        break;
                    }
                    let current_gen = sup.spawn_gen.load(Ordering::SeqCst);
                    if current_gen != my_gen {
                        supervisor_log(&format!(
                            "ignoring the exit of a superseded sidecar (spawn {my_gen} of {current_gen}); a newer one is live"
                        ));
                        break;
                    }
                    let uptime = spawned_at.elapsed();
                    if uptime.as_secs() >= HEALTHY_RUN_SECS {
                        sup.restart_count.store(0, Ordering::SeqCst);
                        supervisor_log(&format!("sidecar had run {uptime:?}; fresh failure, restart budget reset"));
                    }
                    let attempts = sup.restart_count.fetch_add(1, Ordering::SeqCst);
                    if attempts < MAX_CONSECUTIVE_RESTARTS {
                        let delay = backoff_for(attempts);
                        supervisor_log(&format!(
                            "sidecar exited; restarting in {delay:?} (attempt {}/{MAX_CONSECUTIVE_RESTARTS})",
                            attempts + 1
                        ));
                        let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(delay)).await;
                        spawn_sidecar(&app_handle, sup.clone());
                    } else {
                        supervisor_log("sidecar exited 3 times in a row; giving up and telling the user");
                        report_give_up(&app_handle, sup.clone());
                    }
                    break;
                }
                CommandEvent::Error(err) => eprintln!("[server] error: {err}"),
                _ => {}
            }
        }
    });
}

pub fn run() {
    tauri::Builder::default()
        // FIRST: a second launch focuses the existing window instead of
        // spawning a second sidecar.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .invoke_handler(tauri::generate_handler![clipboard::read_clipboard_image, clipboard::read_clipboard_files])
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let sup = Supervisor {
                restart_count: Arc::new(AtomicU32::new(0)),
                child_slot: Arc::new(Mutex::new(None)),
                expected_termination: Arc::new(AtomicBool::new(false)),
                spawn_gen: Arc::new(AtomicU32::new(0)),
            };
            spawn_sidecar(app.handle(), sup.clone());

            // The page is embedded, so it can never fail to load; waiting for
            // the backend here only keeps the first data fetches from racing a
            // cold sidecar. Bounded, and the window opens regardless.
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_secs(15);
            let mut ready = false;
            while start.elapsed() <= timeout {
                if server_responds() {
                    ready = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            spawn_health_watchdog(app.handle().clone(), sup);
            if ready {
                supervisor_log(&format!("server ready in {:?}", start.elapsed()));
            } else {
                supervisor_log(&format!("server did not answer within {timeout:?}; opening the window anyway"));
            }

            // `create: false` in tauri.conf.json keeps Tauri from building the
            // window before this point; build it now.
            let handle = app.handle().clone();
            let windows = handle.config().app.windows.clone();
            for cfg in &windows {
                tauri::WebviewWindowBuilder::from_config(&handle, cfg)?.build()?;
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
