//! Port of `web/codex_usage.py`: native Codex rollout usage.
//!
//! Identity comes from `session_meta`, never from a guess. Discovery is a
//! DIRECTORY SCAN (R-194): `psutil.Process.open_files()` enumerated every handle
//! on the machine, held the GIL, and starved the loop until the watchdog killed
//! the sidecar. Nothing here touches a process or a handle; `discover_rollout`
//! takes a pid only to validate it, exactly as the Python signature did.
//!
//! Only numeric/accounting metadata is retained. Cumulative totals are
//! snapshots, cached input is a subset of input, reasoning a subset of output.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Clock skew between `created_at` and the CLI's first write.
/// No slack (QA M8 F3): `created_at` is stamped BEFORE the CLI starts, on the
/// same clock, so this pane's rollout is always born after it. A minute of
/// slack let the previous pane's rollout, last written 32 s before this spawn,
/// bind while this pane's own rollout did not exist yet.
pub const DISCOVER_SLACK_S: f64 = 0.0;
pub const DISCOVER_FALLBACK_WINDOW_S: f64 = 24.0 * 60.0 * 60.0;
pub const DISCOVER_MAX_DAYS: usize = 31;
/// Only the expected-id search walks history (`codex resume <id>` attaches to a
/// rollout written days ago); bounded to the newest day directories.
pub const DISCOVER_MAX_HISTORY_DAYS: usize = 120;
const META_LINE_CAP: u64 = 2 * 1024 * 1024;

// ---------------------------------------------------------------- pricing

/// Anything that can price a Codex model at a timestamp. `None` = unknown.
pub trait Pricing {
    fn price_for(&self, model: Option<&str>, timestamp: Option<&str>) -> Option<Value>;
}

/// `codex_pricing.json` reference prices (API-equivalent estimate, not the
/// ChatGPT subscription charge).
#[derive(Debug, Clone, Default)]
pub struct ReferencePricing {
    data: Value,
}

impl ReferencePricing {
    /// Parse the text of `codex_pricing.json`. Unreadable text yields an empty
    /// table (every model unknown), with a warning, like the Python.
    pub fn from_json_str(text: &str) -> Self {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => ReferencePricing { data: v },
            Err(e) => {
                tracing::warn!(target: "studio.codex_usage", "Codex reference pricing unavailable: {e}");
                ReferencePricing { data: Value::Null }
            }
        }
    }

    pub fn from_path(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::from_json_str(&t),
            Err(e) => {
                tracing::warn!(target: "studio.codex_usage", "Codex reference pricing unavailable: {e}");
                ReferencePricing { data: Value::Null }
            }
        }
    }
}

impl Pricing for ReferencePricing {
    fn price_for(&self, model: Option<&str>, _timestamp: Option<&str>) -> Option<Value> {
        let row = self.data.get("models")?.get(model?)?;
        let mut out = row.as_object()?.clone();
        out.insert("long_context_threshold".into(), self.data.get("long_context_threshold")?.clone());
        out.insert("source".into(), self.data.get("source")?.clone());
        Some(Value::Object(out))
    }
}

// ---------------------------------------------------------------- helpers

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `payload.get(a) or payload.get(b)`, as a string.
fn first_truthy_str(obj: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if truthy(v) {
                return v.as_str().map(str::to_string);
            }
        }
    }
    None
}

/// `_integer`: a non-negative JSON integer (floats and bools are not).
fn integer(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_i64()?;
    (n >= 0).then_some(n)
}

