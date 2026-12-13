//! Studio-to-Studio peers: this Studio pairs with another machine's Studio.
//! Port of `web/remote_peers.py`.
//!
//! The other machine sees an ordinary Studio Remote v1 device: this sidecar
//! redeems a pairing code at `<peer>/remote/v1/pair` exactly as a phone does,
//! keeps the device token, and from then on proxies the page's requests.
//!
//! **The page never sees the token.** It lives in `config.json` under
//! `remote_peer_tokens` (and an optional Cloudflare Access service token under
//! `remote_peer_access`); non-secret metadata lives in `remote_peers.json`. No
//! route returns a token and no log line carries one.
//!
//! **Where requests go.** Only to a STORED peer url, only under the fixed
//! `/remote/v1` prefix, with every caller-supplied path segment percent-quoted.
//! A url is validated once, at add time: `https` to any host; `http` only to a
//! loopback host or a private-network IP literal. Redirects are never followed
//! (HTTP or WebSocket), and no proxy is used: a proxy would see the bearer.
//!
//! **`/ws/peer/{peer_id}/{session_id}` speaks the page the frames
//! `/ws/terminal/{id}` does.** The origin guard runs BEFORE the upgrade and
//! before the peer lookup, and an unknown peer is refused with the SAME
//! pre-upgrade 403, so a foreign page learns nothing about which peers exist.

use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, Query, State,
    },
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use futures_util::{future::BoxFuture, SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

use super::lan::is_private_address;
use super::util::{lock, machine_name, now_iso, token_hex, write_json_atomic};
use crate::origin_guard::{self, GuardEnv};
use crate::routes::AppState;

const LOG: &str = "studio.peers";
pub const REMOTE_PREFIX: &str = "/remote/v1";
pub const TOKEN_FIELD: &str = "remote_peer_tokens";
pub const ACCESS_FIELD: &str = "remote_peer_access";
pub const USER_AGENT: &str = "PlexarStudio-peer/1";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_DEVICE_NAME: &str = "Plexar Studio";
const HEARTBEAT: Duration = Duration::from_secs(30);
const INPUT_ATTEMPTS: usize = 3;
#[cfg_attr(test, allow(dead_code))]
const INPUT_RETRY_DELAY: Duration = Duration::from_millis(500);
pub const INPUT_MAX_ITEMS: usize = 512;
pub const INPUT_MAX_BYTES: usize = 256 * 1024;
const INPUT_OVERFLOW_BANNER: &str = "\r\n\x1b[31m[Peer is not accepting input; disconnected rather than drop keystrokes]\x1b[0m\r\n";
pub const MAX_UPSTREAM_FRAME: usize = 1024 * 1024;
const SESSION_ENDED_BANNER: &str = "\r\n\x1b[33m[Session ended]\x1b[0m\r\n";
const BODY_CAP: usize = 4 * 1024 * 1024;
const ERROR_BODY_CAP: usize = 1024 * 1024;
const CREATE_FIELDS: [&str; 7] = ["workdir", "harness", "model", "permission_mode", "effort", "bypass", "name"];
const LABEL_MAX: usize = 60;
const RESIZE_MAX_COLS: u64 = 1000;
const RESIZE_MAX_ROWS: u64 = 500;

pub fn local_machine_name() -> String {
    machine_name()
}

/// The name the HOST stores for this Studio: this machine, never the peer's label.
pub fn device_name() -> String {
    let host = local_machine_name();
    if host.is_empty() {
        DEFAULT_DEVICE_NAME.to_string()
    } else {
        format!("{DEFAULT_DEVICE_NAME} ({host})").chars().take(80).collect()
    }
}

/// A peer label: 1..60 chars after trimming, printable only, or None.
pub fn clean_label(raw: &Value) -> Option<String> {
    let s = raw.as_str()?;
    let text: String = s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
    let n = text.chars().count();
    (n > 0 && n <= LABEL_MAX).then_some(text)
}

// ---------------------------------------------------------------- URL validation

fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(false)
}

/// The peer's base url (`scheme://host[:port]`), or None when refused.
///
/// https to any host; http only to a loopback host or a private-network IP
/// literal. No credentials, query, fragment or path beyond a bare `/`.
pub fn normalize_peer_url(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = text.split_once("://")?;
    let scheme = scheme.to_lowercase();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    if authority.contains('@') {
        return None;
    }
    let fragment_pos = tail.find('#');
    let (before_frag, fragment) = match fragment_pos {
        Some(p) => (&tail[..p], &tail[p + 1..]),
        None => (tail, ""),
    };
    let (path, query) = match before_frag.find('?') {
        Some(p) => (&before_frag[..p], &before_frag[p + 1..]),
        None => (before_frag, ""),
    };
    if !query.is_empty() || !fragment.is_empty() || !(path.is_empty() || path == "/") {
        return None;
    }
    let (host, port_text): (String, Option<&str>) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let after = &stripped[end + 1..];
        let port = if after.is_empty() { None } else { Some(after.strip_prefix(':')?) };
        (stripped[..end].to_lowercase(), port)
    } else {
        match authority.matches(':').count() {
            0 => (authority.to_lowercase(), None),
            1 => {
                let (h, p) = authority.split_once(':')?;
                (h.to_lowercase(), Some(p))
            }
            _ => return None,
        }
    };
    if host.is_empty() {
        return None;
    }
    let port: Option<u16> = match port_text {
        None | Some("") => None,
        Some(p) if p.chars().all(|c| c.is_ascii_digit()) => Some(p.parse::<u32>().ok().filter(|n| *n <= 65535)? as u16),
        Some(_) => return None,
    };
    if scheme == "http" && !(is_loopback(&host) || is_private_address(&host)) {
        return None;
    }
    let shown = if host.contains(':') { format!("[{host}]") } else { host };
    Some(format!("{scheme}://{shown}{}", port.map(|p| format!(":{p}")).unwrap_or_default()))
}

/// True for an id that must never become a path segment: empty, `.`, `..`.
pub fn bad_segment(value: &str) -> bool {
    matches!(value.trim(), "" | "." | "..")
}

/// One path segment, percent-quoted so `/`, `..` and `?` cannot leave the prefix.
pub fn seg(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn query_encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------- storage

#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    pub id: String,
    pub label: String,
    pub url: String,
    pub added_at: String,
    pub device_id: Option<String>,
}

impl Peer {
    /// The ONLY shape a route returns. No token, no device id, no Access secret.
    pub fn public(&self, access_token_set: bool) -> Value {
        json!({"id": self.id, "label": self.label, "url": self.url, "added_at": self.added_at, "access_token_set": access_token_set})
    }
}

pub type Access = (String, String);

/// Peer metadata on disk plus tokens in the secrets file. BLOCKING.
pub struct PeerStore {
    meta_path: PathBuf,
    core: Arc<AppState>,
    lock: Mutex<()>,
}

impl PeerStore {
    pub fn new(core: Arc<AppState>, data_dir: &std::path::Path) -> Self {
        PeerStore { meta_path: data_dir.join("remote_peers.json"), core, lock: Mutex::new(()) }
    }

    pub fn meta_path(&self) -> &std::path::Path {
        &self.meta_path
    }

    fn read_meta(&self) -> Vec<Value> {
        let text = match std::fs::read_to_string(&self.meta_path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(e) => {
                tracing::warn!(target: LOG, "Could not read {}; treating as no peers: {e}", self.meta_path.display());
                return Vec::new();
            }
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m.get("peers").and_then(Value::as_array).map(|a| a.iter().filter(|p| p.is_object()).cloned().collect()).unwrap_or_default(),
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::warn!(target: LOG, "Could not read {}; treating as no peers: {e}", self.meta_path.display());
                Vec::new()
            }
        }
    }

    fn write_meta(&self, rows: Vec<Value>) -> std::io::Result<()> {
        write_json_atomic(&self.meta_path, &json!({"peers": rows}), "remote_peers_", 1, Duration::ZERO)
    }

    fn row_to_peer(row: &Value) -> Option<Peer> {
        let id = row.get("id")?.as_str()?.to_string();
        let url = row.get("url")?.as_str()?.to_string();
        let s = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Some(Peer { id, label: s("label"), url, added_at: s("added_at"), device_id: row.get("device_id").and_then(Value::as_str).map(str::to_string) })
    }

    pub fn list(&self) -> Vec<Peer> {
        let _g = lock(&self.lock);
        self.read_meta().iter().filter_map(Self::row_to_peer).collect()
    }

    pub fn get(&self, peer_id: &str) -> Option<Peer> {
        self.list().into_iter().find(|p| p.id == peer_id)
    }

    pub fn token(&self, peer_id: &str) -> Option<String> {
        let _g = lock(&self.lock);
        self.core.settings.read_config().get(TOKEN_FIELD).and_then(|t| t.get(peer_id)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// The peer's `(CF client id, secret)`, or None. Both or neither, always.
    pub fn access(&self, peer_id: &str) -> Option<Access> {
        let _g = lock(&self.lock);
        let cfg = self.core.settings.read_config();
        let entry = cfg.get(ACCESS_FIELD)?.get(peer_id)?;
        let cid = entry.get("client_id")?.as_str().filter(|s| !s.is_empty())?;
        let secret = entry.get("client_secret")?.as_str().filter(|s| !s.is_empty())?;
        Some((cid.to_string(), secret.to_string()))
    }

    fn put_access(data: &mut Map<String, Value>, peer_id: &str, access: Option<&Access>) {
        let mut entries = data.get(ACCESS_FIELD).and_then(Value::as_object).cloned().unwrap_or_default();
        match access {
            None => {
                entries.remove(peer_id);
            }
            Some((cid, secret)) => {
                entries.insert(peer_id.to_string(), json!({"client_id": cid, "client_secret": secret}));
            }
        }
        data.insert(ACCESS_FIELD.into(), Value::Object(entries));
    }

    /// Set or clear a peer's Access service token. False for an unknown peer.
    pub fn set_access(&self, peer_id: &str, access: Option<Access>) -> bool {
        if self.get(peer_id).is_none() {
            return false;
        }
        let _g = lock(&self.lock);
        let pid = peer_id.to_string();
        if let Err(e) = self.core.settings.update_config(move |data| Self::put_access(data, &pid, access.as_ref())) {
            tracing::warn!(target: LOG, "Could not write the Access token for {peer_id}: {e}");
            return false;
        }
        true
    }

    pub fn add(&self, label: &str, url: &str, token: &str, device_id: Option<&str>, access: Option<Access>) -> std::io::Result<Peer> {
        let peer = Peer { id: token_hex(8)[..12].to_string(), label: label.into(), url: url.into(), added_at: now_iso(), device_id: device_id.map(str::to_string) };
        let _g = lock(&self.lock);
        // Token first: a crash between the two writes leaves an orphan secret
        // (harmless, nothing lists it) rather than a listed peer with no token.
        let (pid, tok) = (peer.id.clone(), token.to_string());
        self.core.settings.update_config(move |data| {
            let mut tokens = data.get(TOKEN_FIELD).and_then(Value::as_object).cloned().unwrap_or_default();
            tokens.insert(pid.clone(), json!(tok));
            data.insert(TOKEN_FIELD.into(), Value::Object(tokens));
            if let Some(a) = &access {
                Self::put_access(data, &pid, Some(a));
            }
        })?;
        let mut rows = self.read_meta();
        rows.push(json!({"id": peer.id, "label": peer.label, "url": peer.url, "added_at": peer.added_at, "device_id": peer.device_id}));
        self.write_meta(rows)?;
        Ok(peer)
    }

    /// Replace a peer's label. False for an unknown peer.
    pub fn rename(&self, peer_id: &str, label: &str) -> bool {
        let _g = lock(&self.lock);
        let mut rows = self.read_meta();
        let mut found = false;
        for row in rows.iter_mut() {
            if row.get("id").and_then(Value::as_str) == Some(peer_id) {
                row["label"] = json!(label);
                found = true;
            }
        }
        if found {
            if let Err(e) = self.write_meta(rows) {
                tracing::warn!(target: LOG, "Could not write peers: {e}");
                return false;
            }
        }
        found
    }

    /// Replace a peer's url (the account tunnel's listener moves each start). False for an unknown peer.
    pub fn set_url(&self, peer_id: &str, url: &str) -> bool {
        let _g = lock(&self.lock);
        let mut rows = self.read_meta();
        let Some(row) = rows.iter_mut().find(|r| r.get("id").and_then(Value::as_str) == Some(peer_id)) else { return false };
        row["url"] = json!(url);
        self.write_meta(rows).map_err(|e| tracing::warn!(target: LOG, "Could not write peers: {e}")).is_ok()
    }

    pub fn remove(&self, peer_id: &str) -> bool {
        let _g = lock(&self.lock);
        let rows = self.read_meta();
        let kept: Vec<Value> = rows.iter().filter(|r| r.get("id").and_then(Value::as_str) != Some(peer_id)).cloned().collect();
        let found = kept.len() != rows.len();
        if found {
            if let Err(e) = self.write_meta(kept) {
                tracing::warn!(target: LOG, "Could not write peers: {e}");
            }
        }
        let mut dropped = false;
        let pid = peer_id.to_string();
        let res = self.core.settings.update_config(|data| {
            for field in [TOKEN_FIELD, ACCESS_FIELD] {
                if let Some(Value::Object(entries)) = data.get(field) {
                    if entries.contains_key(&pid) {
                        let mut e = entries.clone();
                        e.remove(&pid);
                        data.insert(field.into(), Value::Object(e));
                        dropped = true;
                    }
                }
            }
        });
        if let Err(e) = res {
            tracing::warn!(target: LOG, "Could not drop the peer's secrets: {e}");
        }
        found || dropped
    }
}

// ---------------------------------------------------------------- upstream clients

#[derive(Debug, Clone)]
pub struct UpstreamResponse {
    /// None only for a genuine connect/DNS/timeout failure.
    pub status: Option<u16>,
    /// Lower-cased names.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl UpstreamResponse {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    pub fn unreachable() -> Self {
        UpstreamResponse { status: None, headers: HashMap::new(), body: Vec::new() }
    }

    fn header(&self, name: &str) -> String {
        self.headers.get(&name.to_lowercase()).cloned().unwrap_or_default()
    }
}

