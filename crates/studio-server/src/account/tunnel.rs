//! B3: `/remote/v1` over the encrypted channel (PLAN 5 "Studio reuse").
//!
//! Requesting side (laptop): a loopback listener per accepted peer; every TCP
//! connection to it (HTTP or WebSocket, the bytes are not parsed) becomes one
//! stream. After the first handshake the laptop asks for pairing; the desktop
//! mints an ordinary paired device (remote/devices.rs) and the laptop adds an
//! ordinary peer (remote/peers.rs) whose url is the listener, so the existing
//! peer code drives everything and revoking the device in the Devices list
//! cuts it (the gateway checks the token on every call).
//!
//! Target side (desktop): every stream is served by its own connection to the
//! gateway's phone surface (`gateway::phone_router`), the same routes a LAN
//! or tunnel device reaches. Nothing else of the app is reachable.
//!
//! Inside the channel (all sealed): `[tag][stream id u32 BE][body]`, tags
//! OPEN, DATA, CLOSE, WINDOW (body = u32 credit), PAIR_REQ, PAIR_RESP (JSON).
//! Flow control: a sender holds at most WINDOW unacknowledged bytes per stream.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ed25519_dalek::VerifyingKey;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};

use super::channel::{self, Handshake};
use super::keys::TunnelRec;
use super::{Account, PairHook, Peer};
use crate::remote::gateway::{self, RemoteGateway};
use crate::remote::peers::PeerService;

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const WINDOW: u8 = 4;
const PAIR_REQ: u8 = 5;
const PAIR_RESP: u8 = 6;
const STREAM_WINDOW: usize = 256 * 1024;
const CHUNK: usize = 16 * 1024;
const MAX_STREAMS: usize = 64;
const HS_TIMEOUT: Duration = Duration::from_secs(10);
const LOG: &str = "studio.account";

struct Stream {
    to_io: mpsc::UnboundedSender<Vec<u8>>,
    credit: Arc<Semaphore>,
}

#[derive(Default)]
struct Chan {
    hs: Option<(Handshake, Instant)>,
    transport: Option<snow::TransportState>,
    streams: HashMap<u32, Stream>,
    next_sid: u32,
}

impl Chan {
    /// Drop the session: every stream ends (its io half sees EOF).
    fn reset(&mut self) {
        self.transport = None;
        for s in self.streams.values() {
            s.credit.close();
        }
        self.streams.clear();
    }
}

pub struct Tunnel {
    account: Arc<Account>,
    gw: Arc<RemoteGateway>,
    peers: Arc<PeerService>,
    chans: Mutex<HashMap<String, Chan>>,
    serve_tx: mpsc::UnboundedSender<DuplexStream>,
    me: Weak<Tunnel>,
}

/// Feeds the gateway router one in-memory connection per stream.
struct StreamListener(mpsc::UnboundedReceiver<DuplexStream>);

