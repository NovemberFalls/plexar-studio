use super::*;
use crate::pty_manager::TerminalSession;
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn g(cwd: &std::path::Path, args: &[&str]) -> String {
    let o = crate::process::hidden_command("git")
        .current_dir(cwd)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct Rig {
    _d: tempfile::TempDir,
    repo: std::path::PathBuf,
    wt: std::path::PathBuf,
    app: Router,
}

fn rig() -> Rig {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    g(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    g(&repo, &["add", "."]);
    g(&repo, &["commit", "-qm", "init"]);
    let wt = d.path().join("repo-worktrees").join("feat-x");
    g(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feat/x"]);
    std::fs::write(wt.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(wt.join("b.txt"), "new\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-qm", "work"]);
    let mgr = Arc::new(PtyManager::new(d.path(), 8520));
    mgr.insert(Arc::new(TerminalSession::bare("s1", "shell", wt.to_str().unwrap())));
    mgr.insert(Arc::new(TerminalSession::bare("p1", "shell", repo.to_str().unwrap())));
    let app = router(Arc::new(ReviewApi::new(mgr)));
    Rig { _d: d, repo, wt, app }
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn lists_committed_and_uncommitted_files_with_counts() {
    let r = rig();
    std::fs::write(r.wt.join("c.txt"), "x\n").unwrap();
    let (st, v) = call(&r.app, "GET", "/api/review/s1", None).await;
    assert_eq!(st, 200);
    assert_eq!(v["branch"], "feat/x");
    assert_eq!(v["base"], "main");
    assert_eq!(v["dirty"], true);
    let f = v["files"].as_array().unwrap();
    let a = f.iter().find(|x| x["path"] == "a.txt").unwrap();
    assert_eq!((a["added"].as_i64(), a["removed"].as_i64(), a["committed"].as_bool()), (Some(1), Some(0), Some(true)));
    assert!(f.iter().any(|x| x["path"] == "c.txt" && x["untracked"] == true));
    let (st, d) = call(&r.app, "GET", "/api/review/s1/diff?path=a.txt", None).await;
    assert_eq!(st, 200);
    assert!(d["diff"].as_str().unwrap().contains("+two"));
    let (_, d) = call(&r.app, "GET", "/api/review/s1/diff?path=c.txt", None).await;
    assert!(d["diff"].as_str().unwrap().contains("+x"));
    assert_eq!(call(&r.app, "GET", "/api/review/s1/diff?path=../x", None).await.0, 400);
    assert_eq!(call(&r.app, "GET", "/api/review/nope", None).await.0, 404);
}

#[tokio::test]
async fn accept_merges_into_the_parent_branch() {
    let r = rig();
    let (st, v) = call(&r.app, "POST", "/api/review/s1/accept", Some(json!({"strategy": "merge", "message": "take it", "confirm": true}))).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(std::fs::read_to_string(r.repo.join("b.txt")).unwrap().trim(), "new");
    assert_eq!(g(&r.repo, &["log", "-1", "--format=%s"]), "take it");
}

#[tokio::test]
async fn accept_squash_makes_one_commit() {
    let r = rig();
    let (st, _) = call(&r.app, "POST", "/api/review/s1/accept", Some(json!({"strategy": "squash", "message": "sq", "confirm": true}))).await;
    assert_eq!(st, 200);
    assert_eq!(g(&r.repo, &["rev-list", "--count", "HEAD"]), "2");
    assert!(r.repo.join("b.txt").exists());
}

#[tokio::test]
async fn accept_refuses_dirty_parent_and_dirty_worker() {
    let r = rig();
    std::fs::write(r.repo.join("a.txt"), "dirty\n").unwrap();
    let (st, v) = call(&r.app, "POST", "/api/review/s1/accept", Some(json!({"strategy": "merge", "confirm": true}))).await;
    assert_eq!(st, 409);
    assert!(v["error"].as_str().unwrap().contains("commit or discard"));
    g(&r.repo, &["checkout", "--", "a.txt"]);
    std::fs::write(r.wt.join("wip.txt"), "x").unwrap();
    assert_eq!(call(&r.app, "POST", "/api/review/s1/accept", Some(json!({"strategy": "merge", "confirm": true}))).await.0, 409);
    assert!(!r.repo.join("b.txt").exists());
}

#[tokio::test]
async fn accept_conflict_is_undone() {
    let r = rig();
    std::fs::write(r.repo.join("a.txt"), "one\nmain\n").unwrap();
    g(&r.repo, &["commit", "-qam", "main edit"]);
    let (st, _) = call(&r.app, "POST", "/api/review/s1/accept", Some(json!({"strategy": "merge", "confirm": true}))).await;
    assert_eq!(st, 409);
    assert!(g(&r.repo, &["status", "--porcelain"]).is_empty());
}

#[tokio::test]
async fn accept_from_a_plain_checkout_is_refused() {
    let r = rig();
    assert_eq!(call(&r.app, "POST", "/api/review/p1/accept", Some(json!({"strategy": "merge", "confirm": true}))).await.0, 400);
}

#[tokio::test]
async fn reject_needs_confirm_and_keeps_the_branch_by_default() {
    let r = rig();
    assert_eq!(call(&r.app, "POST", "/api/review/s1/reject", Some(json!({"delete_branch": true}))).await.0, 400);
    assert!(r.wt.exists());
    let (st, v) = call(&r.app, "POST", "/api/review/s1/reject", Some(json!({"confirm": true}))).await;
    assert_eq!(st, 200, "{v}");
    assert!(!r.wt.exists());
    assert!(g(&r.repo, &["branch", "--list", "feat/x"]).contains("feat/x"));
}

#[tokio::test]
async fn reject_can_delete_the_branch_and_refuses_a_dirty_worktree() {
    let r = rig();
    std::fs::write(r.wt.join("wip.txt"), "x").unwrap();
    g(&r.wt, &["add", "wip.txt"]);
    assert_eq!(call(&r.app, "POST", "/api/review/s1/reject", Some(json!({"confirm": true}))).await.0, 409);
    assert!(r.wt.exists());
    g(&r.wt, &["reset", "-q", "wip.txt"]);
    std::fs::remove_file(r.wt.join("wip.txt")).unwrap();
    let (st, v) = call(&r.app, "POST", "/api/review/s1/reject", Some(json!({"confirm": true, "delete_branch": true}))).await;
    assert_eq!(st, 200);
    assert_eq!(v["branch_deleted"], true);
    assert!(g(&r.repo, &["branch", "--list", "feat/x"]).is_empty());
}
