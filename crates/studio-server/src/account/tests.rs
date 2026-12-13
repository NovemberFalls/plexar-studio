use super::keys::{signed_string, Keys};
use super::*;
use axum::body::Body;
use axum::http::Request;
use axum::Router;
use http_body_util::BodyExt;
use std::sync::atomic::AtomicUsize;
use tower::ServiceExt;

fn sidecar(name: &str, enabled: bool, url: &str) -> (Arc<Account>, Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    SettingsStore::new(dir.path()).update(&json!({"remote": {"account": {"enabled": enabled, "service_url": url}}})).unwrap();
    let a = Account::new(dir.path().to_path_buf(), name.into());
    let r = router(a.clone());
    (a, r, dir)
}

async fn api(r: &Router, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut b = Request::builder().method(method).uri(path).header("host", "127.0.0.1:8520");
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let req = b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_default()).unwrap();
    let resp = r.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn until<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn signing_helpers_match_protocol() {
    // Finding 9: the account and device ids are part of what is signed.
    assert_eq!(
        signed_string("acc", "dev", "GET", "/v1/devices", 5, b""),
        "plexar-v1\nacc\ndev\nGET\n/v1/devices\n5\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

/// Finding 1: a connect_result counts only for a request made here, or one accepted here.
#[tokio::test]
async fn unsolicited_or_mismatched_connect_results_are_ignored() {
    let (a, _r, _dir) = sidecar("box", true, "http://127.0.0.1:9");
    a.lock().keys = Some(Keys::generate());
    let hook = Arc::new(Count::default());
    a.set_hook(hook.clone());
    let peer = |id: &str, key: &str| json!({"device_id": id, "name": "x", "kind": "computer", "pubkey": key});
    let attacker = Keys::generate().pubkey();
    let result = |rid: &str, p: Value| json!({"type": "connect_result", "request_id": rid, "result": "accepted", "peer": p}).to_string();
    let peers = |a: &Account| a.lock().keys.as_ref().unwrap().stored.peers.len();

    // Nothing asked, nothing accepted.
    a.on_text(&result("r0", peer(&"e".repeat(32), &attacker)));
    // An outgoing request to B answered with another device.
    a.lock().outgoing.push(Outgoing { request_id: "r1".into(), to_device_id: "b".repeat(32), to_name: "b".into(), code: String::new(), state: "pending", created: now_ms() });
    a.on_text(&result("r1", peer(&"e".repeat(32), &attacker)));
    // An incoming request from C (key K) accepted here, answered with another key.
    let k = Keys::generate().pubkey();
    a.lock().incoming.push(Incoming { request_id: "r2".into(), from: peer_of(&peer(&"c".repeat(32), &k)), expires_at: u64::MAX, state: "accepted", code: String::new() });
    a.on_text(&result("r2", peer(&"c".repeat(32), &attacker)));
    // ... or one that was never accepted here.
    a.lock().incoming.push(Incoming { request_id: "r3".into(), from: peer_of(&peer(&"d".repeat(32), &k)), expires_at: u64::MAX, state: "pending", code: String::new() });
    a.on_text(&result("r3", peer(&"d".repeat(32), &k)));
    assert_eq!((peers(&a), hook.0.load(Ordering::SeqCst)), (0, 0), "no pair from any of these");

    // The genuine ones do count.
    a.on_text(&result("r2", peer(&"c".repeat(32), &k)));
    a.on_text(&result("r1", peer(&"b".repeat(32), &attacker)));
    assert_eq!((peers(&a), hook.0.load(Ordering::SeqCst)), (2, 2));
}

#[tokio::test]
async fn toggle_off_makes_no_network_call() {
    // A real listener stands in for the service: it must never see a connection.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    tokio::spawn(async move {
        while l.accept().await.is_ok() {
            h.fetch_add(1, Ordering::SeqCst);
        }
    });
    let (a, r, dir) = sidecar("box", false, &url);
    // Even a stored identity must not tempt the socket loop out.
    let mut k = Keys::generate();
    k.stored.account_id = Some("a".repeat(64));
    k.stored.device_id = Some("d".repeat(32));
    k.save(&dir.path().join("account.json")).unwrap();
    let a2 = Account::new(dir.path().to_path_buf(), "box".into());
    let r2 = router(a2.clone());
    let tasks = [a.start(), a2.start()];

    for r in [&r, &r2] {
        assert_eq!(api(r, "GET", "/api/account", None).await.1["status"], "off");
        assert_eq!(api(r, "POST", "/api/account/signin", None).await, (409, json!({"error": "disabled", "message": "The Plexar account is turned off."})));
        assert_eq!(api(r, "POST", "/api/account/signin", Some(json!({"provider": "github"}))).await.0, 409);
        assert_eq!(api(r, "POST", "/api/account/signin", Some(json!({"provider": "gitlab"}))).await.0, 400);
        assert_eq!(api(r, "GET", "/api/account/devices", None).await.0, 409);
        assert_eq!(api(r, "POST", "/api/account/connect", Some(json!({"device_id": "d".repeat(32)}))).await.0, 409);
        assert_eq!(api(r, "GET", "/api/account/requests", None).await, (200, json!({"incoming": [], "outgoing": []})));
        assert_eq!(api(r, "POST", "/api/account/requests/x", Some(json!({"accept": true}))).await.0, 409);
        assert_eq!(api(r, "POST", "/api/account/signout", None).await.0, 409);
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    tasks.iter().for_each(|t| t.abort());
    assert_eq!(a.net_calls.load(Ordering::SeqCst) + a2.net_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(dir.path().join("account.json").exists(), "toggle off keeps the identity");
}

// ---- end to end against the real local service (needs node + remote-service/node_modules) ----

struct Proc(std::process::Child);
impl Drop for Proc {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = crate::process::hidden_command("taskkill").args(["/PID", &self.0.id().to_string(), "/T", "/F"]).output();
        let _ = self.0.kill();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[derive(Default)]
struct Count(AtomicUsize);
impl PairHook for Count {
    fn on_accepted(&self, _p: &Peer, _i_asked: bool) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The browser half of sign-in: follow login_url to the (fake) provider and back.
async fn browser_login(svc: &str, login_url: &str, sub: &str) {
    let c = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    // wrangler dev reports the custom-domain origin (wrangler.toml routes): keep the path, hit the local service.
    let u = reqwest::Url::parse(login_url).unwrap();
    let r = c.get(format!("{svc}{}?{}", u.path(), u.query().unwrap_or(""))).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 302);
    let loc = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let q: HashMap<String, String> = loc.query_pairs().into_owned().collect();
    let cookie = r.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();
    let cb = c
        .get(format!("{svc}/auth/google/callback?code={sub}.{}&state={}", q["nonce"], q["state"]))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cb.status().as_u16(), 200);
    let page = cb.text().await.unwrap();
    assert!(page.contains("Add <strong>") && page.contains("Only continue if"), "{page}");
    // Finding 3: the device is added only on Continue.
    let ok = c
        .post(format!("{svc}/auth/confirm"))
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("state={}&action=continue", q["state"]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs node: starts wrangler dev --local and a fake OIDC issuer"]
async fn two_sidecars_meet_through_the_local_service() {
    let svc_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../remote-service");
    let issuer_js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/account/fake_issuer.mjs");
    let mut issuer = crate::process::hidden_command("node").arg(&issuer_js).stdout(std::process::Stdio::piped()).spawn().expect("node");
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(issuer.stdout.take().unwrap()), &mut line).unwrap();
    let _issuer = Proc(issuer);
    let f = format!("http://127.0.0.1:{}", line.trim());

    let (port, persist) = (free_port(), tempfile::tempdir().unwrap());
    let vars = [
        "GOOGLE_CLIENT_ID:test-client".to_string(),
        "GOOGLE_CLIENT_SECRET:test-secret".to_string(),
        format!("GOOGLE_AUTH_URL:{f}/auth"),
        format!("GOOGLE_TOKEN_URL:{f}/token"),
        format!("GOOGLE_JWKS_URL:{f}/jwks"),
        "GOOGLE_ISSUER:https://issuer.test".to_string(),
        "ACCOUNT_ID_KEY:local-test-key".to_string(),
    ];
    let mut cmd = crate::process::hidden_command("node");
    cmd.current_dir(&svc_dir)
        .args(["node_modules/wrangler/bin/wrangler.js", "dev", "--local", "--ip", "127.0.0.1", "--port", &port.to_string()])
        .args(["--inspector-port", &free_port().to_string(), "--persist-to"])
        .arg(persist.path())
        .env("WRANGLER_SEND_METRICS", "false")
        .env("CI", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for v in &vars {
        cmd.args(["--var", v]);
    }
    let _wrangler = Proc(cmd.spawn().expect("wrangler"));
    let svc = format!("http://127.0.0.1:{port}");
    let mut up = false;
    for _ in 0..180 {
        if reqwest::get(format!("{svc}/health")).await.is_ok_and(|r| r.status().is_success()) {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(up, "local service did not start");

    let (a, ra, _da) = sidecar("laptop", true, &svc);
    let (b, rb, _db) = sidecar("desktop", true, &svc);
    let (ha, hb) = (Arc::new(Count::default()), Arc::new(Count::default()));
    a.set_hook(ha.clone());
    b.set_hook(hb.clone());
    let _tasks = [a.start(), b.start()];

    for (acct, r) in [(&a, &ra), (&b, &rb)] {
        let (st, v) = api(r, "POST", "/api/account/signin", None).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(acct.status()["status"], "signing_in");
        browser_login(&svc, v["login_url"].as_str().unwrap(), "alice").await;
        until("online", || acct.status()["status"] == "online").await;
    }
    assert_eq!(a.status()["account_id"], b.status()["account_id"]);
    let b_id = s(&b.status()["device_id"]);

    // Each sees the other, online.
    let mut seen = false;
    for _ in 0..50 {
        let (st, v) = api(&ra, "GET", "/api/account/devices", None).await;
        assert_eq!(st, 200, "{v}");
        let list = v["devices"].as_array().unwrap().clone();
        assert_eq!(list.len(), 2);
        assert_eq!(list.iter().filter(|d| d["this_device"] == true).count(), 1);
        if list.iter().any(|d| d["device_id"] == b_id.as_str() && d["online"] == true && d["name"] == "desktop") {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen, "laptop sees desktop online");

    // Connect, accept, both see the pair.
    let (st, v) = api(&ra, "POST", "/api/account/connect", Some(json!({"device_id": b_id}))).await;
    assert_eq!(st, 200, "{v}");
    let rid = s(&v["request_id"]);
    until("incoming request", || b.requests()["incoming"].as_array().unwrap().len() == 1).await;
    let inc = b.requests()["incoming"][0].clone();
    assert_eq!(inc["request_id"], rid.as_str());
    assert_eq!(inc["from_name"], "laptop");
    assert_eq!(inc["code"], "", "no code before Accept");
    assert_eq!(api(&rb, "POST", &format!("/api/account/requests/{rid}"), Some(json!({"accept": true}))).await, (200, json!({"ok": true})));
    until("accepted", || a.requests()["outgoing"][0]["state"] == "accepted").await;
    assert_eq!(b.requests()["incoming"][0]["state"], "accepted");
    until("hooks", || ha.0.load(Ordering::SeqCst) == 1 && hb.0.load(Ordering::SeqCst) == 1).await;
    for r in [&ra, &rb] {
        let v = api(r, "GET", "/api/account/devices", None).await.1;
        assert!(v["devices"].as_array().unwrap().iter().any(|d| d["this_device"] == false && d["paired"] == true), "{v}");
    }

    // Sign out forgets the local identity.
    assert_eq!(api(&ra, "POST", "/api/account/signout", None).await, (200, json!({"ok": true})));
    assert_eq!(a.status()["status"], "signed_out");
    assert!(!_da.path().join("account.json").exists());
}
