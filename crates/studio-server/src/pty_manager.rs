//! PTY session manager: `TerminalSession`, spawn, the per-PTY reader thread,
//! paced writes under the per-session write lock, resize, kill, port-scoped
//! child-PID file + startup orphan cleanup, JSONL discovery (all three
//! strategies), the session record, the state ticker and CLI rename-follow.
//! Port of `web/pty_manager.py` plus `server._session_reader`.
//!
//! Delivery is EVENT-DRIVEN: the reader thread bumps `TerminalSession::changed`
//! (a `tokio::sync::watch`) on every append and on every size change. Each
//! subscriber (the desktop replay socket, and later each Remote v1 stream) holds
//! its own receiver, so nobody consumes anybody else's wake-up. A PTY read is
//! never discarded: the thread blocks on the pipe and processes every byte.

use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{watch, Notify};

use crate::injection::{split_preserving_escapes, CHUNK_SIZE, INTER_CHUNK_DELAY, SINGLE_WRITE_MAX};
use crate::jsonl_discovery::{claude_projects_dir, latest_custom_title};
use crate::launch::{self, LaunchCtx, LaunchRefused, LaunchRequest};
use crate::pty::{PtyHandle, Utf8Stream};
use crate::settings::SettingsStore;
use crate::state_tracker::{normalize_cli_title, SessionStateTracker};
use crate::terminal_history::TerminalHistory;

const LOG: &str = "studio.pty";
/// Bounded legacy (non-replay) output queue, as `asyncio.Queue(maxsize=200)`.
const OUTPUT_QUEUE_MAX: usize = 200;
const JSONL_STALE: Duration = Duration::from_secs(180);
const CLI_TITLE_THROTTLE: Duration = Duration::from_secs(5);
const DEAD_PURGE_AFTER: Duration = Duration::from_secs(30);
const MAX_SUBMITTED_TURNS: usize = 200;

/// One submitted input recorded for non-JSONL harnesses (plexar-harness, shell, custom)
/// so Remote v1 `/messages` can reconstruct user/assistant chat turns from PTY history.
#[derive(Debug, Clone)]
pub struct SubmittedTurn {
    pub seq_before: u64,
    pub text: String,
    pub timestamp: String,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Python's `datetime.now(timezone.utc).isoformat()`.
pub fn utc_isoformat(t: SystemTime) -> String {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let micros = d.subsec_micros();
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dd = doy - (153 * mp + 2) / 5 + 1;
    let mm = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mm <= 2 { y + 1 } else { y };
    let base = format!("{y:04}-{mm:02}-{dd:02}T{:02}:{:02}:{:02}", sod / 3600, (sod % 3600) / 60, sod % 60);
    if micros == 0 { format!("{base}+00:00") } else { format!("{base}.{micros:06}+00:00") }
}

/// Mutable per-session fields that are not hot-path.
#[derive(Debug, Default)]
pub struct SessionMeta {
    pub name: String,
    pub name_source: String,
    pub cli_title: Option<String>,
    pub model: String,
    pub live_model: Option<String>,
    pub claude_session_id: Option<String>,
    pub codex_session_id: Option<String>,
    pub antigravity_session_id: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub effort: String,
    pub last_output: Option<Instant>,
    pub last_user_input: Option<Instant>,
    pub jsonl_ids_held: HashSet<String>,
    /// The line being typed into the pane (reset on CR), to recognise `/resume`.
    pub input_line: String,
    /// Wall-clock moment a `/resume` was submitted in the pane: the ONLY thing
    /// that lets discovery look past a session's own transcript (QA M8 F1).
    pub resume_typed_at: Option<SystemTime>,
    pub pre_spawn_files: Option<HashSet<String>>,
    /// Wall-clock spawn moment: the floor for last-resort transcript adoption.
    pub spawned_at: Option<SystemTime>,
    pub cli_title_checked: Option<Instant>,
    pub jsonl_title: Option<String>,
    pub fast_settings_path: Option<String>,
    pub submitted_turns: VecDeque<SubmittedTurn>,
}

pub struct TerminalSession {
    pub id: String,
    pub created_at: String,
    pub provider: String,
    pub harness: String,
    pub working_dir: String,
    /// Lineage. Mutable: an approved adoption re-parents a live session.
    /// Read with `parent_id()`, write with `set_parent_id()`.
    pub parent_id: std::sync::RwLock<Option<String>>,
    /// Proves "I am this pane" to /api/agent/*. Never serialized.
    pub spawn_token: String,
    pub bypass_permissions: bool,
    pub permission_mode: String,
    pub fast: bool,
    pub resumed_at_spawn: bool,
    pub session_id_assigned: bool,
    pub pty: Option<PtyHandle>,
    alive: AtomicBool,
    pub meta: Mutex<SessionMeta>,
    pub tracker: Mutex<SessionStateTracker>,
    pub history: Mutex<TerminalHistory>,
    /// The rendered screen, for reading a waiting prompt (`crate::pending`).
    pub screen: Mutex<vt100::Parser>,
    /// Bumped on every history append, size change and death. Subscribe for wake-ups.
    pub changed: watch::Sender<u64>,
    /// "Latest connection wins" generation for /ws/terminal.
    pub active_consumer: AtomicU64,
    /// Serialises every write into this PTY (user keystrokes vs paced injection).
    pub write_lock: tokio::sync::Mutex<()>,
    pub output_queue: Mutex<VecDeque<String>>,
    pub output_notify: Notify,
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n.max(1)).unwrap_or(std::num::NonZeroU16::MIN)
}

/// The conversation id Claude Code records for its process `pid`, if any.
/// The conversation a pane's claude is showing. Like `live_claude_session`, but
/// when that session is parked (`parkedJobId`: the foreground claude is attached
/// to a daemon background job), the job whose name is the pane's title and whose
/// cwd matches, if exactly one does. Claude Code records no other link.
pub(crate) fn shown_claude_session(home: &Path, pid: u32, title: Option<&str>) -> Option<String> {
    let live = live_claude_session(home, pid)?;
    let read = |p: PathBuf| std::fs::read_to_string(p).ok().and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok());
    let claude = home.join(".claude");
    let Some(me) = read(claude.join("sessions").join(format!("{pid}.json"))) else { return Some(live) };
    let s = |v: &serde_json::Value, k: &str| v.get(k).and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    let (Some(title), false) = (title.map(str::trim).filter(|t| !t.is_empty()), s(&me, "parkedJobId").is_empty()) else { return Some(live) };
    let cwd = s(&me, "cwd");
    let jobs: Vec<String> = std::fs::read_dir(claude.join("jobs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_string_lossy().to_string(), read(e.path().join("state.json"))?)))
        .filter(|(_, j)| s(j, "name") == title && crate::codex::usage::same_directory(&s(j, "cwd"), &cwd))
        .map(|(short, j)| {
            // state.json's sessionId keeps the job's first conversation after a /clear. The job's
            // live process record follows it; resumeSessionId is the next best.
            job_process_session(&claude, &short)
                .or_else(|| Some(s(&j, "resumeSessionId")).filter(|x| !x.is_empty()))
                .unwrap_or_else(|| s(&j, "sessionId"))
        })
        .filter(|id| !id.is_empty() && !id.contains(['/', '\\', '.']))
        .collect();
    match jobs.as_slice() {
        [one] => Some(one.clone()),
        _ => Some(live),
    }
}

/// The conversation background job `short` is on now: its process's sessions/<pid>.json, the most
/// recently updated one if a respawned job left an older record behind.
fn job_process_session(claude: &Path, short: &str) -> Option<String> {
    std::fs::read_dir(claude.join("sessions"))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
            (v.get("jobId").and_then(serde_json::Value::as_str) == Some(short)).then_some(())?;
            let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
            Some((v.get("updatedAt").and_then(serde_json::Value::as_u64).unwrap_or(0), live_claude_session(claude.parent()?, pid)?))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, id)| id)
}

