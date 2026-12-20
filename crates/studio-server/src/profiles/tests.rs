use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn prof(id: &str, harness: &str) -> Profile {
    Profile {
        id: id.into(), name: "Fast".into(), harness: harness.into(), provider: "anthropic".into(), model: "m".into(),
        effort: "high".into(), permission: "plan".into(), bypass: true, working_dir: Some("/w".into()),
        mcp_servers: Some(vec!["fs".into()]),
    }
}

#[test]
fn validation() {
    let dir = tempfile::tempdir().unwrap();
    let s = ProfileStore::new(dir.path());
    assert!(s.validate(&prof("ok-1", "codex")).is_ok());
    assert!(s.validate(&prof("Bad", "codex")).is_err());
    assert!(s.validate(&prof("", "codex")).is_err());
    assert!(s.validate(&prof("x", "nope")).is_err());
    let mut p = prof("x", "codex");
    p.name = "  ".into();
    assert!(s.validate(&p).is_err());
}

#[test]
fn round_trip_and_routes() {
    let dir = tempfile::tempdir().unwrap();
    let s = ProfileStore::new(dir.path());
    s.put(prof("a", "claude-code")).unwrap();
    s.put(prof("b", "shell")).unwrap();
    let mut a2 = prof("a", "claude-code");
    a2.name = "Renamed".into();
    s.put(a2).unwrap();
    let all = ProfileStore::new(dir.path()).list();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].name, "Renamed");
    assert_eq!(all[0].mcp_servers.as_deref(), Some(&["fs".to_string()][..]));
    assert!(s.delete("b").unwrap());
    assert!(!s.delete("b").unwrap());

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let app = router(Arc::new(ProfilesApi::new(dir.path())));
    let call = |m: &str, uri: &str, body: &str| {
        let req = Request::builder().method(m).uri(uri).header("host", "127.0.0.1:8520").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let app = app.clone();
        rt.block_on(async move {
            let res = app.oneshot(req).await.unwrap();
            let st = res.status().as_u16();
            let b = res.into_body().collect().await.unwrap().to_bytes();
            (st, serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null))
        })
    };
    let (st, v) = call("GET", "/api/profiles", "");
    assert_eq!((st, v["profiles"].as_array().unwrap().len()), (200, 1));
    assert_eq!(call("PUT", "/api/profiles/c", r#"{"name":"C","harness":"codex"}"#).0, 200);
    assert_eq!(call("PUT", "/api/profiles/c", r#"{"name":"C","harness":"ghost"}"#).0, 400);
    assert_eq!(call("PUT", "/api/profiles/Bad", r#"{"name":"C","harness":"codex"}"#).0, 400);
    assert_eq!(call("DELETE", "/api/profiles/c", "").0, 200);
    assert_eq!(call("DELETE", "/api/profiles/c", "").0, 404);
}