/// Python `round()` is banker's rounding.
fn round_half_even(x: f64) -> f64 {
    let r = x.round();
    if (x - x.trunc()).abs() == 0.5 && r % 2.0 != 0.0 {
        r - x.signum()
    } else {
        r
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input: i64,
    pub cached: i64,
    pub output: i64,
    pub total: i64,
    pub cache_write: i64,
}

impl Usage {
    const ZERO: Usage = Usage { input: 0, cached: 0, output: 0, total: 0, cache_write: 0 };

    /// `_usage`: None unless every counter is a non-negative integer, cached +
    /// cache-write fit inside input, and total == input + output.
    fn parse(v: Option<&Value>) -> Option<Usage> {
        let v = v?;
        v.as_object()?;
        let u = Usage {
            input: integer(v.get("input_tokens"))?,
            cached: integer(v.get("cached_input_tokens"))?,
            output: integer(v.get("output_tokens"))?,
            total: integer(v.get("total_tokens"))?,
            cache_write: match v.get("cache_write_input_tokens") {
                None => 0,
                other => integer(other)?,
            },
        };
        if u.cached + u.cache_write > u.input || u.total != u.input + u.output {
            return None;
        }
        Some(u)
    }

    fn delta(&self, prior: &Usage) -> Usage {
        Usage {
            input: self.input - prior.input,
            cached: self.cached - prior.cached,
            output: self.output - prior.output,
            total: self.total - prior.total,
            cache_write: self.cache_write - prior.cache_write,
        }
    }

    fn any_negative(&self) -> bool {
        self.input < 0 || self.cached < 0 || self.output < 0 || self.total < 0 || self.cache_write < 0
    }

    fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.cached += o.cached;
        self.output += o.output;
        self.total += o.total;
        self.cache_write += o.cache_write;
    }
}

fn finite_nonneg(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.is_finite() && f >= 0.0).then_some(f)
}

/// `_estimate`: API-equivalent USD for `usage` at `rate`; None when any rate is
/// unknown, malformed, negative or non-finite.
pub fn estimate(usage: &Usage, rate: Option<&Value>) -> Option<f64> {
    let rate = rate?;
    rate.as_object()?;
    let mut inp = finite_nonneg(rate.get("input_per_mtok"))?;
    let mut out = finite_nonneg(rate.get("output_per_mtok"))?;
    let mut cached = finite_nonneg(rate.get("cache_read_per_mtok"))?;
    let writes = usage.cache_write;
    let mut write_rate = match rate.get("cache_write_per_mtok") {
        Some(v) => finite_nonneg(Some(v))?,
        None => {
            if writes == 0 {
                0.0
            } else {
                return None;
            }
        }
    };
    if let Some(th) = rate.get("long_context_threshold") {
        if truthy(th) {
            if let Some(t) = th.as_f64() {
                if usage.input as f64 > t {
                    inp *= 2.0;
                    cached *= 2.0;
                    write_rate *= 2.0;
                    out *= 1.5;
                }
            }
        }
    }
    Some(
        ((usage.input - usage.cached - writes) as f64 * inp
            + usage.cached as f64 * cached
            + writes as f64 * write_rate
            + usage.output as f64 * out)
            / 1_000_000.0,
    )
}

// ---------------------------------------------------------------- limits

fn iso_utc_from_epoch(secs: f64) -> Option<String> {
    let micros = round_half_even(secs * 1e6);
    if !micros.is_finite() || micros.abs() > 253_402_300_799_000_000.0 {
        return None;
    }
    let micros = micros as i64;
    let dt = DateTime::<Utc>::from_timestamp(micros.div_euclid(1_000_000), (micros.rem_euclid(1_000_000) * 1000) as u32)?;
    let frac = micros.rem_euclid(1_000_000);
    Some(if frac != 0 {
        format!("{}.{:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), frac)
    } else {
        format!("{}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"))
    })
}

/// `_subscription_limits`: native observed windows, not a live account query.
pub fn subscription_limits(snapshots: &Map<String, Value>) -> Value {
    let now = Utc::now().timestamp_millis() as f64 / 1000.0;
    subscription_limits_at(snapshots, now)
}