pub(crate) fn live_claude_session(home: &Path, pid: u32) -> Option<String> {
    let raw = std::fs::read_to_string(home.join(".claude").join("sessions").join(format!("{pid}.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if v.get("pid").and_then(serde_json::Value::as_u64) != Some(pid as u64) {
        return None;
    }
    v.get("sessionId").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty() && !s.contains(['/', '\\', '.'])).map(str::to_string)
}

impl TerminalSession {
    /// A session record with no process behind it (tests, and the shape spawn fills).
    pub fn bare(id: &str, harness: &str, working_dir: &str) -> TerminalSession {
        let mut tracker = SessionStateTracker::new();
        tracker.esc_cancels_turn = harness == "antigravity";
        TerminalSession {
            id: id.into(),
            created_at: utc_isoformat(SystemTime::now()),
            provider: "anthropic".into(),
            harness: harness.into(),
            working_dir: working_dir.into(),
            parent_id: std::sync::RwLock::new(None),
            spawn_token: String::new(),
            bypass_permissions: false,
            permission_mode: "default".into(),
            fast: false,
            resumed_at_spawn: false,
            session_id_assigned: false,
            pty: None,
            alive: AtomicBool::new(true),
            meta: Mutex::new(SessionMeta { name_source: "studio".into(), cols: 120, rows: 30, ..Default::default() }),
            tracker: Mutex::new(tracker),
            history: Mutex::new(TerminalHistory::default()),
            screen: Mutex::new(vt100::Parser::new(nz(30), nz(120), 0)),
            changed: watch::channel(0).0,
            active_consumer: AtomicU64::new(0),
            write_lock: tokio::sync::Mutex::new(()),
            output_queue: Mutex::new(VecDeque::new()),
            output_notify: Notify::new(),
        }
    }

    pub fn parent_id(&self) -> Option<String> {
        self.parent_id.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_parent_id(&self, parent: Option<String>) {
        *self.parent_id.write().unwrap_or_else(|p| p.into_inner()) = parent;
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn set_alive(&self, v: bool, cause: &str) {
        let was = self.alive.swap(v, Ordering::SeqCst);
        if was != v {
            tracing::info!(target: LOG, "Terminal {} alive={} cause={}", self.id, v, cause);
            self.bump();
        }
    }

    pub fn process_alive(&self) -> bool {
        self.pty.as_ref().map(|p| p.is_alive()).unwrap_or(false)
    }

    pub fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn activity_state(&self) -> &'static str {
        lock(&self.tracker).state
    }

    /// The prompt this session waits on, if the screen shows one (REMOTE.md "Pending prompts").
    pub fn pending(&self) -> Option<serde_json::Value> {
        if lock(&self.tracker).tick() != "waiting" {
            return None;
        }
        let rows: Vec<String> = {
            let sc = lock(&self.screen);
            let cols = sc.screen().size().1;
            sc.screen().rows(0, cols.get()).collect()
        };
        crate::pending::parse(&rows)
    }

    pub fn last_user_input(&self) -> Option<Instant> {
        lock(&self.meta).last_user_input
    }

    pub fn record_submitted_turn(&self, text: &str) {
        let clean = text.trim_end_matches(['\r', '\n']);
        if clean.trim().is_empty() {
            return;
        }
        // Lock order: read history sequence and drop before locking meta.
        let seq_before = lock(&self.history).sequence;
        let mut m = lock(&self.meta);
        if m.submitted_turns.len() >= MAX_SUBMITTED_TURNS {
            m.submitted_turns.pop_front();
        }
        m.submitted_turns.push_back(SubmittedTurn {
            seq_before,
            text: clean.to_string(),
            timestamp: utc_isoformat(SystemTime::now()),
        });
    }

    pub fn stamp_user_input(&self, text: &str) {
        // Lock order: read history sequence and drop before locking meta.
        let seq_before = lock(&self.history).sequence;
        let track_turns = !matches!(self.harness.as_str(), "claude-code" | "codex" | "antigravity");
        let mut m = lock(&self.meta);
        m.last_user_input = Some(Instant::now());
        // Strip bracketed-paste markers and other CSI sequences; a typed prompt
        // is not a /resume, so only the submitted line's first word counts.
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\x1b' => {
                    if chars.peek() == Some(&'[') {
                        chars.next();
                        for d in chars.by_ref() {
                            if ('\x40'..='\x7e').contains(&d) {
                                break;
                            }
                        }
                    }
                }
                '\r' | '\n' => {
                    let line = m.input_line.clone();
                    let word = line.split_whitespace().next().unwrap_or("");
                    if word.len() >= 4 && "/resume".starts_with(word) {
                        m.resume_typed_at = Some(SystemTime::now());
                    }
                    if track_turns && !line.trim().is_empty() {
                        if m.submitted_turns.len() >= MAX_SUBMITTED_TURNS {
                            m.submitted_turns.pop_front();
                        }
                        m.submitted_turns.push_back(SubmittedTurn {
                            seq_before,
                            text: line,
                            timestamp: utc_isoformat(SystemTime::now()),
                        });
                    }
                    m.input_line.clear();
                }
                '\x7f' | '\x08' => {
                    m.input_line.pop();
                }
                '\x03' | '\x15' => m.input_line.clear(),
                c if c.is_control() => {}
                c => {
                    if m.input_line.len() < 4096 {
                        m.input_line.push(c);
                    }
                }
            }
        }
    }

    pub fn dims(&self) -> (u16, u16) {
        let m = lock(&self.meta);
        (m.cols, m.rows)
    }

    pub fn name(&self) -> String {
        lock(&self.meta).name.clone()
    }

    /// The reader's per-chunk work (`server._session_reader`).
    pub fn on_output(&self, data: &str) {
        let effort = {
            let mut t = lock(&self.tracker);
            t.feed(data);
            (t.effort.clone(), t.live_model.clone())
        };
        let (effort, live_model) = effort;
        lock(&self.history).append(data);
        {
            let (cols, rows) = self.dims();
            let mut sc = lock(&self.screen);
            if sc.screen().size() != (nz(rows), nz(cols)) {
                sc.set_size(nz(rows), nz(cols));
            }
            sc.process(data.as_bytes());
        }
        {
            let mut m = lock(&self.meta);
            m.last_output = Some(Instant::now());
            if let Some(e) = effort {
                m.effort = e;
            }
            if live_model.is_some() {
                m.live_model = live_model;
            }
        }
        {
            let mut q = lock(&self.output_queue);
            if q.len() < OUTPUT_QUEUE_MAX {
                q.push_back(data.to_string());
            }
        }
        self.output_notify.notify_one();
        self.bump();
    }
}

/// Why a create failed, already sorted into the contract's 500 bodies.
#[derive(Debug)]
pub enum CreateError {
    /// ValueError/RuntimeError: "Failed to spawn terminal: <msg>".
    Refused(String),
    /// Claude/Codex/PlexarHarness CLI not found: the message verbatim.
    CliNotFound(String),
    /// FileNotFoundError from the backend: "Could not start the session: <msg>".
    NotFound(String),
    Other(String),
}

impl CreateError {
    pub fn body(&self) -> String {
        match self {
            CreateError::Refused(m) | CreateError::Other(m) => format!("Failed to spawn terminal: {m}"),
            CreateError::CliNotFound(m) => m.clone(),
            CreateError::NotFound(m) => format!("Could not start the session: {m}"),
        }
    }
}

impl From<LaunchRefused> for CreateError {
    fn from(r: LaunchRefused) -> Self {
        CreateError::Refused(r.0)
    }
}

pub struct PtyManager {
    sessions: RwLock<Vec<Arc<TerminalSession>>>,
    pub port: u16,
    pid_track_file: PathBuf,
    pid_lock: Mutex<()>,
    data_dir: PathBuf,
    home: PathBuf,
    settings: SettingsStore,
    max_sessions: usize,
    /// The local-provider registry, installed once at startup.
    local: std::sync::OnceLock<Arc<dyn launch::LocalProviders>>,
    responses_check: std::sync::OnceLock<ResponsesCheck>,
}

/// Can this local provider serve the Codex harness? True / False / None
/// (UNKNOWN, never a refusal).
pub type ResponsesCheck =
    Arc<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<bool>> + Send>> + Send + Sync>;

fn new_terminal_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn token_urlsafe(n: usize) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

impl PtyManager {
    /// Install the Responses-API probe (first call wins).
    pub fn set_responses_check(&self, f: ResponsesCheck) {
        let _ = self.responses_check.set(f);
    }

    /// Python create_terminal's codex+local refusal: only a MEASURED false refuses.
    pub async fn codex_local_refusal(&self, req: &LaunchRequest) -> Option<String> {
        if req.harness != "codex" || req.provider != "local" || req.provider_model.is_empty() {
            return None;
        }
        let pid = req.provider_model.split("::").next().unwrap_or("").to_string();
        let f = self.responses_check.get()?.clone();
        (f(pid.clone()).await == Some(false)).then(|| {
            format!("{pid} does not serve the Responses API, which is the only wire protocol the Codex CLI speaks. Switch the harness to Claude Code to use this engine.")
        })
    }

    /// Install the local-provider registry (first call wins).
    pub fn set_local_providers(&self, local: Arc<dyn launch::LocalProviders>) {
        let _ = self.local.set(local);
    }

    pub fn new(data_dir: &Path, port: u16) -> PtyManager {
        let settings = SettingsStore::new(data_dir);
        let max_sessions = resolve_max_sessions(&settings);
        PtyManager {
            sessions: RwLock::new(Vec::new()),
            port,
            pid_track_file: data_dir.join(format!(".plexar-studio-rust-child-pids-{port}")),
            pid_lock: Mutex::new(()),
            data_dir: data_dir.to_path_buf(),
            home: dirs::home_dir().unwrap_or_default(),
            settings,
            max_sessions,
            local: std::sync::OnceLock::new(),
            responses_check: std::sync::OnceLock::new(),
        }
    }

