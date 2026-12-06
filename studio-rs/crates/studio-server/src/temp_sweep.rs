//! Startup sweep of stale scratch directories (port of `web/temp_sweep.py`).
//!
//! Every Rust `mkdtemp` family is removed on the GRACEFUL shutdown path only,
//! and the sidecar outliving its window makes that path the exception. Startup
//! is reached however the previous process died, so the sweep runs there.
//!
//! **"Not mine" is not "dead".** A MARKED directory (`.plexar-owner`: PID and
//! exe basename) is kept unless its PID is gone or the process now holding that
//! PID is not one of `instance_guard::SIDECAR_NAMES` (both halves: a recycled
//! PID must not keep a directory forever). The 24 h age heuristic applies ONLY
//! to UNMARKED directories. This process's own directories are excluded by
//! RESOLVED PATH. Symlinks are never followed, nothing outside the temp root is
//! touched, and a 2 s budget bounds the pass. BLOCKING; never panics.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const LOG: &str = "studio.server";

/// Every scratch-directory prefix this app creates.
pub const SWEEP_PREFIXES: [&str; 3] = ["plexar_studio_rust_uploads_", "plexar_rust_relays_", "plexar_rust_mailbox_"];
pub const OWNER_MARKER: &str = ".plexar-owner";
pub const LEGACY_MAX_AGE_H: f64 = 24.0;
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepStats {
    pub scanned: usize,
    pub removed: usize,
    pub kept_live: usize,
    pub bytes: u64,
    pub errors: usize,
    pub budget_hit: bool,
}

/// Write the ownership marker (this process's PID and exe basename). Best effort.
pub fn mark_owner(dir: &Path) {
    let exe = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
    mark_owner_as(dir, std::process::id(), &exe);
}

pub fn mark_owner_as(dir: &Path, pid: u32, exe: &str) {
    if let Err(e) = std::fs::write(dir.join(OWNER_MARKER), format!("{pid}\n{exe}\n")) {
        tracing::debug!(target: LOG, "Could not write {OWNER_MARKER} in {}: {e}", dir.display());
    }
}

pub fn read_owner(dir: &Path) -> Option<(u32, String)> {
    let text = std::fs::read_to_string(dir.join(OWNER_MARKER)).ok()?;
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    let exe = lines.next()?.trim().to_string();
    Some((pid, exe))
}

/// The live process name for `pid`, or None when no such process runs.
pub type ProcName = dyn Fn(u32) -> Option<String>;

pub fn system_proc_name(pid: u32) -> Option<String> {
    let mut sys = sysinfo::System::new();
    let p = sysinfo::Pid::from_u32(pid);
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
    sys.process(p).map(|pr| pr.name().to_string_lossy().to_string())
}

fn owner_is_live(pid: u32, proc_name: &ProcName) -> bool {
    match proc_name(pid) {
        Some(live) => crate::instance_guard::SIDECAR_NAMES.iter().any(|n| n.eq_ignore_ascii_case(&live)),
        None => false,
    }
}

fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut newest = std::fs::symlink_metadata(dir).ok()?.modified().ok()?;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.path().symlink_metadata().and_then(|m| m.modified()) {
                newest = newest.max(m);
            }
        }
    }
    Some(newest)
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.path().symlink_metadata() else { continue };
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Sweep `temp_root` (default: the system temp dir). `ours` are this process's
/// live directories.
pub fn sweep_stale(temp_root: Option<&Path>, ours: &[PathBuf], now: SystemTime, budget: Duration, proc_name: &ProcName) -> SweepStats {
    let mut stats = SweepStats::default();
    let root = canon(&temp_root.map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir));
    let started = Instant::now();
    let mine: Vec<PathBuf> = ours.iter().map(|p| canon(p)).collect();
    let mut entries: Vec<_> = match std::fs::read_dir(&root) {
        Ok(rd) => rd.flatten().collect(),
        Err(e) => {
            tracing::debug!(target: LOG, "Temp sweep could not list {}: {e}", root.display());
            return stats;
        }
    };
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if started.elapsed() > budget {
            stats.budget_hit = true;
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !SWEEP_PREFIXES.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else { continue };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let resolved = canon(&path);
        if mine.contains(&resolved) {
            stats.kept_live += 1;
            continue;
        }
        if resolved.parent() != Some(root.as_path()) {
            continue;
        }
        stats.scanned += 1;
        match read_owner(&path) {
            Some((pid, _exe)) => {
                if owner_is_live(pid, proc_name) {
                    stats.kept_live += 1;
                    continue;
                }
            }
            None => {
                let age_h = newest_mtime(&path).and_then(|m| now.duration_since(m).ok()).map(|d| d.as_secs_f64() / 3600.0).unwrap_or(0.0);
                if age_h < LEGACY_MAX_AGE_H {
                    stats.kept_live += 1;
                    continue;
                }
            }
        }
        let size = dir_size(&path);
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                stats.removed += 1;
                stats.bytes += size;
            }
            Err(e) => {
                stats.errors += 1;
                tracing::debug!(target: LOG, "Temp sweep could not remove {}: {e}", path.display());
            }
        }
    }
    if stats.removed > 0 {
        tracing::info!(
            target: LOG,
            "Temp sweep: removed {} stale scratch dir(s), {:.1} MB reclaimed ({} kept live, {} errors{})",
            stats.removed,
            stats.bytes as f64 / (1024.0 * 1024.0),
            stats.kept_live,
            stats.errors,
            if stats.budget_hit { ", budget hit" } else { "" }
        );
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(root: &Path, name: &str) -> PathBuf {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.png"), b"12345").unwrap();
        d
    }

    fn later(h: f64) -> SystemTime {
        SystemTime::now() + Duration::from_secs_f64(h * 3600.0)
    }

    fn none(_: u32) -> Option<String> {
        None
    }

    // test_temp_sweep.py: a marked dir whose PID is gone is removed.
    #[test]
    fn marked_dead_owner_is_removed() {
        let t = tempfile::tempdir().unwrap();
        let d = mk(t.path(), "plexar_studio_rust_uploads_a");
        mark_owner_as(&d, 999_999, "plexar-studio-rust-server.exe");
        let s = sweep_stale(Some(t.path()), &[], SystemTime::now(), DEFAULT_BUDGET, &none);
        assert_eq!(s.removed, 1);
        assert_eq!(s.bytes, 5 + "999999
plexar-studio-rust-server.exe
".len() as u64);
        assert!(!d.exists());
    }

    #[test]
    fn marked_live_sidecar_is_kept_however_old() {
        let t = tempfile::tempdir().unwrap();
        let d = mk(t.path(), "plexar_rust_mailbox_x");
        mark_owner_as(&d, 42, "plexar-studio-rust-server.exe");
        let live = |_: u32| Some("plexar-studio-rust-server.exe".to_string());
        let s = sweep_stale(Some(t.path()), &[], later(1000.0), DEFAULT_BUDGET, &live);
        assert_eq!((s.removed, s.kept_live), (0, 1));
        assert!(d.exists());
    }

    #[test]
    fn recycled_pid_running_something_else_does_not_keep_it() {
        let t = tempfile::tempdir().unwrap();
        let d = mk(t.path(), "plexar_rust_relays_y");
        mark_owner_as(&d, 42, "plexar-studio-rust-server.exe");
        let other = |_: u32| Some("notepad.exe".to_string());
        let s = sweep_stale(Some(t.path()), &[], SystemTime::now(), DEFAULT_BUDGET, &other);
        assert_eq!(s.removed, 1);
        assert!(!d.exists());
    }

    #[test]
    fn unmarked_legacy_dir_uses_age_only() {
        let t = tempfile::tempdir().unwrap();
        let d = mk(t.path(), "plexar_studio_rust_uploads_old");
        let s = sweep_stale(Some(t.path()), &[], SystemTime::now(), DEFAULT_BUDGET, &none);
        assert_eq!((s.removed, s.kept_live), (0, 1), "fresh unmarked dir is kept");
        let s = sweep_stale(Some(t.path()), &[], later(25.0), DEFAULT_BUDGET, &none);
        assert_eq!(s.removed, 1);
        assert!(!d.exists());
    }

    #[test]
    fn our_own_dirs_and_foreign_prefixes_are_never_touched() {
        let t = tempfile::tempdir().unwrap();
        let mine = mk(t.path(), "plexar_rust_mailbox_mine");
        let foreign = mk(t.path(), "cockpit_uploads_python");
        let s = sweep_stale(Some(t.path()), std::slice::from_ref(&mine), later(100.0), DEFAULT_BUDGET, &none);
        assert_eq!(s.removed, 0);
        assert!(mine.exists() && foreign.exists());
    }

    #[test]
    fn files_with_a_prefix_are_not_directories_and_are_skipped() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("plexar_rust_relays_file"), b"x").unwrap();
        let s = sweep_stale(Some(t.path()), &[], later(100.0), DEFAULT_BUDGET, &none);
        assert_eq!(s.scanned, 0);
        assert!(t.path().join("plexar_rust_relays_file").exists());
    }

    #[test]
    fn budget_stops_the_pass() {
        let t = tempfile::tempdir().unwrap();
        mk(t.path(), "plexar_rust_relays_z");
        let s = sweep_stale(Some(t.path()), &[], later(100.0), Duration::ZERO, &none);
        assert!(s.budget_hit);
    }

    #[test]
    fn marker_round_trips() {
        let t = tempfile::tempdir().unwrap();
        mark_owner(t.path());
        let (pid, exe) = read_owner(t.path()).unwrap();
        assert_eq!(pid, std::process::id());
        assert!(!exe.is_empty());
    }
}
