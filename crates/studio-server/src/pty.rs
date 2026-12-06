//! The PTY backend: `portable-pty` (ConPTY on Windows, openpty on Unix).
//!
//! The spawned CLI is NOT a `std::process::Command`: a pseudoconsole child is
//! created by `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, so it
//! is attached to the pseudoconsole and never opens a console window. Every
//! OTHER child (the tree kill below) goes through `process::hidden_command`.

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;

pub struct PtyHandle {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    pid: Option<u32>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Resolve argv[0] against the CHILD's PATH, wrapping `.cmd`/`.bat` in
/// `cmd.exe /c` on Windows (as `conpty.py` does).
pub fn resolve_argv(argv: &[String], env: &BTreeMap<String, String>, cwd: &Path) -> std::io::Result<Vec<String>> {
    let first = argv.first().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"))?;
    let path = env.get("PATH").or_else(|| env.get("Path")).cloned().unwrap_or_default();
    let resolved = which::which_in(first, Some(&path), cwd)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::NotFound, format!("Command not found: {first}")))?;
    let resolved_s = resolved.to_string_lossy().to_string();
    let ext = resolved.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let sys_root = env.get("SystemRoot").cloned().unwrap_or_else(|| r"C:\Windows".to_string());
        let cmd_exe = format!(r"{sys_root}\System32\cmd.exe");
        let mut out = vec![cmd_exe, "/c".to_string(), resolved_s];
        out.extend(argv[1..].iter().cloned());
        return Ok(out);
    }
    let mut out = vec![resolved_s];
    out.extend(argv[1..].iter().cloned());
    Ok(out)
}

impl PtyHandle {
    /// Spawn `argv` (already resolved) in a new PTY with EXACTLY `env`.
    /// Returns the handle and the blocking output reader.
    pub fn spawn(
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> std::io::Result<(PtyHandle, Box<dyn Read + Send>)> {
        let system = native_pty_system();
        let pair = system
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut cmd = CommandBuilder::from_argv(argv.iter().map(Into::into).collect());
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.cwd(cwd);
        let child = pair.slave.spawn_command(cmd).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("os error 2") || msg.contains("not found") {
                std::io::Error::new(std::io::ErrorKind::NotFound, msg)
            } else {
                std::io::Error::other(msg)
            }
        })?;
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().map_err(|e| std::io::Error::other(e.to_string()))?;
        let writer = pair.master.take_writer().map_err(|e| std::io::Error::other(e.to_string()))?;
        let pid = child.process_id();
        Ok((
            PtyHandle { master: Mutex::new(pair.master), writer: Mutex::new(writer), child: Mutex::new(child), pid },
            reader,
        ))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(None))
    }

    pub fn exit_code(&self) -> Option<u32> {
        lock(&self.child).try_wait().ok().flatten().map(|s| s.exit_code())
    }

    /// Blocking write of the whole buffer. A short write is an error, never success.
    pub fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
        let mut w = lock(&self.writer);
        w.write_all(data)?;
        w.flush()
    }

    pub fn resize(&self, rows: u16, cols: u16) -> std::io::Result<()> {
        lock(&self.master)
            .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    /// Kill the child and its whole process tree.
    pub fn kill_tree(&self) {
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
        let mut c = lock(&self.child);
        if matches!(c.try_wait(), Ok(None)) {
            if let Err(e) = c.kill() {
                tracing::debug!(target: "studio.pty", "child kill failed: {e}");
            }
        }
    }
}

/// Terminate `pid` and every descendant. Windows: `taskkill /T /F` (hidden).
/// Elsewhere: walk descendants with sysinfo and SIGKILL them.
pub fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let r = crate::process::hidden_command("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if let Err(e) = r {
            tracing::warn!(target: "studio.pty", "taskkill for PID {pid} failed: {e}");
        }
    }
    #[cfg(not(windows))]
    {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
        let root = Pid::from_u32(pid);
        let mut tree = vec![root];
        let mut i = 0;
        while i < tree.len() {
            let cur = tree[i];
            for (p, proc_) in sys.processes() {
                if proc_.parent() == Some(cur) && !tree.contains(p) {
                    tree.push(*p);
                }
            }
            i += 1;
        }
        for p in tree.iter().rev() {
            if let Some(proc_) = sys.process(*p) {
                proc_.kill();
            }
        }
    }
}

/// Incremental UTF-8 decoder: an incomplete trailing sequence is held for the
/// next read instead of being turned into U+FFFD; invalid bytes are replaced.
#[derive(Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&rest[..good]).unwrap_or(""));
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            rest = &rest[good + n..];
                        }
                        None => {
                            rest = &rest[good..];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Utf8Stream;

    #[test]
    fn utf8_stream_holds_split_sequences() {
        let mut d = Utf8Stream::default();
        let bytes = "é漢x".as_bytes();
        let mut out = String::new();
        for b in bytes {
            out.push_str(&d.push(std::slice::from_ref(b)));
        }
        assert_eq!(out, "é漢x");
        assert_eq!(d.push(&[0xff, b'a']), "\u{fffd}a");
    }
}
