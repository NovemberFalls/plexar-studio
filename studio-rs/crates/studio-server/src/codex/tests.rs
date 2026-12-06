//! Ports of `tests/test_codex_usage.py`, `test_codex_transcript.py`,
//! `test_codex_discovery_no_open_files.py`.

use super::transcript::{self, transcript_page, uncached_page, TOOL_TEXT_MAX};
use super::usage::*;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Tests that touch the process-wide transcript cache run one at a time.
static CACHE_GUARD: Mutex<()> = Mutex::new(());

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

#[cfg(windows)]
fn set_creation_time(path: &Path, when: f64) {
    use std::os::windows::ffi::OsStrExt;
    #[repr(C)]
    struct FileTime {
        lo: u32,
        hi: u32,
    }
    extern "system" {
        fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut u8, disp: u32, flags: u32, tmpl: *mut u8) -> isize;
        fn SetFileTime(h: isize, c: *const FileTime, a: *const FileTime, w: *const FileTime) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let ticks = ((when + 11_644_473_600.0) * 10_000_000.0) as u64;
    let ft = FileTime { lo: ticks as u32, hi: (ticks >> 32) as u32 };
    unsafe {
        let h = CreateFileW(wide.as_ptr(), 0x100, 0, std::ptr::null_mut(), 3, 0x80, std::ptr::null_mut());
        assert!(h != -1 && h != 0, "cannot open {path:?} to set its creation time");
        let ok = SetFileTime(h, &ft, std::ptr::null(), std::ptr::null());
        CloseHandle(h);
        assert!(ok != 0, "cannot set the creation time of {path:?}");
    }
}
#[cfg(not(windows))]
fn set_creation_time(_path: &Path, _when: f64) {}

fn set_mtime(path: &Path, when: f64) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let t = if when >= 0.0 { UNIX_EPOCH + Duration::from_secs_f64(when) } else { UNIX_EPOCH };
    f.set_modified(t).unwrap();
}

fn write_rollout(path: &Path, cwd: &Path, identity: &str, born: f64, source: &str, thread_source: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let line = json!({"type": "session_meta", "payload": {"id": identity, "cwd": cwd.to_string_lossy(), "source": source, "thread_source": thread_source}});
    std::fs::write(path, format!("{line}\n")).unwrap();
    // Both stamps: discovery accepts a file when EITHER is inside the window.
    set_mtime(path, born);
    set_creation_time(path, born);
    path.to_path_buf()
}

fn rollout(path: &Path, cwd: &Path, identity: &str, born: f64) -> PathBuf {
    write_rollout(path, cwd, identity, born, "cli", "user")
}

fn canon(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap();
    PathBuf::from(c.to_string_lossy().trim_start_matches(r"\\?\").to_string())
}

fn disc(cwd: &Path, claimed: &[PathBuf], root: &Path, id: Option<&str>, spawned: Option<f64>) -> Option<PathBuf> {
    discover_rollout(123, &cwd.to_string_lossy(), claimed, Some(root), id, spawned)
}

// ------------------------------------------------------------ discovery

#[test]
fn discovery_never_enumerates_process_handles_and_binds() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    rollout(&root.join("rollout-a.jsonl"), t.path(), "sid-a", now());
    let got = discover_rollout(std::process::id() as i64, &t.path().to_string_lossy(), &[], Some(&root), None, None).unwrap();
    assert_eq!(got.file_name().unwrap(), "rollout-a.jsonl");
}

/// The structural half of test_codex_discovery_no_open_files: Python made
/// `psutil.Process.open_files` raise. The Rust discovery has no process access
/// at all, so the guard is that these sources never name a handle/process
/// enumeration API.
#[test]
fn codex_sources_never_enumerate_handles_or_processes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("codex");
    let banned = ["sysinfo", "open_files", "refresh_processes", "NtQuerySystemInformation", "EnumProcesses", "CreateToolhelp32Snapshot", "netstat2", "psutil"];
    for name in ["mod.rs", "usage.rs", "transcript.rs"] {
        let text = std::fs::read_to_string(dir.join(name)).unwrap();
        // Strip comments so this file's own prose can name the API it forbids.
        let code: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| l.split(" // ").next().unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        for b in banned {
            assert!(!code.contains(b), "{name} must not use {b} on a discovery path");
        }
    }
}

