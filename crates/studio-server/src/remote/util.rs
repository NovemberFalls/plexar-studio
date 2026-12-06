//! Small helpers shared by the remote modules.
//!
//! Self-contained on purpose: the M3 `m3_support` helpers are not declared in
//! `lib.rs` yet, and this module must compile on its own.

use axum::{http::StatusCode, response::{IntoResponse, Response}, Json};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

/// Lock a std mutex, recovering from poisoning.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn now_epoch() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Python's `datetime.fromtimestamp(ts, tz=utc).isoformat()`.
pub fn iso_from_epoch(ts: f64) -> String {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs_f64(ts.max(0.0));
    crate::pty_manager::utc_isoformat(t)
}

pub fn now_iso() -> String {
    crate::pty_manager::utc_isoformat(SystemTime::now())
}

pub fn sha256_hex(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// `hmac.compare_digest`: no early exit on the first differing byte.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `secrets.token_urlsafe(n)`.
pub fn token_urlsafe(n: usize) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// `secrets.token_hex(n)`.
pub fn token_hex(n: usize) -> String {
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    hex(&bytes)
}

/// `{"error": message}` with a status: the dominant error shape of this API.
pub fn error(status: u16, message: &str) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(json!({"error": message}))).into_response()
}

/// `{"detail": message}`: FastAPI HTTPException shape (`require_device`).
pub fn detail(status: u16, message: &str) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(json!({"detail": message}))).into_response()
}

/// This machine's hostname, stripped, at most 64 chars; "" when unavailable.
pub fn machine_name() -> String {
    match sysinfo::System::host_name() {
        Some(n) => n.trim().chars().take(64).collect(),
        None => String::new(),
    }
}

/// Atomic JSON write: temp file in the same directory, rename over the target,
/// retrying a Windows "access denied" on a concurrent replace, then 0600
/// best-effort. Pretty-printed with two spaces, as Python's `indent=2`.
pub fn write_json_atomic(path: &Path, data: &Value, prefix: &str, retries: u32, retry_sleep: Duration) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::Builder::new().prefix(prefix).suffix(".json.tmp").tempfile_in(parent)?;
    let text = serde_json::to_string_pretty(data).map_err(std::io::Error::other)?;
    tmp.write_all(text.as_bytes())?;
    tmp.flush()?;
    let mut file = tmp;
    let mut attempt = 0;
    loop {
        match file.persist(path) {
            Ok(_) => break,
            Err(e) => {
                attempt += 1;
                let denied = e.error.kind() == std::io::ErrorKind::PermissionDenied;
                if denied && attempt < retries {
                    file = e.file;
                    std::thread::sleep(retry_sleep);
                    continue;
                }
                // `e.file` drops here and removes the temp file.
                return Err(e.error);
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            tracing::debug!(target: "studio.remote", "Could not chmod 0600 {}: {e}", path.display());
        }
    }
    Ok(())
}

/// Python's `str.isalnum` per character (Unicode letters and digits).
pub fn is_alnum(c: char) -> bool {
    c.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(sha256_hex("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn ct_eq_semantics() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
    }

    #[test]
    fn iso_matches_python_shape() {
        assert_eq!(iso_from_epoch(0.0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso_from_epoch(1.5), "1970-01-01T00:00:01.500000+00:00");
    }
}
