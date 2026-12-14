//! B3: `/remote/v1` over the encrypted channel (PLAN 5 "Studio reuse").
//!
//! After an Accept both sides run the short-code exchange over the channel
//! (channel.rs) and show the code; each user clicks "Codes match". Only then
//! does the laptop ask for pairing and the desktop (after its own click) mint
//! an ordinary paired device (remote/devices.rs); the laptop adds an ordinary
//! peer (remote/peers.rs) whose url is a loopback listener, so the existing
//! peer code drives everything and revoking the device in the Devices list
//! cuts it (the gateway checks the token on every call).
//!
//! Requesting side (laptop): one loopback listener per peer, on a fresh port
//! each start. Every TCP connection to it becomes one stream, but only if its
//! first request carries the per-peer secret (sent by the peer client as its
//! Access service-token header) and a loopback Host/Origin; anything else gets
//! 403 (other local processes, DNS rebinding).
//!
//! Target side (desktop): every stream is served by its own connection to the
//! gateway's phone surface (`gateway::phone_router`), the same routes a LAN
//! or tunnel device reaches. Nothing else of the app is reachable.
//!
//! Inside the channel (all sealed): `[tag][stream id u32 BE][body]`, tags
//! OPEN, DATA, CLOSE, WINDOW (body = u32 credit), PAIR_REQ, PAIR_RESP (JSON),
//! SAS_COMMIT, SAS_REVEAL. Flow control: a sender holds at most WINDOW
//! unacknowledged bytes per stream; a peer that sends more loses the stream.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ed25519_dalek::VerifyingKey;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::AbortHandle;

use super::channel::{self, Handshake};
use super::keys::TunnelRec;
use super::vault_pipe::{self, VaultPipe};
use super::{Account, PairHook, Peer};
use crate::remote::gateway::{self, RemoteGateway};
use crate::remote::peers::PeerService;

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const WINDOW: u8 = 4;
const PAIR_REQ: u8 = 5;
const PAIR_RESP: u8 = 6;
const SAS_COMMIT: u8 = 7;
const SAS_REVEAL: u8 = 8;
pub(super) const STREAM_WINDOW: usize = 256 * 1024;
const CHUNK: usize = 16 * 1024;
const MAX_STREAMS: usize = 64;
/// Queued DATA messages per stream (bytes are capped by STREAM_WINDOW).
const STREAM_QUEUE: usize = 4096;
const HEAD_MAX: usize = 16 * 1024;
const HS_TIMEOUT: Duration = Duration::from_secs(10);
/// The Access client id the peer client sends next to the listener secret.
const ACCESS_ID: &str = "plexar-account";
const LOG: &str = "studio.account";

struct Stream {
    to_io: mpsc::Sender<Vec<u8>>,
    credit: Arc<Semaphore>,
    /// Bytes received from the peer and not yet written locally.
    owed: Arc<AtomicUsize>,
}

struct Sas {
    nonce: [u8; 32],
    peer_commit: Option<Vec<u8>>,
}

#[derive(Default)]
struct Chan {
    hs: Option<(Handshake, Instant)>,
    transport: Option<snow::TransportState>,
    streams: HashMap<u32, Stream>,
    next_sid: u32,
    sas: Option<Sas>,
    /// Target side: the laptop asked for pairing before this user confirmed.
    pair_wanted: bool,
}

impl Chan {
    /// Drop the session: every stream ends (its io half sees EOF).
    fn reset(&mut self) {
        self.transport = None;
        self.sas = None;
        for s in self.streams.values() {
            s.credit.close();
        }
        self.streams.clear();
    }
}

type Registered = (u32, mpsc::Receiver<Vec<u8>>, Arc<Semaphore>, Arc<AtomicUsize>);