#[test]
fn only_a_rollout_from_after_the_spawn_binds() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    let spawn = now() - 300.0;
    let old = rollout(&root.join("rollout-old.jsonl"), t.path(), "sid-old", spawn - 86400.0);
    let new = rollout(&root.join("rollout-new.jsonl"), t.path(), "sid-new", spawn + 10.0);
    assert_eq!(disc(t.path(), &[], &root, None, Some(spawn)), Some(canon(&new)));
    // Without a spawn time both are in the 24 h window and ambiguity is unknown.
    set_mtime(&old, now());
    assert_eq!(disc(t.path(), &[], &root, None, None), None);
}

/// QA M8 F3: the previous pane's rollout, last written 32 s BEFORE this pane
/// spawned, must not bind while this pane's own rollout does not exist yet.
#[test]
fn f3_a_rollout_last_written_before_the_spawn_never_binds() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    let spawn = now() - 5.0;
    let prev = rollout(&root.join("rollout-prev.jsonl"), t.path(), "sid-prev", spawn - 47.0);
    set_mtime(&prev, spawn - 32.0);
    assert_eq!(disc(t.path(), &[], &root, None, Some(spawn)), None);
    let own = rollout(&root.join("rollout-own.jsonl"), t.path(), "sid-own", spawn + 1.0);
    assert_eq!(disc(t.path(), &[], &root, None, Some(spawn)), Some(canon(&own)));
}

#[test]
fn a_claimed_path_is_skipped_and_expected_id_disambiguates() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    let n = now();
    let first = rollout(&root.join("rollout-first.jsonl"), t.path(), "sid-1", n - 60.0);
    let second = rollout(&root.join("rollout-second.jsonl"), t.path(), "sid-2", n);
    assert_eq!(disc(t.path(), std::slice::from_ref(&second), &root, None, None), Some(canon(&first)));
    assert_eq!(disc(t.path(), &[], &root, Some("sid-1"), None), Some(canon(&first)));
    assert_eq!(disc(t.path(), &[], &root, Some("sid-absent"), None), None);
    // Several unclaimed candidates WITH a spawn time: the newest created wins.
    assert_eq!(disc(t.path(), &[], &root, None, Some(n - 600.0)), Some(canon(&second)));
}

#[test]
fn an_exact_expected_id_binds_a_rollout_older_than_the_spawn_window() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    let n = now();
    let old = rollout(&root.join("rollout-old-aaaa.jsonl"), t.path(), "old", n - 3600.0);
    rollout(&root.join("rollout-new-bbbb.jsonl"), t.path(), "new", n - 5.0);
    assert_eq!(disc(t.path(), &[], &root, Some("old"), Some(n - 60.0)), Some(canon(&old)));
    let buried = rollout(&root.join("2019").join("05").join("04").join("rollout-old-cccc.jsonl"), t.path(), "buried", n - 3600.0);
    assert_eq!(disc(t.path(), &[], &root, Some("buried"), Some(n - 60.0)), Some(canon(&buried)));
    assert_eq!(disc(t.path(), std::slice::from_ref(&old), &root, Some("old"), Some(n - 60.0)), None);
    assert_eq!(
        disc(t.path(), &[], &root, None, Some(n - 60.0)).unwrap().file_name().unwrap(),
        "rollout-new-bbbb.jsonl"
    );
}

#[test]
fn day_directories_are_scanned_and_the_rest_of_the_tree_is_not() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    let today = chrono::Local::now();
    let nested = root
        .join(today.format("%Y").to_string())
        .join(today.format("%m").to_string())
        .join(today.format("%d").to_string())
        .join("rollout-day.jsonl");
    rollout(&nested, t.path(), "sid-day", now());
    let buried = root.join("1999").join("01").join("01").join("rollout-ancient.jsonl");
    rollout(&buried, t.path(), "sid-ancient", now());
    assert_eq!(disc(t.path(), &[], &root, None, None), Some(canon(&nested)));
}

#[test]
fn spawn_epoch_reads_the_session_timestamp_format() {
    let a = spawn_epoch_str("2026-09-11T00:00:00+00:00").unwrap();
    assert!((a - 1789084800.0).abs() <= 1.0, "{a}");
    assert_eq!(spawn_epoch_str("2026-09-11T00:00:00Z"), spawn_epoch_str("2026-09-11T00:00:00"));
    assert_eq!(spawn_epoch_str("not a timestamp"), None);
    assert_eq!(spawn_epoch(&Value::Null), None);
    assert_eq!(spawn_epoch(&json!(1789084800)), Some(1789084800.0));
}

