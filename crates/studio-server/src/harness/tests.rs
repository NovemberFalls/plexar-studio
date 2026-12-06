//! Port of `web/tests/test_harness_routes.py` and the key/catalog half of
//! `test_harness_manager.py`. The ACP runtime is a REAL child process: this test
//! binary re-invoked as a fake agent (`fake_acp_agent_main`, ignored by default and
//! selected with `--ignored --exact`), so the probe's stdio JSON-RPC, its
//! permission/unknown-request handling, its env and its cleanup are exercised
//! without node.

use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use std::collections::HashMap;
use tower::ServiceExt;

const KEY: &str = "plx_route_SECRET_key";

fn fixture() -> Vec<Value> {
    // tests/fixtures/harness_config_options_live.json (captured live 2026-09-23).
    serde_json::from_value(json!([
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "[\"plexar\",\"qwen3.8-27b\"]",
         "options": [{"group": "plexar", "name": "Plexar Rig", "options": [{"value": "[\"plexar\",\"qwen3.8-27b\"]", "name": "Plexar Qwen"}]}]},
        {"id": "reasoning_effort", "name": "Reasoning effort", "category": "thought_level", "type": "select", "currentValue": "",
         "options": [{"value": "", "name": "Provider default"}, {"value": "off", "name": "Off"}, {"value": "high", "name": "High"}]}
    ]))
    .unwrap()
}

// ---- the fake ACP agent (a child process: this test binary) ---------------------------------

/// Not a test. `cargo test -- --ignored --exact harness::tests::fake_acp_agent_main`
/// turns this binary into an ACP agent speaking JSON-RPC lines on stdio. The parent
/// smuggles the log path in `DSH_PERMISSION_MODE` and the behaviour in the path of
/// `PLEXAR_RIG_URL` (`/ok`, `/exits`, `/error`).
#[test]
#[ignore = "child-process helper, not a test"]
fn fake_acp_agent_main() {
    use std::io::{BufRead, Write};
    let log = std::env::var("DSH_PERMISSION_MODE").unwrap_or_default();
    let mode = std::env::var("PLEXAR_RIG_URL").unwrap_or_default();
    let mut out = std::io::stdout();
    // libtest has printed "test <name> ... " without a newline: end that line so the
    // first JSON frame is a line of its own.
    let _ = writeln!(out);
    let _ = out.flush();
    let stdin = std::io::stdin();
    let mut notes = json!({
        "key": std::env::var("PLEXAR_HARNESS_KEY").ok(),
        "rig_url": mode,
        "cwd": std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default(),
    });
    let write_log = |notes: &Value| {
        if !log.is_empty() {
            let _ = std::fs::write(&log, notes.to_string());
        }
    };
    write_log(&notes);
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let id = msg["id"].clone();
        match msg["method"].as_str() {
            Some("initialize") => {
                if mode.ends_with("/exits") {
                    eprintln!("plexar-harness: error key_rejected: the model server said no");
                    std::process::exit(10);
                }
                // An agent->client request we do not support must be ANSWERED, never left hanging.
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": 901, "method": "fs/read_text_file", "params": {}}));
                let _ = out.flush();
                if let Some(Ok(reply)) = lines.next() {
                    notes["unknown_request_reply"] = serde_json::from_str::<Value>(&reply).unwrap_or(Value::Null);
                    write_log(&notes);
                }
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1}}));
                let _ = out.flush();
            }
            Some("session/new") => {
                notes["session_new_cwd"] = msg["params"]["cwd"].clone();
                // A tool-permission prompt: Studio's probe must reject-once.
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {"toolCall": {}}}));
                let _ = out.flush();
                if let Some(Ok(reply)) = lines.next() {
                    notes["permission_reply"] = serde_json::from_str::<Value>(&reply).unwrap_or(Value::Null);
                }
                write_log(&notes);
                // A session/update notification must be ignored, not mistaken for the reply.
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "x"}}}));
                if mode.ends_with("/error") {
                    let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "profile missing"}}));
                } else {
                    let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": {"sessionId": "s", "configOptions": fixture()}}));
                }
                let _ = out.flush();
            }
            _ => {}
        }
    }
}

