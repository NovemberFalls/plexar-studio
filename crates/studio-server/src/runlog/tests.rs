use super::*;

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path().to_path_buf());
    (d, s)
}

fn e(id: &str, ts: f64, desc: &str) -> Value {
    json!({"id": id, "kind": "claude_agent", "parent_session_id": "p1", "description": desc, "status": "done", "ts": ts})
}

#[test]
fn record_dedupes_by_id_and_survives_reload() {
    let (d, s) = store();
    assert!(s.record(e("a", 10.0, "one")));
    assert!(!s.record(e("a", 11.0, "again")));
    assert!(!s.record(json!({"kind": "worker"})), "no id, no entry");
    assert!(s.wants("b") && !s.wants("a"));
    let again = Store::new(d.path().to_path_buf());
    assert!(!again.record(e("a", 12.0, "x")), "dedupe reads the file");
    assert_eq!(again.query("", "", "", 10, None).len(), 1);
}

#[test]
fn long_text_is_clipped() {
    let (_d, s) = store();
    s.record(json!({"id": "a", "result_preview": "x".repeat(5000)}));
    assert_eq!(s.get("a").unwrap()["result_preview"].as_str().unwrap().len(), 2000);
}

#[test]
fn prune_90_days_keeps_recent_and_zero_keeps_all() {
    assert_eq!(DEFAULT_RETENTION_DAYS, 90);
    let (_d, s) = store();
    let at = 1_000.0 * DAY_S;
    s.record(e("old", at - 91.0 * DAY_S, "old"));
    s.record(e("new", at - 89.0 * DAY_S, "new"));
    assert_eq!(s.retention_days(), 90);
    assert_eq!(s.prune(0, at), 0);
    assert_eq!(s.prune(90, at), 1);
    assert!(s.get("old").is_none() && s.get("new").is_some());
}

