//! Outbound HTTP for the provider surface.
//!
//! Python used `urllib` here with two behaviours that matter and are kept:
//!
//! * provider reads go through a NO-REDIRECT opener (SSRF hardening: a validated
//!   loopback endpoint must not be able to 302 us to a metadata URL), so a 3xx
//!   is an HTTP error, not something followed;
//! * `HTTPError` (the server ANSWERED) is a different thing from a transport
//!   failure (it did not), and the callers keep them apart.
//!
//! The Plexar client alone follows redirects (it used the default opener).

use std::time::Duration;

use serde_json::Value;

pub const LOCAL_TIMEOUT: Duration = Duration::from_secs(3);
pub const PLEXAR_TIMEOUT: Duration = Duration::from_secs(6);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(2500);

/// `urllib.error.HTTPError` / `URLError` / "answered but unreadable".
#[derive(Debug)]
pub enum FetchError {
    /// The server answered with a non-2xx status.
    Http { code: u16, body: Vec<u8> },
    /// No answer: connect failure, timeout, TLS...
    Transport(String),
    /// A 2xx whose body was not what we needed (not JSON, not UTF-8).
    Bad(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Http { code, .. } => write!(f, "HTTP {code}"),
            FetchError::Transport(s) => write!(f, "transport: {s}"),
            FetchError::Bad(s) => write!(f, "bad response: {s}"),
        }
    }
}

#[derive(Clone)]
pub struct Clients {
    /// Never follows a redirect.
    pub direct: reqwest::Client,
    /// Default redirect policy (the Plexar client).
    pub follow: reqwest::Client,
}

impl Default for Clients {
    fn default() -> Self {
        Clients::new()
    }
}

impl Clients {
    pub fn new() -> Self {
        Clients {
            direct: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .unwrap_or_default(),
            follow: reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT).build().unwrap_or_default(),
        }
    }
}

pub type Headers = Vec<(String, String)>;

pub fn accept_json() -> Headers {
    vec![("Accept".to_string(), "application/json".to_string())]
}

fn transport(e: reqwest::Error) -> FetchError {
    if e.is_decode() || e.is_body() {
        FetchError::Bad(e.to_string())
    } else {
        FetchError::Transport(e.to_string())
    }
}

async fn send(req: reqwest::RequestBuilder, headers: &[(String, String)], timeout: Duration) -> Result<(u16, Vec<u8>), FetchError> {
    let mut req = req.timeout(timeout);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.map_err(transport)?;
    let code = resp.status().as_u16();
    let ok = resp.status().is_success();
    let body = resp.bytes().await.map_err(transport)?.to_vec();
    if !ok {
        return Err(FetchError::Http { code, body });
    }
    Ok((code, body))
}

/// GET and parse JSON.
pub async fn get_json(client: &reqwest::Client, url: &str, headers: &[(String, String)], timeout: Duration) -> Result<Value, FetchError> {
    let (_, body) = send(client.get(url), headers, timeout).await?;
    serde_json::from_slice(&body).map_err(|e| FetchError::Bad(e.to_string()))
}

/// GET and return the body as (lossy) text.
pub async fn get_text(client: &reqwest::Client, url: &str, headers: &[(String, String)], timeout: Duration) -> Result<String, FetchError> {
    let (_, body) = send(client.get(url), headers, timeout).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The status of a GET, whatever it is (used by the `/v1/responses` probe, which
/// reads the CODE and not the body). `Ok(code)` for any answer, `Err` only for
/// no answer at all.
pub async fn get_status(client: &reqwest::Client, url: &str, headers: &[(String, String)], timeout: Duration) -> Result<u16, String> {
    let mut req = client.get(url).timeout(timeout);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req.send().await.map(|r| r.status().as_u16()).map_err(|e| e.to_string())
}

/// POST an empty body with JSON content-type and parse the JSON reply.
pub async fn post_empty_json(client: &reqwest::Client, url: &str, headers: &[(String, String)], timeout: Duration) -> Result<Value, FetchError> {
    let (_, body) = send(client.post(url).body(Vec::<u8>::new()), headers, timeout).await?;
    serde_json::from_slice(&body).map_err(|e| FetchError::Bad(e.to_string()))
}

/// `urllib.parse.quote` with the default `safe="/"`.
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `urllib.parse.urlencode`: quote_plus (space is `+`, `/` is encoded).
pub fn urlencode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// Python `repr()` of a JSON value, for the one place Python interpolated a dict
/// into prose (`str(raw)`).
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
            let mut out = String::new();
            out.push(q);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == q => {
                        out.push('\\');
                        out.push(c);
                    }
                    c => out.push(c),
                }
            }
            out.push(q);
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v))).collect::<Vec<_>>().join(", ")),
    }
}
