//! `git worktree add` for a worker: `<repo>-worktrees/<branch with / as ->`.
//! Blocking; callers hop to `spawn_blocking`. Every child goes through
//! `process::hidden_command`.

use std::path::{Path, PathBuf};

use crate::process::hidden_command;

fn git(args: &[&str]) -> Result<(bool, String, String), String> {
    let out = hidden_command("git").args(args).stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

/// New branch from HEAD when it does not exist, else the existing branch.
/// Err carries git's own message (e.g. branch already checked out).
pub fn make_worktree(cwd: &str, branch: &str) -> Result<String, String> {
    let (ok, stdout, _) = git(&["-C", cwd, "rev-parse", "--show-toplevel"])?;
    if !ok {
        return Err(format!("{cwd} is not inside a git repository"));
    }
    let root: PathBuf = Path::new(stdout.trim()).components().collect();
    let base = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let parent = root.parent().map(Path::to_path_buf).unwrap_or_default();
    let path = parent.join(format!("{base}-worktrees")).join(branch.replace('/', "-"));
    if path.exists() {
        return Err(format!("worktree path already exists: {}", path.display()));
    }
    let root_s = root.to_string_lossy().to_string();
    let ref_name = format!("refs/heads/{branch}");
    let (exists, _, _) = git(&["-C", &root_s, "rev-parse", "--verify", "--quiet", &ref_name])?;
    let path_s = path.to_string_lossy().to_string();
    let mut argv: Vec<&str> = vec!["-C", &root_s, "worktree", "add", &path_s];
    if exists {
        argv.push(branch);
    } else {
        argv.push("-b");
        argv.push(branch);
    }
    let (ok, stdout, stderr) = git(&argv)?;
    if !ok {
        let msg = if !stderr.trim().is_empty() { stderr } else { stdout };
        let msg = msg.trim();
        return Err(if msg.is_empty() { "git worktree add failed".into() } else { msg.into() });
    }
    Ok(path_s)
}