impl axum::serve::Listener for StreamListener {
    type Io = DuplexStream;
    type Addr = ();
    async fn accept(&mut self) -> (DuplexStream, ()) {
        match self.0.recv().await {
            Some(s) => (s, ()),
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

fn frame(tag: u8, sid: u32, body: &[u8]) -> Vec<u8> {
    [&[tag][..], &sid.to_be_bytes(), body].concat()
}

fn peer_key(a: &Account, peer: &str) -> Option<VerifyingKey> {
    let b = a.with_keys(|k| k.stored.peers.get(peer).cloned()).flatten()?;
    VerifyingKey::from_bytes(&B64.decode(b).ok()?.try_into().ok()?).ok()
}

impl Tunnel {
    /// Registers as the account's pair hook, serves the gateway for incoming
    /// streams and re-opens the listeners of peers accepted earlier.
    pub fn start(account: Arc<Account>, gw: Arc<RemoteGateway>, peers: Arc<PeerService>) -> Arc<Tunnel> {
        let (serve_tx, serve_rx) = mpsc::unbounded_channel();
        let t = Arc::new_cyclic(|me| Tunnel { account: account.clone(), gw: gw.clone(), peers, chans: Mutex::default(), serve_tx, me: me.clone() });
        account.set_hook(t.clone());
        tokio::spawn(async move {
            let _ = axum::serve(StreamListener(serve_rx), gateway::phone_router(gw)).await;
        });
        let recs = account.with_keys(|k| k.stored.tunnels.clone()).unwrap_or_default();
        for (dev, rec) in recs.into_iter().filter(|(_, r)| r.port != 0) {
            let t = t.clone();
            tokio::spawn(async move {
                if let Some(l) = t.bind(&dev, rec.port).await {
                    t.listen(dev, l).await;
                }
            });
        }
        t
    }

    fn chans(&self) -> std::sync::MutexGuard<'_, HashMap<String, Chan>> {
        self.chans.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn rec(&self, peer: &str) -> TunnelRec {
        self.account.with_keys(|k| k.stored.tunnels.get(peer).cloned()).flatten().unwrap_or_default()
    }

    fn set_rec(&self, peer: &str, f: impl FnOnce(&mut TunnelRec)) {
        self.account.with_keys(|k| f(k.stored.tunnels.entry(peer.to_string()).or_default()));
    }

    /// This device's Noise static private key, made on first use.
    fn static_priv(&self) -> Option<Vec<u8>> {
        self.account
            .with_keys(|k| {
                if let Some(p) = k.stored.noise_private.as_ref().and_then(|p| B64.decode(p).ok()) {
                    return p;
                }
                let (p, _) = channel::new_static();
                k.stored.noise_private = Some(B64.encode(&p));
                p
            })
    }

    fn handshake(&self, peer: &str, initiator: bool) -> Option<(Handshake, Option<Vec<u8>>)> {
        let device = self.account.with_keys(|k| k.key.clone())?;
        let peer_dev = peer_key(&self.account, peer)?;
        let pinned = self.rec(peer).static_key.and_then(|s| B64.decode(s).ok());
        let sp = self.static_priv()?;
        let r = if initiator {
            Handshake::initiate(&sp, &device, peer_dev, pinned).map(|(h, m)| (h, Some(m)))
        } else {
            Handshake::respond(&sp, &device, peer_dev, pinned).map(|h| (h, None))
        };
        r.map_err(|e| tracing::warn!(target: LOG, "channel setup failed: {e}")).ok()
    }

    fn send_raw(&self, peer: &str, payload: &[u8]) -> bool {
        self.account.send_frame(peer, payload).is_ok()
    }

    /// Seal and send one inner message. False when there is no channel.
    fn send(&self, peer: &str, plain: &[u8]) -> bool {
        let mut chans = self.chans();
        let Some(t) = chans.get_mut(peer).and_then(|c| c.transport.as_mut()) else { return false };
        // Sealing and queueing under one lock keeps the nonce order on the wire.
        channel::seal(t, plain).is_some_and(|f| self.send_raw(peer, &f))
    }

    fn ready(&self, peer: &str) -> bool {
        self.chans().get(peer).is_some_and(|c| c.transport.is_some())
    }

    /// Requester side: make sure a channel is up, starting a handshake if none is in flight.
    async fn ensure_channel(&self, peer: &str) -> bool {
        let deadline = Instant::now() + HS_TIMEOUT;
        while Instant::now() < deadline {
            if self.ready(peer) {
                return true;
            }
            let stale = self.chans().get(peer).is_none_or(|c| c.hs.as_ref().is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(3)));
            if stale {
                if let Some((h, Some(m1))) = self.handshake(peer, true) {
                    self.chans().entry(peer.to_string()).or_default().hs = Some((h, Instant::now()));
                    self.send_raw(peer, &[&[channel::HS][..], &m1].concat());
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    fn on_handshake(&self, peer: &str, msg: &[u8]) {
        let mut chans = self.chans();
        let c = chans.entry(peer.to_string()).or_default();
        let h = match c.hs.take() {
            Some((h, _)) => h,
            // A first message from the peer: a new session replaces any old one.
            None => {
                drop(chans);
                let Some((h, _)) = self.handshake(peer, false) else { return };
                chans = self.chans();
                chans.entry(peer.to_string()).or_default().reset();
                h
            }
        };
        let c = chans.get_mut(peer).expect("entry exists");
        match h.step(msg) {
            Err(e) => tracing::warn!(target: LOG, "channel handshake refused: {e}"),
            Ok((reply, state)) => {
                if let Some(r) = reply {
                    self.send_raw(peer, &[&[channel::HS][..], &r].concat());
                }
                match state {
                    Err(h) => c.hs = Some((h, Instant::now())),
                    Ok(done) => {
                        c.reset();
                        c.transport = Some(done.transport);
                        drop(chans);
                        let rs = B64.encode(&done.remote_static);
                        self.set_rec(peer, |r| r.static_key = Some(rs));
                    }
                }
            }
        }
    }

    fn on_sealed(&self, peer: &str, sealed: &[u8]) {
        let plain = {
            let mut chans = self.chans();
            let c = chans.entry(peer.to_string()).or_default();
            match c.transport.as_mut().map(|t| channel::open(t, sealed)) {
                Some(Some(p)) => p,
                _ => {
                    c.reset();
                    drop(chans);
                    self.send_raw(peer, &[channel::RESET]);
                    return;
                }
            }
        };
        if plain.len() < 5 {
            return;
        }
        let (tag, sid, body) = (plain[0], u32::from_be_bytes([plain[1], plain[2], plain[3], plain[4]]), &plain[5..]);
        let Some(me) = self.me.upgrade() else { return };
        match tag {
            OPEN => self.on_open(peer, sid),
            DATA => {
                if let Some(s) = self.chans().get(peer).and_then(|c| c.streams.get(&sid)) {
                    let _ = s.to_io.send(body.to_vec());
                }
            }
            WINDOW if body.len() == 4 => {
                if let Some(s) = self.chans().get(peer).and_then(|c| c.streams.get(&sid)) {
                    s.credit.add_permits(u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize);
                }
            }
            CLOSE => {
                if let Some(s) = self.chans().get_mut(peer).and_then(|c| c.streams.remove(&sid)) {
                    s.credit.close();
                }
            }
            PAIR_REQ => {
                let peer = peer.to_string();
                tokio::spawn(async move { me.issue_pairing(peer).await });
            }
            PAIR_RESP => {
                let (peer, v) = (peer.to_string(), serde_json::from_slice::<Value>(body).unwrap_or_default());
                tokio::spawn(async move { me.add_peer(peer, v).await });
            }
            _ => {}
        }
    }

    /// Register a stream; None when the channel is down or full.
    fn register(&self, peer: &str, sid: Option<u32>) -> Option<(u32, mpsc::UnboundedReceiver<Vec<u8>>, Arc<Semaphore>)> {
        let mut chans = self.chans();
        let c = chans.get_mut(peer).filter(|c| c.transport.is_some() && c.streams.len() < MAX_STREAMS)?;
        let sid = sid.unwrap_or_else(|| {
            c.next_sid = c.next_sid.wrapping_add(1);
            c.next_sid
        });
        let (to_io, rx) = mpsc::unbounded_channel();
        let credit = Arc::new(Semaphore::new(STREAM_WINDOW));
        c.streams.insert(sid, Stream { to_io, credit: credit.clone() });
        Some((sid, rx, credit))
    }

    /// Target side: a new stream gets its own connection to the gateway.
    fn on_open(&self, peer: &str, sid: u32) {
        let Some((sid, rx, credit)) = self.register(peer, Some(sid)) else {
            self.send(peer, &frame(CLOSE, sid, &[]));
            return;
        };
        let (ours, theirs) = tokio::io::duplex(CHUNK * 4);
        if self.serve_tx.send(theirs).is_err() {
            return;
        }
        let (me, peer) = (self.me.upgrade(), peer.to_string());
        if let Some(me) = me {
            tokio::spawn(async move { me.pump(ours, peer, sid, rx, credit).await });
        }
    }

    /// Bytes between a local connection and one stream, both ways, until either side ends.
    async fn pump<S: AsyncRead + AsyncWrite>(&self, io: S, peer: String, sid: u32, mut rx: mpsc::UnboundedReceiver<Vec<u8>>, credit: Arc<Semaphore>) {
        let (mut r, mut w) = tokio::io::split(io);
        let up = async {
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = match r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                match credit.acquire_many(n as u32).await {
                    Ok(p) => p.forget(),
                    Err(_) => break,
                }
                if !self.send(&peer, &frame(DATA, sid, &buf[..n])) {
                    break;
                }
            }
        };
        let down = async {
            while let Some(b) = rx.recv().await {
                if w.write_all(&b).await.is_err() {
                    break;
                }
                self.send(&peer, &frame(WINDOW, sid, &(b.len() as u32).to_be_bytes()));
            }
            let _ = w.shutdown().await;
        };
        tokio::select! { _ = up => {}, _ = down => {} }
        let gone = self.chans().get_mut(&peer).and_then(|c| c.streams.remove(&sid)).is_some();
        if gone {
            self.send(&peer, &frame(CLOSE, sid, &[]));
        }
    }

    // ---- requester side ----

    /// Bind the peer's loopback listener (its remembered port when free) and record the port.
    async fn bind(&self, peer: &str, port: u16) -> Option<TcpListener> {
        // shortcut: a taken port falls back to a new one and the stored peer url goes stale; re-Accept to fix.
        let l = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind("127.0.0.1:0").await.map_err(|e| tracing::warn!(target: LOG, "account tunnel listener failed: {e}")).ok()?,
        };
        let port = l.local_addr().ok()?.port();
        self.set_rec(peer, |r| r.port = port);
        Some(l)
    }

    async fn listen(self: Arc<Self>, peer: String, l: TcpListener) {
        while let Ok((sock, _)) = l.accept().await {
            let (me, peer) = (self.clone(), peer.clone());
            tokio::spawn(async move {
                if !me.ensure_channel(&peer).await {
                    return;
                }
                let Some((sid, rx, credit)) = me.register(&peer, None) else { return };
                if me.send(&peer, &frame(OPEN, sid, &[])) {
                    me.pump(sock, peer, sid, rx, credit).await;
                }
            });
        }
    }

    /// The laptop's answer from the desktop: a normal peer whose url is the listener.
    async fn add_peer(self: Arc<Self>, peer: String, v: Value) {
        let (Some(token), Some(device_id)) = (v["token"].as_str(), v["device_id"].as_str()) else {
            tracing::warn!(target: LOG, "account pairing refused by the peer: {}", v["error"].as_str().unwrap_or("unknown"));
            return;
        };
        let rec = self.rec(&peer);
        if rec.port == 0 || rec.peer_id.is_some() {
            return;
        }
        let (svc, label, url, token, device_id) = (self.peers.clone(), rec.name, format!("http://127.0.0.1:{}", rec.port), token.to_string(), device_id.to_string());
        let added = tokio::task::spawn_blocking(move || svc.store.add(&label, &url, &token, Some(&device_id), None)).await;
        match added {
            Ok(Ok(p)) => self.set_rec(&peer, |r| r.peer_id = Some(p.id)),
            _ => tracing::warn!(target: LOG, "could not store the account peer"),
        }
    }

    // ---- target side ----

    /// One ordinary paired device per Accept, named after the requester.
    async fn issue_pairing(self: Arc<Self>, peer: String) {
        let rec = self.rec(&peer);
        let gw = self.gw.clone();
        let answer = tokio::task::spawn_blocking(move || {
            if !rec.pair_allowed {
                return json!({"error": "no accept pending"});
            }
            if !RemoteGateway::remote_enabled_in(&gw.core.settings.read()) {
                return json!({"error": "remote access is off"});
            }
            let name = if rec.name.trim().is_empty() { "Studio".to_string() } else { rec.name };
            match gw.devices.create_pairing().ok().and_then(|p| gw.devices.redeem_pairing(&p.code, &name).ok()) {
                Some((device_id, token)) => json!({"device_id": device_id, "token": token}),
                None => json!({"error": "pairing failed"}),
            }
        })
        .await
        .unwrap_or_else(|_| json!({"error": "pairing failed"}));
        if answer.get("token").is_some() {
            self.set_rec(&peer, |r| r.pair_allowed = false);
        }
        self.send(&peer, &frame(PAIR_RESP, 0, answer.to_string().as_bytes()));
    }
}

impl PairHook for Tunnel {
    fn on_accepted(&self, peer: &Peer, i_asked: bool) {
        let name = peer.name.clone();
        self.set_rec(&peer.device_id, |r| {
            r.name = name;
            r.pair_allowed = !i_asked;
        });
        if !i_asked {
            return;
        }
        let (Some(me), id) = (self.me.upgrade(), peer.device_id.clone()) else { return };
        tokio::spawn(async move {
            if me.rec(&id).port == 0 {
                let Some(l) = me.bind(&id, 0).await else { return };
                tokio::spawn(me.clone().listen(id.clone(), l));
            }
            if me.rec(&id).peer_id.is_none() && me.ensure_channel(&id).await {
                me.send(&id, &frame(PAIR_REQ, 0, &[]));
            }
        });
    }

    fn on_frame(&self, from: &str, payload: &[u8]) {
        match payload.split_first() {
            Some((&channel::HS, m)) => self.on_handshake(from, m),
            Some((&channel::SEALED, m)) => self.on_sealed(from, m),
            Some((&channel::RESET, _)) => {
                if let Some(c) = self.chans().get_mut(from) {
                    c.reset();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::e2e::{connected, peer_sessions};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test(flavor = "multi_thread")]
    async fn laptop_peer_lists_desktop_sessions_through_the_channel() {
        let rig = connected().await;
        let (st, v) = peer_sessions(&rig).await;
        assert_eq!(st, 200, "{v}");
        assert!(v.to_string().contains("sess-1"), "{v}");
        let devs = rig.desktop.gw.devices.list_devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "laptop", "the paired device is named after the laptop");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoking_the_device_cuts_the_relayed_connection() {
        let rig = connected().await;
        assert_eq!(peer_sessions(&rig).await.0, 200);
        // Today's Devices list: DELETE /api/remote/devices/{id} on the desktop.
        let id = rig.desktop.gw.devices.list_devices()[0].id.clone();
        let req = Request::builder().method("DELETE").uri(format!("/api/remote/devices/{id}")).header("host", "127.0.0.1:8520").body(Body::empty()).unwrap();
        let resp = crate::remote::gateway::admin_router(rig.desktop.gw.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let (st, v) = peer_sessions(&rig).await;
        assert_eq!(st, 401, "{v}");
    }
}
