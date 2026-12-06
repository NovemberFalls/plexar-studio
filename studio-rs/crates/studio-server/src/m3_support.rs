//! Small helpers shared by the M3 store modules (usage, pricing, spend,
//! anthropic_usage). Mirrors the Python behaviours the contract depends on:
//!
//! * `iso()` is `datetime.isoformat()` of a UTC-aware datetime: the stored
//!   timestamps are compared LEXICOGRAPHICALLY in SQL, so the exact text shape
//!   (`+00:00`, microseconds only when non-zero) is part of the contract.
//! * `round_to()` is Python's `round(x, n)`: correctly rounded from the exact
//!   binary value (Rust's `{:.n}` formatting does the same), NOT `(x*10^n).round()`.

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};

/// Error type for the store modules. Stringly on purpose: callers log it and
/// the routes map any failure to the contract's 503 / best-effort fallbacks.
#[derive(Debug)]
pub enum StoreError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    Other(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Sql(e) => write!(f, "sqlite: {e}"),
            StoreError::Io(e) => write!(f, "io: {e}"),
            StoreError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sql(e)
    }
}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// Lock a std mutex, recovering from poisoning (a panicked reader must not
/// take the whole store down with it).
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Python `datetime.isoformat()` for a UTC-aware datetime.
pub fn iso(dt: DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        dt.to_rfc3339_opts(SecondsFormat::Secs, false)
    } else {
        dt.to_rfc3339_opts(SecondsFormat::Micros, false)
    }
}

pub fn now_iso() -> String {
    iso(Utc::now())
}

/// Parse an ISO-8601 timestamp the way the Python code does after
/// `.replace("Z", "+00:00")`; a naive value is taken as UTC.
pub fn parse_iso(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim().replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(&s, fmt) {
            return Some(Utc.from_utc_datetime(&n));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(&s, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    None
}

/// Python `round(x, n)`.
pub fn round_to(x: f64, n: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.n$}").parse::<f64>().unwrap_or(x)
}

pub fn round4(x: f64) -> f64 {
    round_to(x, 4)
}

/// First `n` characters (Python `s[:n]`).
pub fn prefix_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_python_shape() {
        let dt = Utc.with_ymd_and_hms(2026, 12, 6, 1, 2, 3).unwrap();
        assert_eq!(iso(dt), "2026-12-06T01:02:03+00:00");
        let dt = dt + chrono::Duration::microseconds(5);
        assert_eq!(iso(dt), "2026-12-06T01:02:03.000005+00:00");
    }

    #[test]
    fn round_is_python_round() {
        // Python: round(2.675, 2) == 2.67 (binary repr below the tie).
        assert_eq!(round_to(2.675, 2), 2.67);
        assert_eq!(round4(0.00005), 0.0001);
        assert_eq!(round4(1.23456789), 1.2346);
    }

    #[test]
    fn parse_iso_variants() {
        assert!(parse_iso("2026-07-19T10:00:00Z").is_some());
        assert!(parse_iso("2026-07-19T10:00:00.123456+00:00").is_some());
        assert!(parse_iso("2026-07-19T10:00:00").is_some());
        assert!(parse_iso("garbage").is_none());
    }
}

/// A tiny canned-response HTTP server for tests (no extra dependency).
#[cfg(test)]
pub mod testsrv {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub struct Canned {
        pub status: u16,
        pub headers: Vec<(&'static str, String)>,
        pub body: String,
    }

    impl Canned {
        pub fn json(status: u16, body: &str) -> Self {
            Canned { status, headers: vec![("Content-Type", "application/json".into())], body: body.into() }
        }
    }

    pub struct Server {
        pub url: String,
        pub hits: Arc<AtomicUsize>,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        pub fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
        /// Raw request heads (request line + headers) seen so far.
        pub fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    /// Serve `responses` in order (the last one repeats). `Connection: close`.
    pub async fn spawn(responses: Vec<Canned>) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (h, r) = (hits.clone(), requests.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let n = h.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&chunk[..k]),
                    }
                }
                r.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                let c = &responses[n.min(responses.len() - 1)];
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    c.status,
                    c.body.len()
                );
                for (k, v) in &c.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(c.body.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        Server { url, hits, requests }
    }
}