pub type Headers = Vec<(String, String)>;

/// One HTTP call to a peer. Injectable so tests run without a network.
pub trait PeerHttp: Send + Sync {
    fn call(&self, method: &str, url: &str, headers: Headers, body: Option<Vec<u8>>) -> BoxFuture<'static, UpstreamResponse>;
}

/// `reqwest` client: redirects NOT followed, NO system or environment proxy
/// (a proxy would see the bearer and the Access secret), 10 s timeout.
pub struct ReqwestPeerHttp {
    client: reqwest::Client,
}

impl Default for ReqwestPeerHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestPeerHttp {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_default();
        ReqwestPeerHttp { client }
    }
}

impl PeerHttp for ReqwestPeerHttp {
    fn call(&self, method: &str, url: &str, headers: Headers, body: Option<Vec<u8>>) -> BoxFuture<'static, UpstreamResponse> {
        let client = self.client.clone();
        let (method, url) = (method.to_string(), url.to_string());
        Box::pin(async move {
            let Ok(m) = reqwest::Method::from_bytes(method.as_bytes()) else { return UpstreamResponse::unreachable() };
            let mut req = client.request(m, &url);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            if let Some(b) = body {
                req = req.body(b);
            }
            let mut resp = match req.send().await {
                Ok(r) => r,
                Err(_) => {
                    tracing::debug!(target: LOG, "Peer request {method} failed to connect");
                    return UpstreamResponse::unreachable();
                }
            };
            let status = resp.status().as_u16();
            let cap = if status >= 400 { ERROR_BODY_CAP } else { BODY_CAP };
            let mut headers = HashMap::new();
            for (k, v) in resp.headers() {
                if let Ok(v) = v.to_str() {
                    headers.insert(k.as_str().to_lowercase(), v.to_string());
                }
            }
            let mut body = Vec::new();
            while body.len() < cap {
                match resp.chunk().await {
                    Ok(Some(c)) => body.extend_from_slice(&c),
                    _ => break,
                }
            }
            body.truncate(cap);
            UpstreamResponse { status: Some(status), headers, body }
        })
    }
}

#[derive(Debug)]
pub enum UpFrame {
    Text(String),
    /// A binary frame: the bridge treats it as "not text".
    Binary,
}

/// What the bridge needs from an upstream connection: frames in, text out.
/// Dropping `outgoing` closes the upstream socket.
pub struct UpstreamConn {
    pub incoming: mpsc::Receiver<UpFrame>,
    pub outgoing: mpsc::UnboundedSender<String>,
}

pub trait PeerWs: Send + Sync {
    fn connect(&self, url: &str, headers: Headers) -> BoxFuture<'static, Result<UpstreamConn, String>>;
}

/// `tokio-tungstenite` connector: no redirects, no proxy, 1 MiB frames, 10 s open.
pub struct TungsteniteConnector;

impl PeerWs for TungsteniteConnector {
    fn connect(&self, url: &str, headers: Headers) -> BoxFuture<'static, Result<UpstreamConn, String>> {
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message as WsMsg};
        let url = url.to_string();
        Box::pin(async move {
            let mut req = url.as_str().into_client_request().map_err(|e| e.to_string())?;
            for (k, v) in headers {
                let name = axum::http::HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
                let val = axum::http::HeaderValue::from_str(&v).map_err(|e| e.to_string())?;
                req.headers_mut().insert(name, val);
            }
            req.headers_mut().insert(axum::http::header::USER_AGENT, axum::http::HeaderValue::from_static(USER_AGENT));
            let mut cfg = WebSocketConfig::default();
            cfg.max_message_size = Some(MAX_UPSTREAM_FRAME);
            cfg.max_frame_size = Some(MAX_UPSTREAM_FRAME);
            let connect = tokio_tungstenite::connect_async_with_config(req, Some(cfg), false);
            let (ws, _resp) = match tokio::time::timeout(HTTP_TIMEOUT, connect).await {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => return Err(error_kind(&e).to_string()),
                Err(_) => return Err("timeout".into()),
            };
            let (mut sink, mut stream) = ws.split();
            let (in_tx, in_rx) = mpsc::channel::<UpFrame>(64);
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        out = out_rx.recv() => match out {
                            Some(t) => { if sink.send(WsMsg::Text(t.into())).await.is_err() { break; } }
                            None => { let _ = sink.send(WsMsg::Close(None)).await; break; }
                        },
                        frame = stream.next() => match frame {
                            Some(Ok(WsMsg::Text(t))) => { if in_tx.send(UpFrame::Text(t.to_string())).await.is_err() { break; } }
                            Some(Ok(WsMsg::Binary(_))) => { if in_tx.send(UpFrame::Binary).await.is_err() { break; } }
                            Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) | Some(Ok(WsMsg::Frame(_))) => {}
                            Some(Ok(WsMsg::Close(_))) | Some(Err(_)) | None => break,
                        },
                    }
                }
            });
            Ok(UpstreamConn { incoming: in_rx, outgoing: out_tx })
        })
    }
}

/// An exception's KIND, never its text: the text can name the request.
fn error_kind(e: &tokio_tungstenite::tungstenite::Error) -> &'static str {
    use tokio_tungstenite::tungstenite::Error as E;
    match e {
        E::Io(_) => "io",
        E::Tls(_) => "tls",
        E::Http(_) => "http",
        E::Url(_) => "url",
        _ => "protocol",
    }
}

// ---------------------------------------------------------------- classification

/// None for a usable answer, else the reason the peer could not serve it.
/// `unreachable`, `access_required` and `unauthorized` must never collapse;
/// `access_refused` (a service token Access rejected) is a fourth.
pub fn classify(resp: &UpstreamResponse, access_set: bool) -> Option<&'static str> {
    let status = match resp.status {
        None => return Some("unreachable"),
        Some(s) => s,
    };
    // Studio never answers 403 on /remote/v1 (the path is origin-exempt), so
    // with a service token presented a 403 is Access refusing THAT token.
    if access_set && status == 403 {
        return Some("access_refused");
    }
    if (300..400).contains(&status) {
        return Some(if resp.header("location").contains("cloudflareaccess.com") { "access_required" } else { "unexpected" });
    }
    let content_type = resp.header("content-type").to_lowercase();
    let head = String::from_utf8_lossy(&resp.body[..resp.body.len().min(256)]).trim().to_lowercase();
    if content_type.contains("html") || head.starts_with("<!doctype html") || head.starts_with("<html") {
        return Some("access_required");
    }
    if status == 401 {
        return Some("unauthorized");
    }
    if status == 404 {
        if let Some(Value::Object(o)) = resp.json() {
            let is_disabled = |k: &str| o.get(k).and_then(Value::as_str) == Some("remote disabled");
            if is_disabled("detail") || is_disabled("error") {
                return Some("remote_disabled");
            }
        }
    }
    if status >= 500 {
        return Some("unexpected");
    }
    None
}

/// Cloudflare Access service-token headers, or none. Never half a token.
pub fn access_headers(access: Option<&Access>) -> Headers {
    match access {
        None => Vec::new(),
        Some((id, secret)) => vec![("CF-Access-Client-Id".into(), id.clone()), ("CF-Access-Client-Secret".into(), secret.clone())],
    }
}

/// `(ok, value)` from `cf_client_id` / `cf_client_secret`. Half a token is not
/// ok; absent, null or empty on BOTH means none; a CR or LF would split a header.
pub fn parse_access(body: &Map<String, Value>) -> (bool, Option<Access>) {
    let present = |v: Option<&Value>| !matches!(v, None | Some(Value::Null)) && v != Some(&json!(""));
    let (cid, secret) = (body.get("cf_client_id"), body.get("cf_client_secret"));
    let (a, b) = (present(cid), present(secret));
    if !a && !b {
        return (true, None);
    }
    let (Some(Value::String(cid)), Some(Value::String(secret))) = (cid, secret) else { return (false, None) };
    if !a || !b {
        return (false, None);
    }
    let (cid, secret) = (cid.trim().to_string(), secret.trim().to_string());
    if cid.is_empty() || secret.is_empty() || cid.contains(['\r', '\n']) || secret.contains(['\r', '\n']) {
        return (false, None);
    }
    (true, Some((cid, secret)))
}

// ---------------------------------------------------------------- service

pub struct PeerService {
    pub store: PeerStore,
    pub http: Arc<dyn PeerHttp>,
    pub ws: Arc<dyn PeerWs>,
}

impl PeerService {
    pub fn new(core: Arc<AppState>, data_dir: &std::path::Path) -> Arc<Self> {
        Self::with_clients(core, data_dir, Arc::new(ReqwestPeerHttp::new()), Arc::new(TungsteniteConnector))
    }

    pub fn with_clients(core: Arc<AppState>, data_dir: &std::path::Path, http: Arc<dyn PeerHttp>, ws: Arc<dyn PeerWs>) -> Arc<Self> {
        Arc::new(PeerService { store: PeerStore::new(core, data_dir), http, ws })
    }

