use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use std::sync::Mutex;
use tower::ServiceExt;

fn sess(id: &str, harness: &str, state: &'static str) -> Arc<TerminalSession> {
    let mut s = TerminalSession::bare(id, harness, "C:/repo");
    s.tracker.get_mut().unwrap().state = state;
    Arc::new(s)
}

type Sent = Arc<Mutex<Vec<(String, String)>>>;

fn fx() -> (Router, Arc<FleetApi>, Sent, Arc<PtyManager>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(dir.path(), 8520));
    mgr.insert(sess("a", "claude-code", "busy"));
    mgr.insert(sess("b", "codex", "idle"));
    mgr.insert(sess("c", "shell", "busy"));
    mgr.insert(sess("d", "claude-code", "waiting"));
    let sent: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let s2 = sent.clone();
    let api = Arc::new(FleetApi::new(mgr.clone()).with_writer(Arc::new(move |id, d| {
        s2.lock().unwrap().push((id, d.to_string()));
        Box::pin(async { true })
    })));
    (router(api.clone()), api, sent, mgr, dir)
}

async fn post(app: &Router, uri: &str, b: Value) -> (StatusCode, Value) {
    let r = Request::post(uri).header("host", "127.0.0.1:8520").header("content-type", "application/json").body(Body::from(b.to_string())).unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    let st = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[test]
fn counts_use_activity_state() {
    let (_, api, _, _m, _d) = fx();
    let c = api.counts();
    assert_eq!((c["live"].as_u64(), c["busy"].as_u64(), c["idle"].as_u64(), c["waiting"].as_u64()), (Some(4), Some(2), Some(1), Some(1)));
}

#[tokio::test]
async fn interrupt_scopes_and_keys() {
    let (app, _, sent, _m, _d) = fx();
    let (st, r) = post(&app, "/api/fleet/interrupt", json!({"scope": "busy"})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["results"].as_array().unwrap().len(), 2);
    let mut got = sent.lock().unwrap().clone();
    got.sort();
    assert_eq!(got, vec![("a".into(), "\x1b".into()), ("c".into(), "\x03".into())]);
    sent.lock().unwrap().clear();
    post(&app, "/api/fleet/interrupt", json!({"scope": ["b", "nope"]})).await;
    assert_eq!(sent.lock().unwrap().clone(), vec![("b".to_string(), "\x1b".to_string())]);
    sent.lock().unwrap().clear();
    post(&app, "/api/fleet/interrupt", json!({"scope": "all"})).await;
    assert_eq!(sent.lock().unwrap().len(), 4);
    let (st, _) = post(&app, "/api/fleet/interrupt", json!({"scope": "weird"})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn end_refuses_without_confirm_then_kills() {
    let (app, _, _, mgr, _d) = fx();
    let (st, _) = post(&app, "/api/fleet/end", json!({"scope": "all"})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = post(&app, "/api/fleet/end", json!({"scope": "all", "confirm": "yes"})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(mgr.all().len(), 4);
    let (st, r) = post(&app, "/api/fleet/end", json!({"session_ids": ["a", "b"], "confirm": true})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["results"].as_array().unwrap().len(), 2);
    assert_eq!(mgr.all().len(), 2);
    let (_, r) = post(&app, "/api/fleet/end", json!({"scope": "all", "confirm": true})).await;
    assert_eq!(r["results"].as_array().unwrap().len(), 2);
    assert!(mgr.all().is_empty());
}
