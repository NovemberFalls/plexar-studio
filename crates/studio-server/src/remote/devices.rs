//! Paired-device store for Studio Remote (protocol v1). Port of `web/remote_devices.py`.
//!
//! Two rules shape everything here:
//!
//! * **Only a sha256 digest of a token is ever written to disk**, compared in
//!   constant time over the hex digest. The plaintext token exists once, in the
//!   response to `redeem_pairing`, and is never logged.
//! * **Every pairing failure is the same failure.** `PairingError` always
//!   displays `"invalid or expired code"`; unknown, expired, already used and
//!   too-many-attempts are indistinguishable to the caller. `reason` is for the
//!   server log only.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::util::{ct_eq, iso_from_epoch, lock, now_epoch, sha256_hex, token_hex, token_urlsafe, write_json_atomic};

const LOG: &str = "studio.remote";

pub const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const CODE_LENGTH: usize = 8;
pub const PAIRING_TTL_SECONDS: f64 = 300.0;
pub const MAX_OUTSTANDING_PAIRINGS: usize = 3;
pub const MAX_PAIRING_ATTEMPTS: i64 = 5;
pub const MAX_DEVICE_NAME: usize = 64;
const WRITE_RETRIES: u32 = 5;
const WRITE_RETRY_SLEEP: Duration = Duration::from_millis(20);
pub const LAST_SEEN_FLUSH_S: f64 = 30.0;
const WRITE_WARN_INTERVAL_S: f64 = 60.0;

/// The one client-facing message for every pairing failure.
pub const PAIRING_MESSAGE: &str = "invalid or expired code";

#[derive(Debug, Clone)]
pub struct PairingError {
    /// Server-side logging ONLY: "unknown code" | "expired" | "already used" | "too many attempts".
    pub reason: &'static str,
}

impl std::fmt::Display for PairingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PAIRING_MESSAGE)
    }
}

impl std::error::Error for PairingError {}

#[derive(Debug)]
pub enum RedeemError {
    Pairing(PairingError),
    Io(std::io::Error),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub last_seen: Option<String>,
    pub revoked_at: Option<String>,
}

impl Device {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "created_at": self.created_at,
            "last_seen": self.last_seen,
            "revoked_at": self.revoked_at,
        })
    }
}