    /// For tests: point `~` somewhere else.
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = home;
        self
    }

    pub fn all(&self) -> Vec<Arc<TerminalSession>> {
        self.sessions.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn insert(&self, s: Arc<TerminalSession>) {
        self.sessions.write().unwrap_or_else(|p| p.into_inner()).push(s);
    }

    pub fn len(&self) -> usize {
        self.sessions.read().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn find(&self, id: &str) -> Option<Arc<TerminalSession>> {
        self.sessions.read().unwrap_or_else(|p| p.into_inner()).iter().find(|s| s.id == id).cloned()
    }

    /// Lookup that also flips `alive` false when the process has exited.
    pub fn get_terminal(&self, id: &str) -> Option<Arc<TerminalSession>> {
        let s = self.find(id)?;
        if s.pty.is_some() && !s.process_alive() {
            s.set_alive(false, "get-process-exited");
        }
        Some(s)
    }

    // ------------------------------------------------------------- PID files

    fn load_child_pids(&self) -> HashSet<u32> {
        std::fs::read_to_string(&self.pid_track_file)
            .map(|t| t.lines().filter_map(|l| l.trim().parse().ok()).collect())
            .unwrap_or_default()
    }

    fn write_child_pids(&self, pids: &HashSet<u32>) {
        let body = pids.iter().map(u32::to_string).collect::<Vec<_>>().join("\n");
        if let Err(e) = std::fs::write(&self.pid_track_file, body) {
            tracing::debug!(target: LOG, "Failed to write child PIDs: {e}");
        }
    }

    fn save_child_pid(&self, pid: u32) {
        let _g = lock(&self.pid_lock);
        let mut p = self.load_child_pids();
        p.insert(pid);
        self.write_child_pids(&p);
    }

    fn remove_child_pid(&self, pid: u32) {
        let _g = lock(&self.pid_lock);
        let mut p = self.load_child_pids();
        p.remove(&pid);
        self.write_child_pids(&p);
    }

    pub fn pid_track_file(&self) -> &Path {
        &self.pid_track_file
    }

    /// Kill children THIS instance (this port) tracked before a crash, but only
    /// when the PID still names a claude/node process (PID reuse guard).
    pub fn cleanup_orphans(&self) {
        let tracked = self.load_child_pids();
        if tracked.is_empty() {
            tracing::debug!(target: LOG, "No tracked child PIDs — skipping orphan cleanup");
            return;
        }
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let pids: Vec<Pid> = tracked.iter().map(|p| Pid::from_u32(*p)).collect();
        let mut sys = System::new();
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, ProcessRefreshKind::nothing());
        let mut killed = 0;
        for pid in pids {
            match sys.process(pid) {
                Some(p) => {
                    let name = p.name().to_string_lossy().to_lowercase();
                    if name.contains("claude") || name.contains("node") {
                        tracing::info!(target: LOG, "Killing orphaned Plexar Studio Rust child: {name} (PID {pid})");
                        crate::pty::kill_process_tree(pid.as_u32());
                        killed += 1;
                    } else {
                        tracing::debug!(target: LOG, "PID {pid} reused by {name:?} — skipping");
                    }
                }
                None => tracing::debug!(target: LOG, "PID {pid} gone during orphan cleanup — skipping"),
            }
        }
        self.write_child_pids(&HashSet::new());
        if killed > 0 {
            tracing::info!(target: LOG, "Cleaned up {killed} orphaned Plexar Studio Rust process(es)");
        }
    }

    // ------------------------------------------------------------- create

    fn base_ctx(&self, terminal_id: &str, spawn_token: &str, orch: std::collections::BTreeMap<String, String>) -> LaunchCtx {
        let settings = self.settings.read();
        let config = self.settings.read_config();
        let cfg_str = |k: &str| config.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let rig = {
            let set = settings.pointer("/harness/rig_url").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !set.is_empty() {
                if set.starts_with("http://") || set.starts_with("https://") {
                    Ok(Some(set))
                } else {
                    Err("The Plexar Harness rig URL in Settings is not a valid http(s) address.".to_string())
                }
            } else {
                let stored = settings.pointer("/providers/plexar/base_url").and_then(Value::as_str).unwrap_or("").to_string();
                let url = if !stored.is_empty() {
                    stored
                } else {
                    std::env::var("COCKPIT_PLEXAR_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "http://127.0.0.1:8760".into())
                };
                Ok(Some(url.trim_end_matches('/').to_string()))
            }
        };
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
        let cli_name = if cfg!(windows) { "plexar-studio-cli.exe" } else { "plexar-studio-cli" };
        LaunchCtx {
            local: self.local.get().cloned(),
            terminal_id: terminal_id.into(),
            spawn_token: spawn_token.into(),
            port: self.port,
            studio_cli: exe_dir.join(cli_name).to_string_lossy().to_string(),
            base_env: std::env::vars().collect(),
            is_windows: cfg!(windows),
            home: self.home.to_string_lossy().to_string(),
            no_color: settings.pointer("/terminal/no_color").and_then(Value::as_bool).unwrap_or(false),
            openrouter_key: cfg_str("openrouter_api_key").or_else(|| std::env::var("OPENROUTER_API_KEY").ok().filter(|s| !s.is_empty())),
            plexar_harness_key: cfg_str("plexar_harness_key").or_else(|| std::env::var("PLEXAR_HARNESS_KEY").ok().filter(|s| !s.is_empty())),
            plexar_rig_url: rig,
            shell_cmd: launch::shell_command(),
            assigned_session_id: uuid::Uuid::new_v4().to_string(),
            session_count: self.len(),
            max_sessions: self.max_sessions,
            cwd: std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            orch,
            write_fast_settings: true,
        }
    }

    /// Spawn a session. BLOCKING (filesystem + process creation): call from
    /// `spawn_blocking`. The reader thread starts immediately.
    pub fn create_terminal(
        self: &Arc<Self>,
        req: &LaunchRequest,
        cols: u16,
        rows: u16,
        parent_id: Option<String>,
    ) -> Result<Arc<TerminalSession>, CreateError> {
        self.create_terminal_with(req, cols, rows, parent_id, Default::default())
    }

    /// `create_terminal` plus the orchestration identity (`PLEXAR_ORCH_RUN`,
    /// `PLEXAR_ORCH_NODE`, `PLEXAR_BRIEF_SHA256`, env name -> value, already
    /// validated by the caller) stamped into the child env. BLOCKING.
    pub fn create_terminal_with(
        self: &Arc<Self>,
        req: &LaunchRequest,
        cols: u16,
        rows: u16,
        parent_id: Option<String>,
        orch: std::collections::BTreeMap<String, String>,
    ) -> Result<Arc<TerminalSession>, CreateError> {
        let terminal_id = new_terminal_id();
        let spawn_token = token_urlsafe(24);
        let ctx = self.base_ctx(&terminal_id, &spawn_token, orch);
        let custom = (!launch::ALLOWED_HARNESSES.contains(&req.harness.as_str()))
            .then(|| crate::harness_registry::HarnessRegistry::new(&self.data_dir).get(&req.harness))
            .flatten();
        let mut plan = match &custom {
            Some(d) => launch::build_custom_plan(req, d, &ctx)?,
            None => launch::build_plan(req, &ctx)?, // builtins + unknown ids (still "Invalid harness")
        };
        let cleanup_fast = |p: &Option<String>| {
            if let Some(path) = p {
                let _ = std::fs::remove_file(path);
            }
        };

        let pre_spawn_files = if req.harness == "claude-code" {
            let dir = claude_projects_dir(&self.home, &plan.workdir);
            Some(list_jsonl(&dir))
        } else {
            None
        };

        let path_now = plan.env.get("PATH").cloned().unwrap_or_default();
        let cli_path = if req.harness == "shell" || custom.is_some() {
            plan.argv[0].clone()
        } else {
            match launch::resolve_cli(&req.harness, &path_now, &self.home) {
                Ok((cli, path)) => {
                    plan.env.insert("PATH".into(), path);
                    cli
                }
                Err(msg) => {
                    cleanup_fast(&plan.fast_settings_path);
                    tracing::error!(target: LOG, "Harness CLI not found: {msg}");
                    return Err(CreateError::CliNotFound(msg));
                }
            }
        };
        tracing::info!(target: LOG, "Spawning: {}", plan.argv.join(" "));
        tracing::info!(target: LOG, "Harness {} found at: {cli_path}", req.harness);
        tracing::info!(target: LOG, "CWD: {}", plan.workdir);
        if plan.effective_bypass {
            tracing::warn!(target: LOG, "Permissions: BYPASSED");
        }

        let cwd = PathBuf::from(&plan.workdir);
        let spawned = crate::pty::resolve_argv(&plan.argv, &plan.env, &cwd)
            .and_then(|argv| PtyHandle::spawn(&argv, &cwd, &plan.env, rows.max(1), cols.max(1)));
        let (pty, reader) = match spawned {
            Ok(x) => x,
            Err(e) => {
                cleanup_fast(&plan.fast_settings_path);
                return Err(if e.kind() == std::io::ErrorKind::NotFound {
                    CreateError::NotFound(e.to_string())
                } else {
                    CreateError::Other(e.to_string())
                });
            }
        };
        let child_pid = pty.pid();
        let mut s = TerminalSession::bare(&terminal_id, &req.harness, &plan.workdir);
        s.provider = req.provider.clone();
        s.parent_id = std::sync::RwLock::new(parent_id);
        s.spawn_token = spawn_token;
        s.bypass_permissions = plan.effective_bypass;
        s.permission_mode = req.permission_mode.clone();
        s.fast = req.fast;
        s.resumed_at_spawn = plan.resumed_at_spawn;
        s.session_id_assigned = plan.session_id_assigned;
        if s.harness == "claude-code" {
            if let Some(pid) = pty.pid() {
                s.tracker.get_mut().unwrap_or_else(|p| p.into_inner()).claude_status_file = Some(self.home.join(".claude").join("sessions").join(format!("{pid}.json")));
            }
        }
        s.pty = Some(pty);
        {
            let m = s.meta.get_mut().unwrap_or_else(|p| p.into_inner());
            m.name = plan.name.clone();
            m.model = plan.display_model.clone();
            m.claude_session_id = plan.claude_session_id.clone();
            m.codex_session_id = plan.codex_session_id.clone();
            m.antigravity_session_id = (s.harness == "antigravity" && !req.resume_session_id.is_empty()).then(|| req.resume_session_id.clone());
            if let Some(cid) = &m.antigravity_session_id {
                if let Some(db_title) = crate::antigravity::lookup_conversation_title(&self.home.join(".gemini").join("antigravity-cli"), cid) {
                    m.cli_title = Some(db_title.clone());
                    let is_default_name = req.name.trim().is_empty()
                        || plan.name.strip_prefix("Session ").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
                    if is_default_name {
                        m.name = db_title;
                        m.name_source = "cli".into();
                    }
                }
            }
            m.cols = cols;
            m.rows = rows;
            m.effort = req.effort.clone();
            m.pre_spawn_files = pre_spawn_files;
            m.spawned_at = Some(SystemTime::now());
            m.fast_settings_path = plan.fast_settings_path.clone();
        }
        let session = Arc::new(s);
        self.insert(session.clone());
        tracing::info!(target: LOG, "Terminal {terminal_id} alive=true cause=spawned harness={}", req.harness);
        if let Some(pid) = child_pid {
            self.save_child_pid(pid);
        }
        start_reader(session.clone(), reader);
        Ok(session)
    }

    /// Spawn an arbitrary argv as a registered session (no harness build). For
    /// fixtures and tests: same reader thread, history, write path and kill path
    /// as a real pane. BLOCKING.
    pub fn spawn_argv(
        &self,
        id: &str,
        argv: &[String],
        cwd: &Path,
        env: &std::collections::BTreeMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> std::io::Result<Arc<TerminalSession>> {
        let resolved = crate::pty::resolve_argv(argv, env, cwd)?;
        let (pty, reader) = PtyHandle::spawn(&resolved, cwd, env, rows, cols)?;
        let mut s = TerminalSession::bare(id, "shell", &cwd.to_string_lossy());
        {
            let m = s.meta.get_mut().unwrap_or_else(|p| p.into_inner());
            m.name = id.to_string();
            m.model = "shell".into();
            m.cols = cols;
            m.rows = rows;
        }
        s.pty = Some(pty);
        let session = Arc::new(s);
        self.insert(session.clone());
        start_reader(session.clone(), reader);
        Ok(session)
    }

    /// Delete the fast-mode temp file once the CLI has had time to read it.
    pub fn cleanup_fast_settings(&self, session: &TerminalSession) {
        if let Some(p) = lock(&session.meta).fast_settings_path.take() {
            if let Err(e) = std::fs::remove_file(&p) {
                tracing::debug!(target: LOG, "Fast mode: failed to remove temp settings file {p}: {e}");
            }
        }
    }

    // ------------------------------------------------------------- lifecycle

    pub fn kill_terminal(&self, id: &str) -> bool {
        let session = {
            let mut v = self.sessions.write().unwrap_or_else(|p| p.into_inner());
            match v.iter().position(|s| s.id == id) {
                Some(i) => v.remove(i),
                None => return false,
            }
        };
        if let Some(pty) = &session.pty {
            if let Some(pid) = pty.pid() {
                self.remove_child_pid(pid);
            }
            pty.kill_tree();
        }
        session.set_alive(false, "kill-requested");
        true
    }

    pub fn shutdown(&self) {
        let ids: Vec<String> = self.all().iter().map(|s| s.id.clone()).collect();
        if !ids.is_empty() {
            tracing::info!(target: LOG, "Shutting down {} session(s)...", ids.len());
        }
        for id in ids {
            self.kill_terminal(&id);
        }
    }

    /// Re-derive `alive` from the process (heals a stale flag on reconnect).
    pub fn resync_alive(&self, id: &str) -> bool {
        let Some(s) = self.find(id) else { return false };
        if s.pty.is_none() {
            return s.is_alive();
        }
        let running = s.process_alive();
        if running && !s.is_alive() {
            tracing::warn!(target: LOG, "Terminal {id} was flagged dead but its process is alive — restoring");
            s.set_alive(true, "resync");
        } else if !running && s.is_alive() {
            s.set_alive(false, "resync-process-exited");
        }
        s.is_alive()
    }

    /// Resize the PTY. Non-integer or out-of-range dims fail (Python's setwinsize raised).
    pub fn resize_terminal(&self, id: &str, cols: &Value, rows: &Value) -> bool {
        let Some(s) = self.find(id) else { return false };
        let Some(pty) = &s.pty else { return false };
        if !pty.is_alive() {
            return false;
        }
        let dim = |v: &Value| v.as_i64().filter(|n| (1..=u16::MAX as i64).contains(n)).map(|n| n as u16);
        let (Some(c), Some(r)) = (dim(cols), dim(rows)) else { return false };
        if let Err(e) = pty.resize(r, c) {
            tracing::debug!(target: LOG, "Resize failed for {id}: {e}");
            return false;
        }
        let changed = {
            let mut m = lock(&s.meta);
            let changed = (m.cols, m.rows) != (c, r);
            m.cols = c;
            m.rows = r;
            changed
        };
        if changed {
            s.bump();
        }
        true
    }

    pub fn rename_terminal(&self, id: &str, name: &str) -> Option<Arc<TerminalSession>> {
        let s = self.find(id)?;
        let (stale_osc, stale_cli) = {
            let mut tr = lock(&s.tracker);
            (normalize_cli_title(tr.osc_title.as_deref()), tr.cli_renamed.take())
        };
        {
            let mut m = lock(&s.meta);
            m.name = name.to_string();
            m.name_source = "studio".into();
            // Seed cli_title with the current OSC title (when present) so a stale OSC
            // title cannot overwrite the manual rename on the next tick, while still
            // letting any later distinct CLI rename take effect.
            m.cli_title = stale_osc.or_else(|| Some(name.to_string()));
            if stale_cli.is_some() {
                m.jsonl_title = stale_cli;
            }
        }
        Some(s)
    }

    // ------------------------------------------------------------- writes

    fn write_sync(session: &TerminalSession, data: &str) -> bool {
        let Some(pty) = &session.pty else { return false };
        if !pty.is_alive() {
            session.set_alive(false, "write-process-exited");
            return false;
        }
        match pty.write_all(data.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                mark_dead_if_process_gone(session, &format!("write raised ({e})"));
                false
            }
        }
    }

    /// Raw synchronous write (POST /input). No pacing, no lock.
    pub fn write_pty(&self, id: &str, data: &str) -> bool {
        match self.find(id) {
            Some(s) if s.process_alive() => Self::write_sync(&s, data),
            _ => false,
        }
    }

    /// The write every input path uses: under the session write lock, small
    /// writes in one call, larger ones in 200-char escape-safe chunks 10 ms apart.
    pub async fn write_pty_async(&self, id: &str, data: &str) -> bool {
        let Some(session) = self.find(id) else { return false };
        if !session.is_alive() {
            return false;
        }
        let _guard = session.write_lock.lock().await;
        let len = data.len();
        if len <= SINGLE_WRITE_MAX {
            let timeout = Duration::from_secs_f64(5.0 + len as f64 / 32768.0);
            return run_write(&session, data.to_string(), timeout, "write timed out").await;
        }
        let chunks = split_preserving_escapes(data, CHUNK_SIZE);
        let n = chunks.len();
        for (i, chunk) in chunks.into_iter().enumerate() {
            let why = format!("write timed out at chunk {}/{}", i + 1, n);
            if !run_write(&session, chunk, Duration::from_secs(10), &why).await {
                return false;
            }
            if i + 1 < n {
                tokio::time::sleep(INTER_CHUNK_DELAY).await;
            }
        }
        true
    }

    // ------------------------------------------------------------- JSONL discovery

    /// The Claude conversation id a pane is showing now, from Claude Code's own records.
    pub(crate) fn shown_conversation(&self, session: &TerminalSession) -> Option<String> {
        let pid = session.pty.as_ref()?.pid()?;
        let title = lock(&session.meta).cli_title.clone();
        shown_claude_session(&self.home, pid, title.as_deref())
    }

    /// Claude Code's transcript for this session, or None. Strategy 1 (known
    /// id, re-locked when stale after an in-terminal /resume), 2 (new file since
    /// spawn), 3 (resume fallback). Non-claude harnesses always None. BLOCKING.
    pub fn get_jsonl_path(&self, session: &TerminalSession) -> Option<PathBuf> {
        if session.harness != "claude-code" || session.working_dir.is_empty() {
            return None;
        }
        let dir = claude_projects_dir(&self.home, &session.working_dir);
        // Strategy 0: Claude Code's own record of which conversation its process
        // is on (~/.claude/sessions/<pid>.json), which follows an in-terminal /resume.
        let title = lock(&session.meta).cli_title.clone();
        if let Some(live) = session.pty.as_ref().and_then(|p| p.pid()).and_then(|pid| shown_claude_session(&self.home, pid, title.as_deref())) {
            let path = dir.join(format!("{live}.jsonl"));
            if path.is_file() {
                let mut m = lock(&session.meta);
                m.jsonl_ids_held.insert(live.clone());
                m.claude_session_id = Some(live);
                return Some(path);
            }
            // After /clear the new conversation has no file until its first message:
            // it is empty, not the one this pane held before.
            if lock(&session.meta).claude_session_id.as_deref().is_some_and(|held| held != live) {
                return None;
            }
        }
        // A conversation another pane's live process is on is never this pane's,
        // even if this pane held it before its own Claude exited.
        if let Some(held) = lock(&session.meta).claude_session_id.clone() {
            let taken = self.others(session).iter().any(|o| o.pty.as_ref().and_then(|p| p.pid()).and_then(|pid| live_claude_session(&self.home, pid)).as_deref() == Some(held.as_str()));
            if taken {
                return None;
            }
        }
        let (sid, resume_at, last_output, pre) = {
            let mut m = lock(&session.meta);
            if let Some(id) = m.claude_session_id.clone() {
                m.jsonl_ids_held.insert(id);
            }
            (m.claude_session_id.clone(), m.resume_typed_at, m.last_output, m.pre_spawn_files.clone())
        };
        // Strategy 1: a known id is the session's transcript. It is left ONLY on
        // positive evidence of an in-terminal /resume (QA M8 F1): typed input
        // alone, or another file being written more recently, is not evidence.
        // Another app's live sessions are invisible to our claimed set.
        if let Some(id) = &sid {
            let path = dir.join(format!("{id}.jsonl"));
            let exists = path.is_file();
            let leave = match resume_at {
                Some(at) => !exists || jsonl_quiet_since(&path, at),
                None => false,
            };
            if leave {
                if let Some(found) = self.follow_resume(session, &dir, resume_at) {
                    return Some(found);
                }
            }
            if exists {
                return Some(path);
            }
            if session.session_id_assigned || resume_at.is_none() {
                return self.adopt_written_since_spawn(session, &dir, last_output.is_some());
            }
        }
        if !dir.is_dir() {
            return None;
        }
        if let Some(pre) = pre {
            let current = list_jsonl(&dir);
            let owned: HashSet<String> = self
                .others(session)
                .iter()
                .filter_map(|o| lock(&o.meta).claude_session_id.clone().map(|i| format!("{i}.jsonl")))
                .collect();
            let newest = current
                .iter()
                .filter(|f| !pre.contains(*f) && !owned.contains(*f))
                .filter_map(|f| mtime(&dir.join(f)).map(|t| (t, f.clone())))
                .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            if let Some((_, f)) = newest {
                let id = f.trim_end_matches(".jsonl").to_string();
                tracing::info!(target: LOG, "Discovered JSONL (new file): {id} for terminal {}", session.id);
                lock(&session.meta).claude_session_id = Some(id);
                return Some(dir.join(f));
            }
        }
        // Strategy 3: spawned with --resume/--continue and no id known, or a typed
        // /resume (then only with positive evidence, see follow_resume).
        if last_output.is_some() && (session.resumed_at_spawn || resume_at.is_some()) {
            if let Some(found) = self.follow_resume(session, &dir, resume_at) {
                tracing::info!(target: LOG, "Discovered JSONL (resume fallback) for terminal {}", session.id);
                return Some(found);
            }
        }
        self.adopt_written_since_spawn(session, &dir, last_output.is_some())
    }

    /// Last resort: a pre-spawn transcript the CLI resumed unseen. Adopt the
    /// single unclaimed file written since spawn; two or more is ambiguous
    /// (another Claude window in the folder), so adopt none.
    fn adopt_written_since_spawn(&self, session: &TerminalSession, dir: &Path, has_output: bool) -> Option<PathBuf> {
        if !has_output || !dir.is_dir() {
            return None;
        }
        let (spawned, own, last_out) = {
            let m = lock(&session.meta);
            (m.spawned_at?, m.claude_session_id.clone(), m.last_output?)
        };
        // The transcript must be written while THIS pane is active: a foreign Claude
        // window in the same folder writing while this pane is idle is not adopted.
        let pane_active_at = SystemTime::now().checked_sub(last_out.elapsed())?;
        let near_pane = |t: SystemTime| t.duration_since(pane_active_at).or_else(|_| pane_active_at.duration_since(t)).is_ok_and(|d| d <= Duration::from_secs(15));
        let mut claimed: HashSet<String> = HashSet::new();
        for o in self.others(session) {
            let m = lock(&o.meta);
            claimed.extend(m.claude_session_id.iter().cloned());
            claimed.extend(m.jsonl_ids_held.iter().cloned());
        }
        let mut hits = list_jsonl(dir).into_iter().map(|f| f.trim_end_matches(".jsonl").to_string()).filter(|id| {
            Some(id) != own.as_ref()
                && !claimed.contains(id)
                && mtime(&dir.join(format!("{id}.jsonl"))).is_some_and(|t| t > spawned && near_pane(t))
        });
        let id = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        tracing::info!(target: LOG, "Discovered JSONL (written since spawn): {id} for terminal {}", session.id);
        let mut m = lock(&session.meta);
        m.claude_session_id = Some(id.clone());
        m.jsonl_ids_held.insert(id.clone());
        Some(dir.join(format!("{id}.jsonl")))
    }

    /// Re-lock after a /resume. With a typed `/resume` at `resume_at`, a
    /// candidate must carry positive evidence: its custom-title equals the
    /// pane's current terminal title, or it was CREATED after the /resume.
    /// Without one (spawned with --continue), the most recently written
    /// unclaimed file, as before.
    fn follow_resume(&self, session: &TerminalSession, dir: &Path, resume_at: Option<SystemTime>) -> Option<PathBuf> {
        let osc = normalize_cli_title(lock(&session.tracker).osc_title.as_deref());
        self.rediscover_jsonl(session, dir, |path, _mtime| match resume_at {
            None => true,
            Some(at) => {
                let born_after = std::fs::metadata(path).and_then(|m| m.created()).map(|b| b >= at).unwrap_or(false);
                born_after
                    || osc.as_ref().is_some_and(|t| latest_custom_title(path, 65536).as_deref() == Some(t.as_str()))
            }
        })
    }

    fn others(&self, session: &TerminalSession) -> Vec<Arc<TerminalSession>> {
        self.all().into_iter().filter(|s| s.id != session.id).collect()
    }

    fn rediscover_jsonl(
        &self,
        session: &TerminalSession,
        dir: &Path,
        evidence: impl Fn(&Path, SystemTime) -> bool,
    ) -> Option<PathBuf> {
        let mut claimed: HashSet<String> = HashSet::new();
        for o in self.others(session) {
            let m = lock(&o.meta);
            if let Some(i) = &m.claude_session_id {
                claimed.insert(i.clone());
            }
            claimed.extend(m.jsonl_ids_held.iter().cloned());
        }
        let own = lock(&session.meta).claude_session_id.clone();
        let now = SystemTime::now();
        let mut best: Option<(SystemTime, String)> = None;
        for name in list_jsonl(dir) {
            let sid = name.trim_end_matches(".jsonl").to_string();
            if Some(&sid) == own.as_ref() || claimed.contains(&sid) {
                continue;
            }
            let Some(t) = mtime(&dir.join(&name)) else { continue };
            let fresh = now.duration_since(t).map(|d| d < JSONL_STALE).unwrap_or(true);
            if fresh && best.as_ref().map(|b| t > b.0).unwrap_or(true) && evidence(&dir.join(&name), t) {
                best = Some((t, sid));
            }
        }
        let (_, new_id) = best?;
        tracing::info!(target: LOG, "Re-locking JSONL for terminal {}: {:?} -> {new_id}", session.id, own);
        let mut m = lock(&session.meta);
        m.claude_session_id = Some(new_id.clone());
        m.jsonl_ids_held.insert(new_id.clone());
        Some(dir.join(format!("{new_id}.jsonl")))
    }

    // ------------------------------------------------------------- records

    /// The REST record (`_session_to_dict`). Ticks the tracker; may flip alive. BLOCKING.
    pub fn session_to_record(&self, s: &TerminalSession) -> studio_protocol::terminal::TerminalRecord {
        let alive = s.process_alive();
        if !alive {
            if s.is_alive() {
                s.set_alive(false, "list-process-exited");
            }
        } else {
            lock(&s.tracker).tick();
        }
        let jsonl = self.get_jsonl_path(s);
        let (state, tokens, cost, ctx) = {
            let t = lock(&s.tracker);
            (t.state, t.total_tokens, t.total_cost, t.context_percent())
        };
        let m = lock(&s.meta);
        studio_protocol::terminal::TerminalRecord {
            id: s.id.clone(),
            name: m.name.clone(),
            name_source: m.name_source.clone(),
            cli_title: m.cli_title.clone(),
            model: m.model.clone(),
            live_model: m.live_model.clone(),
            provider: s.provider.clone(),
            harness: s.harness.clone(),
            created_at: s.created_at.clone(),
            working_dir: s.working_dir.clone(),
            parent_id: s.parent_id(),
            codex_session_id: m.codex_session_id.clone(),
            jsonl_path: jsonl.as_ref().map(|p| p.to_string_lossy().to_string()),
            claude_session_id: if jsonl.is_some() { m.claude_session_id.clone() } else { None },
            bypass_permissions: s.bypass_permissions,
            cols: m.cols,
            rows: m.rows,
            alive,
            activity_state: state.to_string(),
            tokens,
            cost,
            // Codex context comes from codex_usage (M3); null until then.
            context_percent: if s.harness == "codex" { None } else { ctx },
            origin: None,
            antigravity_session_id: m.antigravity_session_id.clone(),
        }
    }

    pub fn session_to_dict(&self, s: &TerminalSession) -> Value {
        serde_json::to_value(self.session_to_record(s)).unwrap_or(Value::Null)
    }
    pub fn list_terminal_records(&self) -> Vec<studio_protocol::terminal::TerminalRecord> {
        self.all().iter().map(|s| self.session_to_record(s)).collect()
    }
    pub fn list_terminals(&self) -> Vec<Value> {
        self.list_terminal_records().into_iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect()
    }

    // ------------------------------------------------------------- rename-follow

    /// Adopt a rename made inside the CLI: the transcript's custom-title (when it
    /// MOVED), else an OSC title that CHANGED from the seeded first one. BLOCKING.
    pub fn refresh_cli_title(&self, s: &TerminalSession) -> Option<String> {
        {
            let mut m = lock(&s.meta);
            if m.cli_title_checked.map(|t| t.elapsed() < CLI_TITLE_THROTTLE).unwrap_or(false) {
                return None;
            }
            m.cli_title_checked = Some(Instant::now());
            if m.name_source == "cli" {
                if let Some(rep) = normalize_cli_title(Some(&m.name)) {
                    if rep != m.name {
                        tracing::info!(target: LOG, "Terminal {} name repaired (decoration stripped): {:?} -> {:?}", s.id, m.name, rep);
                        m.name = rep;
                    }
                }
            }
        }
        let title = if s.harness == "claude-code" {
            self.get_jsonl_path(s).and_then(|p| latest_custom_title(&p, 65536))
        } else {
            None
        }
        .or_else(|| lock(&s.tracker).cli_renamed.clone());
        if let Some(t) = &title {
            if t.eq_ignore_ascii_case("claude") || t.eq_ignore_ascii_case("codex") {
                return None;
            }
        }
        let osc = normalize_cli_title(lock(&s.tracker).osc_title.as_deref());
        let mut m = lock(&s.meta);
        if let Some(t) = title {
            if Some(&t) != m.jsonl_title.as_ref() {
                m.jsonl_title = Some(t.clone());
                if Some(&t) != m.cli_title.as_ref() && t != m.name {
                    m.cli_title = Some(t.clone());
                    m.name = t.clone();
                    m.name_source = "cli".into();
                    tracing::info!(target: LOG, "Terminal {} renamed by the CLI: {t:?}", s.id);
                    return Some(t);
                }
            }
        }
        if matches!(s.harness.as_str(), "antigravity" | "shell") {
            return None;
        }
        let osc = osc?;
        match &m.cli_title {
            None => {
                m.cli_title = Some(osc);
                None
            }
            Some(c) if *c == osc => None,
            Some(_) => {
                m.cli_title = Some(osc.clone());
                m.name = osc.clone();
                m.name_source = "cli".into();
                tracing::info!(target: LOG, "Terminal {} renamed by the CLI: {osc:?}", s.id);
                Some(osc)
            }
        }
    }

    /// One state-ticker pass: tick trackers, purge long-dead sessions.
    fn tick_all(&self) {
        for s in self.all() {
            if s.is_alive() {
                lock(&s.tracker).tick();
            } else if !s.process_alive() {
                let quiet = lock(&s.tracker).last_output_time.elapsed();
                if quiet > DEAD_PURGE_AFTER {
                    tracing::info!(target: LOG, "Purging dead session {}", s.id);
                    self.kill_terminal(&s.id);
                }
            }
        }
    }

    /// 1 s ticker: activity state is authoritative without frontend polling;
    /// CLI rename-follow runs on the blocking pool (it reads the transcript tail).
    pub fn start_state_ticker(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                mgr.tick_all();
                let m2 = mgr.clone();
                let res = tokio::task::spawn_blocking(move || {
                    for s in m2.all() {
                        if s.is_alive() {
                            m2.refresh_cli_title(&s);
                        }
                    }
                })
                .await;
                if let Err(e) = res {
                    tracing::warn!(target: LOG, "State ticker: CLI title refresh failed: {e}");
                }
            }
        })
    }
}