struct Rig {
    dir: tempfile::TempDir,
    log: PathBuf,
    api: Arc<HarnessApi>,
    env: Arc<Mutex<HashMap<String, String>>>,
}

fn agent_command() -> Vec<String> {
    vec![
        std::env::current_exe().unwrap().display().to_string(),
        "--exact".into(),
        "harness::tests::fake_acp_agent_main".into(),
        "--ignored".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ]
}

fn rig_with(rig_url: &str, key: Option<&str>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("agent.log");
    // The agent's behaviour rides harness.rig_url; its log path rides harness.permission_mode.
    std::fs::write(
        dir.path().join("settings.json"),
        json!({"harness": {"rig_url": rig_url, "permission_mode": log.display().to_string()}}).to_string(),
    )
    .unwrap();
    if let Some(k) = key {
        std::fs::write(dir.path().join("config.json"), json!({KEY_FIELD: k}).to_string()).unwrap();
    }
    let env: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let e2 = env.clone();
    let envfn: crate::settings_keys::EnvFn = Arc::new(move |k: &str| e2.lock().unwrap().get(k).cloned());
    let keys = KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(dir.path()))).with_env(envfn);
    let api = Arc::new(
        HarnessApi::new(keys, dir.path().to_path_buf())
            .with_probe_command(agent_command())
            .with_node_version(|| Some("v22.19.0".into()))
            .with_launcher(|| None),
    );
    Rig { dir, log, api, env }
}