pub fn subscription_limits_at(snapshots: &Map<String, Value>, now: f64) -> Value {
    let mut limits: Vec<Value> = Vec::new();
    let mut expired = false;
    let mut observed: Option<String> = None;
    for (identifier, snapshot) in snapshots {
        if let Some(ts) = snapshot.get("observed_at").and_then(Value::as_str) {
            if observed.as_deref().map(|o| ts > o).unwrap_or(true) {
                observed = Some(ts.to_string());
            }
        }
        let name = match snapshot.get("limit_name") {
            Some(v) if truthy(v) => v.as_str().unwrap_or("").to_string(),
            _ => {
                if identifier == "codex" {
                    "Codex".to_string()
                } else {
                    identifier.clone()
                }
            }
        };
        for kind in ["primary", "secondary"] {
            let Some(window) = snapshot.get(kind).filter(|w| w.is_object()) else { continue };
            let percent = window.get("used_percent");
            let minutes = window.get("window_minutes");
            let pct = match percent.and_then(|p| p.as_f64()) {
                Some(p) if p.is_finite() && (0.0..=100.0).contains(&p) => p,
                _ => continue,
            };
            let minutes = match integer(minutes) {
                Some(m) if m > 0 => m,
                _ => continue,
            };
            let mut reset_iso: Option<String> = None;
            if let Some(reset) = window.get("resets_at").and_then(|r| r.as_f64()) {
                if reset.is_finite() {
                    if reset <= now {
                        expired = true;
                        continue;
                    }
                    match iso_utc_from_epoch(reset) {
                        Some(s) => reset_iso = Some(s),
                        None => continue,
                    }
                }
            }
            let (amount, unit) = if minutes % 1440 == 0 {
                (minutes / 1440, "day")
            } else if minutes % 60 == 0 {
                (minutes / 60, "hour")
            } else {
                (minutes, "minute")
            };
            limits.push(json!({
                "kind": format!("{identifier}:{kind}"),
                "label": format!("{name} \u{b7} {amount} {unit}{}", if amount != 1 { "s" } else { "" }),
                "percent": percent.cloned().unwrap_or(Value::Null),
                "resets_at": reset_iso,
                "severity": if pct >= 90.0 { "critical" } else if pct >= 75.0 { "warning" } else { "normal" },
            }));
        }
    }
    let detail = if expired {
        "Expired observations are omitted; waiting for updated Codex limits."
    } else if limits.is_empty() {
        "No subscription limits have been observed in this Codex session."
    } else {
        "Observed in this Codex session; may lag account usage."
    };
    json!({"available": !limits.is_empty(), "limits": limits, "detail": detail, "observed_at": observed})
}

// ---------------------------------------------------------------- discovery

/// Strip the Windows verbatim prefix so two spellings of one path compare equal.
fn clean(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p
}

/// `Path.resolve()`: canonical when it exists, else absolute.
fn resolve(p: &Path) -> PathBuf {
    match std::fs::canonicalize(p) {
        Ok(c) => clean(c),
        Err(_) => std::path::absolute(p).map(clean).unwrap_or_else(|_| p.to_path_buf()),
    }
}

fn normcase(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.replace('/', "\\").to_lowercase()
    } else {
        s
    }
}

/// `os.path.normcase(os.path.abspath(a)) == ...(b)`.
pub(crate) fn same_directory(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let abs = std::path::absolute(s).map(clean).unwrap_or_else(|_| PathBuf::from(s));
        let n = normcase(&abs);
        let trimmed = n.trim_end_matches(['\\', '/']);
        if trimmed.is_empty() { n } else { trimmed.to_string() }
    };
    norm(a) == norm(b)
}

fn epoch_secs(t: std::time::SystemTime) -> f64 {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

/// Birth time where the platform records one (Windows), else mtime. POSIX
/// inode-change time moves on chmod/rename so it is never used.
fn creation_time(meta: &std::fs::Metadata) -> f64 {
    #[cfg(windows)]
    {
        if let Ok(c) = meta.created() {
            return epoch_secs(c);
        }
    }
    meta.modified().map(epoch_secs).unwrap_or(0.0)
}

fn mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified().map(epoch_secs).unwrap_or(0.0)
}

fn local_day_dir(root: &Path, d: NaiveDate) -> PathBuf {
    root.join(format!("{:04}", d.year())).join(format!("{:02}", d.month0() + 1)).join(format!("{:02}", d.day()))
}

fn list_rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("rollout-") && name.ends_with(".jsonl") {
            out.push(e.path());
        }
    }
}

/// The day directories that can hold a rollout, never the whole tree. `root`
/// itself is listed too (older layouts and tests keep rollouts flat).
fn candidate_files(root: &Path, since: f64, history: bool) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    if history {
        let mut days: Vec<PathBuf> = Vec::new();
        let subdirs = |p: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(p)
                .map(|rd| rd.flatten().filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false)).map(|e| e.path()).collect())
                .unwrap_or_default()
        };
        for y in subdirs(root) {
            for m in subdirs(&y) {
                days.extend(subdirs(&m));
            }
        }
        days.sort_by_key(|p| std::cmp::Reverse(p.to_string_lossy().into_owned()));
        dirs.extend(days.into_iter().take(DISCOVER_MAX_HISTORY_DAYS));
    } else {
        let start_dt = Local
            .timestamp_opt(since.floor() as i64, 0)
            .single()
            .unwrap_or_else(Local::now)
            - Duration::days(1);
        let mut day = start_dt.date_naive();
        let end = (Local::now() + Duration::days(1)).date_naive();
        for _ in 0..DISCOVER_MAX_DAYS {
            if day > end {
                break;
            }
            dirs.push(local_day_dir(root, day));
            day += Duration::days(1);
        }
    }
    let mut files = Vec::new();
    for d in dirs {
        list_rollouts(&d, &mut files);
    }
    files
}

