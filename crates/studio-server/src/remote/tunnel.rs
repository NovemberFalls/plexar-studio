//! Studio owns the Cloudflare connector. Port of `web/remote_tunnel.py`.
//!
//! One hidden `cloudflared` child (spawned through `process::hidden_command`),
//! restarted with backoff while the intent is "running", with a ring buffer and
//! a rotating log file.
//!
//! THE TOKEN IS A SECRET AND NEVER ENTERS settings.json: it lives in
//! `config.json` (`cloudflare_tunnel_token`), is never returned by any route
//! (`token_set: bool` only), is passed to the child as an argv element and is
//! scrubbed to `***` from every captured line before the ring or the log file.
//!
//! ORPHANS, AND WHY IDENTITY IS PROVEN BEFORE ANYTHING IS TERMINATED (R-185).
//! `cloudflared.exe` is NOT a Studio process (other Plexar products run the same
//! binary), so terminating by name would take their tunnel down. Spawning writes
//! an ownership record (`connector-owner.json`: connector pid, owning Studio pid,
//! sha256 of the argv; never the token). `sweep_orphan` terminates that pid ONLY
//! when the owning Studio is gone AND the live process is a `cloudflared` AND the
//! hash of its live command line equals the recorded one.

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::util::{hex, lock, now_iso};
use crate::process::hidden_command;
use crate::routes::AppState;

const LOG: &str = "studio.tunnel";

/// Executable basenames a Cloudflare connector can legitimately have: a
/// NECESSARY condition for terminating a recorded pid, never a sufficient one.
pub const CONNECTOR_NAMES: [&str; 2] = ["cloudflared", "cloudflared.exe"];
const RING_LINES: usize = 200;
const STATUS_TAIL: usize = 40;
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
const CONNECTION_MARKER: &str = "Registered tunnel connection";
pub const BACKOFF_START: Duration = Duration::from_secs(1);
pub const BACKOFF_CAP: Duration = Duration::from_secs(60);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
pub const TOKEN_FIELD: &str = "cloudflare_tunnel_token";
const WINDOWS_PATHS: [&str; 2] = [r"C:\Program Files (x86)\cloudflared\cloudflared.exe", r"C:\Program Files\cloudflared\cloudflared.exe"];

/// SHA-256 over the argv joined by NUL: a hash, not the argv (the token is an
/// argv element and a record file is where a secret must not be).
pub fn argv_fingerprint<S: AsRef<str>>(argv: &[S]) -> String {
    let joined = argv.iter().map(|a| a.as_ref()).collect::<Vec<_>>().join("\0");
    hex(&Sha256::digest(joined.as_bytes()))
}

/// Replace the token with `***` anywhere it appears.
pub fn scrub(line: &str, token: Option<&str>) -> String {
    match token {
        Some(t) if !t.is_empty() && line.contains(t) => line.replace(t, "***"),
        _ => line.to_string(),
    }
}

pub fn build_argv(binary: &str, token: &str) -> Vec<String> {
    vec![binary.to_string(), "tunnel".into(), "run".into(), "--token".into(), token.to_string()]
}

/// Configured path -> PATH -> the two Windows install locations. An explicit
/// path that does not exist is "not installed", never a fall-through.
pub fn resolve_binary(tunnel_settings: &Value) -> Option<String> {
    let configured = tunnel_settings.get("cloudflared_path").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !configured.is_empty() {
        return Path::new(&configured).is_file().then_some(configured);
    }
    if let Ok(found) = which::which("cloudflared") {
        return Some(found.to_string_lossy().to_string());
    }
    WINDOWS_PATHS.iter().find(|c| Path::new(c).is_file()).map(|c| c.to_string())
}

// ---------------------------------------------------------------- ownership record

#[derive(Debug, Clone, PartialEq)]
pub struct OwnerRecord {
    pub connector_pid: u32,
    pub argv_sha256: String,
    pub owner_pid: Option<u32>,
}

pub struct OwnerStore {
    path: PathBuf,
}

impl OwnerStore {
    pub fn new(logs_dir: &Path) -> Self {
        OwnerStore { path: logs_dir.join("connector-owner.json") }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Record that THIS Studio process spawned connector `pid`. Best-effort.
    pub fn write(&self, pid: u32, argv: &[String]) {
        let exe = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
        let record = json!({
            "connector_pid": pid,
            "argv_sha256": argv_fingerprint(argv),
            "owner_pid": std::process::id(),
            "owner_exe": exe,
            "started_at": now_iso(),
        });
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&self.path, record.to_string()) {
            tracing::debug!(target: LOG, "Could not write the connector ownership record: {e}");
        }
    }

    /// The stored record, or None when absent/unreadable/wrong-shaped.
    pub fn read(&self) -> Option<OwnerRecord> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        let o = v.as_object()?;
        let connector_pid = u32::try_from(o.get("connector_pid")?.as_u64()?).ok()?;
        let argv_sha256 = o.get("argv_sha256")?.as_str()?.to_string();
        let owner_pid = o.get("owner_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
        Some(OwnerRecord { connector_pid, argv_sha256, owner_pid })
    }

