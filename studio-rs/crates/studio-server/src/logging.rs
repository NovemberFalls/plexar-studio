//! Logging to `<data>/logs/studio.log` and stderr.
//!
//! Unlike the Python app (where uvicorn's dictConfig once stripped handlers and
//! hid the bind error), there is one subscriber for the whole process, so a
//! startup failure is in the file. `RUST_LOG` overrides the default filter.
//!
//! The filter sits behind a `reload` layer so `PUT /api/logs/level` changes
//! what is emitted, and the file rotates by size exactly like Python's
//! `RotatingFileHandler` (`LOG_MAX_BYTES` x `LOG_BACKUP_COUNT`, named
//! `studio.log.1` .. `studio.log.N`), which `/api/logs?mode=retained` reads.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{fmt, layer::SubscriberExt, reload, util::SubscriberInitExt, EnvFilter, Registry};

/// Python `logging_config.LOG_MAX_BYTES` / `LOG_BACKUP_COUNT`.
pub const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const LOG_BACKUP_COUNT: u32 = 3;
pub const LOG_FILE: &str = "studio.log";

type Handle = reload::Handle<EnvFilter, Registry>;

struct Installed {
    handle: Handle,
    path: PathBuf,
    file_active: bool,
    initial: String,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// A size-rotating file writer (rollover before a write that would exceed
/// `max_bytes`, like `RotatingFileHandler.shouldRollover`).
pub struct RotatingFile {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
    backups: u32,
}

impl RotatingFile {
    pub fn open(path: &Path, max_bytes: u64, backups: u32) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(RotatingFile { path: path.to_path_buf(), file: Some(file), size, max_bytes, backups })
    }

    fn numbered(&self, n: u32) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rollover(&mut self) -> std::io::Result<()> {
        self.file = None; // close before renaming (Windows)
        if self.backups > 0 {
            for i in (1..self.backups).rev() {
                let (src, dst) = (self.numbered(i), self.numbered(i + 1));
                if src.exists() {
                    let _ = std::fs::remove_file(&dst);
                    let _ = std::fs::rename(&src, &dst);
                }
            }
            let first = self.numbered(1);
            let _ = std::fs::remove_file(&first);
            let _ = std::fs::rename(&self.path, &first);
            self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        } else {
            self.file = Some(OpenOptions::new().create(true).write(true).truncate(true).open(&self.path)?);
        }
        self.size = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.max_bytes > 0 && self.size > 0 && self.size + buf.len() as u64 > self.max_bytes {
            self.rollover()?;
        }
        if self.file.is_none() {
            self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        let n = self.file.as_mut().map(|f| f.write(buf)).unwrap_or(Ok(0))?;
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map(|f| f.flush()).unwrap_or(Ok(()))
    }
}

/// `DEBUG|INFO|WARNING|ERROR` -> an EnvFilter directive.
pub fn directive_for(level: &str) -> Option<&'static str> {
    Some(match level.to_ascii_uppercase().as_str() {
        "DEBUG" => "debug",
        "INFO" => "info",
        "WARNING" | "WARN" => "warn",
        "ERROR" => "error",
        _ => return None,
    })
}

fn level_name_of(filter: &str) -> String {
    match filter.trim().to_ascii_lowercase().as_str() {
        "debug" | "trace" => "DEBUG",
        "warn" | "warning" => "WARNING",
        "error" => "ERROR",
        _ => "INFO",
    }
    .to_string()
}

/// Install the subscriber. Keep the guard alive for the process lifetime, or
/// buffered lines are lost at exit.
pub fn init(log_dir: &Path) -> Option<WorkerGuard> {
    let env = std::env::var("RUST_LOG").ok().filter(|s| !s.trim().is_empty());
    let initial = env.as_deref().map(level_name_of).unwrap_or_else(|| "INFO".into());
    let filter = env.as_deref().and_then(|e| EnvFilter::try_new(e).ok()).unwrap_or_else(|| EnvFilter::new("info"));
    let (filter, handle) = reload::Layer::new(filter);
    let stderr = fmt::layer().with_writer(std::io::stderr).with_target(true);
    let path = log_dir.join(LOG_FILE);

    let opened = std::fs::create_dir_all(log_dir).and_then(|_| RotatingFile::open(&path, LOG_MAX_BYTES, LOG_BACKUP_COUNT));
    match opened {
        Ok(rot) => {
            let (nb, guard) = tracing_appender::non_blocking(rot);
            let file = fmt::layer().with_writer(nb).with_ansi(false).with_target(true);
            let _ = tracing_subscriber::registry().with(filter).with(stderr).with(file).try_init();
            let _ = INSTALLED.set(Installed { handle, path, file_active: true, initial });
            Some(guard)
        }
        Err(e) => {
            let _ = tracing_subscriber::registry().with(filter).with(stderr).try_init();
            let _ = INSTALLED.set(Installed { handle, path, file_active: false, initial });
            tracing::error!("could not open log file in {}: {e}; logging to stderr only", log_dir.display());
            None
        }
    }
}

/// The `/api/logs` control over the installed subscriber. Without `init`
/// (tests), a control that records the level but changes nothing.
pub fn log_control(fallback_dir: &Path) -> Arc<dyn crate::logs::LogControl> {
    use crate::logs::BasicLogControl;
    match INSTALLED.get() {
        Some(i) => {
            let handle = i.handle.clone();
            Arc::new(
                BasicLogControl::new(i.path.clone())
                    .with_rotation(LOG_MAX_BYTES, LOG_BACKUP_COUNT)
                    .with_file_logging(i.file_active)
                    .with_initial_level(&i.initial)
                    .with_level_setter(move |lvl| {
                        let d = directive_for(lvl).ok_or_else(|| format!("unknown level {lvl}"))?;
                        handle.reload(EnvFilter::new(d)).map_err(|e| e.to_string())
                    }),
            )
        }
        None => Arc::new(BasicLogControl::new(fallback_dir.join(LOG_FILE)).with_rotation(LOG_MAX_BYTES, LOG_BACKUP_COUNT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_by_size_with_numbered_backups() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("studio.log");
        let mut r = RotatingFile::open(&p, 10, 2).unwrap();
        for _ in 0..5 {
            r.write_all(b"12345678\n").unwrap();
        }
        r.flush().unwrap();
        assert!(p.exists());
        assert!(d.path().join("studio.log.1").exists());
        assert!(d.path().join("studio.log.2").exists());
        assert!(!d.path().join("studio.log.3").exists());
        assert!(std::fs::metadata(&p).unwrap().len() <= 10);
    }

    #[test]
    fn level_directives() {
        assert_eq!(directive_for("WARNING"), Some("warn"));
        assert_eq!(directive_for("debug"), Some("debug"));
        assert_eq!(directive_for("bogus"), None);
        assert_eq!(level_name_of("warn"), "WARNING");
    }
}