fn plain_rig(key: Option<&str>) -> Rig {
    rig_with("http://127.0.0.1:9/ok", key)
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<&str>, origin: Option<&str>) -> (StatusCode, Value, String) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let req = match body {
        Some(s) => b.header("content-type", "application/json").body(Body::from(s.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let st = resp.status();
    let text = String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).into_owned();
    (st, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

fn agent_notes(r: &Rig) -> Option<Value> {
    std::fs::read_to_string(&r.log).ok().and_then(|s| serde_json::from_str(&s).ok())
}

// ---- parsing ------------------------------------------------------------------------------------------

#[test]
fn live_fixture_parses_to_one_model_with_its_efforts_including_the_empty_one() {
    let models = parse_models_from_config_options(&fixture());
    assert_eq!(models, vec![json!({"id": "[\"plexar\",\"qwen3.8-27b\"]", "label": "Plexar Qwen", "efforts": ["", "off", "high"]})]);
}

#[test]
fn efforts_null_is_unknown_and_distinct_from_an_empty_list() {
    let no_effort: Vec<Value> = vec![fixture()[0].clone()];
    assert_eq!(parse_models_from_config_options(&no_effort)[0]["efforts"], Value::Null, "no reasoning_effort entry observed");
    let empty_effort = vec![fixture()[0].clone(), json!({"id": "reasoning_effort", "options": []})];
    assert_eq!(parse_models_from_config_options(&empty_effort)[0]["efforts"], json!([]), "present but offered nothing");
    assert_eq!(parse_models_from_config_options(&[]).len(), 0);
    assert_eq!(parse_models_from_config_options(&[json!({"id": "other"})]).len(), 0);
}

#[test]
fn model_leaves_grouped_ungrouped_labels_and_junk() {
    let cfg = vec![json!({"id": "model", "options": [
        {"group": "g", "name": "G", "options": [{"value": "a", "name": "Alpha"}, {"value": "b"}, {"value": ""}, {"name": "no value"}, "junk"]},
        {"value": "c", "name": "Charlie"},
        {"value": "", "name": "empty value is dropped"},
        {"name": "no value either"},
        "junk",
    ]})];
    let m = parse_models_from_config_options(&cfg);
    assert_eq!(m.iter().map(|x| (x["id"].as_str().unwrap(), x["label"].as_str().unwrap())).collect::<Vec<_>>(), vec![("a", "Alpha"), ("b", "b"), ("c", "Charlie")]);
    // Effort values are deduplicated and a null is not a value.
    let cfg = vec![
        json!({"id": "model", "options": [{"value": "m", "name": "M"}]}),
        json!({"id": "reasoning_effort", "options": [{"value": "high"}, {"value": "high"}, {"value": null}, {"value": ""}, {"name": "x"}]}),
    ];
    assert_eq!(parse_models_from_config_options(&cfg)[0]["efforts"], json!(["high", ""]));
}

#[test]
fn node_version_gate() {
    for (v, ok) in [("v22.19.0", true), ("v22.20.1", true), ("v23.0.0", true), ("22.19", true), ("v22.18.9", false), ("v20.11.0", false), ("garbage", false), ("", false)] {
        assert_eq!(node_ok(Some(v)), ok, "{v}");
    }
    assert!(!node_ok(None));
}

#[test]
fn friendly_messages_cover_every_launcher_reason() {
    for r in ["key_missing", "key_rejected", "rig_unreachable", "node_too_old", "profile_install_failed", "bad_rig_url"] {
        assert_ne!(friendly(Some(r)), friendly(None), "{r}");
    }
    assert_eq!(friendly(Some("anything else")), "The Plexar Harness could not start.");
}

// ---- key + status routes -----------------------------------------------------------------------------------

#[tokio::test]
async fn key_is_never_returned_and_status_has_exactly_the_contract_keys() {
    let r = plain_rig(None);
    let app = router(r.api.clone());
    let (st, b, _) = call(&app, "GET", "/api/harness/status", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(b["key_set"], false);
    let mut keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["key_set", "key_source", "launcher", "node_ok", "node_version", "permission_mode", "rig_url", "rig_url_source"]);
    let (st, b, t1) = call(&app, "PUT", "/api/harness/key", Some(&json!({"key": KEY}).to_string()), None).await;
    assert_eq!((st.as_u16(), b), (200, json!({"key_set": true})));
    let (_, b, t2) = call(&app, "GET", "/api/harness/status", None, None).await;
    assert_eq!((b["key_set"].clone(), b["key_source"].clone(), b["node_ok"].clone()), (json!(true), json!("settings"), json!(true)));
    assert!(!t1.contains(KEY) && !t2.contains(KEY));
    // Stored in config.json ONLY.
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg, json!({"plexar_harness_key": KEY}));
    assert!(!std::fs::read_to_string(r.dir.path().join("settings.json")).unwrap().contains(KEY), "never settings.json (exportable)");
    let (_, b, _) = call(&app, "DELETE", "/api/harness/key", None, None).await;
    assert_eq!(b, json!({"key_set": false, "key_source": null}));
}

#[tokio::test]
async fn key_validation_and_the_environment_key_that_a_delete_cannot_remove() {
    let r = plain_rig(None);
    let app = router(r.api.clone());
    for body in [Some("not json"), Some("[1]"), Some("{}"), Some(r#"{"key":""}"#), Some(r#"{"key":"   "}"#), Some(r#"{"key":"a b"}"#), Some(r#"{"key":5}"#), None] {
        let (st, b, _) = call(&app, "PUT", "/api/harness/key", body, None).await;
        assert_eq!((st.as_u16(), b), (400, json!({"error": "key must be a non-empty string without whitespace"})), "{body:?}");
    }
    assert!(!r.dir.path().join("config.json").exists(), "a rejected key writes nothing");
    // Surrounding whitespace is trimmed.
    let (st, _, _) = call(&app, "PUT", "/api/harness/key", Some(r#"{"key":"  plx_trimmed_key  "}"#), None).await;
    assert_eq!(st, 200);
    assert_eq!(r.api.get_key().as_deref(), Some("plx_trimmed_key"));
    // The saved key wins over the environment; deleting it can still leave the env one, and says so.
    r.env.lock().unwrap().insert("PLEXAR_HARNESS_KEY".into(), "plx_env_key_value".into());
    assert_eq!(r.api.key_source(), Some("settings"));
    let (_, b, _) = call(&app, "DELETE", "/api/harness/key", None, None).await;
    assert_eq!(b, json!({"key_set": true, "key_source": "environment"}), "report the truth");
    assert_eq!(r.api.get_key().as_deref(), Some("plx_env_key_value"));
    assert_eq!(r.api.saved_key(), None, "a PTY pane uses only a key the person saved in Studio");
}

#[tokio::test]
async fn status_rig_url_source_tiers() {
    // Tier 1: harness.rig_url.
    let r = rig_with("https://explicit.example.com", None);
    let (_, b, _) = call(&router(r.api.clone()), "GET", "/api/harness/status", None, None).await;
    assert_eq!((b["rig_url_source"].clone(), b["rig_url"].clone()), (json!("harness"), json!("https://explicit.example.com")));
    // Tier 2: the resolved Plexar provider URL (loopback default here).
    let r = rig_with("", None);
    let (_, b, _) = call(&router(r.api.clone()), "GET", "/api/harness/status", None, None).await;
    assert_eq!((b["rig_url_source"].clone(), b["rig_url"].clone()), (json!("plexar_provider"), json!("")));
    // A set-but-invalid value was still an attempt at tier 1, and is a graceful refusal.
    let r = rig_with("not a url", None);
    let (_, b, _) = call(&router(r.api.clone()), "GET", "/api/harness/status", None, None).await;
    assert_eq!(b["rig_url_source"], "harness");
    let err = r.api.resolve_rig_url(&r.api.harness_settings()).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("bad_rig_url"));
    assert_eq!(r.api.permission_mode(), r.log.display().to_string());
}

#[tokio::test]
async fn status_reports_launcher_and_node() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(dir.path()))).with_env(Arc::new(|_| None));
    let api = Arc::new(HarnessApi::new(keys, dir.path().to_path_buf()).with_node_version(|| Some("v18.0.0".into())).with_launcher(|| Some(PathBuf::from("C:/npm/plexar-harness.cmd"))));
    let (_, b, _) = call(&router(api), "GET", "/api/harness/status", None, None).await;
    assert_eq!((b["launcher"].clone(), b["node_version"].clone(), b["node_ok"].clone()), (json!("C:/npm/plexar-harness.cmd"), json!("v18.0.0"), json!(false)));
    assert_eq!(b["permission_mode"], "workspace-write", "the default");
}

// ---- /models: lazy, once, cached, never two at once ------------------------------------------------------------

#[tokio::test]
async fn models_none_source_when_nothing_was_ever_observed_and_no_key_means_no_spawn() {
    let r = plain_rig(None);
    let (st, b, _) = call(&router(r.api.clone()), "GET", "/api/harness/models", None, None).await;
    assert_eq!((st.as_u16(), b), (200, json!({"source": "none", "models": []})));
    assert!(agent_notes(&r).is_none(), "no key: no runtime is ever started");
}

#[tokio::test]
async fn models_probe_is_lazy_once_cached_and_delivers_the_key_only_to_the_child() {
    let r = plain_rig(Some(KEY));
    assert!(agent_notes(&r).is_none(), "nothing probes until the route is asked");
    let app = router(r.api.clone());
    let (st, b, text) = call(&app, "GET", "/api/harness/models", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(b["source"], "session");
    assert_eq!(b["models"], json!([{"id": "[\"plexar\",\"qwen3.8-27b\"]", "label": "Plexar Qwen", "efforts": ["", "off", "high"]}]));
    assert!(!text.contains(KEY), "the key never appears in the response");
    let n = agent_notes(&r).expect("the probe ran");
    assert_eq!(n["key"], KEY, "the child gets the key via its env");
    assert_eq!(n["rig_url"], "http://127.0.0.1:9/ok", "PLEXAR_RIG_URL from harness.rig_url");
    // It ran in a throwaway workspace that was removed afterwards.
    let ws = n["session_new_cwd"].as_str().unwrap().to_string();
    assert!(Path::new(&ws).file_name().unwrap().to_string_lossy().starts_with("plexar_harness_probe_"));
    assert!(!Path::new(&ws).exists(), "temp dir removed");
    assert_eq!(n["cwd"].as_str().unwrap().replace("\\\\?\\", ""), n["session_new_cwd"].as_str().unwrap().replace("\\\\?\\", ""));
    // Studio's own answers to the agent's requests.
    assert_eq!(n["permission_reply"], json!({"jsonrpc": "2.0", "id": 900, "result": {"outcome": {"outcome": "selected", "optionId": "reject-once"}}}), "fail closed");
    assert_eq!(n["unknown_request_reply"]["error"]["code"], -32601, "an unsupported agent request is answered, never left hanging");
    // Persisted to disk, and a fresh cache answers WITHOUT a second probe.
    assert!(r.dir.path().join("harness_models_cache.json").exists());
    std::fs::remove_file(&r.log).unwrap();
    let (_, b, _) = call(&app, "GET", "/api/harness/models", None, None).await;
    assert_eq!(b["source"], "session");
    assert!(agent_notes(&r).is_none(), "no second probe inside 24 h");
}

#[tokio::test]
async fn a_restart_answers_from_the_disk_cache_and_a_corrupt_cache_is_none() {
    let r = plain_rig(Some(KEY));
    let a = r.api.clone();
    tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap();
    // A new process (a new HarnessApi over the same dir): the cache source.
    let keys = KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(r.dir.path()))).with_env(Arc::new(|_| None));
    let fresh = HarnessApi::new(keys, r.dir.path().to_path_buf());
    let listed = fresh.list_models();
    assert_eq!(listed["source"], "cache");
    assert_eq!(listed["models"][0]["label"], "Plexar Qwen");
    assert!(!fresh.models_cache_stale(None), "the file's mtime says it is fresh");
    // Corrupt.
    std::fs::write(r.dir.path().join("harness_models_cache.json"), "{broken").unwrap();
    assert_eq!(fresh.list_models(), json!({"source": "none", "models": []}));
    std::fs::write(r.dir.path().join("harness_models_cache.json"), "[1]").unwrap();
    assert_eq!(fresh.list_models()["source"], "none");
}

