//! Browser-origin guard. A port of `web/origin_guard.py`; read its docstring for
//! the full reasoning. Summary:
//!
//! * **Origin allowlist** stops drive-by / CSRF. A cross-origin fetch always
//!   carries `Origin`; a same-origin one does not, so ABSENT Origin is ALLOWED
//!   on HTTP.
//! * **Loopback `Host` clause** stops DNS rebinding, and it is the only thing
//!   that does: under rebinding the browser sends no Origin at all. An
//!   `Origin == Host` equality check passes rebinding, so it is not used.
//! * **WebSockets** refuse an absent Origin (a browser always sends one on a
//!   handshake). `Origin: null` is a real foreign origin, never "absent".
//! * Exactly two exemptions, asked through ONE predicate `is_origin_exempt`:
//!   `/remote/v1[/...]` (device token is the boundary) and the exact path
//!   `/.well-known/plexar` (side-effect-free handshake).
//!
//! The environment is read at CALL time (`GuardEnv::from_env`) so a non-default
//! port is honoured; tests construct a `GuardEnv` directly.

use std::collections::BTreeSet;

pub const DEFAULT_PORT: &str = "8520";
/// The bind-port env var. Its own name, not the Python app's `PORT`, so a shell
/// set up for Python Studio cannot move this app onto 8420.
pub const PORT_ENV: &str = "PLEXAR_STUDIO_RUST_PORT";
pub const HOST_ENV: &str = "HOST";
pub const DEV_ORIGINS_ENV: &str = "COCKPIT_DEV_ORIGINS";
/// This app's Vite dev server (Python Studio keeps 5174).
pub const DEFAULT_DEV_ORIGINS: &str = "http://localhost:5175,http://127.0.0.1:5175";

const LOOPBACK_HOSTNAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// Tauri's own webview origins. A web page cannot be served from these.
/// The Rust app sets `useHttpsScheme`, so on Windows it presents
/// `https://tauri.localhost`.
const TAURI_ORIGINS: [&str; 2] = ["tauri://localhost", "https://tauri.localhost"];

#[derive(Debug, Clone)]
pub struct GuardEnv {
    pub port: String,
    pub bind_host: String,
    pub dev_origins: String,
}

impl GuardEnv {
    pub fn from_env() -> Self {
        GuardEnv {
            port: std::env::var(PORT_ENV).unwrap_or_else(|_| DEFAULT_PORT.to_string()),
            bind_host: std::env::var(HOST_ENV).unwrap_or_else(|_| "127.0.0.1".to_string()),
            dev_origins: std::env::var(DEV_ORIGINS_ENV)
                .unwrap_or_else(|_| DEFAULT_DEV_ORIGINS.to_string()),
        }
    }

    pub fn defaults() -> Self {
        GuardEnv {
            port: DEFAULT_PORT.to_string(),
            bind_host: "127.0.0.1".to_string(),
            dev_origins: DEFAULT_DEV_ORIGINS.to_string(),
        }
    }
}

/// The hostname from a Host header, port and brackets removed, lowercased.
pub fn split_host(raw: &str) -> String {
    let host = raw.trim();
    if host.is_empty() {
        return String::new();
    }
    if let Some(rest) = host.strip_prefix('[') {
        // [::1]:8520
        return match rest.find(']') {
            Some(end) => rest[..end].to_lowercase(),
            None => rest.to_lowercase(),
        };
    }
    // Only strip a trailing :port; a bare IPv6 literal has many colons.
    let host = if host.matches(':').count() == 1 {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    } else {
        host
    };
    host.to_lowercase()
}

/// True if a Host header names this machine as this machine. Empty is refused.
pub fn is_loopback_host(raw: &str) -> bool {
    let h = split_host(raw);
    LOOPBACK_HOSTNAMES.contains(&h.as_str())
}

/// `/remote/v1` exactly, or under it. `/remote/v10/x` and `/api/remote/*` are not.
pub fn is_remote_path(path: &str) -> bool {
    path == "/remote/v1" || path.starts_with("/remote/v1/")
}

/// The estate-wide handshake. Exact match only.
pub fn is_handshake_path(path: &str) -> bool {
    path == "/.well-known/plexar"
}

/// The single arbiter of "this path is not browser-origin guarded".
pub fn is_origin_exempt(path: &str) -> bool {
    is_remote_path(path) || is_handshake_path(path)
}

/// Fold 127.0.0.1 to localhost so the allowlist holds one string per host.
pub fn normalise_origin(origin: &str) -> String {
    origin.trim().to_lowercase().replace("//127.0.0.1", "//localhost")
}

pub fn allowed_origins(env: &GuardEnv) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    out.insert(normalise_origin(&format!("http://localhost:{}", env.port)));
    out.insert(normalise_origin(&format!("http://127.0.0.1:{}", env.port)));
    for o in TAURI_ORIGINS {
        out.insert(normalise_origin(o));
    }
    for part in env.dev_origins.split(',') {
        let p = part.trim();
        if !p.is_empty() {
            out.insert(normalise_origin(p));
        }
    }
    out
}

/// False when the operator deliberately bound off-loopback (`HOST=0.0.0.0`).
fn host_clause_active(env: &GuardEnv) -> bool {
    LOOPBACK_HOSTNAMES.contains(&env.bind_host.as_str())
}

pub fn origin_allowed(env: &GuardEnv, origin: &str) -> bool {
    allowed_origins(env).contains(&normalise_origin(origin))
}

/// Guard an ordinary HTTP request. `Some(reason)` refuses, `None` allows.
/// Absent Origin is ALLOWED (same-origin fetches omit it).
pub fn check_http(env: &GuardEnv, host: &str, origin: Option<&str>) -> Option<String> {
    if host_clause_active(env) && !is_loopback_host(host) {
        return Some(format!("non-loopback Host: {host:?}"));
    }
    if let Some(o) = origin {
        if !origin_allowed(env, o) {
            return Some(format!("origin not allowed: {o:?}"));
        }
    }
    None
}

/// Guard a WebSocket handshake. Absent (or empty) Origin is REFUSED.
/// Must run before `accept()` and before any terminal lookup.
pub fn check_websocket(env: &GuardEnv, host: &str, origin: Option<&str>) -> Option<String> {
    if host_clause_active(env) && !is_loopback_host(host) {
        return Some(format!("non-loopback Host: {host:?}"));
    }
    let o = match origin {
        Some(o) if !o.is_empty() => o,
        _ => return Some("missing Origin header".to_string()),
    };
    if !origin_allowed(env, o) {
        return Some(format!("origin not allowed: {o:?}"));
    }
    None
}
