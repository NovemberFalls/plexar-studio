//! Review what a worker changed: list files, show a diff, then accept (merge the
//! worker's branch into the parent repo) or reject (drop its worktree).
//!
//! WIRING: `review::router(Arc::new(review::ReviewApi::new(terminals.clone())))`.
//! Blocking git runs in `spawn_blocking`; every child goes through `hidden_command`.
//! Nothing here ever passes `--force`.

#[cfg(test)]
mod tests;

use axum::{
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::process::hidden_command;
use crate::pty_manager::PtyManager;

const DIFF_CAP: usize = 1024 * 1024;

pub struct ReviewApi {
    mgr: Arc<PtyManager>,
}

impl ReviewApi {
    pub fn new(mgr: Arc<PtyManager>) -> ReviewApi {
        ReviewApi { mgr }
    }
}

type Fail = (u16, String);

fn git(cwd: &str, args: &[&str]) -> Result<(bool, String), Fail> {
    let out = hidden_command("git")
        .current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| (500, e.to_string()))?;
    let text = if out.status.success() || out.stderr.is_empty() { &out.stdout } else { &out.stderr };
    Ok((out.status.success(), String::from_utf8_lossy(text).trim_end().to_string()))
}

fn git_ok(cwd: &str, args: &[&str]) -> Result<String, Fail> {
    match git(cwd, args)? {
        (true, s) => Ok(s),
        (false, s) => Err((409, if s.is_empty() { format!("git {} failed", args.join(" ")) } else { s })),
    }
}

struct Ctx {
    wt: String,
    branch: String,
    parent: String,
    base: String,
    linked: bool,
}

/// The session's checkout, its branch and (when it is a linked worktree) the parent repo.
fn ctx(cwd: &str) -> Result<Ctx, Fail> {
    if cwd.is_empty() || !std::path::Path::new(cwd).is_dir() {
        return Err((404, "the session's folder is gone".into()));
    }
    let (ok, wt) = git(cwd, &["rev-parse", "--show-toplevel"])?;
    if !ok {
        return Err((400, "the session is not in a git repository".into()));
    }
    let branch = git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"])?.1;
    // The first entry of `worktree list` is always the main checkout.
    let list = git_ok(&wt, &["worktree", "list", "--porcelain"])?;
    let parent = list.lines().next().and_then(|l| l.strip_prefix("worktree ")).unwrap_or(&wt).to_string();
    let same = std::fs::canonicalize(&parent).ok() == std::fs::canonicalize(&wt).ok();
    let base = if same { String::new() } else { git(&parent, &["rev-parse", "--abbrev-ref", "HEAD"])?.1 };
    Ok(Ctx { wt, branch, parent, base, linked: !same })
}

fn need_linked(c: &Ctx) -> Result<(), Fail> {
    if !c.linked {
        return Err((400, "this session is not running in its own worktree".into()));
    }
    if c.branch == "HEAD" || c.base == "HEAD" {
        return Err((400, "a branch is not checked out (detached HEAD)".into()));
    }
    Ok(())
}

fn numstat(cwd: &str, args: &[&str], files: &mut BTreeMap<String, Value>, committed: bool) -> Result<(), Fail> {
    let mut argv = vec!["diff", "--numstat", "--no-renames"];
    argv.extend_from_slice(args);
    for line in git_ok(cwd, &argv)?.lines() {
        let mut p = line.splitn(3, '\t');
        let (a, r, path) = (p.next().unwrap_or("-"), p.next().unwrap_or("-"), p.next().unwrap_or(""));
        if path.is_empty() {
            continue;
        }
        let e = files.entry(path.to_string()).or_insert_with(|| json!({"path": path, "added": 0, "removed": 0, "committed": false, "uncommitted": false}));
        e["added"] = json!(e["added"].as_i64().unwrap_or(0) + a.parse::<i64>().unwrap_or(0));
        e["removed"] = json!(e["removed"].as_i64().unwrap_or(0) + r.parse::<i64>().unwrap_or(0));
        e[if committed { "committed" } else { "uncommitted" }] = json!(true);
    }
    Ok(())
}

fn overview(cwd: &str) -> Result<Value, Fail> {
    let c = ctx(cwd)?;
    let mut files = BTreeMap::new();
    if c.linked {
        numstat(&c.wt, &[&format!("{}...HEAD", c.base)], &mut files, true)?;
    }
    if git(&c.wt, &["rev-parse", "--verify", "--quiet", "HEAD"])?.0 {
        numstat(&c.wt, &["HEAD"], &mut files, false)?;
    }
    for line in git_ok(&c.wt, &["status", "--porcelain", "--untracked-files=all"])?.lines() {
        if let Some(path) = line.strip_prefix("?? ") {
            let path = path.trim_matches('"');
            files.entry(path.to_string()).or_insert_with(|| json!({"path": path, "added": 0, "removed": 0, "committed": false, "uncommitted": true, "untracked": true}));
        }
    }
    let dirty = !git_ok(&c.wt, &["status", "--porcelain"])?.is_empty();
    Ok(json!({
        "branch": c.branch, "base": c.base, "worktree": c.wt, "parent": c.parent,
        "linked": c.linked, "dirty": dirty, "files": files.into_values().collect::<Vec<_>>(),
    }))
}