pub struct Tunnel {
    account: Arc<Account>,
    gw: Arc<RemoteGateway>,
    peers: Arc<PeerService>,
    chans: Mutex<HashMap<String, Chan>>,
    listeners: Mutex<HashMap<String, AbortHandle>>,
    serve_tx: mpsc::UnboundedSender<DuplexStream>,
    vault: Arc<VaultPipe>,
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

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Finding 5: the request head must name this listener on loopback, come from no
/// foreign Origin, and carry the per-peer secret.
pub(super) fn head_ok(head: &[u8], port: u16, secret: &str) -> bool {
    let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") else { return false };
    let Ok(text) = std::str::from_utf8(&head[..end]) else { return false };
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let (mut host, mut origin, mut sec) = (None, None, None);
    for line in text.split("\r\n").skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => host = Some(v.trim()),
            "origin" => origin = Some(v.trim()),
            "cf-access-client-secret" => sec = Some(v.trim()),
            _ => {}
        }
    }
    !secret.is_empty()
        && host.is_some_and(|h| hosts.iter().any(|x| x == h))
        && origin.is_none_or(|o| hosts.iter().any(|x| o == format!("http://{x}")))
        && sec.is_some_and(|s| ct_eq(s.as_bytes(), secret.as_bytes()))
}

/// Reads the first request head and admits the connection, or answers 403.
/// Checked once per connection: later keep-alive requests come from the same client.
async fn admit(mut sock: TcpStream, port: u16, secret: &str) -> Option<(TcpStream, Vec<u8>)> {
    let mut head = Vec::new();
    let mut buf = [0u8; 2048];
    let read = async {
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() <= HEAD_MAX {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => head.extend_from_slice(&buf[..n]),
            }
        }
    };
    let _ = tokio::time::timeout(HS_TIMEOUT, read).await;
    if head_ok(&head, port, secret) {
        return Some((sock, head));
    }
    tracing::warn!(target: LOG, "refused a local connection to an account tunnel listener");
    let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    None
}

impl Tunnel {
    /// Registers as the account's pair hook, serves the gateway for incoming
    /// streams and re-opens (on fresh ports) the listeners of peers added earlier.
    pub fn start(account: Arc<Account>, gw: Arc<RemoteGateway>, peers: Arc<PeerService>) -> Arc<Tunnel> {
        let (serve_tx, serve_rx) = mpsc::unbounded_channel();
        let t = Arc::new_cyclic(|me| Tunnel {
            account: account.clone(),
            gw: gw.clone(),
            peers,
            chans: Mutex::default(),
            listeners: Mutex::default(),
            serve_tx,
            vault: VaultPipe::start(me.clone()),
            me: me.clone(),
        });
        account.set_hook(t.clone());
        tokio::spawn(async move {
            let _ = axum::serve(StreamListener(serve_rx), gateway::phone_router(gw)).await;
        });
        let recs = account.with_keys(|k| k.stored.tunnels.clone()).unwrap_or_default();
        for (dev, rec) in recs.into_iter() {
            let Some(pid) = rec.peer_id else { continue };
            let t = t.clone();
            tokio::spawn(async move {
                let Some((l, port)) = Tunnel::bind().await else { return };
                let svc = t.peers.clone();
                let url = format!("http://127.0.0.1:{port}");
                let _ = tokio::task::spawn_blocking(move || svc.store.set_url(&pid, &url)).await;
                t.set_rec(&dev, |r| r.port = port);
                t.serve(dev, l);
            });
        }
        t
    }

    fn chans(&self) -> std::sync::MutexGuard<'_, HashMap<String, Chan>> {
        self.chans.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn listeners(&self) -> std::sync::MutexGuard<'_, HashMap<String, AbortHandle>> {
        self.listeners.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn rec(&self, peer: &str) -> TunnelRec {
        self.account.with_keys(|k| k.stored.tunnels.get(peer).cloned()).flatten().unwrap_or_default()
    }

    fn set_rec(&self, peer: &str, f: impl FnOnce(&mut TunnelRec)) {
        self.account.with_keys(|k| f(k.stored.tunnels.entry(peer.to_string()).or_default()));
    }

