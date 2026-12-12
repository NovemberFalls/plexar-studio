//! One-time, READ-ONLY import of Python Studio's data at first start
//! (docs/rust-port-plan.md "Coexistence").
//!
//! Runs only when this app's data dir has no `usage.sqlite3` and the Python
//! Studio's data dir has one. Copies:
//!
//! * `usage.sqlite3`, `pricing.sqlite3` through the SQLite ONLINE BACKUP API
//!   from a connection opened `SQLITE_OPEN_READ_ONLY`, so a live Python writer
//!   cannot hand us a torn file and the source is never opened for writing.
//!   Each copy lands in a `.importing` temp file and is renamed into place.
//! * `settings.json` (non-secret by contract) and `remote_locations.json`
//!   (the saved-locations list Python keeps server-side), byte copies.
//!
//! NEVER copied: provider keys and the harness key in `config.json`. Those are
//! re-entered by the user, never imported automatically.
//!
//! Remote setup IS carried over, once, by `import_remote` (not tied to the first
//! start, so an install that already upgraded catches up): paired devices,
//! peers, and from `config.json` ONLY the tunnel token and peer credentials.
//! 3.0.x dropped these and every upgrade lost its paired phones.
//!
//! The Python data dir is resolved as `web/app_paths.py` does, read-only and
//! without its migrations: `PLEXAR_DATA_DIR` / `COCKPIT_DATA_DIR`, then
//! `~/.plexar-studio` if it is a directory, then `~/.plexar` only if it holds
//! Studio's own marker files, then `~/.claude-cockpit`.
//! `PLEXAR_STUDIO_RUST_IMPORT_FROM` overrides all of that (QA / scratch runs).

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub const IMPORT_FROM_ENV: &str = "PLEXAR_STUDIO_RUST_IMPORT_FROM";
const STUDIO_MARKERS: [&str; 4] = ["usage.sqlite3", "chat.sqlite3", "pricing.sqlite3", "chat-workspace"];
const SQLITE_FILES: [&str; 2] = ["usage.sqlite3", "pricing.sqlite3"];
const PLAIN_FILES: [&str; 2] = ["settings.json", "remote_locations.json"];
const REMOTE_FILES: [&str; 2] = ["remote_devices.json", "remote_peers.json"];
const REMOTE_SECRETS: [&str; 3] = [crate::remote::tunnel::TOKEN_FIELD, crate::remote::peers::TOKEN_FIELD, crate::remote::peers::ACCESS_FIELD];
const REMOTE_MARKER: &str = ".remote-imported";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    pub source: Option<PathBuf>,
    pub imported: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// Pure resolution of Python Studio's data dir (no migration, no creation).
pub fn resolve_python_data_dir(env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(v) = env(IMPORT_FROM_ENV).filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(v));
    }
    for var in ["PLEXAR_DATA_DIR", "COCKPIT_DATA_DIR"] {
        if let Some(v) = env(var).filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(v));
        }
    }
    let home = home?;
    let studio = home.join(".plexar-studio");
    if studio.is_dir() {
        return Some(studio);
    }
    let rig = home.join(".plexar");
    if rig.is_dir() && STUDIO_MARKERS.iter().any(|m| rig.join(m).exists()) {
        return Some(rig);
    }
    let old = home.join(".claude-cockpit");
    old.is_dir().then_some(old)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Copy one SQLite database with the online backup API. The source is opened
/// read-only; the destination is written to a temp name and renamed.
pub fn backup_sqlite_readonly(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = dst.with_extension("sqlite3.importing");
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> rusqlite::Result<()> {
        let source = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        source.busy_timeout(Duration::from_secs(5))?;
        let mut dest = Connection::open(&tmp)?;
        {
            let b = rusqlite::backup::Backup::new(&source, &mut dest)?;
            // Small steps with a pause: a live Python writer is never blocked for long,
            // and a write during the copy restarts it (SQLite guarantees consistency).
            b.run_to_completion(256, Duration::from_millis(5), None)?;
        }
        let ok: String = dest.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    })();
    match res {
        Ok(()) => std::fs::rename(&tmp, dst).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("rename into place failed: {e}")
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e.to_string())
        }
    }
}

