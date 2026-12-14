//! Plexar account client (PLAN B1): sign-in, device registry, connect
//! requests and the reconnecting service socket. The contract is
//! remote-service/PROTOCOL.md; the sidecar API is in `routes.rs`.
//!
//! Privacy: keys, signatures and relayed bytes are never logged. With
//! `remote.account.enabled = false` nothing here touches the network: every
//! service call goes through `gate()`, which refuses and counts.
//!
//! B2/B3 (`channel.rs`, `tunnel.rs`) plug the encrypted channel in through
//! [`PairHook`] (`set_hook`) and send ciphertext with [`Account::send_frame`].
//!
//! Wiring (main.rs): `let account = Account::new(data_dir, name);`
//! `background.push(account.start());` and merge `account.router()` into the app;
//! then `tunnel::Tunnel::start(account.clone(), svc.remote.gateway.clone(), svc.remote.peers.clone());`

pub mod channel;
#[cfg(test)]
mod e2e;
pub mod keys;
mod routes;
#[cfg(test)]
mod tests;
pub mod tunnel;
pub mod vault_pipe;

use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

use crate::settings::SettingsStore;
use keys::{signed_string, Keys};

pub use routes::router;

const POLL_EVERY: Duration = Duration::from_secs(1);
const LOGIN_TTL: Duration = Duration::from_secs(600);
const REQUEST_TTL_MS: u64 = 120_000;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Outgoing socket messages queued at most (finding 6); a full queue refuses the send.
const SOCK_QUEUE: usize = 1024;
const LOG: &str = "studio.account";

#[derive(Clone, Serialize, Debug)]
pub struct Peer {
    pub device_id: String,
    pub name: String,
    pub kind: String,
    pub pubkey: String,
}

/// Where B2 plugs in. Called outside any lock.
pub trait PairHook: Send + Sync {
    /// Both sides get this when a connect request is accepted.
    /// `i_asked`: this device sent the connect request (the requester side).
    fn on_accepted(&self, _peer: &Peer, _i_asked: bool) {}
    /// A relay frame from an accepted peer (payload as received).
    fn on_frame(&self, _from_device_id: &str, _payload: &[u8]) {}
    /// This device's user clicked "Codes match" for that peer.
    fn on_confirmed(&self, _peer_device_id: &str, _i_asked: bool) {}
    /// The pair is gone (pair_removed, Cancel, sign-out): tear everything down now.
    fn on_removed(&self, _peer_device_id: &str) {}
}

#[derive(Debug)]
pub struct ApiErr {
    pub status: u16,
    pub error: String,
    pub message: String,
}

impl ApiErr {
    fn new(status: u16, error: &str, message: impl Into<String>) -> ApiErr {
        ApiErr { status, error: error.into(), message: message.into() }
    }
}

struct Incoming {
    request_id: String,
    from: Peer,
    expires_at: u64,
    /// "pending" -> "accepted" (Accept clicked here) -> "confirmed" (Codes match clicked here).
    state: &'static str,
    code: String,
}

struct Outgoing {
    request_id: String,
    to_device_id: String,
    to_name: String,
    code: String,
    state: &'static str,
    created: u64,
}

#[derive(Default)]
struct Inner {
    keys: Option<Keys>,
    signin_gen: u64,
    signing_in: bool,
    online: bool,
    error: Option<String>,
    online_ids: HashSet<String>,
    names: HashMap<String, String>,
    incoming: Vec<Incoming>,
    outgoing: Vec<Outgoing>,
    sock: Option<mpsc::Sender<Message>>,
    last_ts: u64,
}