    pub fn clear(&self) {
        if let Err(e) = std::fs::remove_file(&self.path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!(target: LOG, "Could not clear the connector ownership record: {e}");
            }
        }
    }
}

// ---------------------------------------------------------------- process view

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub name: String,
    pub cmdline: Vec<String>,
}

/// What the sweep may ask about the machine. The real one reads the process
/// table; tests substitute a fake so no real process is ever touched.
pub trait ProcessView: Send + Sync {
    fn lookup(&self, pid: u32) -> Option<ProcInfo>;
    /// Terminate `pid`; true if it is gone afterwards.
    fn terminate(&self, pid: u32, grace: Duration) -> bool;
    fn current_pid(&self) -> u32 {
        std::process::id()
    }
}

pub struct SystemProcessView;

impl ProcessView for SystemProcessView {
    fn lookup(&self, pid: u32) -> Option<ProcInfo> {
        let mut sys = sysinfo::System::new();
        let p = sysinfo::Pid::from_u32(pid);
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
        let proc = sys.process(p)?;
        Some(ProcInfo {
            name: proc.name().to_string_lossy().to_string(),
            cmdline: proc.cmd().iter().map(|a| a.to_string_lossy().to_string()).collect(),
        })
    }

    fn terminate(&self, pid: u32, grace: Duration) -> bool {
        let mut sys = sysinfo::System::new();
        let p = sysinfo::Pid::from_u32(pid);
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
        let Some(proc) = sys.process(p) else { return true };
        // `kill` is TerminateProcess on Windows (what psutil's terminate does)
        // and SIGKILL elsewhere.
        let _ = proc.kill();
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
            if sys.process(p).is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

fn basename_lower(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_lowercase()
}

/// Is the Studio process that spawned this connector still running? Both
/// halves, the same reasoning `temp_sweep` applies: a bare pid-exists test
/// keeps a record alive forever once the OS recycles that pid.
fn owning_studio_is_live(view: &dyn ProcessView, record: &OwnerRecord) -> bool {
    let Some(pid) = record.owner_pid else { return false };
    if pid == view.current_pid() {
        return true;
    }
    match view.lookup(pid) {
        Some(info) => crate::instance_guard::is_sidecar_name(&basename_lower(&info.name)),
        None => false,
    }
}

/// Terminate a connector this Studio install PROVABLY started and abandoned.
/// Called at startup, best-effort, NEVER panics. Verdict strings:
/// `no_record`, `owner_alive`, `gone`, `not_ours` (name or cmdline), `terminated`.
pub fn sweep_orphan(store: &OwnerStore, view: &dyn ProcessView) -> Value {
    let Some(record) = store.read() else { return json!({"verdict": "no_record"}) };
    if owning_studio_is_live(view, &record) {
        return json!({"verdict": "owner_alive", "pid": record.connector_pid});
    }
    let pid = record.connector_pid;
    let Some(info) = view.lookup(pid) else {
        store.clear();
        return json!({"verdict": "gone", "pid": pid});
    };
    let name = basename_lower(&info.name);
    if !CONNECTOR_NAMES.contains(&name.as_str()) {
        tracing::info!(target: LOG, "Connector sweep: PID {pid} now runs {name} -- not ours, left alone");
        store.clear();
        return json!({"verdict": "not_ours", "pid": pid, "reason": "name"});
    }
    if argv_fingerprint(&info.cmdline) != record.argv_sha256 {
        // A cloudflared that is not the one we started (R-185).
        tracing::info!(target: LOG, "Connector sweep: PID {pid} is a cloudflared with a different command line -- not ours, left alone");
        store.clear();
        return json!({"verdict": "not_ours", "pid": pid, "reason": "cmdline"});
    }
    tracing::warn!(target: LOG, "Connector sweep: terminating orphaned connector PID {pid} left by a previous Studio process");
    view.terminate(pid, TERMINATE_GRACE);
    store.clear();
    json!({"verdict": "terminated", "pid": pid})
}

/// Is a cloudflared running that is NOT the child we started?
fn foreign_running(our_pid: Option<u32>) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys.processes().iter().any(|(pid, p)| {
        let name = p.name().to_string_lossy().to_lowercase();
        CONNECTOR_NAMES.contains(&name.as_str()) && Some(pid.as_u32()) != our_pid
    })
}

/// Any `cloudflared[.exe]` process at all (the admin `/cloudflared` route).
pub fn cloudflared_running() -> bool {
    foreign_running(None)
}

// ---------------------------------------------------------------- manager

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Desired {
    Running,
    Stopped,
}

struct Inner {
    desired: Desired,
    state: &'static str,
    lines: VecDeque<String>,
    restarts: u64,
    connections: u64,
    started_at: Option<String>,
    last_error: Option<String>,
    child: Option<std::process::Child>,
    worker: Option<JoinHandle<()>>,
    /// Asked to run (enabled, autostart, token) while cloudflared was not installed yet.
    waiting_for_binary: bool,
}

type ArgvBuilder = Arc<dyn Fn(&str, &str) -> Vec<String> + Send + Sync>;

/// Knobs production never sets; tests use them to run a fake connector fast.
#[derive(Clone)]
pub struct TunnelOptions {
    pub backoff_start: Duration,
    pub backoff_cap: Duration,
    /// Forces the binary (skips resolution).
    pub binary: Option<String>,
    pub argv: Option<ArgvBuilder>,
}

impl Default for TunnelOptions {
    fn default() -> Self {
        TunnelOptions { backoff_start: BACKOFF_START, backoff_cap: BACKOFF_CAP, binary: None, argv: None }
    }
}

/// Supervises one cloudflared child process. `desired` is the user's intent and
/// `state` is what is true: a crash leaves the intent intact, which is what
/// makes the restart legitimate rather than a surprise.
///
/// Every method is BLOCKING (process table, files, joins): routes call it from
/// `spawn_blocking`.
pub struct TunnelManager {
    core: Arc<AppState>,
    logs_dir: PathBuf,
    owner: OwnerStore,
    opts: TunnelOptions,
    inner: Mutex<Inner>,
    cv: Condvar,
}

impl TunnelManager {
    pub fn new(core: Arc<AppState>, data_dir: &Path) -> Arc<Self> {
        Self::with_options(core, data_dir, TunnelOptions::default())
    }

