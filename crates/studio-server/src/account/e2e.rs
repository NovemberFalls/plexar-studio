//! B2/B3 end to end: two sidecars (Account + Tunnel + gateway + peer client)
//! through an in-process fake of the service's relay socket (PROTOCOL.md
//! "Binary frames"), which records every payload it forwards.

use super::keys::Keys;
use super::tunnel::Tunnel;
use super::*;
use crate::pty_manager::{PtyManager, TerminalSession};
use crate::remote::gateway::{Hooks, RemoteGateway};
use crate::remote::peers::PeerService;
use crate::routes::AppState;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use http_body_util::BodyExt;
use tower::ServiceExt;

pub(super) const MARKER: &str = "PLAINTEXT-MARKER-7f3a9c";

#[derive(Default)]
pub(super) struct Relay {
    socks: Mutex<HashMap<String, mpsc::UnboundedSender<WsMsg>>>,
    pub captured: Mutex<Vec<Vec<u8>>>,
}

impl Relay {
    pub(super) fn push(&self, to: &str, v: Value) {
        if let Some(tx) = self.socks.lock().unwrap().get(to) {
            let _ = tx.send(WsMsg::Text(v.to_string().into()));
        }
    }
}

async fn socket(State(r): State<Arc<Relay>>, headers: HeaderMap, ws: WebSocketUpgrade) -> axum::response::Response {
    let me = headers["x-plexar-device"].to_str().unwrap().to_string();
    ws.on_upgrade(move |sock| relay_conn(r, me, sock))
}

async fn relay_conn(r: Arc<Relay>, me: String, sock: WebSocket) {
    let (mut sink, mut stream) = sock.split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = tx.send(WsMsg::Text(json!({"type": "hello", "device_id": me, "online": []}).to_string().into()));
    r.socks.lock().unwrap().insert(me.clone(), tx);
    let src: Vec<u8> = (0..16).map(|i| u8::from_str_radix(&me[i * 2..i * 2 + 2], 16).unwrap()).collect();
    loop {
        tokio::select! {
            m = stream.next() => match m {
                Some(Ok(WsMsg::Binary(b))) if b.len() >= 16 => {
                    let to: String = b[..16].iter().map(|x| format!("{x:02x}")).collect();
                    r.captured.lock().unwrap().push(b[16..].to_vec());
                    let out = [src.clone(), b[16..].to_vec()].concat();
                    if let Some(tx) = r.socks.lock().unwrap().get(&to) {
                        let _ = tx.send(WsMsg::Binary(out.into()));
                    }
                }
                Some(Ok(_)) => {}
                _ => break,
            },
            Some(out) = rx.recv() => if sink.send(out).await.is_err() { break },
        }
    }
}

pub(super) struct Side {
    pub acct: Arc<Account>,
    pub gw: Arc<RemoteGateway>,
    pub peers: Arc<PeerService>,
    pub terminals: Arc<PtyManager>,
    pub id: String,
    pub pubkey: String,
    pub dir: tempfile::TempDir,
    pub tun: Arc<Tunnel>,
}

fn side(url: &str, name: &str, id: &str) -> Side {
    let dir = tempfile::tempdir().unwrap();
    SettingsStore::new(dir.path())
        .update(&json!({"remote": {"enabled": true, "account": {"enabled": true, "service_url": url}}}))
        .unwrap();
    let mut k = Keys::generate();
    k.stored.account_id = Some("a".repeat(64));
    k.stored.device_id = Some(id.into());
    k.save(&dir.path().join("account.json")).unwrap();
    let acct = Account::new(dir.path().to_path_buf(), name.into());
    acct.start();
    let core = Arc::new(AppState::new(SettingsStore::new(dir.path())));
    let terminals = Arc::new(PtyManager::new(dir.path(), 8520));
    let gw = RemoteGateway::new(core.clone(), terminals.clone(), dir.path(), Hooks::default());
    let peers = PeerService::new(core, dir.path());
    let tun = Tunnel::start(acct.clone(), gw.clone(), peers.clone());
    Side { acct, gw, peers, terminals, id: id.into(), pubkey: k.pubkey(), dir, tun }
}

pub(super) struct Rig {
    pub laptop: Side,
    pub desktop: Side,
    pub relay: Arc<Relay>,
    pub peer_id: String,
}