fn metadata(path: &Path, cwd: &Path, source: &str, thread_source: &str) {
    write(path, &[json!({"type": "session_meta", "payload": {"id": path.file_stem().unwrap().to_string_lossy(), "cwd": cwd.to_string_lossy(), "source": source, "thread_source": thread_source}})]);
}

#[test]
fn binding_ignores_subagents_and_claims_and_refuses_untimed_ambiguity() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    std::fs::create_dir_all(&root).unwrap();
    let first = root.join("rollout-owned.jsonl");
    let other = root.join("rollout-other.jsonl");
    let child = root.join("rollout-child.jsonl");
    metadata(&first, t.path(), "cli", "user");
    metadata(&child, t.path(), "cli", "subagent");
    assert_eq!(disc(t.path(), &[], &root, None, None), Some(canon(&first)));
    assert_eq!(disc(t.path(), std::slice::from_ref(&first), &root, None, None), None);
    metadata(&other, t.path(), "cli", "user");
    assert_eq!(disc(t.path(), &[], &root, None, None), None);
}

#[test]
fn binding_excludes_wrong_cwd_external_path_and_unreadable_root() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("sessions");
    std::fs::create_dir_all(&root).unwrap();
    metadata(&t.path().join("rollout-external.jsonl"), t.path(), "cli", "user");
    metadata(&root.join("rollout-wrong.jsonl"), &root, "cli", "user");
    assert_eq!(disc(t.path(), &[], &root, None, None), None);
    assert_eq!(disc(t.path(), &[], &t.path().join("absent"), None, None), None);
    assert_eq!(discover_rollout(0, &t.path().to_string_lossy(), &[], Some(&root), None, None), None);
}

// ------------------------------------------------------------ usage reader

fn write(path: &Path, entries: &[Value]) {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    for e in entries {
        writeln!(f, "{e}").unwrap();
    }
}

fn usage(inp: i64, cached: i64, out: i64) -> Value {
    json!({"input_tokens": inp, "cached_input_tokens": cached, "output_tokens": out, "reasoning_output_tokens": 4, "total_tokens": inp + out})
}

fn count(totals: Value, last: Value, window: Value) -> Value {
    json!({"timestamp": "2026-09-07T00:00:00Z", "type": "event_msg", "payload": {"type": "token_count", "info": {
        "total_token_usage": totals, "last_token_usage": last, "model_context_window": window}}})
}
fn count_default() -> Value {
    count(usage(100, 70, 10), usage(100, 70, 10), json!(1000))
}
fn model(name: &str) -> Value {
    json!({"type": "turn_context", "payload": {"model": name}})
}
fn rates(inp: f64, out: f64, cached: f64) -> Value {
    json!({"input_per_mtok": inp, "output_per_mtok": out, "cache_read_per_mtok": cached})
}

struct Fixed(Option<Value>);
impl Pricing for Fixed {
    fn price_for(&self, _m: Option<&str>, _t: Option<&str>) -> Option<Value> {
        self.0.clone()
    }
}
struct ByModel;
impl Pricing for ByModel {
    fn price_for(&self, m: Option<&str>, _t: Option<&str>) -> Option<Value> {
        Some(rates(if m == Some("old") { 2.0 } else { 20.0 }, 10.0, 0.2))
    }
}

fn near(a: &Value, b: f64) {
    let a = a.as_f64().unwrap_or_else(|| panic!("not a number: {a}"));
    assert!((a - b).abs() < 1e-12, "{a} != {b}");
}

/// `web/codex_pricing.json`, found by walking up from the crate.
fn reference() -> ReferencePricing {
    let found = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("web").join("codex_pricing.json"))
        .find(|p| p.is_file())
        .expect("web/codex_pricing.json above the crate");
    ReferencePricing::from_path(&found)
}