pub struct Account {
    path: PathBuf,
    settings: SettingsStore,
    device_name: String,
    inner: Mutex<Inner>,
    http: reqwest::Client,
    /// Every attempted service call (HTTP or socket). Tests assert it stays 0 when disabled.
    pub net_calls: AtomicUsize,
    kick: Notify,
    hook: Mutex<Option<Arc<dyn PairHook>>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn peer_of(v: &Value) -> Peer {
    Peer { device_id: s(&v["device_id"]), name: s(&v["name"]), kind: s(&v["kind"]), pubkey: s(&v["pubkey"]) }
}

impl Account {
    pub fn new(data_dir: PathBuf, device_name: String) -> Arc<Account> {
        let path = data_dir.join("account.json");
        let inner = Inner { keys: Keys::load(&path), ..Default::default() };
        Arc::new(Account {
            path,
            settings: SettingsStore::new(&data_dir),
            device_name: if device_name.is_empty() { "Studio".into() } else { device_name },
            inner: Mutex::new(inner),
            http: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("http client"),
            net_calls: AtomicUsize::new(0),
            kick: Notify::new(),
            hook: Mutex::new(None),
        })
    }

    pub fn set_hook(&self, hook: Arc<dyn PairHook>) {
        *self.hook.lock().unwrap() = Some(hook);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enabled(&self) -> bool {
        self.settings.read()["remote"]["account"]["enabled"].as_bool().unwrap_or(false)
    }

    fn service_url(&self) -> String {
        let url = std::env::var("PLEXAR_ACCOUNT_URL")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| s(&self.settings.read()["remote"]["account"]["service_url"]));
        url.trim_end_matches('/').to_string()
    }

    /// The single door to the network: refuses (and stays offline) when disabled.
    fn gate(&self) -> Result<String, ApiErr> {
        if !self.enabled() {
            return Err(ApiErr::new(409, "disabled", "The Plexar account is turned off."));
        }
        self.net_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.service_url())
    }

    fn ids(&self) -> Option<(String, String)> {
        let g = self.lock();
        let st = &g.keys.as_ref()?.stored;
        Some((st.account_id.clone()?, st.device_id.clone()?))
    }

    fn save(&self, g: &Inner) {
        if let Some(k) = &g.keys {
            if let Err(e) = k.save(&self.path) {
                tracing::warn!("could not save account.json: {e}");
            }
        }
    }