    pub fn with_options(core: Arc<AppState>, data_dir: &Path, opts: TunnelOptions) -> Arc<Self> {
        let logs_dir = data_dir.join("logs");
        Arc::new(TunnelManager {
            core,
            owner: OwnerStore::new(&logs_dir),
            logs_dir,
            opts,
            inner: Mutex::new(Inner {
                desired: Desired::Stopped,
                state: "stopped",
                lines: VecDeque::new(),
                restarts: 0,
                connections: 0,
                started_at: None,
                last_error: None,
                child: None,
                worker: None,
                waiting_for_binary: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn owner_store(&self) -> &OwnerStore {
        &self.owner
    }

    // -- config.json token -----------------------------------------------------

    /// The stored connector token, or None if it has never been set.
    pub fn get_token(&self) -> Option<String> {
        self.core.settings.read_config().get(TOKEN_FIELD).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub fn set_token_value(&self, token: &str) -> std::io::Result<()> {
        let t = token.to_string();
        self.core.settings.update_config(move |data| {
            data.insert(TOKEN_FIELD.into(), json!(t));
        })?;
        Ok(())
    }

    fn clear_token_value(&self) -> bool {
        let mut removed = false;
        let res = self.core.settings.update_config(|data| {
            if data.get(TOKEN_FIELD).is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
                data.remove(TOKEN_FIELD);
                removed = true;
            }
        });
        if let Err(e) = res {
            tracing::warn!(target: LOG, "Could not clear the connector token: {e}");
        }
        removed
    }

    fn tunnel_settings(&self) -> Value {
        self.core.settings.read().pointer("/remote/tunnel").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}))
    }

    pub fn binary(&self) -> Option<String> {
        self.opts.binary.clone().or_else(|| resolve_binary(&self.tunnel_settings()))
    }

    fn argv(&self, binary: &str, token: &str) -> Vec<String> {
        match &self.opts.argv {
            Some(f) => f(binary, token),
            None => build_argv(binary, token),
        }
    }

    // -- public API --------------------------------------------------------------

    /// Begin supervising. Idempotent while a worker is alive.
    pub fn start(self: &Arc<Self>) -> Value {
        {
            let mut st = lock(&self.inner);
            if st.desired == Desired::Running && st.worker.as_ref().is_some_and(|w| !w.is_finished()) {
                drop(st);
                return self.status();
            }
            st.desired = Desired::Running;
            st.state = "starting";
            st.restarts = 0;
            st.connections = 0;
            st.last_error = None;
            let me = self.clone();
            let handle = std::thread::Builder::new().name("cloudflared-supervisor".into()).spawn(move || me.supervise());
            match handle {
                Ok(h) => st.worker = Some(h),
                Err(e) => {
                    st.state = "crashed";
                    st.desired = Desired::Stopped;
                    st.last_error = Some(format!("could not start the supervisor: {e}"));
                }
            }
        }
        self.status()
    }

    /// Stop, and stay stopped: desired=stopped so the supervisor will not restart.
    pub fn stop(&self) -> Value {
        let worker = {
            let mut st = lock(&self.inner);
            st.desired = Desired::Stopped;
            if st.state != "stopped" {
                st.state = "stopping";
            }
            st.worker.take()
        };
        self.cv.notify_all();
        self.terminate_child();
        if let Some(w) = worker {
            if w.thread().id() != std::thread::current().id() {
                let deadline = std::time::Instant::now() + TERMINATE_GRACE + Duration::from_secs(2);
                while !w.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if w.is_finished() {
                    let _ = w.join();
                }
            }
        }
        {
            let mut st = lock(&self.inner);
            st.state = "stopped";
            st.child = None;
            st.started_at = None;
        }
        // The child is gone by intent; the record would otherwise name a pid
        // the OS is free to hand to something else.
        self.owner.clear();
        self.status()
    }

    pub fn status(&self) -> Value {
        let binary = self.binary();
        let settings = self.tunnel_settings();
        let token_set = self.get_token().is_some();
        let (pid, snapshot) = {
            let mut st = lock(&self.inner);
            let pid = st.child.as_mut().and_then(|c| match c.try_wait() {
                Ok(None) => Some(c.id()),
                _ => None,
            });
            let tail: Vec<String> = st.lines.iter().rev().take(STATUS_TAIL).cloned().collect::<Vec<_>>().into_iter().rev().collect();
            (pid, (st.state, st.started_at.clone(), st.restarts, st.connections, st.last_error.clone(), tail))
        };
        let (state, started_at, restarts, connections, last_error, tail) = snapshot;
        json!({
            "installed": binary.is_some(),
            "binary": binary,
            "token_set": token_set,
            "enabled": settings.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            "autostart": settings.get("autostart").and_then(Value::as_bool).unwrap_or(true),
            "state": state,
            "pid": pid,
            "started_at": started_at,
            "restarts": restarts,
            "connections": connections,
            "last_error": last_error,
            "foreign_running": foreign_running(pid),
            "log_tail": tail,
        })
    }

    pub fn log_lines(&self) -> Vec<String> {
        lock(&self.inner).lines.iter().cloned().collect()
    }

    /// Bring the running connector in line with settings + token. Called right
    /// after a settings write touches `remote.tunnel`, or after a token
    /// save/delete. Never panics: it rides inside the settings response path.
    pub fn reconcile(self: &Arc<Self>) -> Value {
        let settings = self.tunnel_settings();
        let enabled = settings.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let autostart = settings.get("autostart").and_then(Value::as_bool).unwrap_or(true);
        let state = lock(&self.inner).state;
        if !enabled {
            if state != "stopped" {
                self.stop();
            }
            return self.status();
        }
        let wanted = autostart && self.get_token().is_some() && (state == "stopped" || state == "crashed");
        let have_binary = self.binary().is_some();
        lock(&self.inner).waiting_for_binary = wanted && !have_binary;
        if wanted && have_binary {
            self.start();
        }
        self.status()
    }

    /// Status for the UI's poll. If the connector was wanted before cloudflared was
    /// installed, start it now that the binary exists (once; a manual stop clears the wait).
    pub fn poll_status(self: &Arc<Self>) -> Value {
        let waiting = lock(&self.inner).waiting_for_binary;
        if waiting && self.binary().is_some() {
            lock(&self.inner).waiting_for_binary = false;
            tracing::info!(target: LOG, "cloudflared is installed now; starting the connector");
            return self.reconcile();
        }
        self.status()
    }

    /// Forget the token, and stop the connector: it cannot run without one.
    pub fn clear_token(&self) -> bool {
        let removed = self.clear_token_value();
        let running = lock(&self.inner).desired == Desired::Running;
        if running {
            self.stop();
        }
        removed
    }

    /// Start the connector at boot when the user asked for it. Best-effort.
    pub fn autostart_if_configured(self: &Arc<Self>) -> bool {
        let settings = self.tunnel_settings();
        if !settings.get("enabled").and_then(Value::as_bool).unwrap_or(false) || !settings.get("autostart").and_then(Value::as_bool).unwrap_or(true) {
            return false;
        }
        if self.get_token().is_none() {
            tracing::info!(target: LOG, "Tunnel autostart skipped -- no token configured");
            return false;
        }
        self.start();
        true
    }

    /// Sweep a provable orphan from a previous Studio process (startup).
    pub fn sweep_orphan(&self) -> Value {
        sweep_orphan(&self.owner, &SystemProcessView)
    }

    // -- internals -----------------------------------------------------------------

    fn record(&self, raw: &str, token: Option<&str>) {
        let line = scrub(raw.trim_end_matches(['\r', '\n']), token);
        if line.is_empty() {
            return;
        }
        {
            let mut st = lock(&self.inner);
            if st.lines.len() >= RING_LINES {
                st.lines.pop_front();
            }
            st.lines.push_back(line.clone());
            if line.contains(CONNECTION_MARKER) {
                st.connections += 1;
            }
        }
        self.append_log(&line);
    }

    fn append_log(&self, line: &str) {
        let path = self.logs_dir.join("cloudflared.log");
        let res = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.logs_dir)?;
            if std::fs::metadata(&path).map(|m| m.len() >= LOG_MAX_BYTES).unwrap_or(false) {
                let backup = self.logs_dir.join("cloudflared.log.1");
                let _ = std::fs::remove_file(&backup);
                std::fs::rename(&path, &backup)?;
            }
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            writeln!(f, "{line}")
        })();
        if let Err(e) = res {
            tracing::debug!(target: LOG, "Could not append to the cloudflared log: {e}");
        }
    }

