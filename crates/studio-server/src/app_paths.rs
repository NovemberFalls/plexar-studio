//! Where Plexar Studio Rust keeps its data.
//!
//! Mirrors `web/app_paths.py`'s FIRST rule (an operator-named directory wins,
//! used verbatim) and its "one memoized resolver" rule, but deliberately NOT its
//! migrations: this app must never adopt or move the Python Studio's live
//! `~/.plexar-studio` (two writers on one settings.json / SQLite file is a
//! corruption risk, docs/rust-port-plan.md "Coexistence"), nor the rig's
//! `~/.plexar`. A one-time read-only importer is a later milestone.
//!
//! Precedence:
//!   1. `PLEXAR_STUDIO_RUST_DATA_DIR` - verbatim. The Python app's
//!      `PLEXAR_DATA_DIR` / `COCKPIT_DATA_DIR` are NOT honoured here: a shell
//!      that sets them for Python Studio would otherwise point both apps at one
//!      directory.
//!   2. `~/.plexar-studio-rust`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const DIR_NAME: &str = ".plexar-studio-rust";
pub const ENV_OVERRIDE: &str = "PLEXAR_STUDIO_RUST_DATA_DIR";

static RESOLVED: OnceLock<PathBuf> = OnceLock::new();

/// Pure resolution, for tests: no filesystem access.
pub fn resolve_from(env_override: Option<&str>, home: Option<&Path>) -> PathBuf {
    if let Some(v) = env_override.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(v);
    }
    match home {
        Some(h) => h.join(DIR_NAME),
        // No home directory at all: the working directory is the least
        // surprising place, and it is logged by the caller.
        None => PathBuf::from(DIR_NAME),
    }
}

/// The resolved data directory, created on first call. Memoized for the
/// process so two modules can never disagree about where data lives.
/// Blocking: call from `spawn_blocking` or before the runtime starts.
pub fn data_dir() -> &'static Path {
    RESOLVED.get_or_init(|| {
        let env = std::env::var(ENV_OVERRIDE).ok();
        let dir = resolve_from(env.as_deref(), dirs::home_dir().as_deref());
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("could not create data dir {}: {e}", dir.display());
        }
        dir
    })
}

pub fn data_path(name: &str) -> PathBuf {
    data_dir().join(name)
}

pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_is_used_verbatim() {
        let p = resolve_from(Some("D:/x/y"), Some(Path::new("C:/Users/u")));
        assert_eq!(p, PathBuf::from("D:/x/y"));
    }

    #[test]
    fn blank_override_is_ignored() {
        let p = resolve_from(Some("  "), Some(Path::new("C:/Users/u")));
        assert_eq!(p, Path::new("C:/Users/u").join(".plexar-studio-rust"));
    }

    #[test]
    fn never_the_python_studio_dir() {
        let p = resolve_from(None, Some(Path::new("/home/u")));
        assert_ne!(p, Path::new("/home/u").join(".plexar-studio"));
        assert_ne!(p, Path::new("/home/u").join(".plexar"));
    }
}