#[test]
fn cumulative_snapshots_not_summed_and_last_usage_drives_context() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[model("gpt-fixture"), count_default(), count(usage(300, 250, 30), usage(200, 180, 20), json!(1000))]);
    let pricing = Fixed(Some(rates(2.0, 10.0, 0.2)));
    let mut reader = CodexUsageReader::new();
    let result = reader.read(&path, Some(&pricing));
    assert_eq!(result["total_tokens"], 330);
    assert_eq!(result["cached_input_tokens"], 250);
    assert_eq!(result["context_tokens"], 220);
    assert_eq!(result["context_window"], 1000);
    assert_eq!(result["context_percent"], 22);
    near(&result["estimated_cost_usd"], (50.0 * 2.0 + 250.0 * 0.2 + 30.0 * 10.0) / 1e6);
    assert_eq!(reader.read(&path, Some(&pricing)), result);
    write(&path, &[count(usage(300, 250, 30), usage(200, 180, 20), json!(1000))]);
    assert_eq!(reader.read(&path, Some(&pricing))["estimated_cost_usd"], result["estimated_cost_usd"]);
}

#[test]
fn model_switch_prices_only_increment() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[model("old"), count_default(), model("new"), count(usage(200, 140, 20), usage(100, 70, 10), json!(1000))]);
    let result = CodexUsageReader::new().read(&path, Some(&ByModel));
    near(&result["estimated_cost_usd"], (30.0 * 2.0 + 70.0 * 0.2 + 10.0 * 10.0 + 30.0 * 20.0 + 70.0 * 0.2 + 10.0 * 10.0) / 1e6);
}

#[test]
fn unknown_price_does_not_become_zero_or_claude_fallback() {
    let cases: Vec<Option<Value>> = vec![
        None,
        Some(json!({})),
        Some(json!({"input_per_mtok": 2, "output_per_mtok": 10, "cache_read_per_mtok": null})),
        Some(rates(-1.0, 10.0, 0.2)),
        // NaN cannot be written in JSON; a string stands in for "not a finite number".
        Some(json!({"input_per_mtok": 2, "output_per_mtok": "nan", "cache_read_per_mtok": 0.2})),
    ];
    for rate in cases {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("usage.jsonl");
        write(&path, &[model("unknown"), count(usage(100, 70, 10), usage(100, 70, 10), Value::Null)]);
        let result = CodexUsageReader::new().read(&path, Some(&Fixed(rate.clone())));
        assert_eq!(result["usage_available"], true, "{rate:?}");
        assert!(result["estimated_cost_usd"].is_null(), "{rate:?}");
        assert_eq!(result["price_source"], "unpriced");
        assert!(result["context_window"].is_null());
        assert!(result["context_percent"].is_null());
    }
}

#[test]
fn partial_lines_complete_on_next_read() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    let encoded = count_default().to_string();
    std::fs::write(&path, &encoded[..30]).unwrap();
    let mut reader = CodexUsageReader::new();
    assert!(reader.read(&path, None)["total_tokens"].is_null());
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "{}", &encoded[30..]).unwrap();
    drop(f);
    assert_eq!(reader.read(&path, None)["total_tokens"], 110);
}

#[test]
fn corrupt_usage_is_unknown_and_no_conversation_text_retained() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    let mut broken = usage(100, 70, 10);
    broken["cached_input_tokens"] = json!(900);
    write(
        &path,
        &[json!({"type": "response_item", "payload": {"text": "PRIVATE-CONVERSATION"}}), count(broken, usage(100, 70, 10), json!(1000))],
    );
    let mut reader = CodexUsageReader::new();
    assert!(reader.read(&path, None)["total_tokens"].is_null());
    assert!(!reader.debug_state().contains("PRIVATE-CONVERSATION"));
}

#[test]
fn counter_reset_does_not_create_negative_cost() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[count_default(), count(usage(10, 0, 1), usage(100, 70, 10), json!(1000))]);
    let result = CodexUsageReader::new().read(&path, Some(&Fixed(Some(rates(2.0, 10.0, 0.2)))));
    assert_eq!(result["total_tokens"], 11);
    assert!(result["estimated_cost_usd"].is_null());
}

#[test]
fn reference_prices_include_long_context_and_cache_write() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    let mut totals = usage(300000, 100000, 100);
    totals["cache_write_input_tokens"] = json!(50000);
    write(&path, &[model("gpt-6-astra"), count(totals, usage(100, 70, 10), json!(1000))]);
    let p = reference();
    let result = CodexUsageReader::new().read(&path, Some(&p));
    near(&result["estimated_cost_usd"], (150000.0 * 20.0 + 100000.0 * 2.0 + 50000.0 * 25.0 + 100.0 * 75.0) / 1e6);
    assert!(p.price_for(Some("gpt-unknown"), Some("2026-09-07")).is_none());
}