fn read_first_line(path: &Path) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut r = BufReader::new(f).take(META_LINE_CAP);
    let mut buf = Vec::new();
    r.read_until(b'\n', &mut buf)?;
    Ok(buf)
}

/// `sessions_root`, else `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
fn sessions_dir(sessions_root: Option<&Path>) -> Option<PathBuf> {
    match sessions_root {
        Some(r) => Some(resolve(r)),
        None => {
            let home = std::env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| dirs::home_dir().map(|h| h.join(".codex")))?;
            Some(resolve(&home.join("sessions")))
        }
    }
}

/// `(path, session_meta payload)` of every rollout written at or after `since`.
/// With `id` (a `codex exec resume <id>` rollout predates its process), the
/// rollouts named for that id in the newest history days instead. For
/// `subagents::codex_exec`, which binds `codex exec` runs rather than panes.
pub(crate) fn session_metas(sessions_root: Option<&Path>, since: f64, id: Option<&str>) -> Vec<(PathBuf, Value)> {
    let Some(root) = sessions_dir(sessions_root) else { return Vec::new() };
    let mut out = Vec::new();
    for candidate in candidate_files(&root, since, id.is_some()) {
        let path = resolve(&candidate);
        if !path.starts_with(&root) {
            continue;
        }
        let fresh = match id {
            Some(id) => path.file_name().is_some_and(|n| n.to_string_lossy().contains(id)),
            None => std::fs::metadata(&path).is_ok_and(|m| creation_time(&m).max(mtime(&m)) >= since),
        };
        if !fresh {
            continue;
        }
        let Ok(line) = read_first_line(&path) else { continue };
        let Ok(mut entry) = serde_json::from_slice::<Value>(&line) else { continue };
        if entry.get("type").and_then(Value::as_str) == Some("session_meta") {
            out.push((path, entry.get_mut("payload").map(Value::take).unwrap_or(Value::Null)));
        }
    }
    out
}

/// This pane's root CLI rollout, found by scanning the sessions tree.
///
/// A candidate is a `rollout-*.jsonl` whose first record is a `session_meta`
/// for a user (not subagent) CLI thread in `cwd`, which no other live pane has
/// claimed, and which was created or last written at or after `spawned_at`
/// (epoch seconds) less a minute of slack (no `spawned_at`: the last 24 h).
///
/// `expected_session_id` wins outright, INCLUDING outside that window (a
/// `codex resume <id>` rollout predates the pane); every other filter still
/// applies and the search stops at the match. Otherwise a single unclaimed
/// candidate binds; several with a spawn time bind the most recently CREATED;
/// several without a spawn time stay unknown.
///
/// `pid` is validated only. No handle of that process is inspected.
pub fn discover_rollout(
    pid: i64,
    cwd: &str,
    claimed_paths: &[PathBuf],
    sessions_root: Option<&Path>,
    expected_session_id: Option<&str>,
    spawned_at: Option<f64>,
) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let root = sessions_dir(sessions_root)?;
    let claimed: HashSet<String> = claimed_paths.iter().map(|p| normcase(&resolve(p))).collect();
    let timed = matches!(spawned_at, Some(s) if s.is_finite() && s > 0.0);
    let now = epoch_secs(std::time::SystemTime::now());
    let since = if timed { spawned_at.unwrap() - DISCOVER_SLACK_S } else { now - DISCOVER_FALLBACK_WINDOW_S };
    let wanted = expected_session_id.is_some();
    let mut files = candidate_files(&root, since, wanted);
    if let Some(id) = expected_session_id {
        // The id is usually the filename's uuid; look at those first.
        files.sort_by_key(|p| !p.file_name().map(|n| n.to_string_lossy().contains(id)).unwrap_or(false));
    }
    let mut candidates: Vec<(f64, PathBuf)> = Vec::new();
    for candidate in files {
        let path = resolve(&candidate);
        if !path.starts_with(&root) || claimed.contains(&normcase(&path)) {
            continue;
        }
        let Ok(info) = std::fs::metadata(&path) else { continue };
        // An exact id match is unique, so the spawn window does not apply to it.
        if !wanted && creation_time(&info).max(mtime(&info)) < since {
            continue;
        }
        let Ok(line) = read_first_line(&path) else { continue };
        let Ok(entry) = serde_json::from_slice::<Value>(&line) else { continue };
        let meta = entry.get("payload").cloned().unwrap_or(Value::Null);
        let identity = first_truthy_str(&meta, &["id", "session_id"]);
        let ok = entry.get("type").and_then(Value::as_str) == Some("session_meta")
            && meta.get("source").and_then(Value::as_str) == Some("cli")
            && meta.get("thread_source").map(|v| v.as_str() == Some("user")).unwrap_or(true)
            && meta.get("cwd").and_then(Value::as_str).map(|c| same_directory(c, cwd)).unwrap_or(false)
            && identity.is_some();
        if !ok {
            continue;
        }
        if wanted {
            if identity.as_deref() == expected_session_id {
                return Some(path);
            }
            continue;
        }
        candidates.push((creation_time(&info), path));
    }
    if candidates.is_empty() || (candidates.len() > 1 && !timed) {
        return None;
    }
    candidates.into_iter().max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)).map(|(_, p)| p)
}