    fn terminate_child(&self) {
        let mut st = lock(&self.inner);
        if let Some(c) = st.child.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                // TerminateProcess on Windows; std offers no gentler signal.
                if let Err(e) = c.kill() {
                    tracing::debug!(target: LOG, "kill() on the connector failed: {e}");
                }
            }
        }
    }

    /// Wait up to `dur` for the intent to leave "running"; true if it did.
    fn sleep_interruptible(&self, dur: Duration) -> bool {
        let st = lock(&self.inner);
        let (st, _) = self.cv.wait_timeout_while(st, dur, |s| s.desired == Desired::Running).unwrap_or_else(|p| p.into_inner());
        st.desired != Desired::Running
    }

    fn supervise(self: Arc<Self>) {
        let mut backoff = self.opts.backoff_start;
        let mut attempt = 0u32;
        loop {
            if lock(&self.inner).desired != Desired::Running {
                return;
            }
            let token = self.get_token();
            let binary = self.binary();
            let (Some(token), Some(binary)) = (token.clone(), binary.clone()) else {
                let mut st = lock(&self.inner);
                st.last_error = Some(if token.is_none() { "no token".into() } else { "cloudflared not installed".into() });
                st.state = "crashed";
                st.desired = Desired::Stopped;
                return;
            };
            if attempt > 0 {
                lock(&self.inner).restarts += 1;
                if self.sleep_interruptible(backoff) {
                    return;
                }
                backoff = (backoff * 2).min(self.opts.backoff_cap);
            }
            attempt += 1;
            let code = self.run_once(&binary, &token);
            let mut st = lock(&self.inner);
            if st.desired != Desired::Running {
                st.state = "stopped";
                return;
            }
            st.state = "crashed";
            st.last_error = Some(format!("connector exited with code {}", code.map(|c| c.to_string()).unwrap_or_else(|| "None".into())));
            drop(st);
            tracing::warn!(target: LOG, "cloudflared exited (code {:?}) -- restarting", code);
        }
    }

    fn run_once(self: &Arc<Self>, binary: &str, token: &str) -> Option<i32> {
        let argv = self.argv(binary, token);
        let mut cmd = hidden_command(&argv[0]);
        cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let mut st = lock(&self.inner);
                st.last_error = Some(format!("could not start cloudflared: {e}"));
                st.state = "crashed";
                tracing::error!(target: LOG, "Could not start cloudflared: {e}");
                return None;
            }
        };
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        {
            let mut st = lock(&self.inner);
            st.child = Some(child);
            st.state = "running";
            st.started_at = Some(now_iso());
        }
        // Durable ownership, written BEFORE blocking on the child's output: an
        // unclean death of this process must still leave proof of what we started.
        self.owner.write(pid, &argv);
        tracing::info!(target: LOG, "cloudflared started (PID {pid})");

        let pipes: Vec<Box<dyn Read + Send>> = [stdout.map(|s| Box::new(s) as Box<dyn Read + Send>), stderr.map(|s| Box::new(s) as Box<dyn Read + Send>)]
            .into_iter()
            .flatten()
            .collect();
        let readers: Vec<JoinHandle<()>> = pipes
            .into_iter()
            .map(|pipe| {
                let me = self.clone();
                let tok = token.to_string();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(pipe);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match r.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => me.record(&String::from_utf8_lossy(&buf), Some(&tok)),
                        }
                    }
                })
            })
            .collect();

        // Wait for exit by polling (stop() kills through the same lock).
        let code = loop {
            let done = {
                let mut st = lock(&self.inner);
                match st.child.as_mut() {
                    Some(c) => match c.try_wait() {
                        Ok(Some(status)) => Some(status.code()),
                        Ok(None) => None,
                        Err(_) => Some(None),
                    },
                    None => Some(None),
                }
            };
            if let Some(c) = done {
                break c;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        for r in readers {
            let _ = r.join();
        }
        code
    }
}