#[test]
fn persistent_events_dedupe_key_shape_and_preserve_models() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("rollout.jsonl");
    write(
        &path,
        &[
            json!({"type": "session_meta", "payload": {"id": "native-id"}}),
            model("gpt-6-astra"),
            count_default(),
            model("gpt-5.6-terra"),
            count(usage(200, 140, 20), usage(100, 70, 10), json!(1000)),
        ],
    );
    let p = reference();
    let mut reader = CodexUsageReader::new();
    reader.read(&path, Some(&p));
    let events = reader.take_events(&path);
    assert_eq!(events.len(), 2);
    assert!(reader.take_events(&path).is_empty());
    reader.restore_events(&path, events.clone());
    assert_eq!(reader.take_events(&path), events);
    assert_eq!(events[0]["model"], "gpt-6-astra");
    assert_eq!(events[1]["model"], "gpt-5.6-terra");
    assert_eq!(events[0]["uuid"], "codex:native-id:0:100:10");
    let sum: i64 = events
        .iter()
        .map(|e| e["input_tokens"].as_i64().unwrap() + e["output_tokens"].as_i64().unwrap() + e["cache_read_tokens"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, 220);
    let cost: f64 = events.iter().map(|e| e["estimated_cost_usd"].as_f64().unwrap()).sum();
    assert!((cost - (30.0 * 10.0 + 70.0 * 1.0 + 10.0 * 50.0 + 30.0 * 2.0 + 70.0 * 0.2 + 10.0 * 12.0) / 1e6).abs() < 1e-12);
}

fn record(response: &str, values: Value) -> Value {
    json!({"timestamp": "2026-09-07T00:00:00Z", "type": "token_usage_record", "payload": {"thread_id": "native-id", "response_id": response, "usage": values}})
}

#[test]
fn response_records_survive_snapshot_reset_and_preserve_models() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(
        &path,
        &[
            json!({"type": "session_meta", "payload": {"id": "native-id", "cli_version": "0.153.0"}}),
            model("gpt-6-astra"),
            record("first", usage(100, 70, 10)),
            count_default(),
            model("gpt-5.6-terra"),
            record("second", usage(20, 0, 5)),
            count(usage(20, 0, 5), usage(20, 0, 5), json!(1000)),
        ],
    );
    let p = reference();
    let mut reader = CodexUsageReader::new();
    let result = reader.read(&path, Some(&p));
    assert_eq!(result["total_tokens"], 135);
    assert_eq!(result["context_tokens"], 25);
    near(&result["estimated_cost_usd"], (30.0 * 10.0 + 70.0 * 1.0 + 10.0 * 50.0 + 20.0 * 2.0 + 5.0 * 12.0) / 1e6);
    let events = reader.take_events(&path);
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e["uuid"].as_str().unwrap().contains(":response:")));
    write(&path, &[record("second", usage(20, 0, 5))]);
    assert_eq!(reader.read(&path, Some(&p))["total_tokens"], 135);
    assert!(reader.take_events(&path).is_empty());
}

#[test]
fn current_cli_snapshots_are_not_persisted_before_first_response() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[json!({"type": "session_meta", "payload": {"id": "native-id", "cli_version": "0.153.4"}}), model("gpt-6-astra"), count_default()]);
    let p = reference();
    let mut reader = CodexUsageReader::new();
    reader.read(&path, Some(&p));
    assert!(reader.take_events(&path).is_empty());
    write(&path, &[record("first", usage(100, 70, 10))]);
    assert_eq!(reader.read(&path, Some(&p))["total_tokens"], 110);
    assert_eq!(reader.take_events(&path).len(), 1);
}

#[test]
fn compaction_clears_stale_context_until_native_measurement() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[count_default(), json!({"type": "compacted", "payload": {}})]);
    let result = CodexUsageReader::new().read(&path, None);
    assert!(result["context_tokens"].is_null());
    assert!(result["context_percent"].is_null());
}