impl crate::injection::InjectionTarget for PtyManager {
    fn write_pty_async(&self, terminal_id: &str, data: &str) -> impl std::future::Future<Output = bool> + Send {
        PtyManager::write_pty_async(self, terminal_id, data)
    }
    fn session_idle_and_quiet(&self, terminal_id: &str, quiet_window: Duration) -> Option<bool> {
        let session = self.get_terminal(terminal_id)?;
        if !session.is_alive() { return None; }
        let typing = session.last_user_input().map(|t| t.elapsed() < quiet_window).unwrap_or(false);
        Some(!typing && session.activity_state() == "idle")
    }
}

fn resolve_max_sessions(settings: &SettingsStore) -> usize {
    if let Ok(v) = std::env::var("MAX_SESSIONS") {
        match v.parse::<i64>() {
            Ok(n) if n >= 0 => return n as usize,
            _ => tracing::warn!(target: LOG, "MAX_SESSIONS={v:?} is not a non-negative integer -- falling back to settings"),
        }
    }
    settings.read().pointer("/sessions/max_sessions").and_then(Value::as_u64).map(|n| n as usize).unwrap_or(0)
}

fn mark_dead_if_process_gone(session: &TerminalSession, why: &str) -> bool {
    if session.process_alive() {
        tracing::warn!(target: LOG, "PTY {why} for terminal {}, but the process is still alive — failing this write only", session.id);
        return false;
    }
    tracing::warn!(target: LOG, "PTY {why} for terminal {} and the process has exited — marking dead", session.id);
    session.set_alive(false, "write-failed-process-gone");
    true
}