/// Epoch seconds for a `TerminalSession.created_at` (ISO-8601, UTC when naive).
pub fn spawn_epoch_str(created_at: &str) -> Option<f64> {
    if created_at.is_empty() {
        return None;
    }
    let s = created_at.replace(' ', "T");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
        return Some(dt.timestamp_millis() as f64 / 1000.0 + (dt.timestamp_subsec_micros() % 1000) as f64 / 1e6);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(&s, fmt) {
            let dt = n.and_utc();
            return Some(dt.timestamp() as f64 + dt.timestamp_subsec_micros() as f64 / 1e6);
        }
    }
    tracing::debug!(target: "studio.codex_usage", "Unparsable session created_at: {created_at:?}");
    None
}

/// `spawn_epoch` over a JSON value (number or ISO string).
pub fn spawn_epoch(created_at: &Value) -> Option<f64> {
    match created_at {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => spawn_epoch_str(s),
        _ => None,
    }
}

// ---------------------------------------------------------------- reader

#[derive(Debug)]
struct FileState {
    offset: u64,
    session_id: Option<String>,
    model: Option<String>,
    totals: Option<Usage>,
    last: Option<Usage>,
    context_window: Option<i64>,
    cost: f64,
    priced: bool,
    last_event_ts: Value,
    events: Vec<Value>,
    epoch: i64,
    record_totals: Option<Usage>,
    responses: HashSet<String>,
    expects_records: bool,
    subscription_snapshots: Map<String, Value>,
}

impl FileState {
    fn new() -> Self {
        FileState {
            offset: 0,
            session_id: None,
            model: None,
            totals: None,
            last: None,
            context_window: None,
            cost: 0.0,
            priced: true,
            last_event_ts: Value::Null,
            events: Vec::new(),
            epoch: 0,
            record_totals: None,
            responses: HashSet::new(),
            expects_records: false,
            subscription_snapshots: Map::new(),
        }
    }
}

/// Incrementally reads complete lines. Unknown rates yield `None`, never a
/// Claude fallback price or a fake zero bill. Cost is API-equivalent
/// estimation, not the ChatGPT subscription charge. Wrap in a `Mutex` to share.
#[derive(Debug, Default)]
pub struct CodexUsageReader {
    files: HashMap<String, FileState>,
}

fn key_of(path: &Path) -> String {
    resolve(path).to_string_lossy().into_owned()
}