fn quota(identifier: &str, percent: Value, minutes: i64, reset: i64) -> Value {
    json!({"timestamp": "2026-09-07T20:00:00Z", "type": "event_msg", "payload": {"type": "token_count", "info": null, "rate_limits": {
        "limit_id": identifier, "primary": {"used_percent": percent, "window_minutes": minutes, "resets_at": reset}, "secondary": null}}})
}

#[test]
fn subscription_native_week_window_works_without_usage_info() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[quota("codex", json!(28), 10080, 4102444800)]);
    let v = CodexUsageReader::new().read(&path, None)["subscription_limits"].clone();
    assert_eq!(v["available"], true);
    assert_eq!(
        v["limits"],
        json!([{"kind": "codex:primary", "label": "Codex \u{b7} 7 days", "percent": 28, "resets_at": "2100-01-01T00:00:00+00:00", "severity": "normal"}])
    );
    assert_eq!(v["observed_at"], "2026-09-07T20:00:00Z");
    assert!(v["detail"].as_str().unwrap().contains("Observed"));
}

#[test]
fn subscription_snapshots_preserve_distinct_limit_ids_and_update_same_id() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[quota("codex", json!(28), 10080, 4102444800), quota("gpt-fixture", json!(80), 300, 4102444800), quota("codex", json!(40), 10080, 4102444800)]);
    let limits = CodexUsageReader::new().read(&path, None)["subscription_limits"]["limits"].clone();
    let pairs: Vec<(String, i64)> = limits.as_array().unwrap().iter().map(|l| (l["kind"].as_str().unwrap().into(), l["percent"].as_i64().unwrap())).collect();
    assert_eq!(pairs, vec![("codex:primary".to_string(), 40), ("gpt-fixture:primary".to_string(), 80)]);
    assert_eq!(limits[1]["label"], "gpt-fixture \u{b7} 5 hours");
    assert_eq!(limits[1]["severity"], "warning");
}

#[test]
fn absent_or_invalid_limits_never_become_zero() {
    for entry in [count_default(), quota("codex", Value::Null, 10080, 4102444800), quota("codex", json!(-1), 10080, 4102444800), quota("codex", json!(true), 10080, 4102444800), quota("codex", json!(28), 0, 4102444800)] {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("usage.jsonl");
        write(&path, std::slice::from_ref(&entry));
        let v = CodexUsageReader::new().read(&path, None)["subscription_limits"].clone();
        assert_eq!(v["available"], false, "{entry}");
        assert_eq!(v["limits"], json!([]));
    }
}

#[test]
fn expired_subscription_observation_is_unavailable() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("usage.jsonl");
    write(&path, &[quota("codex", json!(28), 10080, 1)]);
    let v = CodexUsageReader::new().read(&path, None)["subscription_limits"].clone();
    assert_eq!(v["available"], false);
    assert!(v["detail"].as_str().unwrap().contains("Expired"));
}

// ------------------------------------------------------------ transcript

fn texts(page: &Value) -> Vec<String> {
    page["messages"].as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap().to_string()).collect()
}
fn tp(path: &Path, before: Option<u64>, limit: i64) -> Value {
    transcript_page(path, before, limit, "messages")
}
fn native(text: &str) -> Vec<u8> {
    let mut v = json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}}).to_string().into_bytes();
    v.push(b'\n');
    v
}
fn lines(rows: &[Value]) -> String {
    rows.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n") + "\n"
}

#[test]
fn native_messages_paginate_without_response_or_tool_duplicates() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("rollout.jsonl");
    std::fs::write(
        &path,
        lines(&[
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "first question"}}),
            json!({"type": "response_item", "payload": {"type": "message", "message": "duplicate question"}}),
            json!({"type": "event_msg", "payload": {"type": "agent_message", "message": "first answer"}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "follow-up"}}),
        ]),
    )
    .unwrap();
    let page = tp(&path, None, 2);
    assert_eq!(texts(&page), ["first answer", "follow-up"]);
    assert_eq!(page["has_more"], true);
    let older = tp(&path, page["before"].as_u64(), 2);
    assert_eq!(texts(&older), ["first question"]);
    assert_eq!(older["has_more"], false);
}

#[test]
fn missing_is_unavailable_and_partial_append_is_not_corrupt_message() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("rollout.jsonl");
    assert_eq!(tp(&path, None, 50)["available"], false);
    std::fs::write(&path, r#"{"type":"event_msg","payload":"#).unwrap();
    assert_eq!(tp(&path, None, 50)["messages"], json!([]));
}