pub(super) async fn until<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Both sides online at the fake relay, the laptop's request "r1" accepted on
/// the desktop, and both screens showing the short code (nobody confirmed yet).
pub(super) async fn accepted() -> Rig {
    let relay = Arc::new(Relay::default());
    let app = axum::Router::new().route("/v1/socket", get(socket)).with_state(relay.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let laptop = side(&url, "laptop", &"aa".repeat(16));
    let desktop = side(&url, "desktop", &"bb".repeat(16));
    until("online", || laptop.acct.status()["status"] == "online" && desktop.acct.status()["status"] == "online").await;
    let s = Arc::new(TerminalSession::bare("sess-1", "claude", &desktop.dir.path().to_string_lossy()));
    s.meta.lock().unwrap().name = MARKER.into();
    desktop.terminals.insert(s);

    let peer = |x: &Side, name: &str| json!({"device_id": x.id, "name": name, "kind": "computer", "pubkey": x.pubkey});
    // What connect() and respond() leave behind on each side.
    laptop.acct.lock().outgoing.push(Outgoing { request_id: "r1".into(), to_device_id: desktop.id.clone(), to_name: "desktop".into(), code: String::new(), state: "pending", created: now_ms() });
    desktop.acct.lock().incoming.push(Incoming { request_id: "r1".into(), from: peer_of(&peer(&laptop, "laptop")), expires_at: u64::MAX, state: "accepted", code: String::new() });
    relay.push(&desktop.id, json!({"type": "connect_result", "request_id": "r1", "result": "accepted", "peer": peer(&laptop, "laptop")}));
    relay.push(&laptop.id, json!({"type": "connect_result", "request_id": "r1", "result": "accepted", "peer": peer(&desktop, "desktop")}));

    let code = |x: &Side| {
        let r = x.acct.requests();
        let v = if r["outgoing"][0].is_null() { r["incoming"][0]["code"].clone() } else { r["outgoing"][0]["code"].clone() };
        v.as_str().unwrap_or_default().to_string()
    };
    until("both codes", || !code(&laptop).is_empty() && !code(&desktop).is_empty()).await;
    assert_eq!(code(&laptop), code(&desktop), "both screens show the same code");
    Rig { peer_id: String::new(), laptop, desktop, relay }
}

/// `accepted()`, both users clicked "Codes match", and each side holds an ordinary peer for the other.
pub(super) async fn connected() -> Rig {
    let mut rig = accepted().await;
    rig.desktop.acct.confirm("r1", true).await.unwrap();
    rig.laptop.acct.confirm("r1", true).await.unwrap();
    until("laptop peer added", || !rig.laptop.peers.store.list().is_empty()).await;
    until("desktop peer added", || !rig.desktop.peers.store.list().is_empty()).await;
    assert_eq!(rig.desktop.peers.store.list()[0].label, "laptop");
    let p = rig.laptop.peers.store.list().remove(0);
    assert_eq!(p.label, "desktop");
    assert!(p.url.starts_with("http://127.0.0.1:"));
    rig.peer_id = p.id;
    rig
}

/// The laptop's existing peer route: GET /api/peers/{id}/sessions.
pub(super) async fn peer_sessions(rig: &Rig) -> (u16, Value) {
    let req = axum::http::Request::builder()
        .uri(format!("/api/peers/{}/sessions", rig.peer_id))
        .header("host", "127.0.0.1:8520")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = crate::remote::peers::router(rig.laptop.peers.clone()).oneshot(req).await.unwrap();
    let st = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_sees_only_ciphertext() {
    let rig = connected().await;
    let (st, v) = peer_sessions(&rig).await;
    assert_eq!(st, 200, "{v}");
    assert!(v.to_string().contains(MARKER), "the marker made the trip: {v}");
    let frames = rig.relay.captured.lock().unwrap().clone();
    assert!(frames.len() > 4, "traffic went through the relay");
    let token = rig.laptop.peers.store.token(&rig.peer_id).unwrap();
    for f in &frames {
        for needle in [MARKER.as_bytes(), token.as_bytes(), b"/remote/v1", b"HTTP/1.1"] {
            assert!(!f.windows(needle.len()).any(|w| w == needle), "plaintext leaked to the relay");
        }
    }
}