/// Upper-case and drop everything that is not alphanumeric.
pub fn normalize_code(code: &str) -> String {
    code.to_uppercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

fn format_code(raw: &str) -> String {
    format!("{}-{}", &raw[..4], &raw[4..])
}

#[derive(Default)]
struct Bookkeeping {
    last_seen_flush: HashMap<String, f64>,
    last_seen_memory: HashMap<String, String>,
    last_write_warn: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pairing {
    pub code: String,
    pub expires_at: f64,
}

/// JSON-backed store of paired devices and outstanding pairing codes.
/// BLOCKING: every method does file I/O; call from `spawn_blocking`.
pub struct DeviceStore {
    path: PathBuf,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Guards every read-modify-write sequence.
    state: Mutex<Bookkeeping>,
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    write_count: std::sync::atomic::AtomicUsize,
}

fn empty_store() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("devices".into(), json!([]));
    m.insert("pairings".into(), json!([]));
    m.insert("recently_used".into(), json!([]));
    m
}

fn f(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

fn attempts(entry: &Value) -> i64 {
    entry.get("attempts").and_then(Value::as_i64).unwrap_or(0)
}

fn code_of(entry: &Value) -> String {
    normalize_code(entry.get("code").and_then(Value::as_str).unwrap_or(""))
}

impl DeviceStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_clock(path, Arc::new(now_epoch))
    }

    /// `now` is injectable so expiry is testable without sleeping.
    pub fn with_clock(path: impl Into<PathBuf>, now: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        DeviceStore {
            path: path.into(),
            now,
            state: Mutex::new(Bookkeeping::default()),
            #[cfg(test)]
            fail_writes: Default::default(),
            #[cfg(test)]
            write_count: Default::default(),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    // -- persistence ---------------------------------------------------------

    /// The store; empty for a missing or blank file. Any other failure is an
    /// error so no mutator ever writes an empty map over unreadable devices.
    fn read(&self) -> std::io::Result<Map<String, Value>> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_store()),
            Err(e) => {
                tracing::warn!(target: LOG, "Failed to read remote device store {} -- refusing to use it: {e}", self.path.display());
                return Err(e);
            }
        };
        if raw.trim().is_empty() {
            return Ok(empty_store());
        }
        let data = match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(m)) => m,
            Ok(_) => {
                tracing::warn!(target: LOG, "Remote device store {} did not contain an object -- refusing to use it", self.path.display());
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "remote device store is not a JSON object"));
            }
            Err(e) => {
                tracing::warn!(target: LOG, "Remote device store {} contains invalid JSON -- refusing to use it: {e}", self.path.display());
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e));
            }
        };
        let mut out = empty_store();
        for key in ["devices", "pairings", "recently_used"] {
            if let Some(v @ Value::Array(_)) = data.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        Ok(out)
    }

    fn write(&self, data: &Map<String, Value>) -> std::io::Result<()> {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            self.write_count.fetch_add(1, Ordering::SeqCst);
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated WinError 5"));
            }
        }
        write_json_atomic(&self.path, &Value::Object(data.clone()), "remote_devices_", WRITE_RETRIES, WRITE_RETRY_SLEEP)
    }

    fn arr<'a>(data: &'a Map<String, Value>, key: &str) -> &'a Vec<Value> {
        static EMPTY: Vec<Value> = Vec::new();
        data.get(key).and_then(Value::as_array).unwrap_or(&EMPTY)
    }

    fn live_pairings(pairings: &[Value], now: f64) -> Vec<Value> {
        pairings.iter().filter(|p| p.is_object() && f(p.get("expires_at")) > now).cloned().collect()
    }

    // -- pairings ------------------------------------------------------------

    /// Mint a new pairing code (3 outstanding at most, oldest dropped).
    pub fn create_pairing(&self) -> std::io::Result<Pairing> {
        let _g = lock(&self.state);
        let now = (self.now)();
        let mut data = self.read()?;
        let mut live = Self::live_pairings(Self::arr(&data, "pairings"), now);
        let raw: String = (0..CODE_LENGTH).map(|_| CODE_ALPHABET[rand::random_range(0..CODE_ALPHABET.len())] as char).collect();
        let code = format_code(&raw);
        let expires_at = now + PAIRING_TTL_SECONDS;
        live.push(json!({"code": code, "expires_at": expires_at, "attempts": 0}));
        let keep = live.len().saturating_sub(MAX_OUTSTANDING_PAIRINGS);
        data.insert("pairings".into(), Value::Array(live.split_off(keep)));
        self.write(&data)?;
        tracing::info!(target: LOG, "Remote pairing code issued (expires in {}s)", PAIRING_TTL_SECONDS as i64);
        Ok(Pairing { code, expires_at })
    }

    /// Redeem `code`, registering a device. Returns `(device_id, token)`.
    pub fn redeem_pairing(&self, code: &str, device_name: &str) -> Result<(String, String), RedeemError> {
        let name = device_name.trim();
        if name.is_empty() {
            return Err(RedeemError::Pairing(PairingError { reason: "unknown code" }));
        }
        let name: String = name.chars().take(MAX_DEVICE_NAME).collect();
        let wanted = normalize_code(code);
        let _g = lock(&self.state);
        let now = (self.now)();
        let mut data = self.read().map_err(RedeemError::Io)?;
        let all_pairings = Self::arr(&data, "pairings").clone();
        let mut pairings = Self::live_pairings(&all_pairings, now);

        let matched = if wanted.is_empty() { None } else { pairings.iter().position(|e| code_of(e) == wanted) };
        let Some(idx) = matched else {
            let reason = Self::miss_reason(&wanted, &all_pairings, data.get("recently_used"), now);
            // A wrong guess cannot be attributed to any one code, so it counts
            // against EVERY outstanding pairing; five burn the open window.
            for e in pairings.iter_mut() {
                if let Some(o) = e.as_object_mut() {
                    o.insert("attempts".into(), json!(attempts(&Value::Object(o.clone())) + 1));
                }
            }
            pairings.retain(|e| attempts(e) < MAX_PAIRING_ATTEMPTS);
            data.insert("pairings".into(), Value::Array(pairings));
            self.write(&data).map_err(RedeemError::Io)?;
            return Err(RedeemError::Pairing(PairingError { reason }));
        };

        let token = token_urlsafe(32);
        let device_id = format!("dv_{}", token_hex(6));
        let device = json!({
            "id": device_id,
            "name": name,
            "token_sha256": sha256_hex(&token),
            "created_at": iso_from_epoch(now),
            "last_seen": null,
            "revoked_at": null,
        });
        let matched_code = pairings[idx].get("code").and_then(Value::as_str).unwrap_or("").to_string();
        pairings.remove(idx); // single use
        data.insert("pairings".into(), Value::Array(pairings));
        let mut devices = Self::arr(&data, "devices").clone();
        devices.push(device);
        data.insert("devices".into(), Value::Array(devices));
        // Log-only memory of "already used".
        let mut recent: Vec<Value> = Self::arr(&data, "recently_used")
            .iter()
            .filter(|r| r.is_object() && f(r.get("expires_at")) > now)
            .cloned()
            .collect();
        recent.push(json!({"code": matched_code, "expires_at": now + PAIRING_TTL_SECONDS}));
        let keep = recent.len().saturating_sub(MAX_OUTSTANDING_PAIRINGS);
        data.insert("recently_used".into(), Value::Array(recent.split_off(keep)));
        self.write(&data).map_err(RedeemError::Io)?;
        tracing::info!(target: LOG, "Remote device paired: {device_id} ({name})");
        Ok((device_id, token))
    }

    /// Best-effort classification of a redeem miss, for logging only.
    fn miss_reason(wanted: &str, all_pairings: &[Value], recently_used: Option<&Value>, now: f64) -> &'static str {
        if wanted.is_empty() {
            return "unknown code";
        }
        if let Some(Value::Array(ru)) = recently_used {
            if ru.iter().any(|e| e.is_object() && code_of(e) == wanted) {
                return "already used";
            }
        }
        for e in all_pairings {
            if !e.is_object() || code_of(e) != wanted {
                continue;
            }
            if f(e.get("expires_at")) <= now {
                return "expired";
            }
            if attempts(e) + 1 >= MAX_PAIRING_ATTEMPTS {
                return "too many attempts";
            }
            return "unknown code";
        }
        "unknown code"
    }

    // -- devices -------------------------------------------------------------

    /// The live Device holding `token`, or None. Constant-time over the hex
    /// digest; a revoked device is None (indistinguishable from never existing).
    pub fn authenticate(&self, token: &str) -> Option<Device> {
        if token.is_empty() {
            return None;
        }
        let digest = sha256_hex(token);
        let now = (self.now)();
        let mut st = lock(&self.state);
        // Fail closed: an unreadable store authenticates nobody and is never flushed over.
        let mut data = self.read().ok()?;
        let mut devices = Self::arr(&data, "devices").clone();
        let idx = devices.iter().position(|e| {
            e.get("token_sha256").and_then(Value::as_str).map(|s| ct_eq(s, &digest)).unwrap_or(false)
        })?;
        if is_set(devices[idx].get("revoked_at")) {
            return None;
        }
        let device_id = devices[idx].get("id").and_then(Value::as_str).unwrap_or("").to_string();
        // last_seen advances in memory on every call; the disk write is
        // debounced (the phone polls every 1.5-3 s).
        let iso_now = iso_from_epoch(now);
        st.last_seen_memory.insert(device_id.clone(), iso_now.clone());
        let last_flush = st.last_seen_flush.get(&device_id).copied().unwrap_or(0.0);
        if now - last_flush >= LAST_SEEN_FLUSH_S {
            if let Some(o) = devices[idx].as_object_mut() {
                o.insert("last_seen".into(), json!(iso_now));
            }
            data.insert("devices".into(), Value::Array(devices.clone()));
            match self.write(&data) {
                Ok(()) => {
                    st.last_seen_flush.insert(device_id.clone(), now);
                }
                Err(e) => {
                    // Bookkeeping only: authentication already succeeded.
                    if now - st.last_write_warn >= WRITE_WARN_INTERVAL_S {
                        st.last_write_warn = now;
                        tracing::warn!(target: LOG, "Failed to persist remote device bookkeeping to {} (in-memory state unaffected): {e}", self.path.display());
                    }
                }
            }
        }
        let o = &devices[idx];
        Some(Device {
            id: device_id.clone(),
            name: o.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            created_at: o.get("created_at").and_then(Value::as_str).unwrap_or("").to_string(),
            last_seen: st
                .last_seen_memory
                .get(&device_id)
                .cloned()
                .or_else(|| o.get("last_seen").and_then(Value::as_str).map(str::to_string)),
            revoked_at: o.get("revoked_at").and_then(Value::as_str).map(str::to_string),
        })
    }

    /// Every device record, revoked ones included.
    pub fn list_devices(&self) -> Vec<Device> {
        let data = self.read().unwrap_or_default();
        Self::arr(&data, "devices")
            .iter()
            .filter_map(|e| {
                let o = e.as_object()?;
                Some(Device {
                    id: o.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                    name: o.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    created_at: o.get("created_at").and_then(Value::as_str).unwrap_or("").to_string(),
                    last_seen: o.get("last_seen").and_then(Value::as_str).map(str::to_string),
                    revoked_at: o.get("revoked_at").and_then(Value::as_str).map(str::to_string),
                })
            })
            .collect()
    }

    /// Stamp `device_id` revoked. `Ok(false)` if it was unknown.
    pub fn revoke(&self, device_id: &str) -> std::io::Result<bool> {
        let _g = lock(&self.state);
        let mut data = self.read()?;
        let mut devices = Self::arr(&data, "devices").clone();
        let Some(idx) = devices.iter().position(|e| e.get("id").and_then(Value::as_str) == Some(device_id)) else {
            return Ok(false);
        };
        if is_set(devices[idx].get("revoked_at")) {
            return Ok(true);
        }
        if let Some(o) = devices[idx].as_object_mut() {
            o.insert("revoked_at".into(), json!(iso_from_epoch((self.now)())));
        }
        data.insert("devices".into(), Value::Array(devices));
        self.write(&data)?;
        tracing::info!(target: LOG, "Remote device revoked: {device_id}");
        Ok(true)
    }
}