#[test]
fn actual_cli_response_message_schema_excludes_developer_and_duplicate_events() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("native.jsonl");
    let msg = |role: &str, kind: &str, text: &str| json!({"type": "response_item", "payload": {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}});
    std::fs::write(
        &path,
        lines(&[
            msg("developer", "input_text", "internal setup"),
            msg("user", "input_text", "question"),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "question"}}),
            msg("assistant", "output_text", "answer"),
        ]),
    )
    .unwrap();
    let page = tp(&path, None, 1);
    assert_eq!(texts(&page), ["answer"]);
    let older = tp(&path, page["before"].as_u64(), 1);
    assert_eq!(texts(&older), ["question"]);
    assert_eq!(older["has_more"], false);
}

#[test]
fn append_partial_and_native_replaces_legacy_even_on_old_page() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("append.jsonl");
    let legacy = br#"{"type":"event_msg","payload":{"type":"user_message","message":"legacy"}}"#.to_vec();
    let mut legacy_nl = legacy.clone();
    legacy_nl.push(b'\n');
    std::fs::write(&path, &legacy_nl).unwrap();
    assert_eq!(texts(&tp(&path, None, 50)), ["legacy"]);
    let nat = native("native");
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(&nat[..nat.len() - 1]).unwrap();
    drop(f);
    assert_eq!(texts(&tp(&path, None, 50)), ["legacy"]);
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"\n").unwrap();
    drop(f);
    assert_eq!(texts(&tp(&path, None, 50)), ["native"]);
    assert_eq!(tp(&path, Some(legacy_nl.len() as u64), 50)["messages"], json!([]));
}

#[test]
fn truncation_and_replacement_invalidate_index() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("replace.jsonl");
    std::fs::write(&path, native("older long text").repeat(3)).unwrap();
    assert_eq!(tp(&path, None, 50)["messages"].as_array().unwrap().len(), 3);
    std::fs::write(&path, native("short")).unwrap();
    assert_eq!(texts(&tp(&path, None, 50)), ["short"]);
    let replacement = t.path().join("replacement");
    std::fs::write(&replacement, native("other")).unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    assert_eq!(texts(&tp(&path, None, 50)), ["other"]);
    // Truncate and regrow between requests can retain the inode and exceed its old size.
    std::fs::write(&path, native("rebuilt").repeat(4)).unwrap();
    assert_eq!(texts(&tp(&path, None, 50)), ["rebuilt"; 4]);
}

#[test]
fn bounded_index_deep_history_and_lru() {
    use std::sync::atomic::Ordering::Relaxed;
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    transcript::MAX_OFFSETS.store(3, Relaxed);
    transcript::MAX_FILES.store(2, Relaxed);
    transcript::cache_clear();
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("deep.jsonl");
    let body: Vec<u8> = (0..8).flat_map(|n| native(&n.to_string())).collect();
    std::fs::write(&path, body).unwrap();
    let mut page = tp(&path, None, 2);
    let mut all: Vec<String> = Vec::new();
    loop {
        let mut cur = texts(&page);
        cur.extend(all);
        all = cur;
        if page["has_more"] != true {
            break;
        }
        page = tp(&path, page["before"].as_u64(), 2);
    }
    assert_eq!(all, (0..8).map(|n| n.to_string()).collect::<Vec<_>>());
    for n in 0..3 {
        let other = t.path().join(n.to_string());
        std::fs::write(&other, native("x")).unwrap();
        tp(&other, None, 50);
    }
    assert_eq!(transcript::cache_len(), 2);
    assert!(transcript::cache_max_offset_len() <= 3);
    transcript::cache_clear();
    transcript::MAX_OFFSETS.store(50_000, Relaxed);
    transcript::MAX_FILES.store(8, Relaxed);
}