/// Files one import considers (each counts once toward `done`).
pub const TOTAL_STEPS: usize = SQLITE_FILES.len() + PLAIN_FILES.len();

/// The source to import from when this IS a first start, else None. Cheap
/// (a few stats): decide this BEFORE opening the stores, then import in the
/// background after bind.
pub fn pending(dst: &Path, src: Option<PathBuf>) -> Option<PathBuf> {
    if dst.join("usage.sqlite3").exists() {
        return None; // not a first start
    }
    let src = src?;
    if !src.join("usage.sqlite3").is_file() {
        return None;
    }
    if same_dir(&src, dst) {
        tracing::error!("Importer: the Python data dir {} IS this app's data dir; refusing (two writers on one SQLite file)", src.display());
        return None;
    }
    Some(src)
}

/// Run the one-time import into `dst`. Never fails the startup: every problem
/// is recorded in the report and logged.
pub fn run(dst: &Path, src: Option<PathBuf>) -> ImportReport {
    run_with_progress(dst, src, &|_| {})
}

/// `run`, reporting how many of `TOTAL_STEPS` files are finished.
pub fn run_with_progress(dst: &Path, src: Option<PathBuf>, progress: &dyn Fn(usize)) -> ImportReport {
    let mut rep = ImportReport::default();
    let Some(src) = pending(dst, src) else { return rep };
    let mut done = 0usize;
    let mut step = || {
        done += 1;
        progress(done);
    };
    rep.source = Some(src.clone());
    if let Err(e) = std::fs::create_dir_all(dst) {
        tracing::error!("Importer: cannot create {}: {e}", dst.display());
        return rep;
    }
    for name in SQLITE_FILES {
        let (s, d) = (src.join(name), dst.join(name));
        if !s.is_file() {
            rep.skipped.push((name.into(), "absent in source".into()));
        } else if d.exists() {
            rep.skipped.push((name.into(), "already present".into()));
        } else {
            match backup_sqlite_readonly(&s, &d) {
                Ok(()) => rep.imported.push(name.into()),
                Err(e) => rep.skipped.push((name.into(), format!("copy failed: {e}"))),
            }
        }
        step();
    }
    for name in PLAIN_FILES {
        let (s, d) = (src.join(name), dst.join(name));
        if !s.is_file() {
            rep.skipped.push((name.into(), "absent in source".into()));
            step();
            continue;
        }
        if d.exists() {
            rep.skipped.push((name.into(), "already present".into()));
            step();
            continue;
        }
        // Validate it is JSON before adopting it: a torn write must not become our settings.
        match std::fs::read(&s).map_err(|e| e.to_string()).and_then(|b| {
            serde_json::from_slice::<serde_json::Value>(&b).map_err(|e| e.to_string())?;
            std::fs::write(&d, &b).map_err(|e| e.to_string())
        }) {
            Ok(()) => rep.imported.push(name.into()),
            Err(e) => rep.skipped.push((name.into(), format!("copy failed: {e}"))),
        }
        step();
    }
    tracing::info!(
        "Importer: first start; imported {:?} READ-ONLY from {} into {} (skipped: {:?}). Provider keys were NOT imported.",
        rep.imported,
        src.display(),
        dst.display(),
        rep.skipped
    );
    rep
}