    /// One request to `<peer.url>/remote/v1<path>`.
    #[allow(clippy::too_many_arguments)]
    async fn call(&self, peer: &Peer, method: &str, path: &str, body: Option<&Value>, query: Option<&[(&str, &str)]>, token: Option<&str>, access: Option<&Access>) -> UpstreamResponse {
        let mut url = format!("{}{}{}", peer.url, REMOTE_PREFIX, path);
        if let Some(q) = query.filter(|q| !q.is_empty()) {
            url.push('?');
            url.push_str(&q.iter().map(|(k, v)| format!("{}={}", query_encode(k), query_encode(v))).collect::<Vec<_>>().join("&"));
        }
        let mut headers: Headers = vec![("User-Agent".into(), USER_AGENT.into()), ("Accept".into(), "application/json".into())];
        if let Some(t) = token {
            headers.push(("Authorization".into(), format!("Bearer {t}")));
        }
        headers.extend(access_headers(access));
        let data = body.map(|b| {
            headers.push(("Content-Type".into(), "application/json".into()));
            serde_json::to_vec(b).unwrap_or_default()
        });
        self.http.call(method, &url, headers, data).await
    }

    async fn store_call<T: Send + Default + 'static>(self: &Arc<Self>, f: impl FnOnce(&PeerStore) -> T + Send + 'static) -> T {
        let me = self.clone();
        tokio::task::spawn_blocking(move || f(&me.store)).await.unwrap_or_default()
    }

    async fn peer_and_token(self: &Arc<Self>, peer_id: &str) -> Option<(Peer, Option<String>, Option<Access>)> {
        if bad_segment(peer_id) {
            return None;
        }
        let pid = peer_id.to_string();
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let peer = me.store.get(&pid)?;
            let token = me.store.token(&pid);
            let access = me.store.access(&pid);
            Some((peer, token, access))
        })
        .await
        .ok()
        .flatten()
    }

    async fn proxy(self: &Arc<Self>, peer_id: &str, method: &str, path: &str, body: Option<&Value>, query: Option<&[(&str, &str)]>) -> Response {
        let Some((peer, token, access)) = self.peer_and_token(peer_id).await else { return error(404, "unknown peer", None) };
        let Some(token) = token else { return error(401, "no token stored for this peer; pair again", Some("unauthorized")) };
        let resp = self.call(&peer, method, path, body, query, Some(&token), access.as_ref()).await;
        relay(&resp, access.is_some())
    }

    /// Raw input to the peer's PTY, retried with ONE request_id. Only a peer
    /// that could not answer is retried; a 401 or a 4xx is an answer.
    pub async fn send_input(&self, peer: &Peer, token: &str, session_id: &str, text: &str, request_id: Option<String>, access: Option<&Access>) -> bool {
        let request_id = request_id.unwrap_or_else(|| token_hex(12));
        let body = json!({"text": text, "submit": false, "request_id": request_id});
        for attempt in 0..INPUT_ATTEMPTS {
            let resp = self.call(peer, "POST", &format!("/sessions/{}/input", seg(session_id)), Some(&body), None, Some(token), access).await;
            match classify(&resp, access.is_some()) {
                None => return resp.json().and_then(|d| d.get("accepted").map(|a| a == &json!(true))).unwrap_or(false),
                Some(r) if r != "unreachable" && r != "unexpected" => {
                    tracing::warn!(target: LOG, "Peer {} refused input for {session_id}: {r}", peer.id);
                    return false;
                }
                Some(_) => {}
            }
            if attempt + 1 < INPUT_ATTEMPTS {
                tokio::time::sleep(input_retry_delay()).await;
            }
        }
        tracing::warn!(target: LOG, "Peer {} input for {session_id} not delivered after {INPUT_ATTEMPTS} attempts", peer.id);
        false
    }

    /// POST the peer's `/sessions/{id}/resize`. False on anything but `resized: true`.
    pub async fn send_resize(&self, peer: &Peer, token: &str, session_id: &str, cols: &Value, rows: &Value, access: Option<&Access>) -> bool {
        let body = json!({"cols": cols, "rows": rows});
        let resp = self.call(peer, "POST", &format!("/sessions/{}/resize", seg(session_id)), Some(&body), None, Some(token), access).await;
        if classify(&resp, access.is_some()).is_some() || resp.status != Some(200) {
            tracing::debug!(target: LOG, "Peer {} resize for {session_id} not applied (status {:?})", peer.id, resp.status);
            return false;
        }
        resp.json().and_then(|d| d.get("resized").map(|a| a == &json!(true))).unwrap_or(false)
    }
}

fn input_retry_delay() -> Duration {
    #[cfg(test)]
    {
        Duration::from_millis(5)
    }
    #[cfg(not(test))]
    {
        INPUT_RETRY_DELAY
    }
}

fn error(status: u16, message: &str, reason: Option<&str>) -> Response {
    let mut body = json!({"error": message});
    if let Some(r) = reason {
        body["reason"] = json!(r);
    }
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), Json(body)).into_response()
}

/// Hand an upstream answer to the page, with failures kept distinct. 401 stays
/// 401 (re-pair); a peer that could not answer is 502 with its reason; any other
/// answer is passed through with its status and JSON body.
fn relay(resp: &UpstreamResponse, access_set: bool) -> Response {
    match classify(resp, access_set) {
        Some("unauthorized") => return error(401, "peer refused this Studio's token; pair again", Some("unauthorized")),
        Some(reason) => return error(502, &format!("peer could not answer: {reason}"), Some(reason)),
        None => {}
    }
    match resp.json() {
        Some(data @ (Value::Object(_) | Value::Array(_))) => (StatusCode::from_u16(resp.status.unwrap_or(502)).unwrap_or(StatusCode::BAD_GATEWAY), Json(data)).into_response(),
        _ => error(502, "peer answered with something other than JSON", Some("unexpected")),
    }
}

fn read_json(body: &Bytes) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

// ---------------------------------------------------------------- routes

/// Ordinary origin-guarded `/api` routes plus the origin-checked `/ws/peer`.
pub fn router(svc: Arc<PeerService>) -> Router {
    let http = Router::new()
        .route("/api/peers", get(list_peers).post(add_peer))
        .route("/api/peers/{peer_id}/access", put(put_peer_access))
        .route("/api/peers/{peer_id}", put(rename_peer).delete(delete_peer))
        .route("/api/peers/{peer_id}/status", get(peer_status))
        .route("/api/peers/{peer_id}/sessions", get(peer_sessions).post(peer_create_session))
        .route("/api/peers/{peer_id}/sessions/{session_id}", axum::routing::delete(peer_close_session))
        .route("/api/peers/{peer_id}/subagents", get(peer_subagents))
        .route("/api/peers/{peer_id}/sessions/{session_id}/subagents/{agent_id}", get(peer_subagent_report))
        .route("/api/peers/{peer_id}/workdirs", get(peer_workdirs))
        .route("/api/peers/{peer_id}/browse", get(peer_browse))
        .route("/api/peers/{peer_id}/catalog", get(peer_catalog))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(svc.clone());
    let ws = Router::new().route("/ws/peer/{peer_id}/{session_id}", get(ws_peer)).with_state(svc);
    http.merge(ws)
}

type Svc = State<Arc<PeerService>>;

async fn list_peers(State(svc): Svc) -> Response {
    let rows = svc.store_call(|s| s.list().iter().map(|p| p.public(s.access(&p.id).is_some())).collect::<Vec<_>>()).await;
    Json(json!({"peers": rows})).into_response()
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").to_string()
}

fn hostname_of(url: &str) -> String {
    let h = host_of(url);
    if let Some(stripped) = h.strip_prefix('[') {
        return stripped.split(']').next().unwrap_or("").to_string();
    }
    h.split(':').next().unwrap_or("").to_string()
}

async fn add_peer(State(svc): Svc, body: Bytes) -> Response {
    let Some(body) = read_json(&body) else { return error(400, "body must be a JSON object", None) };
    let Some(url) = body.get("url").and_then(Value::as_str).and_then(normalize_peer_url) else {
        return error(400, "url must be https, or http to a loopback or private-network address, with no path", None);
    };
    let code = match body.get("code") {
        Some(Value::String(c)) if !c.trim().is_empty() => c.trim().to_string(),
        _ => return error(400, "code must not be empty", None),
    };
    let (ok, access) = parse_access(&body);
    if !ok {
        return error(400, "cf_client_id and cf_client_secret must be given together", None);
    }
    let mut label = body.get("label").and_then(Value::as_str).map(|s| s.trim().to_string()).unwrap_or_default();
    let candidate = Peer { id: String::new(), label: label.clone(), url: url.clone(), added_at: String::new(), device_id: None };
    // The device name is THIS machine's, never built from the label (which names the peer).
    let resp = svc.call(&candidate, "POST", "/pair", Some(&json!({"code": code, "device_name": device_name()})), None, None, access.as_ref()).await;
    if let Some(reason) = classify(&resp, access.is_some()) {
        tracing::info!(target: LOG, "Peer pairing at {} did not reach Studio: {reason}", host_of(&url));
        return error(502, &format!("peer could not be paired: {reason}"), Some(reason));
    }
    let data = resp.json();
    if resp.status == Some(400) {
        return error(400, "invalid or expired code", None);
    }
    let token = data.as_ref().and_then(|d| d.get("token")).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    let (Some(token), Some(200)) = (token, resp.status) else {
        return error(502, "peer answered the pairing with an unexpected shape", Some("unexpected"));
    };
    let data = data.unwrap_or(Value::Null);
    let device_id = data.get("device_id").and_then(Value::as_str).map(str::to_string);
    if label.is_empty() {
        let machine: String = data.get("machine_name").and_then(Value::as_str).map(|m| m.trim().chars().take(LABEL_MAX).collect()).unwrap_or_default();
        label = if !machine.is_empty() {
            machine
        } else {
            let h = hostname_of(&url);
            if h.is_empty() { url.clone() } else { h }
        };
    }
    let (l, u, a2) = (label, url.clone(), access.clone());
    let added = svc.store_call_result(move |s| s.add(&l, &u, &token, device_id.as_deref(), a2)).await;
    match added {
        Ok(peer) => {
            tracing::info!(target: LOG, "Paired with peer {} at {}", peer.id, host_of(&url));
            Json(json!({"peer": peer.public(access.is_some())})).into_response()
        }
        Err(e) => {
            tracing::error!(target: LOG, "Could not store the peer: {e}");
            error(500, "could not store the peer", None)
        }
    }
}

impl PeerService {
    async fn store_call_result<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&PeerStore) -> std::io::Result<T> + Send + 'static) -> std::io::Result<T> {
        let me = self.clone();
        match tokio::task::spawn_blocking(move || f(&me.store)).await {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    }
}

async fn put_peer_access(State(svc): Svc, UrlPath(peer_id): UrlPath<String>, body: Bytes) -> Response {
    let Some(body) = read_json(&body) else { return error(400, "body must be a JSON object", None) };
    let (ok, access) = parse_access(&body);
    if !ok {
        return error(400, "cf_client_id and cf_client_secret must be given together", None);
    }
    let (pid, a2) = (peer_id.clone(), access.clone());
    let peer = svc.store_call(move |s| if s.set_access(&pid, a2) { s.get(&pid) } else { None }).await;
    let Some(peer) = peer else { return error(404, "unknown peer", None) };
    tracing::info!(target: LOG, "Access service token {} for peer {peer_id}", if access.is_some() { "set" } else { "cleared" });
    Json(json!({"peer": peer.public(access.is_some())})).into_response()
}

async fn rename_peer(State(svc): Svc, UrlPath(peer_id): UrlPath<String>, body: Bytes) -> Response {
    let Some(body) = read_json(&body) else { return error(400, "body must be a JSON object", None) };
    let Some(label) = clean_label(body.get("label").unwrap_or(&Value::Null)) else {
        return error(400, &format!("label must be 1 to {LABEL_MAX} characters"), None);
    };
    if bad_segment(&peer_id) {
        return error(404, "unknown peer", None);
    }
    let pid = peer_id.clone();
    let out = svc
        .store_call(move |s| if s.rename(&pid, &label) { s.get(&pid).map(|p| {
            let a = s.access(&p.id).is_some();
            p.public(a)
        }) } else { None })
        .await;
    match out {
        Some(public) => {
            tracing::info!(target: LOG, "Renamed peer {peer_id}");
            Json(json!({"peer": public})).into_response()
        }
        None => error(404, "unknown peer", None),
    }
}