async fn run_write(session: &Arc<TerminalSession>, data: String, timeout: Duration, why: &str) -> bool {
    let s = session.clone();
    let task = tokio::task::spawn_blocking(move || PtyManager::write_sync(&s, &data));
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(ok)) => ok,
        Ok(Err(e)) => {
            tracing::warn!(target: LOG, "PTY async write error for {}: {e}", session.id);
            false
        }
        Err(_) => {
            mark_dead_if_process_gone(session, why);
            false
        }
    }
}

fn list_jsonl(dir: &Path) -> HashSet<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".jsonl"))
                .collect()
        })
        .unwrap_or_default()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// True when the transcript has not been written since `at` (a typed /resume):
/// the CLI moved on to another file. Missing metadata counts as quiet.
fn jsonl_quiet_since(path: &Path, at: SystemTime) -> bool {
    mtime(path).map(|t| t < at).unwrap_or(true)
}

/// One blocking thread per PTY. Every byte read is decoded and appended; the
/// thread exits only on EOF/error, then marks the session dead.
fn start_reader(session: Arc<TerminalSession>, mut reader: Box<dyn Read + Send>) {
    let name = format!("pty-reader-{}", session.id);
    let res = std::thread::Builder::new().name(name).spawn(move || {
        let mut dec = Utf8Stream::default();
        let mut buf = vec![0u8; 65536];
        // portable-pty creates the pseudoconsole with PSEUDOCONSOLE_INHERIT_CURSOR,
        // so conhost first asks the host for the cursor position (ESC[6n) and the
        // child's output stalls until someone answers. No pane is attached at
        // spawn, so the reader answers that FIRST request itself, once.
        let mut dsr_pending = cfg!(windows);
        let started = Instant::now();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let text = dec.push(&buf[..n]);
                    if dsr_pending && started.elapsed() < Duration::from_secs(5) && text.contains("\x1b[6n") {
                        dsr_pending = false;
                        if let Some(p) = &session.pty {
                            let _ = p.write_all(b"\x1b[1;1R");
                        }
                    }
                    if !text.is_empty() {
                        session.on_output(&text);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    tracing::debug!(target: LOG, "PTY read for {} ended: {e}", session.id);
                    break;
                }
            }
        }
        session.set_alive(false, "read-eof");
        session.output_notify.notify_one();
        session.bump();
    });
    if let Err(e) = res {
        tracing::error!(target: LOG, "could not start the PTY reader thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isoformat_shape() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_micros(1_765_000_000_123_456);
        assert_eq!(utc_isoformat(t), "2025-12-06T05:46:40.123456+00:00");
        assert_eq!(utc_isoformat(SystemTime::UNIX_EPOCH), "1970-01-01T00:00:00+00:00");
    }

    fn mgr(home: &Path, data: &Path) -> Arc<PtyManager> {
        Arc::new(PtyManager::new(data, 8599).with_home(home.to_path_buf()))
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "{}\n").unwrap();
    }

    #[test]
    fn non_claude_harness_never_discovers() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "C:/w";
        touch(&claude_projects_dir(home.path(), wd).join("abc.jsonl"));
        for h in ["codex", "shell", "plexar-harness"] {
            let s = TerminalSession::bare("t1", h, wd);
            lock(&s.meta).last_output = Some(Instant::now());
            lock(&s.meta).last_user_input = Some(Instant::now());
            assert!(m.get_jsonl_path(&s).is_none(), "{h} claimed a transcript");
        }
    }

    #[test]
    fn strategy1_known_id_and_assigned_but_unwritten() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "/proj x";
        let dir = claude_projects_dir(home.path(), wd);
        let mut s = TerminalSession::bare("t1", "claude-code", wd);
        s.session_id_assigned = true;
        lock(&s.meta).claude_session_id = Some("aaaa".into());
        touch(&dir.join("other.jsonl"));
        lock(&s.meta).last_output = Some(Instant::now());
        assert!(m.get_jsonl_path(&s).is_none(), "assigned id with no file and no typing must not look elsewhere");
        touch(&dir.join("aaaa.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("aaaa.jsonl"));
    }

    #[test]
    fn strategy2_new_file_since_spawn_skips_owned() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "/p";
        let dir = claude_projects_dir(home.path(), wd);
        touch(&dir.join("old.jsonl"));
        let s = Arc::new(TerminalSession::bare("t1", "claude-code", wd));
        lock(&s.meta).pre_spawn_files = Some(list_jsonl(&dir));
        let other = Arc::new(TerminalSession::bare("t2", "claude-code", wd));
        lock(&other.meta).claude_session_id = Some("theirs".into());
        m.insert(s.clone());
        m.insert(other);
        touch(&dir.join("theirs.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none());
        touch(&dir.join("mine.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("mine.jsonl"));
        assert_eq!(lock(&s.meta).claude_session_id.as_deref(), Some("mine"));
    }

    #[test]
    fn strategy3_resume_fallback_needs_output_and_a_reason() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "/r";
        let dir = claude_projects_dir(home.path(), wd);
        touch(&dir.join("resumed.jsonl"));
        let s = Arc::new(TerminalSession::bare("t1", "claude-code", wd));
        m.insert(s.clone());
        lock(&s.meta).last_output = Some(Instant::now());
        assert!(m.get_jsonl_path(&s).is_none(), "output alone is not a reason");
        s.stamp_user_input("hello\r");
        assert!(m.get_jsonl_path(&s).is_none(), "a typed prompt is not a /resume");
        std::thread::sleep(Duration::from_millis(30));
        s.stamp_user_input("/resume\r");
        touch(&dir.join("resumed.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none(), "recency is not evidence");
        std::thread::sleep(Duration::from_millis(30));
        touch(&dir.join("created-after.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("created-after.jsonl"));
        // a second pane (spawned with --continue) may not take a transcript the first has held
        let mut s2 = TerminalSession::bare("t2", "claude-code", wd);
        s2.resumed_at_spawn = true;
        let s2 = Arc::new(s2);
        lock(&s2.meta).last_output = Some(Instant::now());
        std::fs::remove_file(dir.join("resumed.jsonl")).unwrap();
        m.insert(s2.clone());
        assert!(m.get_jsonl_path(&s2).is_none());
    }

    /// A pane whose CLI resumed a pre-existing transcript unseen: single, unclaimed,
    /// written since spawn -> adopted; ambiguous, quiet, or claimed -> not.
    fn adopt_fixture(wd: &str) -> (tempfile::TempDir, tempfile::TempDir, Arc<PtyManager>, PathBuf, Arc<TerminalSession>) {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let dir = claude_projects_dir(home.path(), wd);
        touch(&dir.join("old.jsonl"));
        let mut s = TerminalSession::bare("t1", "claude-code", wd);
        s.session_id_assigned = true;
        lock(&s.meta).claude_session_id = Some("assigned".into());
        lock(&s.meta).pre_spawn_files = Some(list_jsonl(&dir));
        lock(&s.meta).last_output = Some(Instant::now());
        let s = Arc::new(s);
        m.insert(s.clone());
        std::thread::sleep(Duration::from_millis(30));
        lock(&s.meta).spawned_at = Some(SystemTime::now());
        std::thread::sleep(Duration::from_millis(30));
        (home, data, m, dir, s)
    }

    #[test]
    fn adopts_a_pre_spawn_transcript_written_after_spawn() {
        let (_h, _d, m, dir, s) = adopt_fixture("/ad1");
        touch(&dir.join("old.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("old.jsonl"));
        assert_eq!(lock(&s.meta).claude_session_id.as_deref(), Some("old"));
    }

    #[test]
    fn does_not_adopt_when_two_transcripts_written_since_spawn() {
        let (_h, _d, m, dir, s) = adopt_fixture("/ad2");
        touch(&dir.join("old.jsonl"));
        touch(&dir.join("other.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none());
        assert_eq!(lock(&s.meta).claude_session_id.as_deref(), Some("assigned"));
    }

    #[test]
    fn does_not_adopt_a_foreign_transcript_while_the_pane_is_idle() {
        let (_h, _d, m, dir, s) = adopt_fixture("/ad5");
        lock(&s.meta).last_output = Instant::now().checked_sub(Duration::from_secs(120));
        touch(&dir.join("old.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none(), "written while this pane was idle: another window's");
    }

    #[test]
    fn does_not_adopt_a_transcript_quiet_since_spawn() {
        let (_h, _d, m, _dir, s) = adopt_fixture("/ad3");
        assert!(m.get_jsonl_path(&s).is_none());
    }

    #[test]
    fn does_not_adopt_a_transcript_claimed_by_another_pane() {
        let (_h, _d, m, dir, s) = adopt_fixture("/ad4");
        let other = Arc::new(TerminalSession::bare("t2", "claude-code", "/ad4"));
        lock(&other.meta).claude_session_id = Some("old".into());
        m.insert(other);
        touch(&dir.join("old.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none());
    }

    fn write_title(p: &Path, title: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let line = serde_json::json!({"type": "custom-title", "customTitle": title}).to_string();
        std::fs::write(p, format!("{line}\n")).unwrap();
    }

    /// QA M8 F1: a fresh `--session-id X` spawn, prompted (typed input) before
    /// Claude has written X.jsonl, while ANOTHER process (invisible to this
    /// app's claimed set) writes a different transcript in the same project.
    #[test]
    fn f1_assigned_id_never_relocks_to_a_foreign_live_transcript() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "C:/Code/Personal/plexar-studio";
        let dir = claude_projects_dir(home.path(), wd);
        touch(&dir.join("foreign.jsonl"));
        let mut s = TerminalSession::bare("t1", "claude-code", wd);
        s.session_id_assigned = true;
        lock(&s.meta).claude_session_id = Some("own".into());
        lock(&s.meta).pre_spawn_files = Some(list_jsonl(&dir));
        let s = Arc::new(s);
        m.insert(s.clone());
        lock(&s.meta).last_output = Some(Instant::now());
        s.stamp_user_input("\x1b[200~Reply with PONG-claude\x1b[201~");
        s.stamp_user_input("\r");
        touch(&dir.join("foreign.jsonl"));
        assert!(m.get_jsonl_path(&s).is_none(), "a typed prompt is not a /resume");
        assert_eq!(lock(&s.meta).claude_session_id.as_deref(), Some("own"));
        touch(&dir.join("own.jsonl"));
        touch(&dir.join("foreign.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("own.jsonl"));
        // Own file gone quiet for > 180 s while the foreign one keeps being written:
        // recency is not evidence.
        let old = SystemTime::now() - Duration::from_secs(600);
        std::fs::File::options().write(true).open(dir.join("own.jsonl")).unwrap().set_modified(old).unwrap();
        s.stamp_user_input("hello\r");
        touch(&dir.join("foreign.jsonl"));
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("own.jsonl"));
    }

    /// An in-terminal /resume IS followed, but only on positive evidence: a new
    /// file created after the /resume was typed, or the OSC title naming it.
    #[test]
    fn typed_resume_follows_only_positive_evidence() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "/rs";
        let dir = claude_projects_dir(home.path(), wd);
        write_title(&dir.join("picked.jsonl"), "Session 25");
        touch(&dir.join("foreign.jsonl"));
        let mut s = TerminalSession::bare("t1", "claude-code", wd);
        s.session_id_assigned = true;
        lock(&s.meta).claude_session_id = Some("own".into());
        let s = Arc::new(s);
        m.insert(s.clone());
        lock(&s.meta).last_output = Some(Instant::now());
        std::thread::sleep(Duration::from_millis(30));
        for ch in ["/", "r", "e", "s", "u", "m", "e", "\r"] {
            s.stamp_user_input(ch);
        }
        touch(&dir.join("foreign.jsonl"));
        write_title(&dir.join("picked.jsonl"), "Session 25");
        assert!(m.get_jsonl_path(&s).is_none(), "recency after /resume is not evidence");
        lock(&s.tracker).osc_title = Some("✳ Session 25".into());
        assert_eq!(m.get_jsonl_path(&s).unwrap(), dir.join("picked.jsonl"));
        assert_eq!(lock(&s.meta).claude_session_id.as_deref(), Some("picked"));
    }

    /// QA M8 F2: rename-follow reads ONLY the session's own bound transcript.
    #[test]
    fn f2_rename_follow_ignores_a_foreign_transcript_title() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let wd = "C:/Code/Personal/plexar-studio";
        let dir = claude_projects_dir(home.path(), wd);
        write_title(&dir.join("foreign.jsonl"), "rust port");
        let mut s = TerminalSession::bare("t1", "claude-code", wd);
        s.session_id_assigned = true;
        lock(&s.meta).claude_session_id = Some("own".into());
        lock(&s.meta).name = "qa-claude".into();
        let s = Arc::new(s);
        m.insert(s.clone());
        lock(&s.meta).last_output = Some(Instant::now());
        s.stamp_user_input("Reply with PONG\r");
        assert_eq!(m.refresh_cli_title(&s), None);
        touch(&dir.join("own.jsonl"));
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s), None);
        assert_eq!(s.name(), "qa-claude");
        write_title(&dir.join("own.jsonl"), "mine now");
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s).as_deref(), Some("mine now"));
    }

    /// QA M8 suspect, live sequence: codex.exe path, then the cwd basename.
    /// The basename is codex's FIRST real title and is only seeded.
    #[test]
    fn codex_default_title_after_exe_path_is_seeded_not_adopted() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let s = TerminalSession::bare("t1", "codex", "C:/Code/Personal/plexar-studio");
        lock(&s.meta).name = "qa-codex".into();
        lock(&s.tracker).osc_title = Some(r"C:\Users\x\AppData\Local\OpenAI\Codex\bin\9ba\codex.exe".into());
        assert_eq!(m.refresh_cli_title(&s), None);
        lock(&s.tracker).osc_title = Some("⠼ plexar-studio".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s), None);
        assert_eq!(s.name(), "qa-codex");
    }

    #[test]
    fn antigravity_pane_tracker_ignores_esc_to_cancel_only() {
        assert!(lock(&TerminalSession::bare("t1", "antigravity", "/c").tracker).esc_cancels_turn);
        assert!(!lock(&TerminalSession::bare("t2", "claude-code", "/c").tracker).esc_cancels_turn);
    }

    #[test]
    fn child_pid_file_is_port_scoped() {
        let data = tempfile::tempdir().unwrap();
        let a = PtyManager::new(data.path(), 8520);
        let b = PtyManager::new(data.path(), 8599);
        assert_ne!(a.pid_track_file(), b.pid_track_file());
        a.save_child_pid(4242);
        assert!(b.load_child_pids().is_empty());
        assert!(a.load_child_pids().contains(&4242));
        a.remove_child_pid(4242);
        assert!(a.load_child_pids().is_empty());
    }

    #[test]
    fn rename_follow_seeds_then_adopts_changes() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let s = TerminalSession::bare("t1", "codex", "/c");
        lock(&s.meta).name = "Session 1".into();
        lock(&s.tracker).osc_title = Some("✳ Startup".into());
        assert_eq!(m.refresh_cli_title(&s), None);
        assert_eq!(lock(&s.meta).cli_title.as_deref(), Some("Startup"));
        assert_eq!(s.name(), "Session 1");
        lock(&s.tracker).osc_title = Some("⠂ Startup".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s), None, "a glyph change is not a rename");
        lock(&s.tracker).osc_title = Some("✳ Renamed".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s).as_deref(), Some("Renamed"));
        assert_eq!(lock(&s.meta).name_source, "cli");
    }

    #[test]
    fn antigravity_ignores_osc_title_but_accepts_cli_renamed() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let s = Arc::new(TerminalSession::bare("a1", "antigravity", "/c"));
        lock(&s.meta).name = "Mobile Standalone".into();
        m.insert(s.clone());
        lock(&s.tracker).osc_title = Some("npm list @tauri-apps/api".into());
        assert_eq!(m.refresh_cli_title(&s), None);
        assert_eq!(s.name(), "Mobile Standalone");
        lock(&s.tracker).cli_renamed = Some("p.mobile".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s).as_deref(), Some("p.mobile"));
        assert_eq!(s.name(), "p.mobile");
        assert_eq!(lock(&s.meta).name_source, "cli");
    }

    #[test]
    fn studio_rename_persists_against_stale_titles_and_accepts_later_cli_rename() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let m = mgr(home.path(), data.path());
        let s = Arc::new(TerminalSession::bare("t1", "codex", "/c"));
        lock(&s.meta).name = "Session 1".into();
        lock(&s.tracker).osc_title = Some("old-osc".into());
        lock(&s.tracker).cli_renamed = Some("old-cli".into());
        m.insert(s.clone());

        assert!(m.rename_terminal("t1", "Manual").is_some());
        assert_eq!(s.name(), "Manual");
        assert_eq!(lock(&s.tracker).cli_renamed, None);
        assert_eq!(m.refresh_cli_title(&s), None);
        assert_eq!(s.name(), "Manual");

        lock(&s.tracker).cli_renamed = Some("new-cli".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s).as_deref(), Some("new-cli"));
        assert_eq!(s.name(), "new-cli");
        assert_eq!(lock(&s.meta).name_source, "cli");

        assert!(m.rename_terminal("t1", "Manual 2").is_some());
        lock(&s.tracker).osc_title = Some("new-osc".into());
        lock(&s.meta).cli_title_checked = None;
        assert_eq!(m.refresh_cli_title(&s).as_deref(), Some("new-osc"));
        assert_eq!(s.name(), "new-osc");
    }
}