#[test]
fn malformed_oversize_and_empty_native_select_native() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("malformed.jsonl");
    let mut body = b"not json\n[]\n".to_vec();
    body.extend(std::iter::repeat_n(b'x', 16 * 1024 * 1024 + 1));
    body.push(b'\n');
    body.extend(native("valid"));
    std::fs::write(&path, body).unwrap();
    assert_eq!(texts(&tp(&path, None, 50)), ["valid"]);
    let mut b2 = br#"{"type":"event_msg","payload":{"type":"user_message","message":"legacy"}}"#.to_vec();
    b2.push(b'\n');
    b2.extend(br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[]}}"#);
    b2.push(b'\n');
    std::fs::write(&path, b2).unwrap();
    assert_eq!(tp(&path, None, 50)["messages"], json!([]));
}

#[test]
fn concurrent_append_index_does_not_duplicate_messages() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("threads.jsonl");
    std::fs::write(&path, native("first")).unwrap();
    tp(&path, None, 50);
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(&native("second")).unwrap();
    drop(f);
    let handles: Vec<_> = (0..20)
        .map(|_| {
            let p = path.clone();
            std::thread::spawn(move || tp(&p, None, 50))
        })
        .collect();
    for h in handles {
        assert_eq!(texts(&h.join().unwrap()), ["first", "second"]);
    }
}

fn tool_rollout(path: &Path) {
    let msg = |role: &str, text: &str, extra: Option<(&str, &str)>| {
        let mut p = json!({"type": "message", "role": role, "content": [{"type": "output_text", "text": text}]});
        if let Some((k, v)) = extra {
            p[k] = json!(v);
        }
        json!({"type": "response_item", "payload": p})
    };
    let exec_input = r#"text(await tools.exec_command({cmd:"git status \"src\"",max_output_tokens:5}));"#;
    let send_args = json!({"target": "/root/w1", "message": "gAAAA"}).to_string();
    std::fs::write(
        path,
        lines(&[
            msg("user", "fix it", None),
            json!({"type": "response_item", "payload": {"type": "reasoning", "encrypted_content": "x"}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call", "name": "exec", "call_id": "c1", "input": exec_input}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c1", "output": [
                {"type": "input_text", "text": "Script completed\nOutput:\n"},
                {"type": "input_text", "text": json!({"output": "nothing to commit", "exit_code": 1}).to_string()}]}}),
            json!({"type": "response_item", "payload": {"type": "function_call", "name": "send_message", "namespace": "collaboration", "call_id": "c2", "arguments": send_args}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c2", "output": ""}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c3", "output": "y".repeat(20000)}}),
            msg("assistant", "done", Some(("phase", "final_answer"))),
        ]),
    )
    .unwrap();
}

#[test]
fn full_detail_includes_tool_calls_and_output_but_default_stays_messages_only() {
    let _g = CACHE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("rollout.jsonl");
    tool_rollout(&path);
    let roles = |p: &Value| p["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(roles(&tp(&path, None, 50)), ["user", "assistant"]);
    let fullp = transcript_page(&path, None, 50, "full");
    let full = fullp["messages"].as_array().unwrap().clone();
    let shape: Vec<(String, Option<String>)> = full.iter().map(|m| (m["role"].as_str().unwrap().into(), m.get("kind").and_then(|k| k.as_str()).map(String::from))).collect();
    let s = |a: &str, b: Option<&str>| (a.to_string(), b.map(String::from));
    assert_eq!(shape, vec![s("user", None), s("tool", Some("call")), s("tool", Some("output")), s("tool", Some("call")), s("tool", Some("output")), s("assistant", None)]);
    assert_eq!(full[1]["text"], "git status \"src\"");
    assert_eq!(full[1]["name"], "exec");
    assert_eq!(full[2]["text"], "Script completed\nOutput:\nnothing to commit\n[exit code 1]");
    assert_eq!(full[3]["text"], "-> /root/w1");
    assert!(!full[3]["text"].as_str().unwrap().contains("gAAAA"));
    assert_eq!(full[4]["truncated"], true);
    assert_eq!(full[4]["text"].as_str().unwrap().chars().count(), TOOL_TEXT_MAX);
    assert_eq!(full[5]["phase"], "final_answer");
    let older = transcript_page(&path, full[2]["index"].as_u64(), 1, "full");
    assert_eq!(older["messages"].as_array().unwrap().iter().map(|m| m["index"].clone()).collect::<Vec<_>>(), vec![full[1]["index"].clone()]);
    assert_eq!(older["has_more"], true);
    let uncached = uncached_page(&path, None, 50, true);
    assert_eq!(uncached["messages"].as_array().unwrap(), &full);
}