#[tokio::test]
async fn the_probe_reruns_only_when_the_cache_is_older_than_24_hours() {
    let r = plain_rig(Some(KEY));
    let a = r.api.clone();
    assert!(tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    // 23h59m old: still fresh.
    lock(&r.api.cache).at = Some(unix_now() - PROBE_MAX_AGE_S + 60.0);
    std::fs::remove_file(&r.log).unwrap();
    let a = r.api.clone();
    assert!(!tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(agent_notes(&r).is_none());
    // 24h02m old: stale, probes again.
    lock(&r.api.cache).at = Some(unix_now() - PROBE_MAX_AGE_S - 120.0);
    assert!(r.api.models_cache_stale(None));
    let a = r.api.clone();
    assert!(tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(agent_notes(&r).is_some());
    assert!(r.api.models_cache_stale(Some(unix_now() + PROBE_MAX_AGE_S + 1.0)));
}

#[tokio::test]
async fn a_probe_never_runs_concurrently_a_second_caller_answers_from_the_cache() {
    let r = plain_rig(Some(KEY));
    // Simulate "a probe is in flight".
    r.api.probe_busy.store(true, Ordering::SeqCst);
    let a = r.api.clone();
    assert!(!tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(agent_notes(&r).is_none(), "no second runtime was started");
    // The guard is released when a probe ends, however it ends.
    r.api.probe_busy.store(false, Ordering::SeqCst);
    let a = r.api.clone();
    assert!(tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(!r.api.probe_busy.load(Ordering::SeqCst));
    // Two real concurrent calls: exactly one probe's worth of work happens.
    let r2 = plain_rig(Some(KEY));
    let (a, b) = (r2.api.clone(), r2.api.clone());
    let (x, y) = tokio::join!(tokio::task::spawn_blocking(move || a.probe_models_if_stale()), tokio::task::spawn_blocking(move || b.probe_models_if_stale()));
    let ran = [x.unwrap(), y.unwrap()].iter().filter(|r| **r).count();
    assert_eq!(ran, 1, "one probe, one caller answered from the cache");
}

#[tokio::test]
async fn probe_failures_are_skipped_never_a_5xx_and_never_touch_the_cache() {
    // The runtime exits with the launcher's failure code.
    let r = rig_with("http://127.0.0.1:9/exits", Some(KEY));
    let (st, b, text) = call(&router(r.api.clone()), "GET", "/api/harness/models", None, None).await;
    assert_eq!((st.as_u16(), b), (200, json!({"source": "none", "models": []})));
    assert!(!text.contains(KEY));
    assert!(!r.dir.path().join("harness_models_cache.json").exists());
    // session/new answered with an error.
    let r = rig_with("http://127.0.0.1:9/error", Some(KEY));
    let (st, b, _) = call(&router(r.api.clone()), "GET", "/api/harness/models", None, None).await;
    assert_eq!((st.as_u16(), b["source"].clone()), (200, json!("none")));
    // The command cannot even start.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.json"), json!({KEY_FIELD: KEY}).to_string()).unwrap();
    let keys = KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(dir.path()))).with_env(Arc::new(|_| None));
    let api = Arc::new(HarnessApi::new(keys, dir.path().to_path_buf()).with_probe_command(vec!["definitely-not-a-real-program-xyz".into()]));
    let a = api.clone();
    assert!(!tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(!api.probe_busy.load(Ordering::SeqCst), "the guard is released after a failure");
    // A bad rig URL setting skips the probe.
    let r = rig_with("not a url", Some(KEY));
    let a = r.api.clone();
    assert!(!tokio::task::spawn_blocking(move || a.probe_models_if_stale()).await.unwrap());
    assert!(agent_notes(&r).is_none(), "a bad rig URL never spawns a runtime");
}

#[test]
fn the_probe_command_prefers_the_launcher_script_then_the_source_launch() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("plexar-harness.cmd");
    std::fs::write(&shim, "x").unwrap();
    let keys = KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(dir.path()))).with_env(Arc::new(|_| None));
    let shim2 = shim.clone();
    let api = HarnessApi::new(keys.clone(), dir.path().to_path_buf()).with_launcher(move || Some(shim2.clone()));
    // No .mjs beside the launcher: falls back to the source launch under harness_root.
    let root = PathBuf::from("C:/h");
    let cmd = api.command(&root);
    assert_eq!(cmd[0], "node");
    assert_eq!(&cmd[1], "--import");
    assert!(cmd[2].starts_with("file:///") && cmd[2].ends_with("node_modules/tsx/dist/esm/index.mjs"), "{cmd:?}");
    assert!(cmd[3].replace('\\', "/").ends_with("apps/cli/src/bin.ts"));
    assert_eq!(&cmd[4..], ["--profile", "plexar-acp"]);
    // With plexar-harness.mjs beside the launcher: node <script> acp, no shim in between.
    std::fs::write(dir.path().join("plexar-harness.mjs"), "x").unwrap();
    let cmd = api.command(&root);
    assert_eq!(cmd[0], "node");
    assert!(cmd[1].ends_with("plexar-harness.mjs"), "{cmd:?}");
    assert_eq!(cmd[2], "acp");
    assert_eq!(cmd.len(), 3);
}

// ---- structure, guard ---------------------------------------------------------------------------------------------------

#[test]
fn the_probe_is_only_reachable_from_the_models_route() {
    // Never at startup: outside this module, nothing may call `probe_models_if_stale`.
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = vec![];
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    let callers: Vec<_> = files
        .iter()
        .filter(|p| !p.components().any(|c| c.as_os_str() == "harness"))
        .filter(|p| std::fs::read_to_string(p).unwrap().contains("probe_models_if_stale"))
        .collect();
    assert!(callers.is_empty(), "the probe must not be called from outside the harness module: {callers:?}");
    let own = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/harness/mod.rs")).unwrap();
    let call_sites = own.matches("api.probe_models_if_stale()").count();
    assert_eq!(call_sites, 1, "exactly one call site: the /api/harness/models handler");
}

#[tokio::test]
async fn every_route_is_origin_guarded_with_a_positive_twin() {
    let r = plain_rig(None);
    let app = router(r.api.clone());
    for (m, p, body) in [("GET", "/api/harness/status", None), ("GET", "/api/harness/models", None), ("PUT", "/api/harness/key", Some(r#"{"key":"plx_abcdefghijk"}"#)), ("DELETE", "/api/harness/key", None)] {
        let (st, b, _) = call(&app, m, p, body, Some("http://evil.example")).await;
        assert_eq!(st, 403, "{m} {p}");
        assert_eq!(b["error"], "forbidden");
    }
    assert!(!r.dir.path().join("config.json").exists(), "a refused PUT never wrote a key");
    for (m, p) in [("GET", "/api/harness/status"), ("GET", "/api/harness/models"), ("DELETE", "/api/harness/key")] {
        let (st, _, _) = call(&app, m, p, None, Some("http://localhost:8520")).await;
        assert_eq!(st, 200, "{m} {p}");
    }
}
