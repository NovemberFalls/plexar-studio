//! Port of `web/window_watchdog.py`: replace a hung desktop window without
//! touching the sessions behind it.
//!
//! Measured 2026-10-26 on the Python app: the Tauri host deadlocked on its own
//! main thread. WebView2 kept painting, so panes visibly updated behind
//! Windows' "(Not Responding)" ghost, but input routes through the host thread.
//! The sidecar was healthy throughout, outlives the window on purpose (see
//! `instance_guard`), and is the one process that can fix it: end ONLY the
//! window process and launch it again; the new window's sidecar exits 3
//! ("attached") and the page reattaches every live session.
//!
//! Rules, each load-bearing:
//! * A process is ended only when its FULL executable path is THIS install's
//!   main exe (the sidecar's own directory joined with [`WINDOW_EXE`]),
//!   checked again on the very handle that is terminated (so a recycled pid
//!   cannot be hit). A same-named exe elsewhere (a 2.x dev build, another
//!   install path) is left alone. Never the sidecar, never a stranger.
//! * "Hung" is Windows' own verdict (`IsHungAppWindow`) sustained for
//!   [`HUNG_AFTER_S`].
//! * A minidump is written BEFORE the kill (last [`DUMPS_KEPT`] kept).
//! * At most [`MAX_RESTARTS`] per [`RESTART_WINDOW_S`]; failures count too.
//! * Runs only in a release (installed) build, or with
//!   `PLEXAR_WINDOW_WATCHDOG=1`; `=0` disables it everywhere.
//!
//! WIRING: `window_watchdog::start(app_paths::logs_dir().join("dumps"))` once
//! from `main`, inside the tokio runtime. It returns `None` when disabled.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const WINDOW_EXE: &str = "plexar-studio.exe";
pub const POLL_S: f64 = 5.0;
pub const HUNG_AFTER_S: f64 = 30.0;
pub const MAX_RESTARTS: usize = 3;
pub const RESTART_WINDOW_S: f64 = 3600.0;
pub const DUMPS_KEPT: usize = 3;

/// Pure decision logic: which pids have been hung long enough to replace.
#[derive(Debug)]
pub struct HangTracker {
    hung_after: f64,
    max_restarts: usize,
    window: f64,
    /// pid -> first time seen hung, in first-seen order.
    hung_since: Vec<(u32, f64)>,
    restarts: Vec<f64>,
    limit_logged: bool,
}

impl Default for HangTracker {
    fn default() -> Self {
        Self::new(HUNG_AFTER_S, MAX_RESTARTS, RESTART_WINDOW_S)
    }
}

impl HangTracker {
    pub fn new(hung_after: f64, max_restarts: usize, window: f64) -> Self {
        HangTracker { hung_after, max_restarts, window, hung_since: Vec::new(), restarts: Vec::new(), limit_logged: false }
    }

    /// Record one probe; return the pids due for replacement now.
    pub fn observe(&mut self, now: f64, hung: &[u32]) -> Vec<u32> {
        self.hung_since.retain(|(p, _)| hung.contains(p));
        let mut sorted = hung.to_vec();
        sorted.sort_unstable();
        for pid in sorted {
            if !self.hung_since.iter().any(|(p, _)| *p == pid) {
                self.hung_since.push((pid, now));
            }
        }
        let due: Vec<u32> = self.hung_since.iter().filter(|(_, t)| now - t >= self.hung_after).map(|(p, _)| *p).collect();
        if due.is_empty() {
            return Vec::new();
        }
        let window = self.window;
        self.restarts.retain(|t| now - t < window);
        if self.restarts.len() >= self.max_restarts {
            if !self.limit_logged {
                tracing::warn!(
                    target: "studio.window_watchdog",
                    "Window hung but {} restarts in the last {:.0} s; not restarting again",
                    self.restarts.len(),
                    self.window
                );
                self.limit_logged = true;
            }
            return Vec::new();
        }
        self.limit_logged = false;
        due
    }

    pub fn restarted(&mut self, pid: u32, now: f64) {
        self.hung_since.retain(|(p, _)| *p != pid);
        self.restarts.push(now);
    }
}

/// `PLEXAR_WINDOW_WATCHDOG`: `0` disables everywhere, `1` forces on (Windows),
/// otherwise on only in an installed (release) build.
pub fn enabled_for(flag: Option<&str>, windows: bool, installed: bool) -> bool {
    if flag == Some("0") || !windows {
        return false;
    }
    flag == Some("1") || installed
}

pub fn enabled() -> bool {
    enabled_for(std::env::var("PLEXAR_WINDOW_WATCHDOG").ok().as_deref(), cfg!(windows), !cfg!(debug_assertions))
}

/// Everything the watchdog does to the OS, so the kill guard is testable.
pub trait WindowOps: Send + Sync {
    /// `{pid: any visible top-level window hung}` for every [`WINDOW_EXE`] process.
    fn window_pids(&self) -> HashMap<u32, bool>;
    /// Executable basename of a live process.
    fn process_name(&self, pid: u32) -> Option<String>;
    fn process_exe(&self, pid: u32) -> Option<PathBuf>;
    fn write_dump(&self, pid: u32, dump_dir: &Path) -> Option<PathBuf>;
    /// End `pid` ONLY if its full executable path still equals `expected`
    /// (see [`same_exe`]), checked on the handle being terminated.
    fn kill_if_exe(&self, pid: u32, expected: &Path) -> bool;
    fn launch(&self, exe: &Path) -> std::io::Result<()>;
}