fn file_diff(cwd: &str, path: &str) -> Result<Value, Fail> {
    let p = std::path::Path::new(path);
    if path.is_empty() || p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err((400, "path must be relative to the worktree".into()));
    }
    let c = ctx(cwd)?;
    let mut out = String::new();
    if c.linked {
        out.push_str(&git(&c.wt, &["diff", &format!("{}...HEAD", c.base), "--", path])?.1);
    }
    if git(&c.wt, &["rev-parse", "--verify", "--quiet", "HEAD"])?.0 {
        let d = git(&c.wt, &["diff", "HEAD", "--", path])?.1;
        if !d.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&d);
        }
    }
    if out.is_empty() && !c.wt.is_empty() && std::path::Path::new(&c.wt).join(path).is_file() {
        // untracked: --no-index exits 1 when the files differ, so read stdout regardless
        let o = hidden_command("git").current_dir(&c.wt).args(["diff", "--no-index", "--", "/dev/null", path]).output().map_err(|e| (500, e.to_string()))?;
        out = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
    }
    let truncated = out.len() > DIFF_CAP;
    if truncated {
        let mut cut = DIFF_CAP;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    Ok(json!({"path": path, "diff": out, "truncated": truncated}))
}

fn accept(cwd: &str, strategy: &str, message: &str) -> Result<Value, Fail> {
    if strategy != "merge" && strategy != "squash" {
        return Err((400, "strategy must be \"merge\" or \"squash\"".into()));
    }
    let c = ctx(cwd)?;
    need_linked(&c)?;
    if !git_ok(&c.parent, &["status", "--porcelain"])?.is_empty() {
        return Err((409, format!("{} has uncommitted changes: commit or discard them first", c.parent)));
    }
    if !git_ok(&c.wt, &["status", "--porcelain"])?.is_empty() {
        return Err((409, "the worker has uncommitted changes: commit or discard them first".into()));
    }
    let msg = if message.trim().is_empty() { format!("Merge branch '{}'", c.branch) } else { message.to_string() };
    let (ok, text, abort): (bool, String, &[&str]) = if strategy == "merge" {
        let (ok, t) = git(&c.parent, &["merge", "--no-ff", "-m", &msg, &c.branch])?;
        (ok, t, &["merge", "--abort"])
    } else {
        let (ok, t) = git(&c.parent, &["merge", "--squash", &c.branch])?;
        if ok {
            let (ok2, t2) = git(&c.parent, &["commit", "-m", &msg])?;
            (ok2, t2, &["reset", "--merge"])
        } else {
            (ok, t, &["reset", "--merge"])
        }
    };
    if !ok {
        let _ = git(&c.parent, abort);
        return Err((409, format!("merge failed and was undone: {text}")));
    }
    let head = git_ok(&c.parent, &["rev-parse", "HEAD"])?;
    Ok(json!({"merged": true, "strategy": strategy, "into": c.base, "branch": c.branch, "commit": head}))
}

fn reject(cwd: &str, delete_branch: bool) -> Result<Value, Fail> {
    let c = ctx(cwd)?;
    need_linked(&c)?;
    git_ok(&c.parent, &["worktree", "remove", &c.wt])
        .map_err(|(_, m)| (409, format!("could not remove the worktree (uncommitted work? commit or discard it first): {m}")))?;
    let (mut deleted, mut branch_error) = (false, Value::Null);
    if delete_branch {
        // -D: rejecting means dropping unmerged commits; the caller confirmed twice.
        match git(&c.parent, &["branch", "-D", &c.branch])? {
            (true, _) => deleted = true,
            (false, m) => branch_error = json!(m),
        }
    }
    Ok(json!({"removed": true, "branch": c.branch, "branch_deleted": deleted, "branch_error": branch_error}))
}

// ---- routes ----------------------------------------------------------------------------------

pub fn router(api: Arc<ReviewApi>) -> Router {
    Router::new()
        .route("/api/review/{id}", get(get_review))
        .route("/api/review/{id}/diff", get(get_diff))
        .route("/api/review/{id}/accept", post(post_accept))
        .route("/api/review/{id}/reject", post(post_reject))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn reply(r: Result<Value, Fail>) -> Response {
    match r {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err((s, m)) => (StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(json!({"error": m}))).into_response(),
    }
}

async fn run<F>(api: &ReviewApi, id: &str, f: F) -> Response
where
    F: FnOnce(String) -> Result<Value, Fail> + Send + 'static,
{
    let Some(s) = api.mgr.get_terminal(id) else {
        return reply(Err((404, "no such session".into())));
    };
    let cwd = s.working_dir.clone();
    reply(tokio::task::spawn_blocking(move || f(cwd)).await.unwrap_or_else(|_| Err((500, "internal error".into()))))
}

async fn get_review(State(api): State<Arc<ReviewApi>>, UrlPath(id): UrlPath<String>) -> Response {
    run(&api, &id, |cwd| overview(&cwd)).await
}

async fn get_diff(State(api): State<Arc<ReviewApi>>, UrlPath(id): UrlPath<String>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    run(&api, &id, move |cwd| file_diff(&cwd, &path)).await
}

async fn post_accept(State(api): State<Arc<ReviewApi>>, UrlPath(id): UrlPath<String>, Json(b): Json<Value>) -> Response {
    if b.get("confirm") != Some(&Value::Bool(true)) {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"detail": "accept needs confirm: true"}))).into_response();
    }
    let strategy = b.get("strategy").and_then(Value::as_str).unwrap_or("merge").to_string();
    let message = b.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    run(&api, &id, move |cwd| accept(&cwd, &strategy, &message)).await
}

async fn post_reject(State(api): State<Arc<ReviewApi>>, UrlPath(id): UrlPath<String>, Json(b): Json<Value>) -> Response {
    if b.get("confirm") != Some(&Value::Bool(true)) {
        return reply(Err((400, "confirm:true is required to reject".into())));
    }
    let del = b.get("delete_branch") == Some(&Value::Bool(true));
    run(&api, &id, move |cwd| reject(&cwd, del)).await
}