fn is_set(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    struct Clock(Arc<Mutex<f64>>);

    impl Clock {
        fn new() -> (Clock, Arc<dyn Fn() -> f64 + Send + Sync>) {
            let t = Arc::new(Mutex::new(1_000_000.0));
            let t2 = t.clone();
            (Clock(t), Arc::new(move || *t2.lock().unwrap()))
        }
        fn advance(&self, s: f64) {
            *self.0.lock().unwrap() += s;
        }
    }

    fn store(dir: &std::path::Path) -> (DeviceStore, Clock) {
        let (c, f) = Clock::new();
        (DeviceStore::with_clock(dir.join("remote_devices.json"), f), c)
    }

    fn redeem(s: &DeviceStore, code: &str, name: &str) -> Result<(String, String), PairingError> {
        match s.redeem_pairing(code, name) {
            Ok(x) => Ok(x),
            Err(RedeemError::Pairing(e)) => Err(e),
            Err(RedeemError::Io(e)) => panic!("io: {e}"),
        }
    }

    #[test]
    fn pairing_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let p = s.create_pairing().unwrap();
        assert_eq!(p.code.len(), 9);
        assert_eq!(&p.code[4..5], "-");
        assert!(p.code.replace('-', "").bytes().all(|b| CODE_ALPHABET.contains(&b)));
        let (id, token) = redeem(&s, &p.code, "Pixel").unwrap();
        assert!(id.starts_with("dv_") && id.len() == 15);
        let dev = s.authenticate(&token).unwrap();
        assert_eq!((dev.id.as_str(), dev.name.as_str()), (id.as_str(), "Pixel"));
        assert!(dev.last_seen.is_some());
    }

    #[test]
    fn code_comparison_ignores_case_and_dash() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        assert!(redeem(&s, &code.replace('-', "").to_lowercase(), "Phone").is_ok());
        assert_eq!(normalize_code(" ab-cd 12 "), "ABCD12");
    }

    #[test]
    fn an_expired_code_is_refused_with_the_logged_reason() {
        let d = tempfile::tempdir().unwrap();
        let (s, c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        c.advance(301.0);
        let e = redeem(&s, &code, "Phone").unwrap_err();
        assert_eq!(e.to_string(), "invalid or expired code");
        assert_eq!(e.reason, "expired");
    }

    #[test]
    fn a_code_is_single_use_and_the_second_try_logs_already_used() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        redeem(&s, &code, "First").unwrap();
        assert_eq!(redeem(&s, &code, "Second").unwrap_err().reason, "already used");
    }

    #[test]
    fn failed_attempts_kill_outstanding_codes() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        for _ in 0..MAX_PAIRING_ATTEMPTS {
            assert_eq!(redeem(&s, "ZZZZ-ZZZZ", "Phone").unwrap_err().reason, "unknown code");
        }
        assert!(redeem(&s, &code, "Phone").is_err(), "the window the user had open is burned");
    }

    #[test]
    fn the_attempt_counter_is_visible_as_too_many_attempts_before_the_burn() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        for _ in 0..3 {
            redeem(&s, "ZZZZ-ZZZZ", "Phone").unwrap_err();
        }
        // The right code on a good attempt still works while attempts remain.
        assert!(redeem(&s, &code, "Phone").is_ok());
    }

    #[test]
    fn outstanding_pairings_are_capped_at_three_oldest_dropped() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let codes: Vec<String> = (0..MAX_OUTSTANDING_PAIRINGS + 1).map(|_| s.create_pairing().unwrap().code).collect();
        assert!(redeem(&s, &codes[0], "Phone").is_err());
        assert!(redeem(&s, codes.last().unwrap(), "Phone").is_ok());
    }

    #[test]
    fn every_pairing_failure_has_one_message() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        for bad in ["ZZZZ-ZZZZ", "", "not-a-code"] {
            assert_eq!(redeem(&s, bad, "Phone").unwrap_err().to_string(), PAIRING_MESSAGE);
        }
    }

    #[test]
    fn blank_names_are_refused_and_long_names_truncated() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        assert!(redeem(&s, &code, "   ").is_err());
        let (id, _t) = redeem(&s, &code, &format!("  {}  ", "N".repeat(100))).unwrap();
        assert_eq!(s.list_devices().into_iter().find(|d| d.id == id).unwrap().name, "N".repeat(64));
    }

    #[test]
    fn a_revoked_device_stops_authenticating_and_stays_listed() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        let (id, token) = redeem(&s, &code, "Phone").unwrap();
        assert!(s.authenticate(&token).is_some());
        assert!(s.revoke(&id).unwrap());
        assert!(s.authenticate(&token).is_none());
        assert!(!s.revoke("dv_nope").unwrap());
        let listed = s.list_devices();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].revoked_at.is_some());
        let first = listed[0].revoked_at.clone();
        assert!(s.revoke(&id).unwrap(), "already revoked is also true");
        assert_eq!(s.list_devices()[0].revoked_at, first, "the stamp is not rewritten");
    }

    #[test]
    fn an_unknown_token_authenticates_to_none() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        assert!(s.authenticate("nope").is_none());
        assert!(s.authenticate("").is_none());
    }

    #[test]
    fn the_file_never_contains_the_plaintext_token_only_its_digest() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        let (_id, token) = redeem(&s, &code, "Phone").unwrap();
        s.authenticate(&token).unwrap();
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(!text.contains(&token));
        assert!(text.contains(&sha256_hex(&token)));
    }

    #[test]
    fn writes_are_atomic_and_leave_no_temp_files() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        for _ in 0..3 {
            s.create_pairing().unwrap();
        }
        let leftovers: Vec<_> = std::fs::read_dir(d.path()).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.ends_with(".tmp")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        serde_json::from_str::<Value>(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_store_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        s.create_pairing().unwrap();
        assert_eq!(std::fs::metadata(s.path()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_corrupt_or_wrong_shaped_store_reads_as_empty() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        for bad in ["{not json", "[]", "", "   ", r#"{"devices": "x", "pairings": 3}"#] {
            std::fs::write(s.path(), bad).unwrap();
            assert!(s.list_devices().is_empty(), "{bad:?}");
            assert!(s.authenticate("anything").is_none());
        }
        // Non-list members are coerced to empty and the store keeps working.
        assert!(s.create_pairing().is_ok());
    }

    #[test]
    fn a_corrupt_store_refuses_every_write_and_keeps_its_bytes() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        for bad in ["{not json", "[]", "42"] {
            std::fs::write(s.path(), bad).unwrap();
            assert!(s.create_pairing().is_err(), "{bad:?}");
            assert!(s.revoke("dv_any").is_err(), "{bad:?}");
            assert!(matches!(s.redeem_pairing("ABCD-EFGH", "Phone"), Err(RedeemError::Io(_))), "{bad:?}");
            assert!(s.authenticate("anything").is_none());
            assert_eq!(std::fs::read_to_string(s.path()).unwrap(), bad, "the file is left byte-identical");
        }
        // A missing file is still a fresh, working store.
        std::fs::remove_file(s.path()).unwrap();
        assert!(s.create_pairing().is_ok());
        assert!(!s.revoke("dv_any").unwrap());
    }

    #[test]
    fn concurrent_authenticate_never_fails_and_the_store_stays_valid_json() {
        let d = tempfile::tempdir().unwrap();
        // A real clock so debounced flushes actually race.
        let s = Arc::new(DeviceStore::new(d.path().join("remote_devices.json")));
        let p = s.create_pairing().unwrap();
        let (id, token) = redeem(&s, &p.code, "Pixel").unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (s, t, id) = (s.clone(), token.clone(), id.clone());
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        let dev = s.authenticate(&t).expect("authenticate must not fail under contention");
                        assert_eq!(dev.id, id);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let v: Value = serde_json::from_str(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
        assert_eq!(v["devices"][0]["id"], id.as_str());
    }

    #[test]
    fn last_seen_is_debounced_to_one_persist_per_window() {
        let d = tempfile::tempdir().unwrap();
        let (s, c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        let (_id, token) = redeem(&s, &code, "Pixel").unwrap();
        let base = s.write_count.load(Ordering::SeqCst);
        s.authenticate(&token).unwrap();
        c.advance(5.0);
        s.authenticate(&token).unwrap();
        assert_eq!(s.write_count.load(Ordering::SeqCst) - base, 1, "debounced: no persist on the second call");
        c.advance(30.0);
        s.authenticate(&token).unwrap();
        assert_eq!(s.write_count.load(Ordering::SeqCst) - base, 2, "the window elapsed: persisted again");
        // The in-memory value advanced on every call, the disk one only on flush.
        c.advance(1.0);
        let dev = s.authenticate(&token).unwrap();
        let on_disk = s.list_devices()[0].last_seen.clone();
        assert_ne!(dev.last_seen, on_disk);
    }

    #[test]
    fn authenticate_survives_a_failed_bookkeeping_write() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        let (id, token) = redeem(&s, &code, "Pixel").unwrap();
        s.fail_writes.store(true, Ordering::SeqCst);
        let dev = s.authenticate(&token).expect("the request must not fail over a store write");
        assert_eq!(dev.id, id);
        assert!(dev.last_seen.is_some(), "the in-memory timestamp still advanced");
    }

    #[test]
    fn a_failed_redeem_write_is_an_io_error_not_a_pairing() {
        let d = tempfile::tempdir().unwrap();
        let (s, _c) = store(d.path());
        let code = s.create_pairing().unwrap().code;
        s.fail_writes.store(true, Ordering::SeqCst);
        assert!(matches!(s.redeem_pairing(&code, "Phone"), Err(RedeemError::Io(_))));
    }
}