async fn delete_peer(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    let pid = peer_id.clone();
    if !svc.store_call(move |s| s.remove(&pid)).await {
        return error(404, "unknown peer", None);
    }
    tracing::info!(target: LOG, "Forgot peer {peer_id}");
    Json(json!({"removed": true})).into_response()
}

fn alnum_key(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// True when the stored label is THIS machine's hostname and the peer's differs.
/// Compared on letters and digits only.
pub fn named_after_this_machine(label: &str, machine: &str, here_name: &str) -> bool {
    let here = alnum_key(here_name);
    !here.is_empty() && alnum_key(label) == here && alnum_key(machine) != here
}

async fn peer_status(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    let Some((peer, token, access)) = svc.peer_and_token(&peer_id).await else {
        return Json(json!({"reachable": false, "authorized": null, "reason": "unknown_peer"})).into_response();
    };
    let Some(token) = token else {
        return Json(json!({"reachable": null, "authorized": false, "reason": "unauthorized"})).into_response();
    };
    let resp = svc.call(&peer, "GET", "/hello", None, None, Some(&token), access.as_ref()).await;
    match classify(&resp, access.is_some()) {
        Some("unreachable") => return Json(json!({"reachable": false, "authorized": null, "reason": "unreachable"})).into_response(),
        Some(reason) => {
            let authorized = if matches!(reason, "unauthorized" | "access_required" | "access_refused") { json!(false) } else { Value::Null };
            return Json(json!({"reachable": true, "authorized": authorized, "reason": reason})).into_response();
        }
        None => {}
    }
    let data = resp.json();
    let Some(Value::Object(data)) = data.filter(|_| resp.status == Some(200)) else {
        return Json(json!({"reachable": true, "authorized": null, "reason": "unexpected"})).into_response();
    };
    let machine: String = data.get("machine_name").and_then(Value::as_str).map(|m| m.trim().chars().take(LABEL_MAX).collect()).unwrap_or_default();
    let mut relabelled = false;
    if !machine.is_empty() && named_after_this_machine(&peer.label, &machine, &local_machine_name()) {
        // Paired before the host named itself: fix the label once, through the store.
        let (pid, m2) = (peer.id.clone(), machine.clone());
        relabelled = svc.store_call(move |s| s.rename(&pid, &m2)).await;
        if relabelled {
            tracing::info!(target: LOG, "Relabelled peer {} with the name it reports", peer.id);
        }
    }
    Json(json!({"reachable": true, "authorized": true, "reason": null, "machine_name": if machine.is_empty() { Value::Null } else { json!(machine) }, "relabelled": relabelled})).into_response()
}

async fn peer_sessions(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    svc.proxy(&peer_id, "GET", "/sessions", None, None).await
}

async fn peer_create_session(State(svc): Svc, UrlPath(peer_id): UrlPath<String>, body: Bytes) -> Response {
    let Some(body) = read_json(&body) else { return error(400, "body must be a JSON object", None) };
    let mut payload = Map::new();
    for k in CREATE_FIELDS {
        if let Some(v) = body.get(k) {
            payload.insert(k.to_string(), v.clone());
        }
    }
    svc.proxy(&peer_id, "POST", "/sessions", Some(&Value::Object(payload)), None).await
}

async fn peer_close_session(State(svc): Svc, UrlPath((peer_id, session_id)): UrlPath<(String, String)>) -> Response {
    if bad_segment(&session_id) {
        return error(404, "unknown session", None);
    }
    svc.proxy(&peer_id, "DELETE", &format!("/sessions/{}", seg(&session_id)), None, None).await
}

async fn peer_subagents(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    svc.proxy(&peer_id, "GET", "/subagents", None, None).await
}

async fn peer_subagent_report(State(svc): Svc, UrlPath((peer_id, session_id, agent_id)): UrlPath<(String, String, String)>) -> Response {
    if bad_segment(&session_id) || bad_segment(&agent_id) {
        return error(404, "unknown agent", None);
    }
    svc.proxy(&peer_id, "GET", &format!("/sessions/{}/subagents/{}", seg(&session_id), seg(&agent_id)), None, None).await
}

async fn peer_workdirs(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    svc.proxy(&peer_id, "GET", "/workdirs", None, None).await
}

async fn peer_browse(State(svc): Svc, UrlPath(peer_id): UrlPath<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    svc.proxy(&peer_id, "GET", "/browse", None, Some(&[("path", path.as_str())])).await
}

async fn peer_catalog(State(svc): Svc, UrlPath(peer_id): UrlPath<String>) -> Response {
    svc.proxy(&peer_id, "GET", "/catalog", None, None).await
}

// ---------------------------------------------------------------- WebSocket bridge

/// The verdict on one upstream frame.
#[derive(Debug, PartialEq)]
pub enum PageVerdict {
    /// Relay this frame to the page.
    Send(Value),
    /// The session ended.
    Ended,
    /// A known frame the page does not take (pong, an impossible size).
    Skip,
    /// Close the bridge; the reason names the shape, never the content.
    Bad(&'static str),
}

fn seq(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
}

/// Validate one upstream frame.
pub fn page_frame(raw: &UpFrame) -> PageVerdict {
    let UpFrame::Text(raw) = raw else { return PageVerdict::Bad("not text") };
    if raw.len() > MAX_UPSTREAM_FRAME {
        return PageVerdict::Bad("oversize");
    }
    let Ok(frame) = serde_json::from_str::<Value>(raw) else { return PageVerdict::Bad("not JSON") };
    let Some(f) = frame.as_object() else { return PageVerdict::Bad("not an object") };
    match f.get("type").and_then(Value::as_str) {
        Some("replay_start") => {
            let flag = |k: &str| match f.get(k) {
                None => Some(false),
                Some(Value::Bool(b)) => Some(*b),
                _ => None,
            };
            match (flag("reset"), flag("truncated")) {
                (Some(r), Some(t)) => PageVerdict::Send(json!({"type": "replay_start", "reset": r, "truncated": t})),
                _ => PageVerdict::Bad("replay_start fields"),
            }
        }
        Some("output") => match (seq(f.get("seq")), f.get("data").and_then(Value::as_str)) {
            (Some(s), Some(d)) => PageVerdict::Send(json!({"type": "output", "seq": s, "data": d})),
            _ => PageVerdict::Bad("output fields"),
        },
        Some("replay_end") => match seq(f.get("seq")) {
            Some(s) => PageVerdict::Send(json!({"type": "replay_end", "seq": s})),
            None => PageVerdict::Bad("replay_end fields"),
        },
        Some("ended") => PageVerdict::Ended,
        Some("resize") => match (seq(f.get("cols")), seq(f.get("rows"))) {
            (Some(c), Some(r)) => {
                // A size no terminal has is dropped here, not relayed (a hostile
                // peer could otherwise freeze the viewer's page).
                if (1..=RESIZE_MAX_COLS).contains(&c) && (1..=RESIZE_MAX_ROWS).contains(&r) {
                    PageVerdict::Send(json!({"type": "resize", "cols": c, "rows": r}))
                } else {
                    PageVerdict::Skip
                }
            }
            _ => PageVerdict::Bad("resize fields"),
        },
        Some("pong") => PageVerdict::Skip,
        _ => PageVerdict::Bad("unknown type"),
    }
}

pub fn ws_url(peer: &Peer, session_id: &str, after: Option<i64>) -> String {
    let scheme = if peer.url.starts_with("https://") { "wss" } else { "ws" };
    let rest = peer.url.split_once("://").map(|x| x.1).unwrap_or(&peer.url);
    let mut url = format!("{scheme}://{rest}{REMOTE_PREFIX}/sessions/{}/stream", seg(session_id));
    if let Some(a) = after {
        url.push_str(&format!("?after={a}"));
    }
    url
}

fn refuse() -> Response {
    // The same refusal for a refused origin and an unknown peer: no oracle.
    StatusCode::FORBIDDEN.into_response()
}

async fn ws_peer(
    ws: WebSocketUpgrade,
    State(svc): Svc,
    UrlPath((peer_id, session_id)): UrlPath<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    // BEFORE the upgrade and before the peer lookup, exactly as /ws/terminal does it.
    let env = GuardEnv::from_env();
    let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if let Some(reason) = origin_guard::check_websocket(&env, host, origin) {
        tracing::warn!(target: LOG, "Refused WS /ws/peer: {reason}");
        return refuse();
    }
    let Some((peer, Some(token), access)) = svc.peer_and_token(&peer_id).await else { return refuse() };
    if bad_segment(&session_id) {
        return refuse();
    }
    let after = q.get("after").and_then(|a| a.parse::<i64>().ok()).filter(|a| *a >= 0);
    ws.on_upgrade(move |socket| bridge(svc, socket, peer, token, access, session_id, after))
}

enum InputItem {
    Input(String),
    Resize(Value, Value),
}

struct Shared {
    queued: AtomicUsize,
    pending_bytes: AtomicUsize,
    close_with: Mutex<(u16, String)>,
}

async fn bridge(svc: Arc<PeerService>, socket: WebSocket, peer: Peer, token: String, access: Option<Access>, session_id: String, after: Option<i64>) {
    let (mut sink, mut stream) = socket.split();
    // One writer owns the sink; everything else sends through this channel.
    let (page_tx, mut page_rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = page_rx.recv().await {
            let closing = matches!(m, Message::Close(_));
            if sink.send(m).await.is_err() || closing {
                break;
            }
        }
    });

    let mut headers: Headers = vec![("Authorization".into(), format!("Bearer {token}"))];
    headers.extend(access_headers(access.as_ref()));
    let conn = match svc.ws.connect(&ws_url(&peer, &session_id, after), headers).await {
        Ok(c) => c,
        Err(kind) => {
            // The error KIND can be logged; the text can name the url but never the header.
            tracing::warn!(target: LOG, "Peer {} stream for {session_id} could not open: {kind}", peer.id);
            let _ = page_tx.send(Message::Close(Some(CloseFrame { code: 1011, reason: "peer unreachable".into() })));
            drop(page_tx);
            let _ = writer.await;
            return;
        }
    };
    let UpstreamConn { incoming: mut up_in, outgoing: up_out } = conn;

    let shared = Arc::new(Shared { queued: AtomicUsize::new(0), pending_bytes: AtomicUsize::new(0), close_with: Mutex::new((1000, String::new())) });
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<(InputItem, usize)>();

    // upstream -> page
    let t_up = {
        let (page_tx, shared) = (page_tx.clone(), shared.clone());
        let (peer_id, sid) = (peer.id.clone(), session_id.clone());
        tokio::spawn(async move {
            while let Some(frame) = up_in.recv().await {
                match page_frame(&frame) {
                    PageVerdict::Send(v) => {
                        if page_tx.send(Message::Text(v.to_string().into())).is_err() {
                            return;
                        }
                    }
                    PageVerdict::Ended => {
                        let _ = page_tx.send(Message::Text(SESSION_ENDED_BANNER.into()));
                        return;
                    }
                    PageVerdict::Bad(why) => {
                        tracing::warn!(target: LOG, "Peer {peer_id} sent an invalid frame for {sid} ({why}); closing");
                        *lock(&shared.close_with) = (1011, "peer sent an invalid frame".into());
                        return;
                    }
                    PageVerdict::Skip => {}
                }
            }
        })
    };

    // page -> bridge queue
    let t_page = {
        let (page_tx, shared, in_tx) = (page_tx.clone(), shared.clone(), in_tx.clone());
        let (peer_id, sid) = (peer.id.clone(), session_id.clone());
        tokio::spawn(async move {
            let enqueue = |item: InputItem, size: usize| -> bool {
                let queued = shared.queued.load(Ordering::SeqCst);
                let bytes = shared.pending_bytes.load(Ordering::SeqCst);
                if queued >= INPUT_MAX_ITEMS || bytes + size > INPUT_MAX_BYTES {
                    tracing::warn!(target: LOG, "Peer {peer_id} input backlog full for {sid} ({queued} items, {bytes} bytes); closing");
                    let _ = page_tx.send(Message::Text(INPUT_OVERFLOW_BANNER.into()));
                    *lock(&shared.close_with) = (1013, "input backlog full".into());
                    return false;
                }
                shared.queued.fetch_add(1, Ordering::SeqCst);
                shared.pending_bytes.fetch_add(size, Ordering::SeqCst);
                let _ = in_tx.send((item, size));
                true
            };
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).to_string(),
                    Ok(Message::Close(_)) | Err(_) => return,
                    Ok(_) => continue,
                };
                if text.is_empty() {
                    continue;
                }
                if text.starts_with('{') {
                    if let Ok(Value::Object(ctrl)) = serde_json::from_str::<Value>(&text) {
                        match ctrl.get("type").and_then(Value::as_str) {
                            Some("resize") => {
                                // Queued with the input so it lands in order with keystrokes.
                                let item = InputItem::Resize(ctrl.get("cols").cloned().unwrap_or(Value::Null), ctrl.get("rows").cloned().unwrap_or(Value::Null));
                                if !enqueue(item, 64) {
                                    return;
                                }
                                continue;
                            }
                            Some("pong") => continue,
                            _ => {}
                        }
                    }
                }
                let size = text.len();
                if !enqueue(InputItem::Input(text), size) {
                    return;
                }
            }
        })
    };

    // one writer to the peer, in order: keystrokes must arrive in the order typed.
    let t_drain = {
        let (svc, peer, token, access, sid, shared, page_tx) = (svc.clone(), peer.clone(), token.clone(), access.clone(), session_id.clone(), shared.clone(), page_tx.clone());
        tokio::spawn(async move {
            while let Some((item, size)) = in_rx.recv().await {
                shared.pending_bytes.fetch_sub(size, Ordering::SeqCst);
                shared.queued.fetch_sub(1, Ordering::SeqCst);
                match item {
                    InputItem::Input(text) => {
                        svc.send_input(&peer, &token, &sid, &text, None, access.as_ref()).await;
                    }
                    InputItem::Resize(c, r) => {
                        if !svc.send_resize(&peer, &token, &sid, &c, &r, access.as_ref()).await {
                            // An older peer without the route, a refused size or a failed call.
                            let _ = page_tx.send(Message::Text(r#"{"type":"resize_failed"}"#.into()));
                        }
                    }
                }
            }
        })
    };

    let t_beat = {
        let (page_tx, up_out) = (page_tx.clone(), up_out.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(heartbeat()).await;
                if page_tx.send(Message::Text(r#"{"type":"ping"}"#.into())).is_err() {
                    return;
                }
                let _ = up_out.send(r#"{"type":"ping"}"#.to_string());
            }
        })
    };

    // The bridge ends when EITHER direction ends.
    let (mut t_up, mut t_page) = (t_up, t_page);
    tokio::select! {
        _ = &mut t_up => {},
        _ = &mut t_page => {},
    }
    // Let typed input that already left the page reach the peer before closing.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while shared.queued.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for t in [&t_up, &t_page, &t_drain, &t_beat] {
        t.abort();
    }
    drop(in_tx);
    drop(up_out);
    let (code, reason) = lock(&shared.close_with).clone();
    let _ = page_tx.send(Message::Close(Some(CloseFrame { code, reason: reason.into() })));
    drop(page_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
}

fn heartbeat() -> Duration {
    HEARTBEAT
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsStore;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn url_validation() {
        for (raw, expected) in [
            ("https://studio.example.com", Some("https://studio.example.com")),
            ("https://studio.example.com/", Some("https://studio.example.com")),
            ("HTTPS://Studio.Example.com:8443", Some("https://studio.example.com:8443")),
            ("http://localhost:8420", Some("http://localhost:8420")),
            ("http://127.0.0.1:8420", Some("http://127.0.0.1:8420")),
            ("http://[::1]:8420", Some("http://[::1]:8420")),
            ("http://192.168.1.20:8421", Some("http://192.168.1.20:8421")),
            ("http://10.0.0.5", Some("http://10.0.0.5")),
            ("http://100.64.0.9:8421", Some("http://100.64.0.9:8421")),
            ("http://studio.example.com", None),
            ("http://8.8.8.8", None),
            ("http://169.254.169.254", None),
            ("http://[fd00::1]:8421", Some("http://[fd00::1]:8421")),
            ("ftp://x.example.com", None),
            ("https://user:pw@x.example.com", None),
            ("https://x.example.com/path", None),
            ("https://x.example.com?q=1", None),
            ("https://x.example.com#f", None),
            ("https://x.example.com:99999", None),
            ("https://x.example.com:abc", None),
            ("https://", None),
            ("", None),
            ("https://x .example.com", None),
            ("x.example.com", None),
        ] {
            assert_eq!(normalize_peer_url(raw).as_deref(), expected, "{raw}");
        }
    }

    #[test]
    fn segments_and_quoting() {
        assert!(bad_segment("") && bad_segment(".") && bad_segment("..") && bad_segment("  "));
        assert!(!bad_segment("ab12"));
        assert_eq!(seg("a/b?c"), "a%2Fb%3Fc");
        assert_eq!(seg("../x"), "..%2Fx");
        assert_eq!(seg("ok-1_2.3~"), "ok-1_2.3~");
    }

    #[test]
    fn a_label_keeps_only_printable_characters() {
        assert_eq!(clean_label(&json!("  Desk  ")).as_deref(), Some("Desk"));
        assert_eq!(clean_label(&json!("a\u{7}b\nc")).as_deref(), Some("abc"));
        assert_eq!(clean_label(&json!("   ")), None);
        assert_eq!(clean_label(&json!("x".repeat(61))), None);
        assert!(clean_label(&json!("x".repeat(60))).is_some());
        assert_eq!(clean_label(&json!(5)), None);
    }

    fn resp(status: Option<u16>, headers: &[(&str, &str)], body: &str) -> UpstreamResponse {
        UpstreamResponse { status, headers: headers.iter().map(|(k, v)| (k.to_lowercase(), v.to_string())).collect(), body: body.as_bytes().to_vec() }
    }

    #[test]
    fn classification_order_and_reasons() {
        let c = |r: UpstreamResponse, a: bool| classify(&r, a);
        assert_eq!(c(resp(None, &[], ""), false), Some("unreachable"));
        assert_eq!(c(resp(Some(403), &[], "{}"), true), Some("access_refused"));
        assert_eq!(c(resp(Some(403), &[], "{}"), false), None);
        assert_eq!(c(resp(Some(302), &[("Location", "https://t.cloudflareaccess.com/x")], ""), false), Some("access_required"));
        assert_eq!(c(resp(Some(302), &[("Location", "https://elsewhere/")], ""), false), Some("unexpected"));
        assert_eq!(c(resp(Some(200), &[("Content-Type", "text/html")], "<p>"), false), Some("access_required"));
        assert_eq!(c(resp(Some(200), &[], "  <!DOCTYPE html><html>"), false), Some("access_required"));
        assert_eq!(c(resp(Some(401), &[], r#"{"detail":"unauthorized"}"#), false), Some("unauthorized"));
        assert_eq!(c(resp(Some(404), &[], r#"{"detail":"remote disabled"}"#), false), Some("remote_disabled"));
        assert_eq!(c(resp(Some(404), &[], r#"{"error":"remote disabled"}"#), false), Some("remote_disabled"));
        assert_eq!(c(resp(Some(404), &[], r#"{"error":"unknown session"}"#), false), None);
        assert_eq!(c(resp(Some(503), &[], "{}"), false), Some("unexpected"));
        assert_eq!(c(resp(Some(200), &[], r#"{"ok":1}"#), false), None);
    }

    #[test]
    fn page_frame_validation() {
        let t = |s: &str| page_frame(&UpFrame::Text(s.to_string()));
        assert_eq!(t(r#"{"type":"replay_start","reset":true,"truncated":false,"cols":80,"rows":24}"#), PageVerdict::Send(json!({"type":"replay_start","reset":true,"truncated":false})));
        assert_eq!(t(r#"{"type":"replay_start"}"#), PageVerdict::Send(json!({"type":"replay_start","reset":false,"truncated":false})));
        assert_eq!(t(r#"{"type":"replay_start","reset":"yes"}"#), PageVerdict::Bad("replay_start fields"));
        assert_eq!(t(r#"{"type":"output","seq":3,"data":"hi"}"#), PageVerdict::Send(json!({"type":"output","seq":3,"data":"hi"})));
        assert_eq!(t(r#"{"type":"output","seq":-1,"data":"hi"}"#), PageVerdict::Bad("output fields"));
        assert_eq!(t(r#"{"type":"output","seq":true,"data":"hi"}"#), PageVerdict::Bad("output fields"));
        assert_eq!(t(r#"{"type":"output","seq":1,"data":5}"#), PageVerdict::Bad("output fields"));
        assert_eq!(t(r#"{"type":"replay_end","seq":9}"#), PageVerdict::Send(json!({"type":"replay_end","seq":9})));
        assert_eq!(t(r#"{"type":"ended"}"#), PageVerdict::Ended);
        assert_eq!(t(r#"{"type":"pong"}"#), PageVerdict::Skip);
        assert_eq!(t(r#"{"type":"resize","cols":120,"rows":30}"#), PageVerdict::Send(json!({"type":"resize","cols":120,"rows":30})));
        assert_eq!(t(r#"{"type":"resize","cols":0,"rows":30}"#), PageVerdict::Skip);
        assert_eq!(t(r#"{"type":"resize","cols":1001,"rows":30}"#), PageVerdict::Skip);
        assert_eq!(t(r#"{"type":"resize","cols":"x","rows":30}"#), PageVerdict::Bad("resize fields"));
        assert_eq!(t(r#"{"type":"surprise"}"#), PageVerdict::Bad("unknown type"));
        assert_eq!(t("not json"), PageVerdict::Bad("not JSON"));
        assert_eq!(t("[1]"), PageVerdict::Bad("not an object"));
        assert_eq!(page_frame(&UpFrame::Binary), PageVerdict::Bad("not text"));
        assert_eq!(t(&"x".repeat(MAX_UPSTREAM_FRAME + 1)), PageVerdict::Bad("oversize"));
    }

    #[test]
    fn access_parsing_is_both_or_neither() {
        let p = |v: Value| parse_access(v.as_object().unwrap());
        assert_eq!(p(json!({})), (true, None));
        assert_eq!(p(json!({"cf_client_id": null, "cf_client_secret": ""})), (true, None));
        assert_eq!(p(json!({"cf_client_id": "a", "cf_client_secret": "b"})), (true, Some(("a".into(), "b".into()))));
        assert_eq!(p(json!({"cf_client_id": " a ", "cf_client_secret": " b "})), (true, Some(("a".into(), "b".into()))));
        assert_eq!(p(json!({"cf_client_id": "a"})), (false, None));
        assert_eq!(p(json!({"cf_client_secret": "b"})), (false, None));
        assert_eq!(p(json!({"cf_client_id": "a\r\nX: y", "cf_client_secret": "b"})), (false, None));
        assert_eq!(p(json!({"cf_client_id": 1, "cf_client_secret": "b"})), (false, None));
    }

    #[test]
    fn ws_url_quotes_and_swaps_scheme() {
        let mut p = Peer { id: "p".into(), label: "l".into(), url: "https://h.example.com".into(), added_at: String::new(), device_id: None };
        assert_eq!(ws_url(&p, "a b", None), "wss://h.example.com/remote/v1/sessions/a%20b/stream");
        p.url = "http://192.168.1.2:8421".into();
        assert_eq!(ws_url(&p, "s1", Some(7)), "ws://192.168.1.2:8421/remote/v1/sessions/s1/stream?after=7");
    }

    #[test]
    fn relabel_rule_ignores_spaces_and_punctuation() {
        assert!(named_after_this_machine("Studio Laptop", "Desk", "Studio-Laptop"));
        assert!(!named_after_this_machine("Studio Laptop", "Studio laptop", "Studio-Laptop"));
        assert!(!named_after_this_machine("Other", "Desk", "Studio-Laptop"));
        assert!(!named_after_this_machine("Studio", "Desk", ""));
    }

    // -------------------------------------------------------------- route tests

    type Calls = Arc<Mutex<Vec<(String, String, Headers, Option<Vec<u8>>)>>>;

    type Handler = Box<dyn Fn(&str, &str) -> UpstreamResponse + Send + Sync>;

    struct FakeHttp {
        calls: Calls,
        handler: Handler,
    }

    impl PeerHttp for FakeHttp {
        fn call(&self, method: &str, url: &str, headers: Headers, body: Option<Vec<u8>>) -> BoxFuture<'static, UpstreamResponse> {
            self.calls.lock().unwrap().push((method.into(), url.into(), headers, body));
            let r = (self.handler)(method, url);
            Box::pin(async move { r })
        }
    }

    struct NoWs;
    impl PeerWs for NoWs {
        fn connect(&self, _url: &str, _headers: Headers) -> BoxFuture<'static, Result<UpstreamConn, String>> {
            Box::pin(async { Err("io".to_string()) })
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        svc: Arc<PeerService>,
        calls: Calls,
    }

    fn rig(handler: impl Fn(&str, &str) -> UpstreamResponse + Send + Sync + 'static) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let http = Arc::new(FakeHttp { calls: calls.clone(), handler: Box::new(handler) });
        let svc = PeerService::with_clients(core, dir.path(), http, Arc::new(NoWs));
        Rig { dir, svc, calls }
    }

    fn json_resp(status: u16, v: Value) -> UpstreamResponse {
        UpstreamResponse { status: Some(status), headers: HashMap::from([("content-type".to_string(), "application/json".to_string())]), body: v.to_string().into_bytes() }
    }

    async fn call(svc: &Arc<PeerService>, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path).header("host", "127.0.0.1:8520");
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = router(svc.clone()).oneshot(b.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn pair_ok() -> UpstreamResponse {
        json_resp(200, json!({"device_id": "dv_1", "token": "PEER-TOKEN-XYZ", "protocol": 1, "app_version": "1", "machine_name": "Desk-PC"}))
    }

    async fn pair_one(r: &Rig) -> String {
        let (s, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "ABCD-EFGH"}))).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b["peer"]["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn pairing_success_stores_the_token_out_of_band_and_never_returns_it() {
        let r = rig(|_, _| pair_ok());
        let (s, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": " abcd-efgh "}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["peer"]["label"], "Desk-PC", "label defaults to the peer's machine name");
        assert_eq!(b["peer"]["access_token_set"], false);
        assert!(!b.to_string().contains("PEER-TOKEN-XYZ"));
        let id = b["peer"]["id"].as_str().unwrap();
        assert_eq!(id.len(), 12);
        // Secrets are in config.json, never in the metadata file or settings.json.
        let config = std::fs::read_to_string(r.dir.path().join("config.json")).unwrap();
        assert!(config.contains("PEER-TOKEN-XYZ"));
        let meta = std::fs::read_to_string(r.dir.path().join("remote_peers.json")).unwrap();
        assert!(!meta.contains("PEER-TOKEN-XYZ"));
        assert!(!std::fs::read_to_string(r.dir.path().join("settings.json")).unwrap_or_default().contains("PEER-TOKEN-XYZ"));
        // The pairing call carried this machine's device name and trimmed code, no bearer.
        {
            let calls = r.calls.lock().unwrap();
            let (m, url, headers, body) = &calls[0];
            assert_eq!((m.as_str(), url.as_str()), ("POST", "https://studio.example.com/remote/v1/pair"));
            assert!(!headers.iter().any(|(k, _)| k == "Authorization"));
            let sent: Value = serde_json::from_slice(body.as_ref().unwrap()).unwrap();
            assert_eq!(sent["code"], "abcd-efgh");
            assert!(sent["device_name"].as_str().unwrap().starts_with("Plexar Studio"));
        }
        // Listing has no token either.
        let (_, list) = call(&r.svc, "GET", "/api/peers", None).await;
        assert_eq!(list["peers"].as_array().unwrap().len(), 1);
        assert!(!list.to_string().contains("PEER-TOKEN-XYZ"));
    }

    #[tokio::test]
    async fn a_refused_code_is_400_and_stores_nothing() {
        let r = rig(|_, _| json_resp(400, json!({"error": "invalid or expired code"})));
        let (s, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "NOPE"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"], "invalid or expired code");
        assert!(!r.dir.path().join("remote_peers.json").exists());
        assert!(!r.dir.path().join("config.json").exists());
    }

    #[tokio::test]
    async fn add_validation_makes_no_request() {
        let r = rig(|_, _| pair_ok());
        for (body, msg) in [
            (json!({"url": "http://studio.example.com", "code": "X"}), "url must be https"),
            (json!({"url": "https://studio.example.com", "code": " "}), "code must not be empty"),
            (json!({"url": "https://studio.example.com", "code": "X", "cf_client_id": "a"}), "cf_client_id and cf_client_secret must be given together"),
        ] {
            let (s, b) = call(&r.svc, "POST", "/api/peers", Some(body)).await;
            assert_eq!(s, StatusCode::BAD_REQUEST);
            assert!(b["error"].as_str().unwrap().starts_with(msg), "{b}");
        }
        assert!(r.calls.lock().unwrap().is_empty(), "nothing left this machine");
    }

    #[tokio::test]
    async fn delete_peer_forgets_the_token_and_the_access_secret() {
        let r = rig(|_, _| pair_ok());
        let (s, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "X", "cf_client_id": "cid", "cf_client_secret": "csecret"}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["peer"]["access_token_set"], true);
        let id = b["peer"]["id"].as_str().unwrap().to_string();
        let (s, b) = call(&r.svc, "DELETE", &format!("/api/peers/{id}"), None).await;
        assert_eq!((s, b), (StatusCode::OK, json!({"removed": true})));
        let config = std::fs::read_to_string(r.dir.path().join("config.json")).unwrap();
        assert!(!config.contains("PEER-TOKEN-XYZ") && !config.contains("csecret"), "{config}");
        let (s, _) = call(&r.svc, "DELETE", &format!("/api/peers/{id}"), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn access_headers_ride_pairing_and_proxy_and_are_absent_when_unset() {
        let r = rig(|_, url| if url.ends_with("/pair") { pair_ok() } else { json_resp(200, json!({"sessions": []})) });
        let (_, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "X", "cf_client_id": "cid", "cf_client_secret": "csecret"}))).await;
        let id = b["peer"]["id"].as_str().unwrap().to_string();
        call(&r.svc, "GET", &format!("/api/peers/{id}/sessions"), None).await;
        {
            let calls = r.calls.lock().unwrap();
            for (_, _, headers, _) in calls.iter() {
                assert!(headers.contains(&("CF-Access-Client-Id".into(), "cid".into())), "{headers:?}");
                assert!(headers.contains(&("CF-Access-Client-Secret".into(), "csecret".into())));
            }
            let proxied = &calls[1].2;
            assert!(proxied.contains(&("Authorization".into(), "Bearer PEER-TOKEN-XYZ".into())));
            assert!(proxied.contains(&("User-Agent".into(), USER_AGENT.into())));
        }
        // Clearing removes them.
        let (s, b) = call(&r.svc, "PUT", &format!("/api/peers/{id}/access"), Some(json!({}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["peer"]["access_token_set"], false);
        r.calls.lock().unwrap().clear();
        call(&r.svc, "GET", &format!("/api/peers/{id}/sessions"), None).await;
        assert!(!r.calls.lock().unwrap()[0].2.iter().any(|(k, _)| k.starts_with("CF-Access")));
        // And set again.
        let (_, b) = call(&r.svc, "PUT", &format!("/api/peers/{id}/access"), Some(json!({"cf_client_id": "n", "cf_client_secret": "m"}))).await;
        assert_eq!(b["peer"]["access_token_set"], true);
        let (s, _) = call(&r.svc, "PUT", "/api/peers/nope/access", Some(json!({}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call(&r.svc, "PUT", &format!("/api/peers/{id}/access"), Some(json!({"cf_client_id": "only"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_403_with_a_service_token_is_access_refused_not_a_generic_error() {
        let r = rig(|_, url| if url.ends_with("/pair") { pair_ok() } else { json_resp(403, json!({})) });
        let (_, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "X", "cf_client_id": "cid", "cf_client_secret": "csecret"}))).await;
        let id = b["peer"]["id"].as_str().unwrap().to_string();
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/sessions"), None).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert_eq!(b["reason"], "access_refused");
        let (_, st) = call(&r.svc, "GET", &format!("/api/peers/{id}/status"), None).await;
        assert_eq!(st, json!({"reachable": true, "authorized": false, "reason": "access_refused"}));
    }

    #[tokio::test]
    async fn status_split_never_collapses_the_three_failure_shapes() {
        for (resp, expected) in [
            (UpstreamResponse::unreachable(), json!({"reachable": false, "authorized": null, "reason": "unreachable"})),
            (json_resp(401, json!({"detail": "unauthorized"})), json!({"reachable": true, "authorized": false, "reason": "unauthorized"})),
            (resp(Some(302), &[("Location", "https://x.cloudflareaccess.com/")], ""), json!({"reachable": true, "authorized": false, "reason": "access_required"})),
            (json_resp(404, json!({"detail": "remote disabled"})), json!({"reachable": true, "authorized": null, "reason": "remote_disabled"})),
            (json_resp(503, json!({})), json!({"reachable": true, "authorized": null, "reason": "unexpected"})),
            (json_resp(200, json!([1])), json!({"reachable": true, "authorized": null, "reason": "unexpected"})),
        ] {
            let hello = Arc::new(Mutex::new(resp));
            let h = hello.clone();
            let r = rig(move |_, url| if url.ends_with("/pair") { pair_ok() } else { h.lock().unwrap().clone() });
            let id = pair_one(&r).await;
            let (s, st) = call(&r.svc, "GET", &format!("/api/peers/{id}/status"), None).await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(st, expected);
        }
        let r = rig(|_, _| pair_ok());
        let (_, st) = call(&r.svc, "GET", "/api/peers/ghost/status", None).await;
        assert_eq!(st, json!({"reachable": false, "authorized": null, "reason": "unknown_peer"}));
    }

    #[tokio::test]
    async fn status_success_carries_machine_name_and_relabels_a_host_named_peer_once() {
        let here = local_machine_name();
        if alnum_key(&here).is_empty() {
            return;
        }
        let r = rig(|_, url| {
            if url.ends_with("/pair") {
                json_resp(200, json!({"device_id": "d", "token": "T", "machine_name": ""}))
            } else {
                json_resp(200, json!({"protocol": 1, "machine_name": "Desk-PC"}))
            }
        });
        // Pair with the label the OLD behaviour produced: this machine's own hostname.
        let (_, b) = call(&r.svc, "POST", "/api/peers", Some(json!({"url": "https://studio.example.com", "code": "X", "label": here}))).await;
        let id = b["peer"]["id"].as_str().unwrap().to_string();
        let (_, st) = call(&r.svc, "GET", &format!("/api/peers/{id}/status"), None).await;
        assert_eq!(st["machine_name"], "Desk-PC");
        assert_eq!(st["relabelled"], true);
        let (_, st) = call(&r.svc, "GET", &format!("/api/peers/{id}/status"), None).await;
        assert_eq!(st["relabelled"], false, "only once");
        let (_, list) = call(&r.svc, "GET", "/api/peers", None).await;
        assert_eq!(list["peers"][0]["label"], "Desk-PC");
    }

    #[tokio::test]
    async fn a_proxied_401_is_401_not_unreachable_and_other_answers_pass_through() {
        let r = rig(|m, url| {
            if url.ends_with("/pair") {
                pair_ok()
            } else if url.contains("/subagents") {
                json_resp(401, json!({"detail": "unauthorized"}))
            } else if m == "POST" {
                json_resp(201, json!({"session": {"id": "s1"}}))
            } else if url.ends_with("/catalog") {
                json_resp(200, json!("not an object"))
            } else {
                json_resp(404, json!({"error": "unknown session"}))
            }
        });
        let id = pair_one(&r).await;
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/subagents"), None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(b, json!({"error": "peer refused this Studio's token; pair again", "reason": "unauthorized"}));
        let (s, b) = call(&r.svc, "POST", &format!("/api/peers/{id}/sessions"), Some(json!({"workdir": "/w"}))).await;
        assert_eq!((s, b["session"]["id"].as_str()), (StatusCode::CREATED, Some("s1")));
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/catalog"), None).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert_eq!(b["reason"], "unexpected");
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/workdirs"), None).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("unknown session")), "the peer's own status and body");
    }

    #[tokio::test]
    async fn create_passes_only_contract_fields_and_quotes_ids() {
        let r = rig(|_, url| if url.ends_with("/pair") { pair_ok() } else { json_resp(200, json!({"closed": true})) });
        let id = pair_one(&r).await;
        r.calls.lock().unwrap().clear();
        call(&r.svc, "POST", &format!("/api/peers/{id}/sessions"), Some(json!({"workdir": "/w", "harness": "codex", "bypass": true, "evil": "x", "parent_id": "p", "name": "n"}))).await;
        {
            let calls = r.calls.lock().unwrap();
            let sent: Value = serde_json::from_slice(calls[0].3.as_ref().unwrap()).unwrap();
            assert_eq!(sent, json!({"workdir": "/w", "harness": "codex", "bypass": true, "name": "n"}));
        }
        call(&r.svc, "DELETE", &format!("/api/peers/{id}/sessions/a%2Fb"), None).await;
        assert!(r.calls.lock().unwrap().last().unwrap().1.ends_with("/remote/v1/sessions/a%2Fb"));
        r.calls.lock().unwrap().clear();
        let (s, b) = call(&r.svc, "DELETE", &format!("/api/peers/{id}/sessions/.."), None).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("unknown session")));
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/sessions/s1/subagents/.."), None).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("unknown agent")));
        assert!(r.calls.lock().unwrap().is_empty(), "dot segments are refused before any url exists");
        call(&r.svc, "GET", &format!("/api/peers/{id}/browse?path=C%3A%5CCode%20x"), None).await;
        assert!(r.calls.lock().unwrap()[0].1.ends_with("/remote/v1/browse?path=C%3A%5CCode+x"));
    }

    #[tokio::test]
    async fn unknown_peer_is_404_and_no_stored_token_is_401() {
        let r = rig(|_, _| pair_ok());
        let (s, b) = call(&r.svc, "GET", "/api/peers/ghost/sessions", None).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::NOT_FOUND, Some("unknown peer")));
        // A listed peer whose token is gone.
        let id = pair_one(&r).await;
        std::fs::write(r.dir.path().join("config.json"), "{}").unwrap();
        let (s, b) = call(&r.svc, "GET", &format!("/api/peers/{id}/sessions"), None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(b["error"], "no token stored for this peer; pair again");
        assert_eq!(b["reason"], "unauthorized");
    }

    #[tokio::test]
    async fn rename_validates_and_404s() {
        let r = rig(|_, _| pair_ok());
        let id = pair_one(&r).await;
        let (s, b) = call(&r.svc, "PUT", &format!("/api/peers/{id}"), Some(json!({"label": "  New name  "}))).await;
        assert_eq!((s, b["peer"]["label"].as_str()), (StatusCode::OK, Some("New name")));
        let (s, b) = call(&r.svc, "PUT", &format!("/api/peers/{id}"), Some(json!({"label": " "}))).await;
        assert_eq!((s, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("label must be 1 to 60 characters")));
        let (s, _) = call(&r.svc, "PUT", "/api/peers/ghost", Some(json!({"label": "x"}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_peers_routes_keep_the_origin_guard() {
        let r = rig(|_, _| pair_ok());
        let req = Request::builder().method("GET").uri("/api/peers").header("host", "studio.example.com").body(Body::empty()).unwrap();
        let resp = router(r.svc.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let req = Request::builder().method("GET").uri("/api/peers").header("host", "127.0.0.1:8520").header("origin", "https://evil.example").body(Body::empty()).unwrap();
        let resp = router(r.svc.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn input_retry_reuses_one_request_id_and_a_401_is_not_retried() {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let r = rig(move |_, url| {
            if url.ends_with("/pair") {
                return pair_ok();
            }
            if n2.fetch_add(1, Ordering::SeqCst) < 2 { UpstreamResponse::unreachable() } else { json_resp(200, json!({"accepted": true})) }
        });
        let id = pair_one(&r).await;
        let peer = r.svc.store.get(&id).unwrap();
        r.calls.lock().unwrap().clear();
        assert!(r.svc.send_input(&peer, "T", "s1", "hello", None, None).await);
        let calls = r.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        let ids: Vec<String> = calls.iter().map(|c| serde_json::from_slice::<Value>(c.3.as_ref().unwrap()).unwrap()["request_id"].as_str().unwrap().to_string()).collect();
        assert!(ids.iter().all(|i| i == &ids[0]) && ids[0].len() == 24, "{ids:?}");
        let sent: Value = serde_json::from_slice(calls[0].3.as_ref().unwrap()).unwrap();
        assert_eq!((sent["text"].as_str(), sent["submit"].as_bool()), (Some("hello"), Some(false)));
        // 401: one attempt only.
        let r = rig(|_, url| if url.ends_with("/pair") { pair_ok() } else { json_resp(401, json!({"detail": "unauthorized"})) });
        let id = pair_one(&r).await;
        let peer = r.svc.store.get(&id).unwrap();
        r.calls.lock().unwrap().clear();
        assert!(!r.svc.send_input(&peer, "T", "s1", "x", None, None).await);
        assert_eq!(r.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resize_is_true_only_on_resized_true() {
        let r = rig(|_, url| if url.ends_with("/pair") { pair_ok() } else if url.contains("/s-ok/") { json_resp(200, json!({"resized": true})) } else { json_resp(404, json!({"error": "unknown session"})) });
        let id = pair_one(&r).await;
        let peer = r.svc.store.get(&id).unwrap();
        assert!(r.svc.send_resize(&peer, "T", "s-ok", &json!(80), &json!(24), None).await);
        assert!(!r.svc.send_resize(&peer, "T", "s-old", &json!(80), &json!(24), None).await);
    }

    #[test]
    fn config_json_writers_share_one_lock() {
        // Tunnel token + peer tokens written from many threads: nothing is lost.
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
        let store = Arc::new(PeerStore::new(core.clone(), dir.path()));
        let mut handles = Vec::new();
        for i in 0..8 {
            let (s, c) = (store.clone(), core.clone());
            handles.push(std::thread::spawn(move || {
                s.add(&format!("p{i}"), "https://x.example.com", &format!("tok{i}"), None, None).unwrap();
                c.settings.update_config(|d| {
                    d.insert(format!("other{i}"), json!(i));
                }).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let cfg = core.settings.read_config();
        assert_eq!(cfg.get(TOKEN_FIELD).unwrap().as_object().unwrap().len(), 8);
        assert_eq!((0..8).filter(|i| cfg.contains_key(&format!("other{i}"))).count(), 8);
        assert_eq!(store.list().len(), 8);
    }

    // -------------------------------------------------------------- the real clients, against a local server

    async fn local_server(app: Router) -> u16 {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        port
    }

    #[tokio::test]
    async fn the_real_http_client_never_follows_a_redirect_ignores_proxies_and_reports_unreachable() {
        use axum::routing::get as aget;
        let app = Router::new()
            .route("/redir", aget(|| async { (StatusCode::FOUND, [("location", "https://evil.example/")], "") }))
            .route("/echo", aget(|h: HeaderMap| async move {
                Json(json!({"auth": h.get("authorization").and_then(|v| v.to_str().ok()), "ua": h.get("user-agent").and_then(|v| v.to_str().ok()), "cf": h.get("cf-access-client-id").and_then(|v| v.to_str().ok())}))
            }))
            .route("/big", aget(|| async { vec![b'x'; BODY_CAP + 1000] }));
        let port = local_server(app).await;
        // A proxy in the environment would see the bearer: the client must not use it.
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:1");
        std::env::set_var("http_proxy", "http://127.0.0.1:1");
        let client = ReqwestPeerHttp::new();
        // The environment is read when a client is BUILT; restore it at once so
        // concurrently running tests' clients never see the dead proxy.
        std::env::remove_var("HTTP_PROXY");
        std::env::remove_var("http_proxy");
        let r = client.call("GET", &format!("http://127.0.0.1:{port}/redir"), vec![], None).await;
        assert_eq!(r.status, Some(302), "a 3xx is reported, never followed");
        assert_eq!(classify(&r, false), Some("unexpected"));
        let r = client
            .call("GET", &format!("http://127.0.0.1:{port}/echo"), vec![("Authorization".into(), "Bearer T".into()), ("User-Agent".into(), USER_AGENT.into()), ("CF-Access-Client-Id".into(), "cid".into())], None)
            .await;
        assert_eq!(r.status, Some(200), "the environment proxy was ignored");
        assert_eq!(r.json().unwrap(), json!({"auth": "Bearer T", "ua": USER_AGENT, "cf": "cid"}));
        let r = client.call("GET", &format!("http://127.0.0.1:{port}/big"), vec![], None).await;
        assert_eq!(r.body.len(), BODY_CAP, "the body is capped");
        let dead = free_port_unused();
        let r = client.call("GET", &format!("http://127.0.0.1:{dead}/x"), vec![], None).await;
        assert_eq!(r.status, None);
        assert_eq!(classify(&r, false), Some("unreachable"));
    }

    fn free_port_unused() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn the_real_ws_connector_carries_headers_frames_both_ways_and_ends_on_close() {
        use axum::routing::get as aget;
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let app = Router::new().route(
            "/remote/v1/sessions/{id}/stream",
            aget(move |ws: WebSocketUpgrade, h: HeaderMap| {
                let s2 = s2.clone();
                async move {
                    for k in ["authorization", "user-agent", "cf-access-client-id"] {
                        if let Some(v) = h.get(k).and_then(|v| v.to_str().ok()) {
                            s2.lock().unwrap().push((k.to_string(), v.to_string()));
                        }
                    }
                    ws.on_upgrade(|mut sock: WebSocket| async move {
                        let _ = sock.send(Message::Text(r#"{"type":"replay_end","seq":1}"#.into())).await;
                        let _ = sock.send(Message::Binary(vec![1, 2, 3].into())).await;
                        if let Some(Ok(Message::Text(t))) = sock.recv().await {
                            let _ = sock.send(Message::Text(format!("echo:{t}").into())).await;
                        }
                        let _ = sock.send(Message::Close(None)).await;
                    })
                }
            }),
        );
        let port = local_server(app).await;
        let conn = TungsteniteConnector
            .connect(&format!("ws://127.0.0.1:{port}/remote/v1/sessions/s1/stream"), vec![("Authorization".into(), "Bearer T".into()), ("CF-Access-Client-Id".into(), "cid".into())])
            .await
            .unwrap();
        let UpstreamConn { mut incoming, outgoing } = conn;
        assert!(matches!(incoming.recv().await, Some(UpFrame::Text(t)) if t.contains("replay_end")));
        assert!(matches!(incoming.recv().await, Some(UpFrame::Binary)));
        outgoing.send("ping-me".into()).unwrap();
        assert!(matches!(incoming.recv().await, Some(UpFrame::Text(t)) if t == "echo:ping-me"));
        assert!(incoming.recv().await.is_none(), "a peer close ends the stream");
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains(&("authorization".into(), "Bearer T".into())));
        assert!(seen.contains(&("user-agent".into(), USER_AGENT.into())));
        assert!(seen.contains(&("cf-access-client-id".into(), "cid".into())));
        // A redirect is NOT followed: the handshake fails, with the kind (never the text) reported.
        let app = Router::new().route("/remote/v1/sessions/{id}/stream", aget(|| async { (StatusCode::FOUND, [("location", "wss://evil.example/")], "") }));
        let port = local_server(app).await;
        let err = TungsteniteConnector.connect(&format!("ws://127.0.0.1:{port}/remote/v1/sessions/s1/stream"), vec![("Authorization".into(), "Bearer SECRET".into())]).await.err().unwrap();
        assert_eq!(err, "http");
        assert!(!err.contains("SECRET"));
        // Nothing listening: a plain failure kind.
        let dead = free_port_unused();
        assert_eq!(TungsteniteConnector.connect(&format!("ws://127.0.0.1:{dead}/x"), vec![]).await.err().unwrap(), "io");
    }

    // -------------------------------------------------------------- WS bridge (real sockets)

    struct FakeWs {
        /// What the "peer" sends, and what the bridge sent to it.
        feed: Mutex<Option<mpsc::Receiver<UpFrame>>>,
        sent: Arc<Mutex<Vec<String>>>,
        urls: Arc<Mutex<Vec<(String, Headers)>>>,
    }

    impl PeerWs for FakeWs {
        fn connect(&self, url: &str, headers: Headers) -> BoxFuture<'static, Result<UpstreamConn, String>> {
            self.urls.lock().unwrap().push((url.to_string(), headers));
            let incoming = self.feed.lock().unwrap().take();
            let sent = self.sent.clone();
            Box::pin(async move {
                let Some(incoming) = incoming else { return Err("io".to_string()) };
                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                tokio::spawn(async move {
                    while let Some(t) = out_rx.recv().await {
                        sent.lock().unwrap().push(t);
                    }
                });
                Ok(UpstreamConn { incoming, outgoing: out_tx })
            })
        }
    }

    struct WsRig {
        port: u16,
        feed: mpsc::Sender<UpFrame>,
        sent: Arc<Mutex<Vec<String>>>,
        urls: Arc<Mutex<Vec<(String, Headers)>>>,
        calls: Calls,
        peer_id: String,
        _dir: tempfile::TempDir,
    }

    async fn ws_rig(http: impl Fn(&str, &str) -> UpstreamResponse + Send + Sync + 'static) -> WsRig {
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let (feed_tx, feed_rx) = mpsc::channel(64);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let urls = Arc::new(Mutex::new(Vec::new()));
        let ws = Arc::new(FakeWs { feed: Mutex::new(Some(feed_rx)), sent: sent.clone(), urls: urls.clone() });
        let svc = PeerService::with_clients(core, dir.path(), Arc::new(FakeHttp { calls: calls.clone(), handler: Box::new(http) }), ws);
        let peer = svc.store.add("Desk", "https://studio.example.com", "PEER-TOKEN-XYZ", None, Some(("cid".into(), "csecret".into()))).unwrap();
        let app = router(svc);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        WsRig { port, feed: feed_tx, sent, urls, calls, peer_id: peer.id, _dir: dir }
    }

    async fn ws_connect(port: u16, path: &str, origin: Option<&str>) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, tokio_tungstenite::tungstenite::Error> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://127.0.0.1:{port}{path}").into_client_request().unwrap();
        if let Some(o) = origin {
            req.headers_mut().insert("origin", o.parse().unwrap());
        }
        tokio_tungstenite::connect_async(req).await.map(|(s, _)| s)
    }

    async fn next_text<S>(s: &mut S) -> String
    where
        S: futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), s.next()).await.expect("timed out waiting for a frame") {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) => return t.to_string(),
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None | Some(Err(_)) => return "<closed>".to_string(),
                Some(Ok(_)) => continue,
            }
        }
    }

    #[tokio::test]
    async fn ws_refuses_a_foreign_origin_a_missing_origin_and_an_unknown_peer_identically() {
        let r = ws_rig(|_, _| UpstreamResponse::unreachable()).await;
        let good = format!("/ws/peer/{}/s1", r.peer_id);
        for (path, origin) in [(good.as_str(), Some("https://evil.example")), (good.as_str(), None), ("/ws/peer/ghost/s1", Some("http://localhost:8520")), ("/ws/peer/ghost/..", Some("http://localhost:8520"))] {
            let err = ws_connect(r.port, path, origin).await.err().unwrap_or_else(|| panic!("{path} {origin:?} must be refused"));
            match err {
                tokio_tungstenite::tungstenite::Error::Http(resp) => assert_eq!(resp.status(), 403, "{path}"),
                other => panic!("expected an HTTP 403 handshake refusal, got {other:?}"),
            }
        }
        assert!(r.urls.lock().unwrap().is_empty(), "no upstream connection was attempted");
        // A dot-segment SESSION on a REAL peer is the same refusal.
        let err = ws_connect(r.port, &format!("/ws/peer/{}/..", r.peer_id), Some("http://localhost:8520")).await.err().unwrap();
        assert!(matches!(err, tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == 403));
    }

    #[tokio::test]
    async fn ws_frame_round_trip_input_resize_and_ended() {
        let r = ws_rig(|_, url| {
            if url.ends_with("/resize") { json_resp(200, json!({"resized": true})) } else { json_resp(200, json!({"accepted": true})) }
        })
        .await;
        let mut ws = ws_connect(r.port, &format!("/ws/peer/{}/sess%201?after=7", r.peer_id), Some("http://localhost:8520")).await.unwrap();
        // The upstream URL and credentials.
        {
            let urls = r.urls.lock().unwrap();
            assert_eq!(urls[0].0, "wss://studio.example.com/remote/v1/sessions/sess%201/stream?after=7");
            assert!(urls[0].1.contains(&("Authorization".into(), "Bearer PEER-TOKEN-XYZ".into())));
            assert!(urls[0].1.contains(&("CF-Access-Client-Id".into(), "cid".into())));
        }
        r.feed.send(UpFrame::Text(r#"{"type":"replay_start","reset":true,"truncated":false,"cols":80,"rows":24}"#.into())).await.unwrap();
        r.feed.send(UpFrame::Text(r#"{"type":"output","seq":1,"data":"hello"}"#.into())).await.unwrap();
        r.feed.send(UpFrame::Text(r#"{"type":"pong"}"#.into())).await.unwrap();
        r.feed.send(UpFrame::Text(r#"{"type":"replay_end","seq":1}"#.into())).await.unwrap();
        assert_eq!(next_text(&mut ws).await, r#"{"type":"replay_start","reset":true,"truncated":false}"#);
        assert_eq!(next_text(&mut ws).await, r#"{"type":"output","seq":1,"data":"hello"}"#);
        assert_eq!(next_text(&mut ws).await, r#"{"type":"replay_end","seq":1}"#);
        // Keystrokes in order, then a resize, all through the REST input/resize routes.
        ws.send(tokio_tungstenite::tungstenite::Message::Text("ls".into())).await.unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"pong"}"#.into())).await.unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"resize","cols":100,"rows":40}"#.into())).await.unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"nope":1}"#.into())).await.unwrap();
        for _ in 0..100 {
            if r.calls.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let calls = r.calls.lock().unwrap();
            let seen: Vec<(String, String)> = calls
                .iter()
                .map(|c| {
                    let b: Value = serde_json::from_slice(c.3.as_ref().unwrap()).unwrap();
                    (c.1.rsplit('/').next().unwrap().to_string(), b.get("text").and_then(Value::as_str).unwrap_or("").to_string())
                })
                .collect();
            assert_eq!(seen, vec![("input".into(), "ls".into()), ("resize".into(), String::new()), ("input".into(), r#"{"nope":1}"#.into())]);
        }
        // The session ends: the page gets the banner text and the bridge closes.
        r.feed.send(UpFrame::Text(r#"{"type":"ended"}"#.into())).await.unwrap();
        assert_eq!(next_text(&mut ws).await, "\r\n\x1b[33m[Session ended]\x1b[0m\r\n");
        assert_eq!(next_text(&mut ws).await, "<closed>");
    }

    #[tokio::test]
    async fn ws_a_failed_resize_degrades_to_resize_failed() {
        let r = ws_rig(|_, url| if url.ends_with("/resize") { json_resp(404, json!({"error": "unknown"})) } else { json_resp(200, json!({"accepted": true})) }).await;
        let mut ws = ws_connect(r.port, &format!("/ws/peer/{}/s1", r.peer_id), Some("http://localhost:8520")).await.unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"resize","cols":100,"rows":40}"#.into())).await.unwrap();
        assert_eq!(next_text(&mut ws).await, r#"{"type":"resize_failed"}"#);
    }

    #[tokio::test]
    async fn ws_an_invalid_upstream_frame_closes_1011_without_echoing_the_content() {
        let r = ws_rig(|_, _| UpstreamResponse::unreachable()).await;
        let mut ws = ws_connect(r.port, &format!("/ws/peer/{}/s1", r.peer_id), Some("http://localhost:8520")).await.unwrap();
        r.feed.send(UpFrame::Text(r#"{"type":"output","seq":"SECRET-CONTENT"}"#.into())).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(cf)))) => {
                assert_eq!(u16::from(cf.code), 1011);
                assert_eq!(cf.reason.to_string(), "peer sent an invalid frame");
                assert!(!cf.reason.to_string().contains("SECRET"));
            }
            other => panic!("expected a 1011 close, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_an_unreachable_peer_closes_1011_peer_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
        let svc = PeerService::with_clients(core, dir.path(), Arc::new(FakeHttp { calls: Arc::new(Mutex::new(vec![])), handler: Box::new(|_, _| UpstreamResponse::unreachable()) }), Arc::new(NoWs));
        let peer = svc.store.add("Desk", "https://studio.example.com", "T", None, None).unwrap();
        let app = router(svc);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut ws = ws_connect(port, &format!("/ws/peer/{}/s1", peer.id), Some("http://localhost:8520")).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(cf)))) => {
                assert_eq!((u16::from(cf.code), cf.reason.to_string()), (1011, "peer unreachable".to_string()));
            }
            other => panic!("expected close 1011, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_input_backlog_is_bounded_and_announced() {
        // A peer that never answers input: the queue fills, the page is told, 1013.
        let r = ws_rig(|_, _| UpstreamResponse::unreachable()).await;
        let mut ws = ws_connect(r.port, &format!("/ws/peer/{}/s1", r.peer_id), Some("http://localhost:8520")).await.unwrap();
        for i in 0..(INPUT_MAX_ITEMS + 50) {
            if ws.send(tokio_tungstenite::tungstenite::Message::Text(format!("k{i}").into())).await.is_err() {
                break;
            }
        }
        let mut banner = false;
        let mut code = None;
        for _ in 0..(INPUT_MAX_ITEMS + 100) {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) if t.contains("not accepting input") => banner = true,
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(cf))))) => {
                    code = Some((u16::from(cf.code), cf.reason.to_string()));
                    break;
                }
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
        assert!(banner, "the page is told why");
        assert_eq!(code, Some((1013, "input backlog full".to_string())));
        let _ = r.sent.lock().unwrap().len();
    }
}