/// Windows paths compare case-insensitively and with either separator.
pub fn same_exe(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_start_matches(r"\\?\").to_lowercase();
    norm(a) == norm(b)
}

/// THIS install's window exe: the sidecar's own directory + [`WINDOW_EXE`].
pub fn this_install_window_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(|d| d.join(WINDOW_EXE))
}

/// Dump, end and relaunch one hung window. True if a new window was launched.
/// Only a process whose full exe path is `main_exe` is ever touched.
pub fn replace(ops: &dyn WindowOps, pid: u32, dump_dir: &Path, main_exe: &Path) -> bool {
    match ops.process_name(pid) {
        Some(n) if n.eq_ignore_ascii_case(WINDOW_EXE) => {}
        Some(_) => {
            tracing::warn!(target: "studio.window_watchdog", "pid {pid} is no longer {WINDOW_EXE}; leaving it alone");
            return false;
        }
        None => {
            tracing::info!(target: "studio.window_watchdog", "Hung window pid {pid} already gone");
            return false;
        }
    }
    let Some(exe) = ops.process_exe(pid) else {
        tracing::info!(target: "studio.window_watchdog", "Hung window pid {pid} already gone");
        return false;
    };
    if !same_exe(&exe, main_exe) {
        tracing::warn!(
            target: "studio.window_watchdog",
            "Hung window pid {pid} is {}, not this install's {}; leaving it alone",
            exe.display(),
            main_exe.display()
        );
        return false;
    }
    let dump = ops.write_dump(pid, dump_dir);
    if !ops.kill_if_exe(pid, main_exe) {
        tracing::warn!(target: "studio.window_watchdog", "Could not end hung window pid {pid}");
        return false;
    }
    if let Err(e) = ops.launch(&exe) {
        tracing::warn!(target: "studio.window_watchdog", "Could not relaunch {}: {e}", exe.display());
        return false;
    }
    tracing::warn!(
        target: "studio.window_watchdog",
        "Window pid {pid} was hung; ended it and relaunched {} (dump: {}). Sessions kept.",
        exe.display(),
        dump.map(|d| d.display().to_string()).unwrap_or_else(|| "none".into())
    );
    true
}

/// Poll forever. Every blocking call runs in `spawn_blocking`; nothing here may
/// stall the loop.
pub async fn run(ops: Arc<dyn WindowOps>, dump_dir: PathBuf, main_exe: PathBuf) {
    let mut tracker = HangTracker::default();
    let t0 = std::time::Instant::now();
    loop {
        let o = ops.clone();
        match tokio::task::spawn_blocking(move || o.window_pids()).await {
            Ok(windows) => {
                let hung: Vec<u32> = windows.iter().filter(|(_, h)| **h).map(|(p, _)| *p).collect();
                for pid in tracker.observe(t0.elapsed().as_secs_f64(), &hung) {
                    let o = ops.clone();
                    let d = dump_dir.clone();
                    let m = main_exe.clone();
                    // Counted even on failure, so a kill that keeps failing is rate-limited too.
                    let _ = tokio::task::spawn_blocking(move || replace(o.as_ref(), pid, &d, &m)).await;
                    tracker.restarted(pid, t0.elapsed().as_secs_f64());
                }
            }
            Err(e) => tracing::warn!(target: "studio.window_watchdog", "Window watchdog probe failed: {e}"),
        }
        tokio::time::sleep(Duration::from_secs_f64(POLL_S)).await;
    }
}

/// Start the watchdog when enabled. Must be called inside the tokio runtime.
pub fn start(dump_dir: PathBuf) -> Option<tokio::task::JoinHandle<()>> {
    if !enabled() {
        return None;
    }
    let Some(main_exe) = this_install_window_exe() else {
        tracing::warn!(target: "studio.window_watchdog", "Cannot resolve this install's directory; window watchdog off");
        return None;
    };
    start_with(Arc::new(win::SystemOps), dump_dir, main_exe)
}

pub fn start_with(ops: Arc<dyn WindowOps>, dump_dir: PathBuf, main_exe: PathBuf) -> Option<tokio::task::JoinHandle<()>> {
    tracing::info!(target: "studio.window_watchdog", "Window watchdog running ({}, hung after {HUNG_AFTER_S:.0} s)", main_exe.display());
    Some(tokio::spawn(run(ops, dump_dir, main_exe)))
}

/// Keep the newest [`DUMPS_KEPT`] `window-hang-*.dmp` files.
pub fn prune_dumps(dump_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dump_dir) else { return };
    let mut names: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().map(|n| n.to_string_lossy().starts_with("window-hang-") && n.to_string_lossy().ends_with(".dmp")).unwrap_or(false)
        })
        .collect();
    names.sort();
    let excess = names.len().saturating_sub(DUMPS_KEPT);
    for old in names.into_iter().take(excess) {
        if let Err(e) = std::fs::remove_file(&old) {
            tracing::debug!(target: "studio.window_watchdog", "Could not prune old dump {}: {e}", old.display());
        }
    }
}

mod win;
pub use win::SystemOps;

#[cfg(test)]
mod tests;