impl CodexUsageReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn forget(&mut self, path: &Path) {
        self.files.remove(&key_of(path));
    }

    /// Persistable events observed since the last take.
    pub fn take_events(&mut self, path: &Path) -> Vec<Value> {
        match self.files.get_mut(&key_of(path)) {
            Some(s) => std::mem::take(&mut s.events),
            None => Vec::new(),
        }
    }

    /// Put a failed database batch back before newly observed events.
    pub fn restore_events(&mut self, path: &Path, events: Vec<Value>) {
        if let Some(s) = self.files.get_mut(&key_of(path)) {
            let mut merged = events;
            merged.append(&mut s.events);
            s.events = merged;
        }
    }

    /// Bytes of retained state, for the "no conversation text retained" test.
    #[cfg(test)]
    pub(crate) fn debug_state(&self) -> String {
        format!("{:?}", self.files)
    }

    /// Read any new complete lines of `path` and return the summary dict.
    /// BLOCKING file IO: call from `spawn_blocking`.
    pub fn read(&mut self, path: &Path, pricing: Option<&dyn Pricing>) -> Value {
        let path = resolve(path);
        let key = path.to_string_lossy().into_owned();
        let state = self.files.entry(key.clone()).or_insert_with(FileState::new);
        let size = std::fs::metadata(&path).map(|m| m.len());
        if let Ok(sz) = size {
            if sz < state.offset {
                *state = FileState::new();
            }
        }
        match std::fs::File::open(&path) {
            Ok(mut f) => {
                if f.seek(SeekFrom::Start(state.offset)).is_ok() {
                    let mut r = BufReader::new(f);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match r.read_until(b'\n', &mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        if !line.ends_with(b"\n") {
                            break;
                        }
                        state.offset += line.len() as u64;
                        if let Ok(entry) = serde_json::from_slice::<Value>(&line) {
                            consume(state, &entry, pricing);
                        }
                    }
                }
            }
            Err(e) => tracing::debug!(target: "studio.codex_usage", "Codex rollout unavailable: {e}"),
        }
        let totals: Option<Usage> = state.record_totals.or(state.totals);
        let context_tokens = state.last.map(|l| l.total);
        let window = state.context_window.filter(|w| *w != 0);
        let context_percent = match (window, context_tokens) {
            (Some(w), Some(t)) => Some(round_half_even(t as f64 * 100.0 / w as f64).min(100.0) as i64),
            _ => None,
        };
        let have = totals.is_some();
        json!({
            "session_id": state.session_id,
            "model": state.model,
            "total_tokens": totals.map(|t| t.total),
            "input_tokens": totals.map(|t| t.input),
            "cached_input_tokens": totals.map(|t| t.cached),
            "output_tokens": totals.map(|t| t.output),
            "context_tokens": context_tokens,
            "context_window": window,
            "context_percent": context_percent,
            "estimated_cost_usd": if state.priced && have { json!(state.cost) } else { Value::Null },
            "price_source": if state.priced && have { "configured" } else { "unpriced" },
            "usage_available": have,
            "last_event_ts": state.last_event_ts.clone(),
            "subscription_limits": subscription_limits(&state.subscription_snapshots),
        })
    }
}

fn ts_str(entry: &Value) -> Option<&str> {
    entry.get("timestamp").and_then(Value::as_str)
}

fn rate_for(pricing: Option<&dyn Pricing>, state: &FileState, entry: &Value) -> Option<Value> {
    pricing.and_then(|p| p.price_for(state.model.as_deref(), ts_str(entry)))
}

fn consume(state: &mut FileState, entry: &Value, pricing: Option<&dyn Pricing>) {
    let Some(payload) = entry.get("payload").filter(|p| p.is_object()) else { return };
    match entry.get("type").and_then(Value::as_str) {
        Some("session_meta") => {
            state.session_id = first_truthy_str(payload, &["id", "session_id"]);
            state.expects_records = match payload.get("cli_version") {
                None => false,
                Some(Value::String(v)) => {
                    let parts: Option<Vec<i64>> = v.split('.').take(3).map(|p| p.trim().parse::<i64>().ok()).collect();
                    parts.map(|p| p >= vec![0, 153, 0]).unwrap_or(false)
                }
                Some(_) => false,
            };
        }
        Some("compacted") => state.last = None,
        Some("turn_context") => {
            if let Some(m) = payload.get("model").and_then(Value::as_str) {
                state.model = Some(m.to_string());
            }
        }
        Some("token_usage_record") => consume_record(state, entry, payload, pricing),
        Some("event_msg") if payload.get("type").and_then(Value::as_str) == Some("token_count") => {
            consume_token_count(state, entry, payload, pricing)
        }
        _ => {}
    }
}