#[test]
fn query_filters_orders_and_pages() {
    let (_d, s) = store();
    s.record(e("a", 1.0, "Fix the Parser"));
    s.record(json!({"id": "b", "kind": "codex_exec", "parent_session_id": "p2", "description": "other", "ts": 2.0}));
    s.record(e("c", 3.0, "write docs"));
    let ids = |v: Vec<Value>| v.iter().map(|x| x["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids(s.query("", "", "", 10, None)), ["c", "b", "a"]);
    assert_eq!(ids(s.query("parser", "", "", 10, None)), ["a"]);
    assert_eq!(ids(s.query("", "p2", "", 10, None)), ["b"]);
    assert_eq!(ids(s.query("", "", "claude_agent", 10, None)), ["c", "a"]);
    assert_eq!(ids(s.query("", "", "", 10, Some(3.0))), ["b", "a"]);
    assert_eq!(ids(s.query("", "", "", 1, None)), ["c"]);
}

#[test]
fn clear_and_settings_round_trip() {
    let (_d, s) = store();
    s.record(e("a", 1.0, "x"));
    assert!(s.clear());
    assert!(s.query("", "", "", 10, None).is_empty());
    assert!(s.clear(), "clearing nothing is fine");
    assert!(s.set_retention_days(7));
    assert_eq!(s.retention_days(), 7);
}

fn q_enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn test_router(roots: Vec<PathBuf>, home: PathBuf) -> (tempfile::TempDir, Router) {
    let d = tempfile::tempdir().unwrap();
    let api = Arc::new(
        RunlogApi::new(Arc::new(Store::new(d.path().to_path_buf())))
            .with_home(home)
            .with_roots(Arc::new(move || roots.clone())),
    );
    (d, router(api))
}

async fn get_uri(app: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8787")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

fn write_png(path: &Path, secs: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    // Minimal valid 8-byte PNG header + payload.
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
}

#[tokio::test]
async fn pictures_scan_skips_ignored_sorts_caps_and_guards() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_png(&home.path().join("home_img.png"), 9_000_000);
    for dir in ["node_modules", ".git", "target"] {
        write_png(&proj.path().join(dir).join("skip.png"), 9_000_000);
    }
    for i in 0..15u64 {
        write_png(&proj.path().join(format!("img_{i:02}.png")), 1_700_000_000 + i);
    }
    write_png(&outside.path().join("secret.png"), 9_000_000);

    let (_sd, app) = test_router(vec![home.path().to_path_buf(), proj.path().to_path_buf()], home.path().to_path_buf());
    let (status, _, bytes) = get_uri(&app, "/api/runlog/pictures").await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let pics = body["pictures"].as_array().unwrap();
    assert_eq!(pics.len(), 12, "capped at 12");
    assert_eq!(pics[0]["name"], "img_14.png", "newest first");
    assert_eq!(pics[11]["name"], "img_03.png");
    assert!(pics.iter().all(|p| p["name"] != "skip.png" && p["name"] != "home_img.png"));

    let (status, _, _) = get_uri(&app, &format!("/api/runlog/pictures?workdir={}", q_enc(&outside.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = get_uri(&app, &format!("/api/runlog/pictures?workdir={}", q_enc(&home.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "home dir must be excluded as a root");
}

#[tokio::test]
async fn picture_serve_valid_and_rejects_outside_traversal_and_ext() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let ok_png = proj.path().join("shot.png");
    let bad_ext = proj.path().join("note.txt");
    let ext_png = outside.path().join("secret.png");
    write_png(&ok_png, 1_700_000_100);
    std::fs::write(&bad_ext, "hello").unwrap();
    write_png(&ext_png, 1_700_000_100);

    let (_sd, app) = test_router(vec![proj.path().to_path_buf()], home.path().to_path_buf());
    let (status, headers, bytes) = get_uri(&app, &format!("/api/runlog/picture?path={}", q_enc(&ok_png.to_string_lossy()))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, max-age=30");
    assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");

    let (status, _, _) = get_uri(&app, &format!("/api/runlog/picture?path={}", q_enc(&ext_png.to_string_lossy()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let trav = proj.path().join("..").join(outside.path().file_name().unwrap()).join("secret.png");
    let (status, _, _) = get_uri(&app, &format!("/api/runlog/picture?path={}", q_enc(&trav.to_string_lossy()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = get_uri(&app, &format!("/api/runlog/picture?path={}", q_enc(&bad_ext.to_string_lossy()))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn roadmap_reads_valid_missing_malformed_and_rejects_outside() {
    let home = tempfile::tempdir().unwrap();
    let proj_ok = tempfile::tempdir().unwrap();
    let proj_empty = tempfile::tempdir().unwrap();
    let proj_bad = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();

    std::fs::create_dir_all(proj_ok.path().join("docs")).unwrap();
    std::fs::write(proj_ok.path().join("docs").join("roadmap.json"), r#"{"title":"Ship v4","steps":[]}"#).unwrap();
    std::fs::create_dir_all(proj_bad.path().join("docs")).unwrap();
    std::fs::write(proj_bad.path().join("docs").join("roadmap.json"), "{not json").unwrap();

    let (_sd, app) = test_router(
        vec![proj_ok.path().to_path_buf(), proj_empty.path().to_path_buf(), proj_bad.path().to_path_buf()],
        home.path().to_path_buf(),
    );

    let (status, _, bytes) = get_uri(&app, &format!("/api/runlog/roadmap?workdir={}", q_enc(&proj_ok.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["present"], true);
    assert_eq!(body["roadmap"]["title"], "Ship v4");

    let (status, _, bytes) = get_uri(&app, &format!("/api/runlog/roadmap?workdir={}", q_enc(&proj_empty.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["present"], false);
    assert!(body.get("error").is_none());

    let (status, _, bytes) = get_uri(&app, &format!("/api/runlog/roadmap?workdir={}", q_enc(&proj_bad.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["present"], false);
    assert!(body["error"].is_string());

    let (status, _, _) = get_uri(&app, &format!("/api/runlog/roadmap?workdir={}", q_enc(&outside.path().to_string_lossy()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