#[cfg(test)]
mod live_session_tests {
    use super::live_claude_session;

    #[test]
    fn reads_claude_pid_record_and_rejects_mismatch_or_paths() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path().join(".claude").join("sessions");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("42.json"), r#"{"pid":42,"sessionId":"31e5184a-c94f"}"#).unwrap();
        std::fs::write(d.join("43.json"), r#"{"pid":99,"sessionId":"x"}"#).unwrap();
        std::fs::write(d.join("44.json"), r#"{"pid":44,"sessionId":"..\\evil"}"#).unwrap();
        assert_eq!(live_claude_session(home.path(), 42).as_deref(), Some("31e5184a-c94f"));
        assert_eq!(live_claude_session(home.path(), 43), None, "pid in file must match");
        assert_eq!(live_claude_session(home.path(), 44), None, "no path characters");
        assert_eq!(live_claude_session(home.path(), 45), None);
    }

    #[test]
    fn parked_session_shows_the_background_job_named_like_the_pane() {
        use super::shown_claude_session;
        let home = tempfile::tempdir().unwrap();
        let c = home.path().join(".claude");
        std::fs::create_dir_all(c.join("sessions")).unwrap();
        std::fs::write(c.join("sessions").join("7.json"), r#"{"pid":7,"sessionId":"e8c8","cwd":"C:\\w","parkedJobId":"0608"}"#).unwrap();
        std::fs::write(c.join("sessions").join("8.json"), r#"{"pid":8,"sessionId":"plain","cwd":"C:\\w"}"#).unwrap();
        let job = |id: &str, name: &str, cwd: &str| {
            std::fs::create_dir_all(c.join("jobs").join(id)).unwrap();
            std::fs::write(c.join("jobs").join(id).join("state.json"), serde_json::json!({"name": name, "cwd": cwd, "sessionId": format!("{id}-full")}).to_string()).unwrap();
        };
        job("5d89", "modeling pipeline", "C:\\w");
        job("aaaa", "modeling pipeline", "C:\\other");
        assert_eq!(shown_claude_session(home.path(), 7, Some("modeling pipeline")).as_deref(), Some("5d89-full"));
        assert_eq!(shown_claude_session(home.path(), 7, Some("something else")).as_deref(), Some("e8c8"), "no match keeps own id");
        assert_eq!(shown_claude_session(home.path(), 8, Some("modeling pipeline")).as_deref(), Some("plain"), "not parked: own id");
        job("bbbb", "modeling pipeline", "C:\\w");
        assert_eq!(shown_claude_session(home.path(), 7, Some("modeling pipeline")).as_deref(), Some("e8c8"), "ambiguous keeps own id");
    }

    #[test]
    fn a_background_job_after_clear_shows_its_new_conversation() {
        use super::shown_claude_session;
        let home = tempfile::tempdir().unwrap();
        let c = home.path().join(".claude");
        std::fs::create_dir_all(c.join("sessions")).unwrap();
        std::fs::create_dir_all(c.join("jobs").join("5d89")).unwrap();
        std::fs::write(c.join("sessions").join("7.json"), r#"{"pid":7,"sessionId":"e8c8","cwd":"C:\\w","parkedJobId":"0608"}"#).unwrap();
        let state = |extra: &str| std::fs::write(c.join("jobs").join("5d89").join("state.json"), format!(r#"{{"name":"modeling pipeline","cwd":"C:\\w","sessionId":"old"{extra}}}"#)).unwrap();
        state(r#","resumeSessionId":"resumed""#);
        assert_eq!(shown_claude_session(home.path(), 7, Some("modeling pipeline")).as_deref(), Some("resumed"), "no job process: resumeSessionId");
        std::fs::write(c.join("sessions").join("9.json"), r#"{"pid":9,"sessionId":"cleared","jobId":"5d89","updatedAt":2}"#).unwrap();
        std::fs::write(c.join("sessions").join("3.json"), r#"{"pid":3,"sessionId":"stale","jobId":"5d89","updatedAt":1}"#).unwrap();
        assert_eq!(shown_claude_session(home.path(), 7, Some("modeling pipeline")).as_deref(), Some("cleared"), "the job's newest process record wins");
        state("");
        std::fs::remove_file(c.join("sessions").join("9.json")).unwrap();
        std::fs::remove_file(c.join("sessions").join("3.json")).unwrap();
        assert_eq!(shown_claude_session(home.path(), 7, Some("modeling pipeline")).as_deref(), Some("old"), "nothing newer: sessionId");
    }
}