    /// This device's Noise static private key, made on first use.
    fn static_priv(&self) -> Option<Vec<u8>> {
        self.account.with_keys(|k| {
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
                        self.start_sas(peer);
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
        self.on_plain(peer, &plain);
    }

    fn on_plain(&self, peer: &str, plain: &[u8]) {
        if plain.len() < 5 {
            return;
        }
        let (tag, sid, body) = (plain[0], u32::from_be_bytes([plain[1], plain[2], plain[3], plain[4]]), &plain[5..]);
        let Some(me) = self.me.upgrade() else { return };
        match tag {
            OPEN => self.on_open(peer, sid),
            DATA => {
                let mut chans = self.chans();
                let Some(s) = chans.get(peer).and_then(|c| c.streams.get(&sid)) else { return };
                // Finding 6: more than the granted window, or a full queue, ends the stream.
                let over = s.owed.fetch_add(body.len(), Ordering::SeqCst) + body.len() > STREAM_WINDOW || s.to_io.try_send(body.to_vec()).is_err();
                if over {
                    if let Some(s) = chans.get_mut(peer).and_then(|c| c.streams.remove(&sid)) {
                        s.credit.close();
                    }
                    drop(chans);
                    self.send(peer, &frame(CLOSE, sid, &[]));
                }
            }
            WINDOW if body.len() == 4 => {
                if let Some(s) = self.chans().get(peer).and_then(|c| c.streams.get(&sid)) {
                    let n = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                    if s.credit.available_permits() + n <= STREAM_WINDOW {
                        s.credit.add_permits(n);
                    }
                }
            }
            CLOSE => {
                if let Some(s) = self.chans().get_mut(peer).and_then(|c| c.streams.remove(&sid)) {
                    s.credit.close();
                }
            }
            // Only from a peer whose code this user confirmed (SPEC 9.7: confirmed channels).
            vault_pipe::VAULT if sid == 0 && self.rec(peer).confirmed => self.vault.deliver(peer, body),
            SAS_COMMIT => self.on_sas_commit(peer, body),
            SAS_REVEAL => self.on_sas_reveal(peer, body),
            PAIR_REQ => {
                if self.rec(peer).pair_allowed {
                    let peer = peer.to_string();
                    tokio::spawn(async move { me.issue_pairing(peer).await });
                } else if let Some(c) = self.chans().get_mut(peer) {
                    c.pair_wanted = true; // answered once this user clicks "Codes match"
                }
            }
            PAIR_RESP => {
                let (peer, v) = (peer.to_string(), serde_json::from_slice::<Value>(body).unwrap_or_default());
                tokio::spawn(async move { me.add_peer(peer, v).await });
            }
            _ => {}
        }
    }

    /// Pipe -> channel: one Vault frame to a confirmed peer; dropped otherwise.
    pub(super) fn vault_out(self: Arc<Self>, peer: String, body: Vec<u8>) {
        if body.len() > vault_pipe::MAX_BODY || !self.rec(&peer).confirmed {
            return;
        }
        tokio::spawn(async move {
            if self.ensure_channel(&peer).await {
                self.send(&peer, &frame(vault_pipe::VAULT, 0, &body));
            }
        });
    }

    // ---- short code (finding 2) ----

    fn my_sas_keys(&self) -> Option<([u8; 32], Vec<u8>)> {
        let dev = self.account.with_keys(|k| k.key.verifying_key().to_bytes())?;
        Some((dev, channel::x25519_public(&self.static_priv()?)))
    }

    /// Send our commitment once per session while an Accept waits for its code.
    fn start_sas(&self, peer: &str) {
        if !self.rec(peer).sas_pending {
            return;
        }
        let Some((dev, st)) = self.my_sas_keys() else { return };
        let nonce: [u8; 32] = rand::random();
        {
            let mut chans = self.chans();
            let Some(c) = chans.get_mut(peer).filter(|c| c.transport.is_some() && c.sas.is_none()) else { return };
            c.sas = Some(Sas { nonce, peer_commit: None });
        }
        self.send(peer, &frame(SAS_COMMIT, 0, &channel::sas_commit(&nonce, &st, &dev)));
    }

    /// The peer's commitment: only now do we reveal our nonce.
    fn on_sas_commit(&self, peer: &str, commit: &[u8]) {
        if commit.len() != 32 {
            return;
        }
        self.start_sas(peer);
        let nonce = {
            let mut chans = self.chans();
            let Some(sas) = chans.get_mut(peer).and_then(|c| c.sas.as_mut()).filter(|s| s.peer_commit.is_none()) else { return };
            sas.peer_commit = Some(commit.to_vec());
            sas.nonce
        };
        self.send(peer, &frame(SAS_REVEAL, 0, &nonce));
    }

    fn on_sas_reveal(&self, peer: &str, nonce: &[u8]) {
        let Some((mine, commit)) = self.chans().get(peer).and_then(|c| c.sas.as_ref()).and_then(|s| Some((s.nonce, s.peer_commit.clone()?))) else { return };
        let peer_static = self.rec(peer).static_key.and_then(|s| B64.decode(s).ok());
        let (Some(peer_static), Some(peer_dev), Some((dev, st))) = (peer_static, peer_key(&self.account, peer), self.my_sas_keys()) else { return };
        if nonce.len() != 32 || channel::sas_commit(nonce, &peer_static, peer_dev.as_bytes()) != commit {
            tracing::warn!(target: LOG, "short-code exchange refused: the reveal does not open the commitment");
            if let Some(c) = self.chans().get_mut(peer) {
                c.reset();
            }
            return;
        }
        let code = channel::sas_code([&dev, &st, &mine], [peer_dev.as_bytes(), &peer_static, nonce]);
        self.set_rec(peer, |r| {
            r.sas_pending = false;
            r.sas_code = Some(code.clone());
        });
        self.account.set_code(peer, &code);
    }

    // ---- streams ----

    /// Register a stream; None when the channel is down or full.
    fn register(&self, peer: &str, sid: Option<u32>) -> Option<Registered> {
        // Both sides open streams on one channel: the lower device id takes odd ids, the other even ones.
        // An unknown own id would give both sides the same parity: no streams then.
        let odd = self.account.with_keys(|k| k.stored.device_id.clone()).flatten()?.as_str() < peer;
        let mut chans = self.chans();
        let c = chans.get_mut(peer).filter(|c| c.transport.is_some() && c.streams.len() < MAX_STREAMS)?;
        // A peer-chosen id must be of the peer's parity and free, so it can never claim one of ours.
        if sid.is_some_and(|s| (s & 1 == 1) == odd || c.streams.contains_key(&s)) {
            return None;
        }
        let sid = sid.unwrap_or_else(|| loop {
            c.next_sid = c.next_sid.wrapping_add(1);
            let s = c.next_sid.wrapping_mul(2) | odd as u32;
            if !c.streams.contains_key(&s) {
                break s; // terminates: at most MAX_STREAMS ids are in use
            }
        });
        let (to_io, rx) = mpsc::channel(STREAM_QUEUE);
        let credit = Arc::new(Semaphore::new(STREAM_WINDOW));
        let owed = Arc::new(AtomicUsize::new(0));
        c.streams.insert(sid, Stream { to_io, credit: credit.clone(), owed: owed.clone() });
        Some((sid, rx, credit, owed))
    }

    /// Target side: a new stream gets its own connection to the gateway.
    fn on_open(&self, peer: &str, sid: u32) {
        let Some((sid, rx, credit, owed)) = self.register(peer, Some(sid)) else {
            self.send(peer, &frame(CLOSE, sid, &[]));
            return;
        };
        let (ours, theirs) = tokio::io::duplex(CHUNK * 4);
        if self.serve_tx.send(theirs).is_err() {
            return;
        }
        let (me, peer) = (self.me.upgrade(), peer.to_string());
        if let Some(me) = me {
            tokio::spawn(async move { me.pump(ours, peer, (sid, rx, credit, owed)).await });
        }
    }

    /// Bytes between a local connection and one stream, both ways, until either side ends.
    async fn pump<S: AsyncRead + AsyncWrite>(&self, io: S, peer: String, (sid, mut rx, credit, owed): Registered) {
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
                owed.fetch_sub(b.len(), Ordering::SeqCst);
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

    /// A fresh loopback port, every time (finding 5: no remembered port to squat).
    async fn bind() -> Option<(TcpListener, u16)> {
        let l = TcpListener::bind("127.0.0.1:0").await.map_err(|e| tracing::warn!(target: LOG, "account tunnel listener failed: {e}")).ok()?;
        let port = l.local_addr().ok()?.port();
        Some((l, port))
    }

    fn serve(self: &Arc<Self>, peer: String, l: TcpListener) {
        let h = tokio::spawn(self.clone().listen(peer.clone(), l));
        if let Some(old) = self.listeners().insert(peer, h.abort_handle()) {
            old.abort();
        }
    }

    async fn listen(self: Arc<Self>, peer: String, l: TcpListener) {
        let port = l.local_addr().map(|a| a.port()).unwrap_or(0);
        while let Ok((sock, _)) = l.accept().await {
            let (me, peer) = (self.clone(), peer.clone());
            tokio::spawn(async move {
                let secret = me.rec(&peer).secret.unwrap_or_default();
                let Some((sock, head)) = admit(sock, port, &secret).await else { return };
                if !me.ensure_channel(&peer).await {
                    return;
                }
                let Some(reg) = me.register(&peer, None) else { return };
                if me.send(&peer, &frame(OPEN, reg.0, &[])) {
                    let (r, w) = sock.into_split();
                    me.pump(tokio::io::join(std::io::Cursor::new(head).chain(r), w), peer, reg).await;
                }
            });
        }
    }

    /// The laptop's answer from the desktop: a normal peer whose url is the listener.
    async fn add_peer(self: Arc<Self>, peer: String, v: Value) {
        let (Some(token), Some(device_id)) = (v["token"].as_str(), v["device_id"].as_str()) else {
            tracing::warn!(target: LOG, "account pairing refused by the peer: {}", v["error"].as_str().unwrap_or("no answer"));
            return;
        };
        let rec = self.rec(&peer);
        if !rec.confirmed || rec.sas_code.is_none() || rec.peer_id.is_some() {
            return;
        }
        let Some((l, port)) = Tunnel::bind().await else { return };
        let secret: String = (0..32).map(|_| format!("{:02x}", rand::random::<u8>())).collect();
        let access = Some((ACCESS_ID.to_string(), secret.clone()));
        let (svc, label, url, token, device_id) = (self.peers.clone(), rec.name, format!("http://127.0.0.1:{port}"), token.to_string(), device_id.to_string());
        let added = tokio::task::spawn_blocking(move || svc.store.add(&label, &url, &token, Some(&device_id), access)).await;
        match added {
            Ok(Ok(p)) => {
                self.set_rec(&peer, |r| {
                    r.peer_id = Some(p.id);
                    r.secret = Some(secret);
                    r.port = port;
                });
                self.serve(peer, l);
            }
            _ => tracing::warn!(target: LOG, "could not store the account peer"),
        }
    }

    // ---- target side ----

    /// One ordinary paired device per Accept, named after the requester, once this user confirmed the code.
    async fn issue_pairing(self: Arc<Self>, peer: String) {
        // Test-and-clear in one step: two PAIR_REQs cannot both pass before the mint.
        let rec = self.account.with_keys(|k| {
            let r = k.stored.tunnels.get_mut(&peer)?;
            let snap = r.clone();
            r.pair_allowed = false;
            Some(snap)
        });
        let rec = rec.flatten().unwrap_or_default();
        if let Some(c) = self.chans().get_mut(&peer) {
            c.pair_wanted = false;
        }
        let gw = self.gw.clone();
        let allowed = rec.pair_allowed;
        let answer = tokio::task::spawn_blocking(move || {
            if !(rec.pair_allowed && rec.confirmed && rec.sas_code.is_some()) {
                return json!({"error": "no confirmed accept"});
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
        let issued = answer["device_id"].as_str().map(str::to_string);
        let kept = self.account.with_keys(|k| {
            // get_mut: a pair removed meanwhile is not recreated.
            let r = k.stored.tunnels.get_mut(&peer)?;
            match issued.clone() {
                Some(d) => r.issued_device = Some(d),
                None => r.pair_allowed = allowed, // minting failed: the one issuance is still owed
            }
            Some(())
        });
        if kept.flatten().is_none() {
            // Removed while minting: the token must not outlive the pair, nor be sent.
            if let Some(d) = issued {
                self.revoke_issued(d);
            }
            return;
        }
        self.send(&peer, &frame(PAIR_RESP, 0, answer.to_string().as_bytes()));
    }

    /// What DELETE /api/remote/devices/{id} does: stamp it revoked and hang up its sockets.
    fn revoke_issued(&self, device_id: String) {
        let gw = self.gw.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = gw.devices.revoke(&device_id) {
                tracing::error!(target: LOG, "could not revoke the account peer's device: {e}");
            }
            gw.registry.close_device(&device_id);
        });
    }
}

impl PairHook for Tunnel {
    fn on_accepted(&self, peer: &Peer, i_asked: bool) {
        let (name, kind) = (peer.name.clone(), peer.kind.clone());
        self.set_rec(&peer.device_id, |r| {
            r.name = name;
            r.kind = kind;
            r.pair_allowed = false;
            r.confirmed = false;
            r.sas_code = None;
            r.sas_pending = true;
        });
        if self.ready(&peer.device_id) {
            self.start_sas(&peer.device_id);
        }
        if !i_asked {
            return; // the requester starts the handshake; the code exchange follows it
        }
        let (Some(me), id) = (self.me.upgrade(), peer.device_id.clone()) else { return };
        tokio::spawn(async move { me.ensure_channel(&id).await });
    }

    /// Access goes both ways: each side asks the other for a token, and answers
    /// the other's ask once its own user confirmed (one issuance per confirm).
    fn on_confirmed(&self, peer: &str, _i_asked: bool) {
        self.set_rec(peer, |r| {
            r.confirmed = true;
            r.pair_allowed = r.sas_code.is_some();
        });
        let (Some(me), peer) = (self.me.upgrade(), peer.to_string()) else { return };
        if self.chans().get(&peer).is_some_and(|c| c.pair_wanted) {
            let (me, peer) = (me.clone(), peer.clone());
            tokio::spawn(async move { me.issue_pairing(peer).await });
        }
        // Owner design: phones control computers; a computer never asks a phone for access.
        if self.rec(&peer).kind == "phone" {
            return;
        }
        tokio::spawn(async move {
            if me.ensure_channel(&peer).await {
                me.send(&peer, &frame(PAIR_REQ, 0, &[]));
            }
        });
    }

    /// Finding 4: channel, streams, listener and the stored peer go at once.
    fn on_removed(&self, peer: &str) {
        if let Some(mut c) = self.chans().remove(peer) {
            c.reset();
        }
        if let Some(h) = self.listeners().remove(peer) {
            h.abort();
        }
        let rec = self.account.with_keys(|k| k.stored.tunnels.remove(peer)).flatten().unwrap_or_default();
        // The token this side gave the peer dies with the pair, not only the one it gave us.
        if let Some(d) = rec.issued_device {
            self.revoke_issued(d);
        }
        if let Some(pid) = rec.peer_id {
            let svc = self.peers.clone();
            tokio::task::spawn_blocking(move || svc.store.remove(&pid));
        }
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
    use super::super::e2e::{accepted, connected, peer_sessions, until};
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// Finding 2: the token moves only after BOTH users clicked "Codes match".
    #[tokio::test(flavor = "multi_thread")]
    async fn pairing_waits_for_both_confirmations() {
        let rig = accepted().await;
        rig.laptop.acct.confirm("r1", true).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(rig.desktop.gw.devices.list_devices().is_empty(), "no token before the desktop's own click");
        assert!(rig.laptop.peers.store.list().is_empty());
        rig.desktop.acct.confirm("r1", true).await.unwrap();
        until("laptop peer", || !rig.laptop.peers.store.list().is_empty()).await;
        until("desktop peer", || !rig.desktop.peers.store.list().is_empty()).await;
        assert_eq!(rig.desktop.gw.devices.list_devices().len(), 1);
        assert_eq!(rig.laptop.gw.devices.list_devices().len(), 1, "access goes both ways");
    }

    /// One side's remote access off: only its direction fails; the other still pairs.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_access_off_on_one_side_fails_only_its_direction() {
        let rig = accepted().await;
        rig.desktop.gw.core.settings.update(&json!({"remote": {"enabled": false}})).unwrap();
        rig.desktop.acct.confirm("r1", true).await.unwrap();
        rig.laptop.acct.confirm("r1", true).await.unwrap();
        until("desktop peer", || !rig.desktop.peers.store.list().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(rig.desktop.gw.devices.list_devices().is_empty(), "the desktop issues nothing");
        assert!(rig.laptop.peers.store.list().is_empty());
        assert_eq!(rig.laptop.gw.devices.list_devices().len(), 1);
    }

    /// A replayed PAIR_REQ after the one issuance gets nothing more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replayed_pair_request_issues_nothing_more() {
        let rig = connected().await;
        rig.desktop.tun.on_plain(&rig.laptop.id, &frame(PAIR_REQ, 0, &[]));
        rig.laptop.tun.on_plain(&rig.desktop.id, &frame(PAIR_REQ, 0, &[]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(rig.desktop.gw.devices.list_devices().len(), 1);
        assert_eq!(rig.laptop.gw.devices.list_devices().len(), 1);
    }

    /// Vault frames cross a confirmed channel to the other side's pipe client, peer id attached.
    #[tokio::test(flavor = "multi_thread")]
    async fn vault_frames_reach_the_pipe_only_over_a_confirmed_channel() {
        let rig = connected().await;
        let mut rx = rig.desktop.tun.vault.attach_test_client();
        rig.laptop.tun.clone().vault_out(rig.desktop.id.clone(), b"{\"t\":\"x\"}".to_vec());
        let f = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert_eq!(vault_pipe::decode(&f[4..]), Some((rig.laptop.id.to_ascii_lowercase(), b"{\"t\":\"x\"}".to_vec())));

        let rig = accepted().await; // channel possible, codes not confirmed
        let mut rx = rig.desktop.tun.vault.attach_test_client();
        rig.desktop.tun.on_plain(&rig.laptop.id, &frame(vault_pipe::VAULT, 0, b"{}"));
        rig.laptop.tun.clone().vault_out(rig.desktop.id.clone(), b"{}".to_vec());
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(rx.try_recv().is_err(), "an unconfirmed peer reaches nothing");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn desktop_confirm_alone_issues_nothing_and_cancel_tears_down() {
        let rig = accepted().await;
        rig.desktop.acct.confirm("r1", true).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(rig.desktop.gw.devices.list_devices().is_empty());
        assert!(rig.laptop.gw.devices.list_devices().is_empty(), "the unconfirmed laptop issues nothing");
        assert!(rig.desktop.peers.store.list().is_empty());
        rig.laptop.acct.confirm("r1", false).await.unwrap(); // Cancel
        assert!(!rig.laptop.tun.ready(&rig.desktop.id), "cancel drops the channel");
        assert!(rig.laptop.acct.with_keys(|k| k.stored.peers.is_empty()).unwrap());
    }

    /// Finding 2: a reveal that does not open the commitment gives no code.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reveal_that_breaks_its_commitment_is_refused() {
        let rig = accepted().await;
        let (t, peer) = (&rig.laptop.tun, rig.desktop.id.clone());
        t.set_rec(&peer, |r| {
            r.sas_pending = true;
            r.sas_code = None;
        });
        t.chans().get_mut(&peer).unwrap().sas = Some(Sas { nonce: [1; 32], peer_commit: Some(vec![0; 32]) });
        t.on_plain(&peer, &frame(SAS_REVEAL, 0, &[2; 32]));
        assert!(t.rec(&peer).sas_code.is_none());
        assert!(!t.ready(&peer), "the session is dropped");
    }

    /// Finding 4: pair_removed ends the channel, the listener and the stored peer at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn pair_removed_tears_everything_down() {
        let rig = connected().await;
        let port = rig.laptop.tun.rec(&rig.desktop.id).port;
        rig.relay.push(&rig.laptop.id, json!({"type": "pair_removed", "peer_device_id": rig.desktop.id}));
        rig.relay.push(&rig.desktop.id, json!({"type": "pair_removed", "peer_device_id": rig.laptop.id}));
        until("laptop peer gone", || rig.laptop.peers.store.list().is_empty()).await;
        until("desktop peer gone", || rig.desktop.peers.store.list().is_empty()).await;
        assert!(!rig.laptop.tun.ready(&rig.desktop.id) && !rig.desktop.tun.ready(&rig.laptop.id));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "listener closed");
    }

    /// Finding 5: the listener wants the per-peer secret and a loopback Host/Origin.
    #[tokio::test(flavor = "multi_thread")]
    async fn listener_refuses_requests_without_the_secret() {
        let rig = connected().await;
        let rec = rig.laptop.tun.rec(&rig.desktop.id);
        let (port, secret) = (rec.port, rec.secret.unwrap());
        let ask = |head: String| async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(head.as_bytes()).await.unwrap();
            let mut out = vec![0u8; 64];
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut out)).await.unwrap().unwrap_or(0);
            String::from_utf8_lossy(&out[..n]).to_string()
        };
        let req = |host: &str, extra: &str| format!("GET /remote/v1/sessions HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n");
        let me = format!("127.0.0.1:{port}");
        assert!(ask(req(&me, "")).await.starts_with("HTTP/1.1 403"));
        assert!(ask(req(&me, "CF-Access-Client-Secret: nope\r\n")).await.starts_with("HTTP/1.1 403"));
        let good = format!("CF-Access-Client-Secret: {secret}\r\n");
        assert!(ask(req("evil.example", &good)).await.starts_with("HTTP/1.1 403"), "DNS rebinding");
        assert!(ask(req(&me, &format!("{good}Origin: https://evil.example\r\n"))).await.starts_with("HTTP/1.1 403"));
        // With the secret it reaches the desktop (401: no bearer token here).
        assert!(ask(req(&me, &good)).await.starts_with("HTTP/1.1 401"));
        assert_eq!(peer_sessions(&rig).await.0, 200, "the peer client sends the secret itself");
    }

    /// Finding 6: a peer that ignores the window loses the stream instead of filling memory.
    #[tokio::test(flavor = "multi_thread")]
    async fn data_past_the_window_closes_the_stream() {
        let rig = connected().await;
        let (t, peer) = (&rig.desktop.tun, rig.laptop.id.clone());
        let _held = t.register(&peer, Some(4243)).unwrap(); // nobody drains it (odd: the laptop's parity)
        let chunk = vec![7u8; CHUNK];
        for _ in 0..STREAM_WINDOW / CHUNK {
            t.on_plain(&peer, &frame(DATA, 4243, &chunk));
        }
        assert!(t.chans()[&peer].streams.contains_key(&4243), "within the window");
        t.on_plain(&peer, &frame(DATA, 4243, &chunk));
        assert!(!t.chans()[&peer].streams.contains_key(&4243), "past the window: closed");
    }

    /// Removing a pair revokes the token this side gave the peer, not only the one it holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_pair_revokes_the_token_this_side_issued() {
        let rig = connected().await;
        let dev = rig.desktop.tun.rec(&rig.laptop.id).issued_device.expect("recorded at issuance");
        assert!(rig.desktop.gw.devices.list_devices().iter().any(|d| d.id == dev && d.revoked_at.is_none()));
        rig.relay.push(&rig.desktop.id, json!({"type": "pair_removed", "peer_device_id": rig.laptop.id}));
        until("desktop's device revoked", || rig.desktop.gw.devices.list_devices().iter().any(|d| d.id == dev && d.revoked_at.is_some())).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_pair_requests_issue_one_token() {
        let rig = connected().await;
        let (t, peer) = (&rig.desktop.tun, rig.laptop.id.clone());
        t.set_rec(&peer, |r| r.pair_allowed = true);
        for _ in 0..4 {
            t.on_plain(&peer, &frame(PAIR_REQ, 0, &[]));
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(rig.desktop.gw.devices.list_devices().len(), 2, "the earlier issuance plus exactly one");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_cannot_open_a_stream_id_of_our_parity() {
        let rig = connected().await;
        let (t, peer) = (&rig.desktop.tun, rig.laptop.id.clone()); // desktop: even ids
        t.on_plain(&peer, &frame(OPEN, 2, &[]));
        assert!(!t.chans()[&peer].streams.contains_key(&2), "our parity: refused");
        let (sid, ..) = t.register(&peer, None).unwrap();
        assert_eq!(sid & 1, 0);
        t.chans().get_mut(&peer).unwrap().next_sid = (sid / 2).wrapping_sub(1);
        let (again, ..) = t.register(&peer, None).unwrap();
        assert_ne!(again, sid, "the allocator skips ids in use");
        t.account.with_keys(|k| k.stored.device_id = None);
        assert!(t.register(&peer, Some(5)).is_none(), "unknown own id: no streams");
    }

    /// Phones control computers; a computer never asks a phone for access.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_pair_request_is_sent_to_a_phone() {
        let rig = accepted().await;
        rig.laptop.tun.set_rec(&rig.desktop.id, |r| r.kind = "phone".into());
        rig.laptop.acct.confirm("r1", true).await.unwrap();
        rig.desktop.acct.confirm("r1", true).await.unwrap();
        until("laptop issued to the phone", || rig.laptop.gw.devices.list_devices().len() == 1).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(rig.desktop.gw.devices.list_devices().is_empty(), "the laptop never asked the phone");
    }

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