    fn sign_headers(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<(&'static str, String)>, ApiErr> {
        let mut g = self.lock();
        let ts = now_ms().max(g.last_ts + 1); // strictly increasing per device
        g.last_ts = ts;
        let k = g.keys.as_ref().ok_or_else(|| ApiErr::new(409, "signed_out", "Not signed in."))?;
        let (Some(a), Some(d)) = (k.stored.account_id.clone(), k.stored.device_id.clone()) else {
            return Err(ApiErr::new(409, "signed_out", "Not signed in."));
        };
        Ok(vec![
            ("X-Plexar-Signature", k.sign(&signed_string(&a, &d, method, path, ts, body))),
            ("X-Plexar-Account", a),
            ("X-Plexar-Device", d),
            ("X-Plexar-Timestamp", ts.to_string()),
        ])
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>, signed: bool) -> Result<Value, ApiErr> {
        let base = self.gate()?;
        let raw = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = self.http.request(method.clone(), format!("{base}{path}"));
        if !raw.is_empty() {
            req = req.header("content-type", "application/json").body(raw.clone());
        }
        if signed {
            for (k, v) in self.sign_headers(method.as_str(), path, raw.as_bytes())? {
                req = req.header(k, v);
            }
        }
        let resp = req.send().await.map_err(|e| ApiErr::new(502, "service_unreachable", e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| ApiErr::new(502, "service_unreachable", e.without_url().to_string()))?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status >= 400 {
            let code = v["error"].as_str().unwrap_or("service_error");
            return Err(ApiErr::new(status, code, v["message"].as_str().unwrap_or(code)));
        }
        Ok(v)
    }

    // ---- API.md ----

    pub fn status(&self) -> Value {
        let enabled = self.enabled();
        let g = self.lock();
        let st = g.keys.as_ref().map(|k| &k.stored);
        let account_id = st.and_then(|s| s.account_id.clone());
        let status = if !enabled {
            "off"
        } else if account_id.is_none() {
            if g.signing_in { "signing_in" } else { "signed_out" }
        } else if g.online {
            "online"
        } else {
            "offline"
        };
        json!({
            "enabled": enabled,
            "status": status,
            "account_id": account_id,
            "device_id": st.and_then(|s| s.device_id.clone()),
            "device_name": self.device_name,
            "error": g.error,
        })
    }

    pub async fn signin(self: &Arc<Self>, provider: &str) -> Result<String, ApiErr> {
        if !self.enabled() {
            return self.gate().map(|_| String::new());
        }
        let pubkey = {
            let mut g = self.lock();
            if g.keys.as_ref().is_some_and(|k| k.stored.account_id.is_some()) {
                return Err(ApiErr::new(409, "signed_in", "Already signed in; sign out first."));
            }
            if g.keys.is_none() {
                g.keys = Some(Keys::generate());
                self.save(&g);
            }
            g.keys.as_ref().unwrap().pubkey()
        };
        let v = self
            .call(Method::POST, "/v1/signin/start", Some(json!({"device_pubkey": pubkey, "device_name": self.device_name, "kind": "computer", "provider": provider})), false)
            .await?;
        let (login_url, poll_id) = (s(&v["login_url"]), s(&v["poll_id"]));
        let gen = {
            let mut g = self.lock();
            g.signin_gen += 1;
            g.signing_in = true;
            g.error = None;
            g.signin_gen
        };
        tokio::spawn(self.clone().poll_loop(poll_id, gen));
        Ok(login_url)
    }

    async fn poll_loop(self: Arc<Self>, poll_id: String, gen: u64) {
        let deadline = Instant::now() + LOGIN_TTL;
        while Instant::now() < deadline {
            tokio::time::sleep(POLL_EVERY).await;
            let body = {
                let g = self.lock();
                let Some(k) = g.keys.as_ref().filter(|_| g.signin_gen == gen) else { return };
                let ts = now_ms();
                json!({"poll_id": poll_id, "ts": ts, "sig": k.sign(&format!("plexar-poll-v1\n{poll_id}\n{ts}"))})
            };
            match self.call(Method::POST, "/v1/signin/poll", Some(body), false).await {
                Ok(v) if v["status"] == "pending" => continue,
                Ok(v) if v["status"] == "done" => {
                    let mut g = self.lock();
                    if g.signin_gen != gen {
                        return;
                    }
                    if let Some(k) = g.keys.as_mut() {
                        k.stored.account_id = Some(s(&v["account_id"]));
                        k.stored.device_id = Some(s(&v["device_id"]));
                    }
                    g.signing_in = false;
                    self.save(&g);
                    drop(g);
                    self.kick.notify_one();
                    return;
                }
                Ok(v) => {
                    self.lock().error = Some(v["message"].as_str().unwrap_or("Sign-in failed.").to_string());
                    break;
                }
                Err(e) if e.status >= 500 => continue, // transient
                Err(e) => {
                    if e.error != "disabled" {
                        self.lock().error = Some(e.message);
                    }
                    break;
                }
            }
        }
        let mut g = self.lock();
        if g.signin_gen == gen {
            g.signing_in = false;
        }
    }

    pub async fn signout(&self) -> Result<(), ApiErr> {
        if let Some((_, me)) = self.ids() {
            match self.call(Method::DELETE, &format!("/v1/devices/{me}"), None, true).await {
                Ok(_) => {}
                Err(e) if e.status == 401 || e.status == 404 => {} // already gone on the service
                Err(e) => return Err(e),
            }
        } else if !self.enabled() {
            self.gate()?;
        }
        let peers: Vec<String> = self.lock().keys.as_ref().map(|k| k.stored.peers.keys().cloned().collect()).unwrap_or_default();
        for p in peers {
            self.removed(&p);
        }
        let _ = std::fs::remove_file(&self.path);
        {
            let mut g = self.lock();
            let gen = g.signin_gen + 1;
            *g = Inner { signin_gen: gen, last_ts: g.last_ts, ..Default::default() };
        }
        self.kick.notify_one();
        Ok(())
    }

    pub async fn devices(&self) -> Result<Value, ApiErr> {
        let v = self.call(Method::GET, "/v1/devices", None, true).await?;
        let me = self.ids().map(|(_, d)| d).unwrap_or_default();
        let mut g = self.lock();
        let list: Vec<Value> = v["devices"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|d| {
                let id = s(&d["device_id"]);
                g.names.insert(id.clone(), s(&d["name"]));
                let this = id == me;
                json!({
                    "device_id": id,
                    "name": d["name"],
                    "kind": d["kind"],
                    "last_seen": d["last_seen"],
                    "online": g.online_ids.contains(&id) || (this && g.online),
                    "this_device": this,
                    "paired": g.keys.as_ref().is_some_and(|k| k.stored.peers.contains_key(&id)),
                })
            })
            .collect();
        Ok(json!({"devices": list}))
    }

    pub async fn connect(&self, to: &str) -> Result<String, ApiErr> {
        let v = self.call(Method::POST, "/v1/connect", Some(json!({"to_device_id": to})), true).await?;
        let request_id = s(&v["request_id"]);
        let mut g = self.lock();
        let to_name = g.names.get(to).cloned().unwrap_or_default();
        // The target's key arrives with the accept, so the code is "" until then.
        g.outgoing.push(Outgoing { request_id: request_id.clone(), to_device_id: to.into(), to_name, code: String::new(), state: "pending", created: now_ms() });
        Ok(request_id)
    }

    pub fn requests(&self) -> Value {
        let now = now_ms();
        let mut g = self.lock();
        g.incoming.retain(|r| r.state != "pending" || r.expires_at > now);
        for o in g.outgoing.iter_mut().filter(|o| o.state == "pending" && now > o.created + REQUEST_TTL_MS) {
            o.state = "expired";
        }
        let incoming: Vec<Value> = g
            .incoming
            .iter()
            .map(|r| json!({"request_id": r.request_id, "from_device_id": r.from.device_id, "from_name": r.from.name, "state": r.state, "code": r.code}))
            .collect();
        let outgoing: Vec<Value> = g
            .outgoing
            .iter()
            .map(|o| json!({"request_id": o.request_id, "to_device_id": o.to_device_id, "to_name": o.to_name, "code": o.code, "state": o.state}))
            .collect();
        json!({"incoming": incoming, "outgoing": outgoing})
    }

    pub fn respond(&self, request_id: &str, accept: bool) -> Result<(), ApiErr> {
        self.gate()?;
        let mut g = self.lock();
        if !g.incoming.iter().any(|r| r.request_id == request_id && r.state == "pending") {
            return Err(ApiErr::new(404, "request_not_found", "No such pending connect request."));
        }
        let msg = json!({"type": if accept { "accept" } else { "reject" }, "request_id": request_id}).to_string();
        let sent = g.sock.as_ref().is_some_and(|tx| tx.try_send(Message::text(msg)).is_ok());
        if !sent {
            return Err(ApiErr::new(503, "offline", "Not connected to the service."));
        }
        if accept {
            // Remembered: only this request's connect_result may create the pair (finding 1).
            g.incoming.iter_mut().filter(|r| r.request_id == request_id).for_each(|r| r.state = "accepted");
        } else {
            g.incoming.retain(|r| r.request_id != request_id);
        }
        Ok(())
    }

    /// "Codes match" (yes) or "Cancel" (no) for an accepted request, on either side.
    /// The desktop issues the pairing only after its own yes; the laptop adds the
    /// peer only after its own yes. No tears the pair down here and at the service.
    pub async fn confirm(&self, request_id: &str, yes: bool) -> Result<(), ApiErr> {
        self.gate()?;
        let (peer, i_asked) = {
            let mut g = self.lock();
            if let Some(o) = g.outgoing.iter_mut().find(|o| o.request_id == request_id && o.state == "accepted") {
                if o.code.is_empty() {
                    return Err(ApiErr::new(409, "no_code", "The code is not ready yet."));
                }
                o.state = if yes { "confirmed" } else { "cancelled" };
                (o.to_device_id.clone(), true)
            } else if let Some(r) = g.incoming.iter_mut().find(|r| r.request_id == request_id && r.state == "accepted") {
                if r.code.is_empty() {
                    return Err(ApiErr::new(409, "no_code", "The code is not ready yet."));
                }
                r.state = "confirmed";
                let p = r.from.device_id.clone();
                if !yes {
                    g.incoming.retain(|r| r.request_id != request_id);
                }
                (p, false)
            } else {
                return Err(ApiErr::new(404, "request_not_found", "No accepted connect request with that id."));
            }
        };
        if yes {
            let hook = self.hook.lock().unwrap().clone();
            if let Some(h) = hook {
                h.on_confirmed(&peer, i_asked);
            }
            return Ok(());
        }
        self.removed(&peer);
        // Best effort: the other side then gets pair_removed and tears down too.
        let _ = self.call(Method::DELETE, &format!("/v1/pairs/{peer}"), None, true).await;
        Ok(())
    }

    /// B2: the short code for an accepted pair is known; both screens show it.
    pub(crate) fn set_code(&self, peer_device_id: &str, code: &str) {
        let mut g = self.lock();
        g.outgoing.iter_mut().filter(|o| o.to_device_id == peer_device_id && o.state == "accepted").for_each(|o| o.code = code.into());
        g.incoming.iter_mut().filter(|r| r.from.device_id == peer_device_id && r.state == "accepted").for_each(|r| r.code = code.into());
    }

    /// Forget a peer locally and tell the tunnel to tear it down.
    fn removed(&self, peer: &str) {
        {
            let mut g = self.lock();
            if let Some(k) = g.keys.as_mut() {
                k.stored.peers.remove(peer);
            }
            self.save(&g);
            g.incoming.retain(|r| r.from.device_id != peer || r.state == "pending");
            g.outgoing.iter_mut().filter(|o| o.to_device_id == peer && matches!(o.state, "accepted" | "confirmed")).for_each(|o| o.state = "cancelled");
        }
        let hook = self.hook.lock().unwrap().clone();
        if let Some(h) = hook {
            h.on_removed(peer);
        }
    }

    /// B2: one relay frame to an accepted, online peer. The payload must already be ciphertext.
    pub fn send_frame(&self, to_device_id: &str, payload: &[u8]) -> Result<(), ApiErr> {
        self.gate()?;
        let id = (0..to_device_id.len())
            .step_by(2)
            .map(|i| to_device_id.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect::<Option<Vec<u8>>>()
            .filter(|b| b.len() == 16)
            .ok_or_else(|| ApiErr::new(400, "bad_request", "device_id must be 32 hex"))?;
        let g = self.lock();
        let tx = g.sock.as_ref().ok_or_else(|| ApiErr::new(503, "offline", "Not connected to the service."))?;
        tx.try_send(Message::binary([id, payload.to_vec()].concat())).map_err(|_| ApiErr::new(503, "offline", "Not connected to the service (or its queue is full)."))
    }

    /// B2/B3: run `f` on the stored identity and save it. None when there is none.
    pub(crate) fn with_keys<R>(&self, f: impl FnOnce(&mut Keys) -> R) -> Option<R> {
        let mut g = self.lock();
        let r = f(g.keys.as_mut()?);
        self.save(&g);
        Some(r)
    }

    pub fn device_id(&self) -> Option<String> {
        self.ids().map(|(_, d)| d)
    }

    // ---- socket ----

    /// Starts the socket supervisor. It idles (no network) while disabled or signed out.
    pub fn start(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                if me.enabled() && me.ids().is_some() {
                    match me.socket_once().await {
                        Ok(true) => backoff = Duration::from_secs(1),
                        Ok(false) => {}
                        Err(e) => me.lock().error = Some(e),
                    }
                    {
                        let mut g = me.lock();
                        g.online = false;
                        g.sock = None;
                        g.online_ids.clear();
                    }
                    tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = me.kick.notified() => {} }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                } else {
                    tokio::select! { _ = tokio::time::sleep(Duration::from_secs(1)) => {}, _ = me.kick.notified() => {} }
                }
            }
        })
    }

    /// One socket session. Ok(true) if it got as far as `hello`.
    async fn socket_once(&self) -> Result<bool, String> {
        let base = self.gate().map_err(|e| e.message)?;
        let url = format!("{}/v1/socket", base.replacen("http", "ws", 1));
        let mut req = url.into_client_request().map_err(|e| e.to_string())?;
        for (k, v) in self.sign_headers("GET", "/v1/socket", b"").map_err(|e| e.message)? {
            req.headers_mut().insert(k, v.parse().map_err(|_| "bad header".to_string())?);
        }
        let (ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| format!("socket: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::channel(SOCK_QUEUE);
        self.lock().sock = Some(tx);
        let mut hello = false;
        loop {
            tokio::select! {
                m = stream.next() => match m {
                    Some(Ok(Message::Text(t))) => hello |= self.on_text(&t),
                    Some(Ok(Message::Binary(b))) if b.len() >= 16 => {
                        let from: String = b[..16].iter().map(|x| format!("{x:02x}")).collect();
                        // Only accepted peers reach the tunnel, whatever the relay sends (finding 4).
                        let known = self.lock().keys.as_ref().is_some_and(|k| k.stored.peers.contains_key(&from));
                        let hook = self.hook.lock().unwrap().clone();
                        if let (true, Some(h)) = (known, hook) { h.on_frame(&from, &b[16..]); }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                },
                Some(out) = rx.recv() => if sink.send(out).await.is_err() { break },
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if !(self.enabled() && self.ids().is_some()) {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
        }
        Ok(hello)
    }

    /// Returns true on `hello`.
    fn on_text(&self, t: &str) -> bool {
        let Ok(m) = serde_json::from_str::<Value>(t) else { return false };
        let mut accepted = None;
        let mut gone = None;
        let mut g = self.lock();
        match m["type"].as_str().unwrap_or_default() {
            "hello" => {
                g.online_ids = m["online"].as_array().into_iter().flatten().map(s).collect();
                g.online = true;
                g.error = None;
                drop(g);
                return true;
            }
            "presence" => {
                let id = s(&m["device_id"]);
                if m["online"].as_bool() == Some(true) {
                    g.online_ids.insert(id);
                } else {
                    g.online_ids.remove(&id);
                }
            }
            "connect_request" => {
                let from = peer_of(&m["from"]);
                let request_id = s(&m["request_id"]);
                if !g.incoming.iter().any(|r| r.request_id == request_id) {
                    g.names.insert(from.device_id.clone(), from.name.clone());
                    g.incoming.push(Incoming { request_id, from, expires_at: m["expires_at"].as_u64().unwrap_or(0), state: "pending", code: String::new() });
                }
            }
            "connect_result" => {
                let (request_id, peer) = (s(&m["request_id"]), peer_of(&m["peer"]));
                let ok = m["result"] == "accepted";
                // Finding 1: only the answer to a request made here, or the pair
                // for a request accepted here (same device and key as asked), counts.
                let asked = g.outgoing.iter().any(|o| o.request_id == request_id && o.state == "pending" && o.to_device_id == peer.device_id);
                let answered = g.incoming.iter().any(|r| {
                    r.request_id == request_id && r.state == "accepted" && r.from.device_id == peer.device_id && r.from.pubkey == peer.pubkey
                });
                if !(asked || (ok && answered)) || peer.pubkey.is_empty() {
                    tracing::warn!(target: LOG, "ignored a connect_result that matches no request made or accepted here");
                    return false;
                }
                if let Some(o) = g.outgoing.iter_mut().find(|o| o.request_id == request_id) {
                    o.state = if ok { "accepted" } else { "rejected" };
                }
                if ok {
                    if let Some(k) = g.keys.as_mut() {
                        k.stored.peers.insert(peer.device_id.clone(), peer.pubkey.clone());
                    }
                    self.save(&g);
                    accepted = Some((peer, asked));
                }
            }
            "pair_removed" => gone = Some(s(&m["peer_device_id"])),
            "error" => {
                let rid = s(&m["request_id"]);
                if m["error"] == "request_expired" {
                    if let Some(o) = g.outgoing.iter_mut().find(|o| o.request_id == rid) {
                        o.state = "expired";
                    }
                }
                g.error = Some(m["message"].as_str().unwrap_or("error").to_string());
            }
            _ => {}
        }
        drop(g);
        if let Some(p) = gone {
            self.removed(&p);
        }
        if let Some((p, asked)) = accepted {
            let hook = self.hook.lock().unwrap().clone();
            if let Some(h) = hook {
                h.on_accepted(&p, asked);
            }
        }
        false
    }
}