/// Carry Python Studio's remote setup into `dst`, once. Returns what was taken.
/// Nothing of ours is ever overwritten, and the source is only read.
pub fn import_remote(dst: &Path, src: Option<&Path>) -> Vec<String> {
    use serde_json::Value;
    let mut got = Vec::new();
    let Some(src) = src.filter(|s| s.is_dir() && !same_dir(s, dst)) else { return got };
    if dst.join(REMOTE_MARKER).exists() || std::fs::create_dir_all(dst).is_err() {
        return got;
    }
    let json = |p: &Path| std::fs::read(p).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let write = |p: &Path, v: &Value| crate::remote::util::write_json_atomic(p, v, "import_", 1, Duration::ZERO);
    for name in REMOTE_FILES {
        let d = dst.join(name);
        if d.exists() {
            continue;
        }
        if let Some(v) = json(&src.join(name)) {
            match write(&d, &v) {
                Ok(()) => got.push(name.to_string()),
                Err(e) => tracing::warn!("Importer: could not carry over {name}: {e}"),
            }
        }
    }
    if let Some(Value::Object(theirs)) = json(&src.join("config.json")) {
        let path = dst.join("config.json");
        // A config of ours that exists but cannot be read is left alone, and the
        // marker is not written: never write over keys we could not read.
        let mut ours = match std::fs::read(&path) {
            Ok(b) => match serde_json::from_slice::<Value>(&b) {
                Ok(Value::Object(m)) => m,
                _ => return got,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
            Err(_) => return got,
        };
        let before = got.len();
        for key in REMOTE_SECRETS {
            if let (false, Some(v)) = (ours.contains_key(key), theirs.get(key)) {
                ours.insert(key.to_string(), v.clone());
                got.push(key.to_string());
            }
        }
        if got.len() > before {
            if let Err(e) = write(&path, &Value::Object(ours)) {
                tracing::warn!("Importer: could not carry over the remote credentials: {e}");
                return got;
            }
        }
    }
    let _ = std::fs::write(dst.join(REMOTE_MARKER), b"");
    // Names only: never the values.
    tracing::info!("Importer: remote setup carried over from {}: {:?}", src.display(), got);
    got
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_remote_setup_once_and_never_provider_keys() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let devices = r#"{"devices":[{"id":"dv_1","token_sha256":"ab"}],"pairings":[]}"#;
        std::fs::write(src.path().join("remote_devices.json"), devices).unwrap();
        std::fs::write(src.path().join("remote_peers.json"), "{not json").unwrap();
        std::fs::write(
            src.path().join("config.json"),
            r#"{"openrouter_api_key":"sk-or-secret","cloudflare_tunnel_token":"old-tunnel","remote_peer_tokens":{"p1":"t"}}"#,
        )
        .unwrap();
        // Ours already has a tunnel token and a provider key: both must survive.
        std::fs::write(dst.path().join("config.json"), r#"{"cloudflare_tunnel_token":"mine","anthropic_api_key":"keep"}"#).unwrap();
        let before = std::fs::read(src.path().join("config.json")).unwrap();

        let got = import_remote(dst.path(), Some(src.path()));
        assert_eq!(got, ["remote_devices.json", "remote_peer_tokens"]);
        let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(dst.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["cloudflare_tunnel_token"], "mine", "ours is never overwritten");
        assert_eq!(cfg["anthropic_api_key"], "keep");
        assert_eq!(cfg["remote_peer_tokens"]["p1"], "t");
        assert!(cfg.get("openrouter_api_key").is_none(), "provider keys are never imported");
        let dev: serde_json::Value = serde_json::from_slice(&std::fs::read(dst.path().join("remote_devices.json")).unwrap()).unwrap();
        assert_eq!(dev["devices"][0]["id"], "dv_1");
        assert!(!dst.path().join("remote_peers.json").exists(), "a torn file is not adopted");
        assert_eq!(std::fs::read(src.path().join("config.json")).unwrap(), before, "source untouched");

        // Once: a device the user revoked here must not come back on the next start.
        std::fs::remove_file(dst.path().join("remote_devices.json")).unwrap();
        assert!(import_remote(dst.path(), Some(src.path())).is_empty());
        assert!(!dst.path().join("remote_devices.json").exists());
        // No source, or the source IS our dir: nothing, and no marker.
        let lone = tempfile::tempdir().unwrap();
        assert!(import_remote(lone.path(), None).is_empty());
        assert!(import_remote(lone.path(), Some(lone.path())).is_empty());
        assert!(!lone.path().join(REMOTE_MARKER).exists());
    }

    #[test]
    fn an_unreadable_config_of_ours_is_left_alone_and_retried() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(src.path().join("config.json"), r#"{"cloudflare_tunnel_token":"old"}"#).unwrap();
        std::fs::write(dst.path().join("config.json"), "{torn").unwrap();
        assert!(import_remote(dst.path(), Some(src.path())).is_empty());
        assert_eq!(std::fs::read(dst.path().join("config.json")).unwrap(), b"{torn");
        assert!(!dst.path().join(REMOTE_MARKER).exists(), "it is tried again next start");
    }

    fn make_db(p: &Path, rows: i64) {
        let c = Connection::open(p).unwrap();
        c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).unwrap();
        c.execute_batch("CREATE TABLE t(x INTEGER)").unwrap();
        for i in 0..rows {
            c.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
        }
    }

    #[test]
    fn imports_readonly_once_and_never_config() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        make_db(&src.path().join("usage.sqlite3"), 50);
        make_db(&src.path().join("pricing.sqlite3"), 3);
        std::fs::write(src.path().join("settings.json"), r#"{"spend":{"mode":"api"}}"#).unwrap();
        std::fs::write(src.path().join("config.json"), r#"{"openrouter_api_key":"sk-or-secret"}"#).unwrap();
        // A live writer holds the source open (WAL, uncheckpointed rows).
        let live = Connection::open(src.path().join("usage.sqlite3")).unwrap();
        live.execute("INSERT INTO t VALUES (999)", []).unwrap();
        let before = std::fs::read(src.path().join("usage.sqlite3")).unwrap();

        let rep = run(dst.path(), Some(src.path().to_path_buf()));
        assert_eq!(rep.imported, ["usage.sqlite3", "pricing.sqlite3", "settings.json"]);
        assert!(!dst.path().join("config.json").exists(), "secrets are never imported");
        let n: i64 = Connection::open(dst.path().join("usage.sqlite3")).unwrap().query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 51, "WAL content of the live writer is included");
        assert_eq!(std::fs::read(src.path().join("usage.sqlite3")).unwrap(), before, "source main file untouched");
        drop(live);

        // second start: nothing happens
        let rep2 = run(dst.path(), Some(src.path().to_path_buf()));
        assert!(rep2.imported.is_empty() && rep2.source.is_none());
    }

    #[test]
    fn refuses_same_dir_and_missing_source() {
        let d = tempfile::tempdir().unwrap();
        assert!(run(d.path(), None).imported.is_empty());
        let other = tempfile::tempdir().unwrap();
        assert!(run(d.path(), Some(other.path().to_path_buf())).source.is_none(), "no usage.sqlite3 in source");
        make_db(&other.path().join("usage.sqlite3"), 1);
        std::fs::remove_file(other.path().join("usage.sqlite3")).ok();
    }

    #[test]
    fn resolves_like_app_paths() {
        let home = tempfile::tempdir().unwrap();
        let none = |_: &str| None;
        assert_eq!(resolve_python_data_dir(&none, Some(home.path())), None);
        std::fs::create_dir_all(home.path().join(".claude-cockpit")).unwrap();
        assert_eq!(resolve_python_data_dir(&none, Some(home.path())), Some(home.path().join(".claude-cockpit")));
        std::fs::create_dir_all(home.path().join(".plexar")).unwrap();
        assert_eq!(resolve_python_data_dir(&none, Some(home.path())), Some(home.path().join(".claude-cockpit")), "rig dir without markers is not ours");
        std::fs::write(home.path().join(".plexar").join("usage.sqlite3"), b"").unwrap();
        assert_eq!(resolve_python_data_dir(&none, Some(home.path())), Some(home.path().join(".plexar")));
        std::fs::create_dir_all(home.path().join(".plexar-studio")).unwrap();
        assert_eq!(resolve_python_data_dir(&none, Some(home.path())), Some(home.path().join(".plexar-studio")));
        let env = |k: &str| (k == "COCKPIT_DATA_DIR").then(|| "D:/x".to_string());
        assert_eq!(resolve_python_data_dir(&env, Some(home.path())), Some(PathBuf::from("D:/x")));
        let env = |k: &str| (k == IMPORT_FROM_ENV).then(|| "E:/y".to_string());
        assert_eq!(resolve_python_data_dir(&env, Some(home.path())), Some(PathBuf::from("E:/y")));
    }
}