// ---------------------------------------------------------------- routes

/// Ordinary origin-guarded `/api` routes: no exemption is added or wanted.
pub fn router(mgr: Arc<TunnelManager>) -> Router {
    Router::new()
        .route("/api/remote/tunnel", get(tunnel_status))
        .route("/api/remote/tunnel/start", post(tunnel_start))
        .route("/api/remote/tunnel/stop", post(tunnel_stop))
        .route("/api/remote/tunnel/token", put(tunnel_put_token).delete(tunnel_delete_token))
        .route("/api/remote/tunnel/log", get(tunnel_log))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(mgr)
}

fn jerr(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Response> {
    tokio::task::spawn_blocking(f).await.map_err(|e| jerr(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn tunnel_status(State(m): State<Arc<TunnelManager>>) -> Response {
    match blocking(move || m.poll_status()).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn tunnel_start(State(m): State<Arc<TunnelManager>>) -> Response {
    match blocking(move || {
        if m.get_token().is_none() {
            return Err("no token");
        }
        if m.binary().is_none() {
            return Err("cloudflared not installed");
        }
        Ok(m.start())
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(msg)) => jerr(StatusCode::CONFLICT, msg),
        Err(r) => r,
    }
}

async fn tunnel_stop(State(m): State<Arc<TunnelManager>>) -> Response {
    match blocking(move || m.stop()).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn tunnel_put_token(State(m): State<Arc<TunnelManager>>, body: Bytes) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return jerr(StatusCode::BAD_REQUEST, "body must be valid JSON");
    };
    let Some(obj) = v.as_object() else {
        return jerr(StatusCode::BAD_REQUEST, "body must be a JSON object");
    };
    let token = match obj.get("token") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return jerr(StatusCode::BAD_REQUEST, "token must not be empty"),
    };
    let res = blocking(move || {
        let r = m.set_token_value(&token);
        if r.is_ok() {
            tracing::info!(target: LOG, "Cloudflare connector token saved");
            m.reconcile();
        }
        r
    })
    .await;
    match res {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => jerr(StatusCode::INTERNAL_SERVER_ERROR, &format!("could not save the token: {e}")),
        Err(r) => r,
    }
}

async fn tunnel_delete_token(State(m): State<Arc<TunnelManager>>) -> Response {
    match blocking(move || m.clear_token()).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(r) => r,
    }
}

async fn tunnel_log(State(m): State<Arc<TunnelManager>>) -> Response {
    match blocking(move || m.log_lines()).await {
        Ok(lines) => Json(json!({"lines": lines})).into_response(),
        Err(r) => r,
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsStore;

    // The fake connector is THIS test binary re-executed into an `--ignored`
    // test: no interpreter needed, and it never runs in a normal pass.
    #[test]
    #[ignore = "child fixture for the tunnel tests; run by re-exec only"]
    fn fake_cloudflared_child() {
        let mode = std::env::var("FAKE_CF_MODE").unwrap_or_default();
        let token = std::env::var("FAKE_CF_TOKEN").unwrap_or_default();
        if mode.is_empty() {
            return;
        }
        println!("tunnel starting with token {token}");
        eprintln!("Registered tunnel connection connIndex=0");
        println!("Registered tunnel connection connIndex=1");
        let _ = std::io::stdout().flush();
        match mode.as_str() {
            "stay" => std::thread::sleep(Duration::from_secs(120)),
            _ => std::process::exit(7),
        }
    }

    /// Serialises the tests that set process-wide env for the child.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn fixture(dir: &Path, with_token: bool) -> (Arc<AppState>, Arc<TunnelManager>) {
        let core = Arc::new(AppState::new(SettingsStore::new(dir)));
        let exe = std::env::current_exe().unwrap().to_string_lossy().to_string();
        let opts = TunnelOptions {
            backoff_start: Duration::from_millis(30),
            backoff_cap: Duration::from_millis(120),
            binary: Some(exe),
            argv: Some(Arc::new(|bin: &str, _token: &str| {
                vec![
                    bin.to_string(),
                    "--ignored".into(),
                    "--exact".into(),
                    "remote::tunnel::tests::fake_cloudflared_child".into(),
                    "--nocapture".into(),
                    "--test-threads=1".into(),
                ]
            })),
        };
        let m = TunnelManager::with_options(core.clone(), dir, opts);
        if with_token {
            m.set_token_value("SECRET-TUNNEL-TOKEN").unwrap();
        }
        (core, m)
    }

    fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..300 {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn start_reports_running_with_two_connections_then_stops_and_the_token_never_leaks() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("FAKE_CF_MODE", "stay");
        std::env::set_var("FAKE_CF_TOKEN", "SECRET-TUNNEL-TOKEN");
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), true);
        let st = m.start();
        assert!(matches!(st["state"].as_str(), Some("starting" | "running")));
        assert!(wait_for(|| m.status()["connections"] == 2), "{}", m.status());
        let st = m.status();
        assert_eq!(st["state"], "running");
        assert!(st["pid"].is_u64());
        assert_eq!(st["token_set"], true);
        // The token never appears in the tail, the ring, the log file or the owner record.
        let tail = st["log_tail"].to_string();
        assert!(!tail.contains("SECRET-TUNNEL-TOKEN"), "{tail}");
        assert!(tail.contains("***"));
        let log = std::fs::read_to_string(d.path().join("logs").join("cloudflared.log")).unwrap();
        assert!(!log.contains("SECRET-TUNNEL-TOKEN") && log.contains("***"));
        let rec = std::fs::read_to_string(m.owner_store().path()).unwrap();
        assert!(!rec.contains("SECRET-TUNNEL-TOKEN"));
        assert!(m.owner_store().read().is_some());
        // Stop is final and clears the record.
        let st = m.stop();
        assert_eq!(st["state"], "stopped");
        assert!(st["pid"].is_null());
        assert!(m.owner_store().read().is_none());
        std::env::remove_var("FAKE_CF_MODE");
    }

    #[test]
    fn a_crashing_connector_restarts_with_backoff_and_intent_survives() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("FAKE_CF_MODE", "crash");
        std::env::set_var("FAKE_CF_TOKEN", "SECRET-TUNNEL-TOKEN");
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), true);
        m.start();
        assert!(wait_for(|| m.status()["restarts"].as_u64().unwrap_or(0) >= 2), "{}", m.status());
        let st = m.status();
        assert!(st["last_error"].as_str().unwrap().contains("connector exited with code"), "{st}");
        m.stop();
        assert_eq!(m.status()["state"], "stopped");
        std::env::remove_var("FAKE_CF_MODE");
    }

    #[test]
    fn the_supervisor_stops_itself_when_there_is_no_token() {
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), false);
        m.start();
        assert!(wait_for(|| m.status()["state"] == "crashed"));
        assert_eq!(m.status()["last_error"], "no token");
        // desired went back to stopped: a restart would be a spawn loop.
        assert_eq!(lock(&m.inner).desired, Desired::Stopped);
    }

    #[test]
    fn clear_token_stops_a_running_connector_and_removes_it_from_config() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("FAKE_CF_MODE", "stay");
        std::env::set_var("FAKE_CF_TOKEN", "SECRET-TUNNEL-TOKEN");
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), true);
        m.start();
        assert!(wait_for(|| m.status()["state"] == "running"));
        assert!(m.clear_token());
        assert_eq!(m.status()["state"], "stopped");
        assert!(m.get_token().is_none());
        assert!(!m.clear_token(), "nothing left to clear");
        std::env::remove_var("FAKE_CF_MODE");
    }

    #[test]
    fn the_token_lives_in_config_json_never_settings_json() {
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), true);
        let config = std::fs::read_to_string(d.path().join("config.json")).unwrap();
        assert!(config.contains("SECRET-TUNNEL-TOKEN"));
        let settings = std::fs::read_to_string(d.path().join("settings.json")).unwrap_or_default();
        assert!(!settings.contains("SECRET-TUNNEL-TOKEN"));
        assert!(m.get_token().is_some());
    }

    #[test]
    fn reconcile_stops_when_disabled_and_is_a_noop_without_a_token() {
        let d = tempfile::tempdir().unwrap();
        let (core, m) = fixture(d.path(), false);
        core.settings.update(&json!({"remote": {"tunnel": {"enabled": true, "autostart": true}}})).unwrap();
        let st = m.reconcile();
        assert_eq!(st["state"], "stopped", "no token: nothing starts");
        core.settings.update(&json!({"remote": {"tunnel": {"enabled": false}}})).unwrap();
        assert_eq!(m.reconcile()["state"], "stopped");
    }

    #[test]
    fn starts_once_the_binary_appears() {
        let d = tempfile::tempdir().unwrap();
        let (core, m) = fixture(d.path(), true);
        core.settings.update(&json!({"remote": {"tunnel": {"enabled": true, "autostart": true}}})).unwrap();
        // As if reconcile ran while cloudflared was missing: wanted, but nothing started.
        lock(&m.inner).waiting_for_binary = true;
        assert_eq!(m.status()["state"], "stopped");
        let st = m.poll_status();
        assert_ne!(st["state"], "stopped", "the poll starts the connector once the binary is there");
        assert!(!lock(&m.inner).waiting_for_binary);
        m.stop();
        assert_eq!(m.poll_status()["state"], "stopped", "a manual stop is not undone by the poll");
    }

    #[test]
    fn status_shape_and_defaults() {
        let d = tempfile::tempdir().unwrap();
        let (_core, m) = fixture(d.path(), false);
        let st = m.status();
        let keys: Vec<&str> = st.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["installed", "binary", "token_set", "enabled", "autostart", "state", "pid", "started_at", "restarts", "connections", "last_error", "foreign_running", "log_tail"]
        );
        assert_eq!(st["state"], "stopped");
        assert_eq!(st["autostart"], true);
        assert_eq!(st["enabled"], false);
    }

    #[test]
    fn explicit_missing_binary_path_is_not_installed_with_no_fallthrough() {
        assert_eq!(resolve_binary(&json!({"cloudflared_path": "Z:/definitely/not/here/cloudflared.exe"})), None);
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("cf.exe");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(resolve_binary(&json!({"cloudflared_path": f.to_string_lossy()})), Some(f.to_string_lossy().to_string()));
    }

    // -- orphan sweep (identity proven, never by name) ------------------------

    struct FakeView {
        procs: Mutex<Vec<(u32, ProcInfo)>>,
        terminated: Mutex<Vec<u32>>,
        me: u32,
    }

    impl FakeView {
        fn new(procs: Vec<(u32, ProcInfo)>) -> Self {
            FakeView { procs: Mutex::new(procs), terminated: Mutex::new(vec![]), me: 4242 }
        }
    }

    impl ProcessView for FakeView {
        fn lookup(&self, pid: u32) -> Option<ProcInfo> {
            self.procs.lock().unwrap().iter().find(|(p, _)| *p == pid).map(|(_, i)| i.clone())
        }
        fn terminate(&self, pid: u32, _g: Duration) -> bool {
            self.terminated.lock().unwrap().push(pid);
            true
        }
        fn current_pid(&self) -> u32 {
            self.me
        }
    }

    fn argv() -> Vec<String> {
        build_argv("C:/cf/cloudflared.exe", "TOK")
    }

    fn record(store: &OwnerStore, connector: u32, owner: u32) {
        let v = json!({"connector_pid": connector, "argv_sha256": argv_fingerprint(&argv()), "owner_pid": owner, "owner_exe": "x", "started_at": "t"});
        std::fs::write(store.path(), v.to_string()).unwrap();
    }

    fn info(name: &str, cmd: Vec<String>) -> ProcInfo {
        ProcInfo { name: name.into(), cmdline: cmd }
    }

    #[test]
    fn no_record_is_a_no_op() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        assert_eq!(sweep_orphan(&s, &FakeView::new(vec![]))["verdict"], "no_record");
    }

    #[test]
    fn a_live_owning_studio_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        record(&s, 900, 4242); // owner == this process
        let v = FakeView::new(vec![(900, info("cloudflared.exe", argv()))]);
        assert_eq!(sweep_orphan(&s, &v)["verdict"], "owner_alive");
        assert!(v.terminated.lock().unwrap().is_empty());
        // Another live Studio sidecar owns it: also alive.
        record(&s, 900, 777);
        let v = FakeView::new(vec![(900, info("cloudflared.exe", argv())), (777, info("plexar-studio-rust-server.exe", vec![]))]);
        assert_eq!(sweep_orphan(&s, &v)["verdict"], "owner_alive");
        // A recycled owner pid now running something else is NOT alive.
        let v = FakeView::new(vec![(900, info("cloudflared.exe", argv())), (777, info("notepad.exe", vec![]))]);
        assert_eq!(sweep_orphan(&s, &v)["verdict"], "terminated");
    }

    #[test]
    fn a_vanished_connector_is_just_forgotten() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        record(&s, 900, 111);
        let v = FakeView::new(vec![]);
        assert_eq!(sweep_orphan(&s, &v)["verdict"], "gone");
        assert!(s.read().is_none(), "record cleared");
    }

    #[test]
    fn a_recorded_pid_with_a_different_command_line_is_never_touched() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        record(&s, 900, 111);
        let other = vec!["cloudflared.exe".to_string(), "tunnel".into(), "run".into(), "plexar-vllm".into()];
        let v = FakeView::new(vec![(900, info("cloudflared.exe", other))]);
        let out = sweep_orphan(&s, &v);
        assert_eq!(out["verdict"], "not_ours");
        assert_eq!(out["reason"], "cmdline");
        assert!(v.terminated.lock().unwrap().is_empty(), "R-185: another product's connector survives");
    }

    #[test]
    fn a_pid_now_running_something_else_is_never_touched() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        record(&s, 900, 111);
        let v = FakeView::new(vec![(900, info("chrome.exe", argv()))]);
        let out = sweep_orphan(&s, &v);
        assert_eq!((out["verdict"].as_str(), out["reason"].as_str()), (Some("not_ours"), Some("name")));
        assert!(v.terminated.lock().unwrap().is_empty());
    }

    #[test]
    fn a_proven_orphan_is_terminated_and_the_record_cleared() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        record(&s, 900, 111);
        let v = FakeView::new(vec![(900, info("cloudflared.exe", argv()))]);
        let out = sweep_orphan(&s, &v);
        assert_eq!(out["verdict"], "terminated");
        assert_eq!(*v.terminated.lock().unwrap(), vec![900]);
        assert!(s.read().is_none());
    }

    #[test]
    fn a_damaged_record_is_no_record() {
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        for bad in ["not json", "[]", r#"{"connector_pid":"x","argv_sha256":1}"#, r#"{"connector_pid":5}"#] {
            std::fs::write(s.path(), bad).unwrap();
            assert_eq!(sweep_orphan(&s, &FakeView::new(vec![]))["verdict"], "no_record", "{bad}");
        }
    }

    #[test]
    fn fingerprint_is_a_stable_nul_joined_sha256_that_hides_the_token() {
        let fp = argv_fingerprint(&["a", "b"]);
        assert_eq!(fp.len(), 64);
        assert_eq!(fp, argv_fingerprint(&["a", "b"]));
        assert_ne!(fp, argv_fingerprint(&["ab"]));
        let d = tempfile::tempdir().unwrap();
        let s = OwnerStore::new(d.path());
        s.write(5, &argv());
        assert!(!std::fs::read_to_string(s.path()).unwrap().contains("TOK"));
    }

    #[test]
    fn scrub_replaces_every_occurrence() {
        assert_eq!(scrub("a TOK b TOK", Some("TOK")), "a *** b ***");
        assert_eq!(scrub("a", None), "a");
        assert_eq!(scrub("a", Some("")), "a");
    }
}