fn consume_record(state: &mut FileState, entry: &Value, payload: &Value, pricing: Option<&dyn Pricing>) {
    let response = match payload.get("response_id").and_then(Value::as_str) {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => return,
    };
    let Some(values) = Usage::parse(payload.get("usage")) else { return };
    if let Some(t) = payload.get("thread_id") {
        if truthy(t) && t.as_str() != state.session_id.as_deref() {
            return;
        }
    }
    if state.responses.contains(&response) {
        return;
    }
    if state.record_totals.is_none() {
        // Per-response accounting is authoritative when available; token_count
        // snapshots can reset after resume/compaction.
        state.record_totals = Some(Usage::ZERO);
        state.cost = 0.0;
        state.priced = true;
        state.events.clear();
    }
    state.responses.insert(response.clone());
    state.record_totals.as_mut().unwrap().add(&values);
    let rate = rate_for(pricing, state, entry);
    let est = estimate(&values, rate.as_ref());
    match est {
        None => state.priced = false,
        Some(e) => state.cost += e,
    }
    state.last_event_ts = entry.get("timestamp").cloned().unwrap_or(Value::Null);
    if let (Some(sid), Some(model), Some(ts)) = (state.session_id.clone(), state.model.clone(), ts_str(entry)) {
        state.events.push(json!({
            "session_id": sid,
            "uuid": format!("codex:{sid}:response:{response}"),
            "timestamp": ts,
            "model": model,
            "input_tokens": values.input - values.cached - values.cache_write,
            "cache_read_tokens": values.cached,
            "cache_creation_tokens": values.cache_write,
            "output_tokens": values.output,
            "estimated_cost_usd": est,
        }));
    }
}

fn window_snapshot(w: Option<&Value>) -> Value {
    match w.filter(|w| w.is_object()) {
        Some(w) => json!({
            "used_percent": w.get("used_percent").cloned().unwrap_or(Value::Null),
            "window_minutes": w.get("window_minutes").cloned().unwrap_or(Value::Null),
            "resets_at": w.get("resets_at").cloned().unwrap_or(Value::Null),
        }),
        None => Value::Null,
    }
}

fn consume_token_count(state: &mut FileState, entry: &Value, payload: &Value, pricing: Option<&dyn Pricing>) {
    if let Some(limits) = payload.get("rate_limits").filter(|l| l.is_object()) {
        let ident_v = match limits.get("limit_id") {
            Some(v) if truthy(v) => v.clone(),
            _ => json!("codex"),
        };
        if let Some(identifier) = ident_v.as_str() {
            // Only accounting fields; never retain arbitrary payload data.
            let name = limits.get("limit_name").filter(|n| n.is_string()).cloned().unwrap_or(Value::Null);
            state.subscription_snapshots.insert(
                identifier.to_string(),
                json!({
                    "limit_name": name,
                    "primary": window_snapshot(limits.get("primary")),
                    "secondary": window_snapshot(limits.get("secondary")),
                    "observed_at": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                }),
            );
        }
    }
    let Some(info) = payload.get("info").filter(|i| i.is_object()) else { return };
    state.context_window = integer(info.get("model_context_window")).filter(|w| *w != 0);
    state.last = Usage::parse(info.get("last_token_usage"));
    if state.record_totals.is_some() {
        return;
    }
    let Some(totals) = Usage::parse(info.get("total_token_usage")) else { return };
    let prior = state.totals.unwrap_or(Usage::ZERO);
    let delta = totals.delta(&prior);
    if delta.any_negative() || delta.cached + delta.cache_write > delta.input {
        state.priced = false;
        state.epoch += 1;
    } else if delta.total != 0 {
        let rate = rate_for(pricing, state, entry);
        let est = estimate(&delta, rate.as_ref());
        match est {
            None => state.priced = false,
            Some(e) => state.cost += e,
        }
        if !state.expects_records {
            if let (Some(sid), Some(model), Some(ts)) = (state.session_id.clone(), state.model.clone(), ts_str(entry)) {
                state.events.push(json!({
                    "session_id": sid,
                    "uuid": format!("codex:{sid}:{}:{}:{}", state.epoch, totals.input, totals.output),
                    "timestamp": ts,
                    "model": model,
                    "input_tokens": delta.input - delta.cached - delta.cache_write,
                    "cache_read_tokens": delta.cached,
                    "cache_creation_tokens": delta.cache_write,
                    "output_tokens": delta.output,
                    "estimated_cost_usd": est,
                }));
            }
        }
    }
    state.totals = Some(totals);
    state.last_event_ts = entry.get("timestamp").cloned().unwrap_or(Value::Null);
}
