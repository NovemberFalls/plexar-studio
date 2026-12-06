//! Port of `web/tests/test_logs.py` (the tail, redaction, retained and route
//! halves; the Python handler-installation tests belong to `logging.rs`).

use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn rig(max_bytes: u64) -> (tempfile::TempDir, PathBuf, Router, Arc<BasicLogControl>) {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("studio.log");
    let ctl = Arc::new(BasicLogControl::new(path.clone()).with_rotation(max_bytes, 3));
    let app = router(ctl.clone() as Arc<dyn LogControl>);
    (d, path, app, ctl)
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<&str>, origin: Option<&str>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let req = match body {
        Some(s) => b.header("content-type", "application/json").body(Body::from(s.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// ---- tail -----------------------------------------------------------------

#[test]
fn tail_returns_last_n_lines_in_order() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.log");
    std::fs::write(&p, (0..10).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
    let (lines, truncated, size) = tail_file(&p, 3);
    assert_eq!(lines, vec!["line 7", "line 8", "line 9"]);
    assert!(truncated, "more lines existed than were returned");
    assert!(size > 0);
}

#[test]
fn tail_of_short_file_returns_everything_untruncated() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.log");
    std::fs::write(&p, "one\ntwo\n").unwrap();
    let (lines, truncated, _) = tail_file(&p, 100);
    assert_eq!(lines, vec!["one", "two"]);
    assert!(!truncated);
}

#[test]
fn tail_spanning_multiple_blocks() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.log");
    // ~150 KiB: several 64 KiB blocks.
    let body: String = (0..5000).map(|i| format!("line {i} {}\n", "x".repeat(20))).collect();
    std::fs::write(&p, &body).unwrap();
    let (lines, truncated, size) = tail_file(&p, 1000);
    assert_eq!(lines.len(), 1000);
    assert_eq!(lines[0], format!("line 4000 {}", "x".repeat(20)));
    assert_eq!(lines[999], format!("line 4999 {}", "x".repeat(20)));
    assert!(truncated);
    assert_eq!(size, body.len() as u64);
}

#[test]
fn tail_missing_file_is_clean_empty() {
    let d = tempfile::tempdir().unwrap();
    let (lines, truncated, size) = tail_file(&d.path().join("nope.log"), 100);
    assert!(lines.is_empty());
    assert!(!truncated);
    assert_eq!(size, 0);
}

#[test]
fn tail_drops_a_partial_first_line_when_it_did_not_reach_byte_zero() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.log");
    let long = "y".repeat(200_000);
    std::fs::write(&p, format!("{long}\nlast\n")).unwrap();
    let (lines, truncated, _) = tail_file(&p, 1);
    assert_eq!(lines, vec!["last"]);
    assert!(truncated);
}

// ---- redaction --------------------------------------------------------------

#[test]
fn redaction_hides_key_shapes() {
    for secret in ["sk-ant-api03-AAAAbbbbCCCCddddEEEEffff", "sk-or-v1-0123456789abcdef0123456789abcdef", "sk-proj-ZZZZyyyyXXXXwwww"] {
        let line = format!("2026-07-30 [INFO] cockpit.server: using {secret} now");
        let out = redact(&line);
        assert!(!out.contains(secret), "{out}");
        assert!(out.contains("<redacted>"));
        let prefix = format!("{}-", secret.split('-').next().unwrap());
        assert!(out.contains(&prefix), "the prefix survives so the reader knows which key leaked");
    }
}

#[test]
fn redaction_hides_bearer_tokens() {
    let out = redact("Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456");
    assert!(!out.contains("abcdefghijklmnopqrstuvwxyz123456"));
    assert!(out.contains("Bearer <redacted>"));
}

#[test]
fn redaction_leaves_ordinary_lines_alone() {
    let line = r"2026-07-30 [INFO] cockpit.pty: spawned C:\Users\x\.local\bin\claude.exe";
    assert_eq!(redact(line), line);
}

// ---- routes -----------------------------------------------------------------

#[tokio::test]
async fn logs_route_redacts_and_has_the_full_shape() {
    let (_d, p, app, _) = rig(2 * 1024 * 1024);
    std::fs::write(&p, "plain line\nleaked sk-ant-api03-AAAAbbbbCCCCddddEEEE tail\n").unwrap();
    let (st, b) = call(&app, "GET", "/api/logs", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(b["lines"][0], "plain line");
    assert!(b["lines"][1].as_str().unwrap().contains("sk-ant-<redacted>"));
    assert!(!b.to_string().contains("AAAAbbbbCCCC"));
    assert_eq!(b["scope"], "active");
    assert_eq!(b["files_read"], json!(["studio.log"]));
    assert_eq!(b["read_errors"], json!([]));
    assert_eq!(b["rotation"], json!({"max_bytes": 2097152, "backup_count": 3, "max_total_bytes": 8388608}));
    assert_eq!(b["file_logging"], true);
    assert_eq!(b["path"], p.display().to_string());
}

#[tokio::test]
async fn logs_missing_file_is_clean() {
    let (_d, _p, app, _) = rig(2 * 1024 * 1024);
    let (st, b) = call(&app, "GET", "/api/logs", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(b["lines"], json!([]));
    assert_eq!(b["size_bytes"], 0);
    assert_eq!(b["files_read"], json!([]));
    assert_eq!(b["truncated"], false);
}

#[tokio::test]
async fn logs_lines_clamped_at_both_ends() {
    let (_d, p, app, _) = rig(2 * 1024 * 1024);
    std::fs::write(&p, (0..5000).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
    let (_, low) = call(&app, "GET", "/api/logs?lines=0", None, None).await;
    let (_, high) = call(&app, "GET", "/api/logs?lines=999999", None, None).await;
    let (_, junk) = call(&app, "GET", "/api/logs?lines=abc", None, None).await;
    let (_, spaced) = call(&app, "GET", "/api/logs?lines=%2010%20", None, None).await;
    assert_eq!(low["lines"].as_array().unwrap().len(), 1);
    assert_eq!(high["lines"].as_array().unwrap().len(), 2000);
    assert_eq!(junk["lines"].as_array().unwrap().len(), 500, "junk falls back to the default, never a 422");
    assert_eq!(spaced["lines"].as_array().unwrap().len(), 10, "int(' 10 ') parses in Python");
}

#[tokio::test]
async fn logs_all_includes_retained_files_oldest_first() {
    let (d, _p, app, _) = rig(2 * 1024 * 1024);
    for (suffix, text) in [("", "newest\n"), (".1", "recent\n"), (".2", "older\n"), (".3", "oldest\n"), (".4", "excluded\n")] {
        std::fs::write(d.path().join(format!("studio.log{suffix}")), text).unwrap();
    }
    let (_, body) = call(&app, "GET", "/api/logs?lines=all", None, None).await;
    let (_, numeric) = call(&app, "GET", "/api/logs?lines=2000", None, None).await;
    assert_eq!(body["lines"], json!(["oldest", "older", "recent", "newest"]));
    assert_eq!(body["scope"], "retained");
    assert_eq!(body["files_read"], json!(["studio.log.3", "studio.log.2", "studio.log.1", "studio.log"]));
    assert_eq!(body["read_errors"], json!([]));
    assert_eq!(body["truncated"], false);
    assert_eq!(numeric["lines"], json!(["newest"]));
    assert_eq!(numeric["scope"], "active");
}

#[tokio::test]
async fn logs_all_redacts_backups_too() {
    let (d, p, app, _) = rig(2 * 1024 * 1024);
    let secret = "sk-ant-api03-AAAAbbbbCCCCddddEEEE";
    std::fs::write(d.path().join("studio.log.1"), format!("old {secret}\n")).unwrap();
    std::fs::write(&p, "Authorization: Bearer abcdefghijklmnopqrstuvwxyz\n").unwrap();
    let (_, body) = call(&app, "GET", "/api/logs?lines=all", None, None).await;
    assert_eq!(body["lines"].as_array().unwrap().len(), 2);
    assert!(body["lines"].as_array().unwrap().iter().all(|l| l.as_str().unwrap().contains("<redacted>")));
    assert!(!body.to_string().contains(secret));
    assert!(!body.to_string().contains("abcdefghijklmnopqrstuvwxyz"));
}

#[tokio::test]
async fn logs_all_caps_bytes_and_discards_partial_old_line() {
    let (d, p, app, _) = rig(8);
    std::fs::write(&p, b"new1\nnew2\n").unwrap();
    let mut old = vec![b'x'; 40];
    old.extend_from_slice(b"\nold\n");
    std::fs::write(d.path().join("studio.log.1"), old).unwrap();
    std::fs::write(d.path().join("studio.log.2"), b"outside budget\n").unwrap();
    let (_, body) = call(&app, "GET", "/api/logs?lines=all", None, None).await;
    assert_eq!(body["lines"], json!(["old", "new1", "new2"]));
    assert_eq!(body["truncated"], true);
    assert_eq!(body["rotation"]["max_total_bytes"], 32);
    assert_eq!(body["size_bytes"], 70);
}

#[tokio::test]
async fn logs_all_reports_an_unreadable_backup() {
    let (d, p, app, _) = rig(2 * 1024 * 1024);
    std::fs::write(&p, "current\n").unwrap();
    // A DIRECTORY named like the backup: stat succeeds, reading it fails.
    std::fs::create_dir(d.path().join("studio.log.1")).unwrap();
    let (_, body) = call(&app, "GET", "/api/logs?lines=all", None, None).await;
    assert_eq!(body["lines"], json!(["current"]));
    assert_eq!(body["read_errors"], json!(["studio.log.1"]));
    assert_eq!(body["truncated"], true);
}

#[tokio::test]
async fn logs_all_missing_files_is_honest_empty() {
    let (_d, _p, app, _) = rig(2 * 1024 * 1024);
    let (_, body) = call(&app, "GET", "/api/logs?lines=all", None, None).await;
    assert_eq!(body["lines"], json!([]));
    assert_eq!(body["scope"], "retained");
    assert_eq!(body["files_read"], json!([]));
    assert_eq!(body["read_errors"], json!([]));
    assert_eq!(body["truncated"], false);
    assert_eq!(body["size_bytes"], 0);
}

#[tokio::test]
async fn level_get_put_roundtrip_is_case_insensitive() {
    let (_d, _p, app, ctl) = rig(1024);
    let (st, b) = call(&app, "GET", "/api/logs/level", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(b, json!({"level": "INFO", "levels": ["DEBUG", "INFO", "WARNING", "ERROR"]}));
    let (st, b) = call(&app, "PUT", "/api/logs/level", Some(r#"{"level":"debug"}"#), None).await;
    assert_eq!(st, 200);
    assert_eq!(b, json!({"ok": true, "level": "DEBUG"}));
    assert_eq!(ctl.current_level(), "DEBUG");
    let (_, b) = call(&app, "GET", "/api/logs/level", None, None).await;
    assert_eq!(b["level"], "DEBUG");
}

#[tokio::test]
async fn level_put_rejects_junk() {
    let (_d, _p, app, ctl) = rig(1024);
    for (body, msg) in [
        ("not json", "body must be valid JSON"),
        ("[1]", "body must be a JSON object"),
        (r#"{"level":"LOUD"}"#, "level must be one of DEBUG, INFO, WARNING, ERROR"),
        (r#"{"level":5}"#, "level must be one of DEBUG, INFO, WARNING, ERROR"),
        (r#"{}"#, "level must be one of DEBUG, INFO, WARNING, ERROR"),
    ] {
        let (st, b) = call(&app, "PUT", "/api/logs/level", Some(body), None).await;
        assert_eq!(st, 400, "{body}");
        assert_eq!(b, json!({"error": msg}), "{body}");
    }
    assert_eq!(ctl.current_level(), "INFO", "a rejected level changes nothing");
}

#[tokio::test]
async fn level_setter_hook_is_called_with_the_normalised_level() {
    let d = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let s2 = seen.clone();
    let ctl = Arc::new(BasicLogControl::new(d.path().join("studio.log")).with_level_setter(move |l| {
        s2.lock().unwrap().push(l.to_string());
        Ok(())
    }));
    let app = router(ctl as Arc<dyn LogControl>);
    call(&app, "PUT", "/api/logs/level", Some(r#"{"level":"warning"}"#), None).await;
    assert_eq!(*seen.lock().unwrap(), vec!["WARNING".to_string()]);
}

#[tokio::test]
async fn every_route_is_origin_guarded_and_has_a_positive_twin() {
    let (_d, _p, app, _) = rig(1024);
    for (m, p, body) in [("GET", "/api/logs", None), ("GET", "/api/logs/level", None), ("PUT", "/api/logs/level", Some(r#"{"level":"INFO"}"#)), ("POST", "/api/logs/reveal", None)] {
        let (st, b) = call(&app, m, p, body, Some("http://evil.example")).await;
        assert_eq!(st, 403, "{m} {p}");
        assert_eq!(b["error"], "forbidden");
        if p != "/api/logs/reveal" {
            // (reveal would open a real file manager window)
            let (st, _) = call(&app, m, p, body, Some("http://localhost:8520")).await;
            assert_eq!(st, 200, "{m} {p}");
        }
    }
}
