//! The V1 manual relay (`bridge_manager.start_manual`) and its large-message
//! file handoff. Messages over `RELAY_INLINE_MAX` bytes are NOT pasted inline
//! (ConPTY drops bytes under a large fast burst); the full text goes to a relay
//! file and a compact prompt names it.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use super::{write_owner_marker, MbDeps};

pub const RELAY_INLINE_MAX: usize = 2048;
pub const RELAY_FILE_MAX_AGE: Duration = Duration::from_secs(600);
const LOG: &str = "studio.bridge";

static RELAY_DIR: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();

fn relay_dir() -> &'static Path {
    let (_, path) = RELAY_DIR.get_or_init(|| {
        let td = tempfile::Builder::new().prefix("plexar_rust_relays_").tempdir().expect("relay scratch dir");
        write_owner_marker(td.path());
        let p = td.path().to_path_buf();
        (td, p)
    });
    path
}

/// Remove the relay scratch directory (graceful shutdown).
pub fn cleanup_relay_dir() {
    if let Some((_, p)) = RELAY_DIR.get() {
        let _ = std::fs::remove_dir_all(p);
    }
}

/// Blocking: GC stale relay files, then write `text` to a fresh one.
fn cleanup_and_write(dir: &Path, text: &str) -> std::io::Result<PathBuf> {
    if let Ok(rd) = std::fs::read_dir(dir) {
        let now = std::time::SystemTime::now();
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).map(|a| a > RELAY_FILE_MAX_AGE);
            if old == Some(true) && e.file_name() != ".plexar-owner" {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let path = dir.join(format!("{}_relay.txt", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Inline text when small; otherwise a relay file and a compact reference prompt.
pub async fn maybe_file_handoff(full_text: &str, peer_name: Option<&str>) -> std::io::Result<String> {
    maybe_file_handoff_in(relay_dir(), full_text, peer_name).await
}

pub(crate) async fn maybe_file_handoff_in(dir: &Path, full_text: &str, peer_name: Option<&str>) -> std::io::Result<String> {
    let len = full_text.len();
    if len <= RELAY_INLINE_MAX {
        return Ok(full_text.to_string());
    }
    let (d, t) = (dir.to_path_buf(), full_text.to_string());
    let path = tokio::task::spawn_blocking(move || cleanup_and_write(&d, &t)).await.map_err(std::io::Error::other)??;
    tracing::info!(target: LOG, "File handoff: relay payload too large ({len} bytes, peer={peer_name:?}) -- saved to {}", path.display());
    Ok(match peer_name.filter(|n| !n.is_empty()) {
        Some(name) => format!(
            "[PEER REPLY from session \"{name}\"]\nThe full message was large, so it was saved to:\n{}\nRead that file to see the complete message, then respond.",
            path.display()
        ),
        None => format!("A large message was saved to:\n{}\nRead that file to see the complete content, then respond.", path.display()),
    })
}

/// One-shot relay. `{"ok": true}` or `{"ok": false, "error": ...}`.
pub async fn start_manual(deps: &MbDeps, from_id: &str, to_id: &str, message: &str, prefix: Option<&str>) -> serde_json::Value {
    use super::pyfmt::repr;
    use serde_json::json;
    let from = (deps.lookup)(from_id).filter(|s| s.alive);
    let Some(from) = from else { return json!({"ok": false, "error": format!("Source session {} not found or dead", repr(from_id))}) };
    let to = (deps.lookup)(to_id).filter(|s| s.alive);
    let Some(to) = to else { return json!({"ok": false, "error": format!("Target session {} not found or dead", repr(to_id))}) };
    let full_text = match prefix.filter(|p| !p.is_empty()) {
        Some(p) => format!("{p}\n{message}"),
        None => message.to_string(),
    };
    tracing::info!(target: LOG, "Manual relay: {from_id} ({}) -> {to_id} ({}), {} chars", from.name, to.name, full_text.chars().count());
    // Injecting while the session is mid-render truncates on ConPTY.
    if !(deps.idle)(to_id.to_string(), crate::injection::MANUAL_WAIT_MAX).await {
        tracing::warn!(target: LOG, "Manual relay: target {to_id} ({}) did not reach idle -- aborting", to.name);
        return json!({"ok": false, "error": "Target session is busy \u{2014} try again when it is idle"});
    }
    let inject = match maybe_file_handoff(&full_text, Some(&from.name)).await {
        Ok(t) => t,
        Err(e) => return json!({"ok": false, "error": format!("Could not write relay file: {e}")}),
    };
    if !(deps.paste)(to_id.to_string(), inject).await {
        return json!({"ok": false, "error": "PTY write failed for target session"});
    }
    json!({"ok": true})
}
