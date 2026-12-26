use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

/// Writes a fake executable `name` printing `out` and exiting `code`.
fn fake(dir: &Path, name: &str, out: &str, code: i32) {
    #[cfg(windows)]
    std::fs::write(dir.join(format!("{name}.cmd")), format!("@echo off\r\necho {out}\r\nexit /b {code}\r\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\necho '{out}'\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn api(dir: &Path) -> CliHealthApi {
    CliHealthApi::with_env(dir.to_path_buf(), dir.to_string_lossy().to_string())
}

fn find(v: &Value, h: &str) -> Value {
    v["harnesses"].as_array().unwrap().iter().find(|e| e["harness"] == h).unwrap().clone()
}

#[test]
fn parses_versions() {
    assert_eq!(parse_version("1.0.33 (Claude Code)\n").as_deref(), Some("1.0.33"));
    assert_eq!(parse_version("codex-cli 0.46.0-beta.1\n").as_deref(), Some("0.46.0-beta.1"));
    assert_eq!(parse_version("\n  weird build \n").as_deref(), Some("weird build"));
    assert_eq!(parse_version(""), None);
}

#[test]
fn tail_keeps_last_4k() {
    let t = tail(vec![b'a'; 5000].into_iter().chain(b"END".iter().copied()).collect());
    assert_eq!(t.len(), OUTPUT_TAIL);
    assert!(t.ends_with("END"));
}

#[test]
fn version_latest_and_signin_from_fake_binaries() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "codex", "codex-cli 0.46.0", 0);
    fake(d.path(), "npm", "9.9.9", 0);
    std::fs::create_dir_all(d.path().join(".codex")).unwrap();
    std::fs::write(d.path().join(".codex").join("auth.json"), "{}").unwrap();
    let a = api(d.path());
    let s = a.status();
    let c = find(&s, "codex");
    assert_eq!(c["installed"], true);
    assert_eq!(c["version"], "0.46.0");
    assert_eq!(c["latest"], "9.9.9");
    assert_eq!(c["signed_in"], true);
    assert_eq!(c["update_command"], "npm i -g @openai/codex");
    let cur = find(&s, "cursor-agent");
    assert_eq!(cur["installed"], false);
    assert!(cur["signed_in"].is_null() && cur["version"].is_null() && cur["latest"].is_null());
    assert!(find(&s, "plexar-harness")["update_command"].is_null());
    let agy = find(&s, "antigravity");
    assert_eq!(agy["update_command"], "agy update");
    assert!(agy["signed_in"].is_null() && agy["latest"].is_null());
}

#[test]
fn second_read_is_served_from_cache_without_spawning() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "codex", "0.1.2", 0);
    fake(d.path(), "npm", "0.1.3", 0);
    let a = api(d.path());
    a.status();
    let n = a.spawns.load(Ordering::SeqCst);
    assert!(n >= 2);
    a.status();
    assert_eq!(a.spawns.load(Ordering::SeqCst), n);
}

#[test]
fn failing_npm_gives_null_latest() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "codex", "0.1.2", 0);
    fake(d.path(), "npm", "boom", 1);
    assert!(find(&api(d.path()).status(), "codex")["latest"].is_null());
}

#[test]
fn update_runs_only_on_explicit_call_and_returns_exit_code() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "codex", "0.1.2", 0);
    fake(d.path(), "npm", "installed", 3);
    let a = api(d.path());
    a.status();
    let before = a.spawns.load(Ordering::SeqCst);
    let r = a.update("codex").unwrap();
    assert_eq!(a.spawns.load(Ordering::SeqCst), before + 1);
    assert_eq!(r["exit_code"], 3);
    assert!(r["output"].as_str().unwrap().contains("installed"));
    assert_eq!(a.update("plexar-harness").unwrap_err().0, 400);
}

#[tokio::test]
async fn routes_get_and_unknown_update() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "codex", "0.1.2", 0);
    let app = router(Arc::new(api(d.path())));
    let r = app.clone().oneshot(Request::get("/api/cli-health").header("host", "127.0.0.1:8520").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(find(&v, "codex")["version"], "0.1.2");
    let r = app.oneshot(Request::post("/api/cli-health/nope/update").header("host", "127.0.0.1:8520").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(r.status(), 404);
}
