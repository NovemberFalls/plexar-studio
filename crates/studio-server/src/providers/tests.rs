//! Unit tests for the provider surface: registry and retirement, the Plexar
//! client, model normalisation, the metrics adapter and managed vLLM. Port of
//! `test_vllm_local_retirement`, `test_vllm_ownership`, `test_plexar_client`,
//! `test_plexar_provider`, `test_plexar_scope_caps`, `test_provider_endpoint`,
//! `test_vllm_metrics`, `test_prometheus_export`, `test_fleet_history`,
//! `test_managed_vllm` and `test_vllm_models_dir`. Upstreams are REAL fake HTTP
//! servers on loopback; docker and `lms` are a fake [`Runner`].

use super::*;
use axum::http::StatusCode;
use serde_json::json;
use std::collections::HashMap;

use crate::settings::SettingsStore;
use crate::settings_keys::{EnvFn, KeyResolver};

// ---- shared test utilities ----------------------------------------------------------

/// `(method or "*", path, status, body)`.
type Rule = (String, String, u16, Value);

#[derive(Clone, Debug)]
pub(super) struct Seen {
    pub method: String,
    pub path_query: String,
    pub headers: HashMap<String, String>,
}

pub(super) struct Fake {
    pub base: String,
    pub port: u16,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    table: Arc<Mutex<Vec<Rule>>>,
}

impl Fake {
    /// Replace/add the answer for `(method, path)`.
    pub fn set(&self, method: &str, path: &str, status: u16, body: Value) {
        let mut t = self.table.lock().unwrap();
        t.retain(|(m, p, _, _)| !(m == method && p == path));
        t.push((method.into(), path.into(), status, body));
    }
    pub fn count(&self, method: &str, path: &str) -> usize {
        self.seen.lock().unwrap().iter().filter(|s| s.method == method && s.path_query.split('?').next() == Some(path)).count()
    }
    pub fn last(&self, method: &str, path: &str) -> Option<Seen> {
        self.seen.lock().unwrap().iter().rev().find(|s| s.method == method && s.path_query.split('?').next() == Some(path)).cloned()
    }
}

/// `rows`: `(method or "*", path, status, body)`. A `Value::String` body is sent
/// as raw `text/plain` (a Prometheus scrape); `{"__seq":[...]}` answers in turn.
pub(super) async fn fake(rows: Vec<(&str, &str, u16, Value)>) -> Fake {
    let table: Arc<Mutex<Vec<Rule>>> =
        Arc::new(Mutex::new(rows.into_iter().map(|(m, p, s, b)| (m.to_string(), p.to_string(), s, b)).collect()));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(vec![]));
    let (t2, s2) = (table.clone(), seen.clone());
    let app = Router::new().fallback(move |req: axum::extract::Request| {
        let (t, s) = (t2.clone(), s2.clone());
        async move {
            let method = req.method().to_string();
            let uri = req.uri().clone();
            let mut headers = HashMap::new();
            for (k, v) in req.headers() {
                headers.insert(k.as_str().to_lowercase(), v.to_str().unwrap_or("").to_string());
            }
            s.lock().unwrap().push(Seen { method: method.clone(), path_query: uri.to_string(), headers });
            let hit = {
                let mut g = t.lock().unwrap();
                g.iter_mut().find(|(m, p, _, _)| (m == "*" || *m == method) && p == uri.path()).map(|(_, _, st, body)| {
                    if let Some(seq) = body.get_mut("__seq").and_then(|v| v.as_array_mut()) {
                        let next = if seq.len() > 1 { seq.remove(0) } else { seq[0].clone() };
                        (*st, next)
                    } else {
                        (*st, body.clone())
                    }
                })
            };
            match hit {
                Some((status, Value::String(text))) => (StatusCode::from_u16(status).unwrap(), [("content-type", "text/plain")], text).into_response(),
                Some((status, body)) => (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response(),
                None => (StatusCode::NOT_FOUND, axum::Json(json!({"detail": "nf"}))).into_response(),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.ok();
    });
    Fake { base: format!("http://{addr}"), port: addr.port(), seen, table }
}

use axum::response::IntoResponse;

pub(super) fn env_of(pairs: &[(&str, &str)]) -> EnvFn {
    let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Arc::new(move |k: &str| m.get(k).cloned())
}

/// A fake [`Runner`] recording every argv; `code` is the exit code it reports.
pub(super) fn recording_runner(code: i32) -> (Runner, Arc<Mutex<Vec<Vec<String>>>>) {
    let log: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(vec![]));
    let l2 = log.clone();
    let runner: Runner = Arc::new(move |argv: Vec<String>| {
        let l = l2.clone();
        Box::pin(async move {
            l.lock().unwrap().push(argv);
            Ok(RunOut { code, stderr: "fixture stderr".into() })
        })
    });
    (runner, log)
}

pub(super) struct Rig {
    pub dir: tempfile::TempDir,
    pub p: Arc<Providers>,
}

pub(super) struct RigOpts<'a> {
    pub env: Vec<(&'a str, &'a str)>,
    pub settings: Option<Value>,
    pub config: Option<Value>,
    pub options: Options,
}

impl Default for RigOpts<'_> {
    fn default() -> Self {
        RigOpts { env: vec![], settings: None, config: None, options: Options { windows: Some(false), wsl_distro: Some(None), ..Options::default() } }
    }
}

pub(super) fn rig(o: RigOpts) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    if let Some(s) = &o.settings {
        std::fs::write(dir.path().join("settings.json"), s.to_string()).unwrap();
    }
    if let Some(c) = &o.config {
        std::fs::write(dir.path().join("config.json"), c.to_string()).unwrap();
    }
    let keys = KeyResolver::new(Arc::new(SettingsStore::new(dir.path()))).with_env(env_of(&o.env));
    let p = Providers::with_options(keys, dir.path().to_path_buf(), o.options);
    Rig { dir, p }
}

pub(super) fn plain_rig() -> Rig {
    rig(RigOpts::default())
}

fn caps(p: &Providers, id: &str) -> Vec<String> {
    p.get_provider(id).unwrap().capabilities
}

// ---- vllm-local retirement (test_vllm_local_retirement.py) -------------------------

#[test]
fn it_is_gone_by_default() {
    let r = plain_rig();
    assert!(r.p.get_provider("vllm-local").is_none(), "a permanently unreachable provider row teaches people to ignore red rows");
}

#[test]
fn plexar_and_lmstudio_are_untouched_by_the_retirement() {
    let r = plain_rig();
    assert!(r.p.get_provider("plexar-vllm").is_some());
    assert!(r.p.get_provider("lmstudio-local").is_some());
    assert_eq!(r.p.provider_ids(), vec!["lmstudio-local", "plexar-vllm"]);
    assert_eq!(r.p.default_provider_id(), "lmstudio-local");
}

#[test]
fn an_explicitly_declared_direct_vllm_keeps_it() {
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_DIRECT", "1")], ..RigOpts::default() });
    let p = r.p.get_provider("vllm-local").expect("declared direct vLLM stays");
    assert!(!p.capabilities.is_empty(), "and keeps its capabilities");
    // Direct, not managed: no model-control.
    assert!(!p.has_cap("model-control"));
}

#[test]
fn managed_intent_keeps_it_because_studio_launches_that_container() {
    for (env, settings) in [(vec![("COCKPIT_MANAGED_VLLM", "1")], None), (vec![], Some(json!({"providers": {"vllm": {"managed": true}}})))] {
        let r = rig(RigOpts { env, settings, ..RigOpts::default() });
        let p = r.p.get_provider("vllm-local").expect("registered when we own the container");
        assert!(p.has_cap("model-control"), "owned -> the restart control is a promise we can keep");
    }
}

#[test]
fn retirement_is_idempotent_and_reversible_and_the_definition_survives() {
    let r = plain_rig();
    r.p.retire_vllm_local_if_unused();
    r.p.retire_vllm_local_if_unused();
    assert!(r.p.get_provider("vllm-local").is_none());
    r.p.register_vllm_local();
    r.p.register_vllm_local();
    let back = r.p.get_provider("vllm-local").unwrap();
    assert_eq!(back.broker_url, r.p.vllm_def.broker_url);
    assert_eq!(r.p.provider_ids().iter().filter(|i| *i == "vllm-local").count(), 1);
    assert!(!r.p.vllm_def.broker_url.is_empty(), "popping the entry is not deleting the provider");
}

#[test]
fn capability_refresh_tolerates_the_entry_being_absent() {
    let r = plain_rig();
    r.p.refresh_vllm_model_control(); // must not panic
}

// ---- ownership (test_vllm_ownership.py) ----------------------------------------------

#[test]
fn env_beats_settings_in_both_directions_and_unset_is_distinct_from_zero() {
    let on = json!({"providers": {"vllm": {"managed": true}}});
    let off = json!({"providers": {"vllm": {"managed": false}}});
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "0")], settings: Some(on.clone()), ..RigOpts::default() });
    assert!(!r.p.managed_intent(false), "\"0\" is a hard off even with the toggle on");
    assert_eq!(r.p.ownership()["source"], "env");
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1")], settings: Some(off.clone()), ..RigOpts::default() });
    assert!(r.p.managed_intent(false), "\"1\" is a hard on even with the toggle off");
    let r = rig(RigOpts { settings: Some(on), ..RigOpts::default() });
    assert!(r.p.managed_intent(false), "unset env: the stored setting speaks");
    assert_eq!(r.p.ownership()["source"], "settings");
    assert_eq!(r.p.ownership()["env_set"], false);
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "")], ..RigOpts::default() });
    assert!(r.p.env.managed_vllm.is_none(), "empty is unset, as `if COCKPIT_MANAGED_VLLM:` was");
}

#[test]
fn the_stored_setting_is_memoized_so_a_save_cannot_flip_ownership_mid_process() {
    let r = rig(RigOpts { settings: Some(json!({"providers": {"vllm": {"managed": false}}})), ..RigOpts::default() });
    assert!(!r.p.managed_intent(false));
    // A Settings save flips it on disk...
    std::fs::write(r.dir.path().join("settings.json"), json!({"providers": {"vllm": {"managed": true}}}).to_string()).unwrap();
    assert!(!r.p.managed_intent(false), "frozen at first read");
    assert!(r.p.managed_intent(true), "the live read still sees it");
    let o = r.p.ownership();
    assert_eq!(o["effective"], false);
    assert_eq!(o["configured"], true);
    assert_eq!(o["pending_restart"], true, "saved, restart Studio");
    assert_eq!(o["requires_restart"], true);
    assert!(o["reason"].as_str().unwrap().contains("next time Plexar Studio restarts"));
    // After a reset (a restart) it is settled.
    r.p.reset_managed_cache();
    assert!(r.p.managed_intent(false));
    assert_eq!(r.p.ownership()["pending_restart"], false);
}

#[test]
fn an_external_vllm_defers_and_a_restart_would_not_help() {
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1")], ..RigOpts::default() });
    assert!(r.p.is_managed());
    r.p.vllm.lock().unwrap().external = true;
    r.p.refresh_vllm_model_control();
    assert!(!r.p.is_managed(), "the double-bind verdict overrides BOTH config sources");
    let o = r.p.ownership();
    assert_eq!(o["external"], true);
    assert_eq!(o["source"], "external");
    assert_eq!(o["pending_restart"], false, "different situation, different fix");
    assert!(!caps(&r.p, "vllm-local").contains(&"model-control".to_string()), "no restart button for a container we never started");
}

// ---- providers file + defaults --------------------------------------------------------

fn provider_file(dir: &Path, body: Value) -> String {
    let p = dir.join("providers.json");
    std::fs::write(&p, body.to_string()).unwrap();
    p.display().to_string()
}

#[test]
fn providers_file_replaces_the_registry_and_the_first_entry_is_the_default() {
    let d = tempfile::tempdir().unwrap();
    let f = provider_file(
        d.path(),
        json!({"providers": [
            {"id": "mine", "label": "Mine", "kind": "lmstudio", "scope": "local", "broker_url": "http://127.0.0.1:9", "capabilities": ["models"]},
            {"id": "vllm-local", "label": "V", "kind": "vllm", "scope": "local", "broker_url": "http://127.0.0.1:10", "management_url": "http://127.0.0.1:11",
             "capabilities": ["models", "metrics"], "auth": {"bearer": "tok"}},
        ]}),
    );
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &f)], ..RigOpts::default() });
    assert_eq!(r.p.provider_ids(), vec!["mine", "vllm-local"]);
    assert_eq!(r.p.default_provider_id(), "mine");
    let mine = r.p.get_provider("mine").unwrap();
    assert_eq!(mine.management_url, "http://127.0.0.1:9", "management_url defaults to broker_url");
    assert_eq!(r.p.get_provider("vllm-local").unwrap().management_url, "http://127.0.0.1:11");
    assert_eq!(r.p.get_provider("vllm-local").unwrap().auth.bearer, "tok");
    assert!(r.p.get_provider("plexar-vllm").is_none());
}

#[test]
fn an_invalid_providers_file_keeps_the_defaults_all_or_nothing() {
    let d = tempfile::tempdir().unwrap();
    let cases = [
        json!({"providers": []}),
        json!({"providers": [{"id": "x", "label": "X", "kind": "k", "scope": "local", "broker_url": "http://127.0.0.1:9"}]}), // no capabilities
        json!({"providers": [{"id": "x", "label": "X", "kind": "k", "scope": "local", "broker_url": "file:///etc/passwd", "capabilities": []}]}),
        json!({"providers": [{"id": "x", "label": "X", "kind": "k", "scope": "local", "broker_url": "http://127.0.0.1:9", "management_url": "gopher://h", "capabilities": []}]}),
        json!({"nope": 1}),
    ];
    for (i, body) in cases.iter().enumerate() {
        let f = provider_file(d.path(), body.clone());
        let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &f)], ..RigOpts::default() });
        assert_eq!(r.p.provider_ids(), vec!["lmstudio-local", "plexar-vllm"], "case {i} must keep the default registry");
    }
    // A file that does not exist or is not JSON.
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", "/definitely/not/here.json")], ..RigOpts::default() });
    assert_eq!(r.p.default_provider_id(), "lmstudio-local");
    std::fs::write(d.path().join("bad.json"), "{not json").unwrap();
    let bad = d.path().join("bad.json").display().to_string();
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &bad)], ..RigOpts::default() });
    assert_eq!(r.p.provider_ids().len(), 2);
}

#[test]
fn lmstudio_model_control_is_a_promise_only_when_the_lms_cli_exists() {
    let r = plain_rig();
    assert_eq!(caps(&r.p, "lmstudio-local"), vec!["models", "health"]);
    let r = rig(RigOpts { options: Options { lms_cli: Some("lms".into()), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert_eq!(caps(&r.p, "lmstudio-local"), vec!["models", "health", "model-control"]);
}

#[test]
fn default_plexar_capabilities_are_the_full_promised_set() {
    let r = plain_rig();
    assert_eq!(caps(&r.p, "plexar-vllm"), vec!["models", "health", "instances", "reports", "gpus", "timeseries", "model-control", "identity"]);
}

// ---- SSRF host allowlist ---------------------------------------------------------------

#[test]
fn local_host_allowlist_matches_cpython_for_every_class() {
    // (host, allowed): measured against CPython's `ipaddress`.
    for (host, ok) in [
        ("localhost", true),
        ("127.0.0.1", true),
        ("10.0.0.1", true),
        ("192.168.1.5", true),
        ("172.16.0.9", true),
        ("fd00::1", true),
        ("192.0.2.1", true),
        ("0.1.2.3", true),
        ("::1", false),         // IPv6 loopback is `is_reserved` in CPython: refused (reject-first)
        ("::", false),
        ("0.0.0.0", false),
        ("169.254.169.254", false), // cloud metadata (link-local)
        ("fe80::1", false),
        ("224.0.0.1", false),
        ("240.0.0.1", false),
        ("255.255.255.255", false),
        ("100.64.0.1", false),  // CGNAT: neither private nor global
        ("8.8.8.8", false),
        ("example.com", false), // hostnames refused: DNS rebinding
        ("LOCALHOST", false),   // only the exact literal
        ("", false),
    ] {
        assert_eq!(registry::is_allowed_local_host(host), ok, "{host}");
    }
}

#[test]
fn endpoint_hint_is_host_and_port_only() {
    let mk = |scope: &str, url: &str| Provider {
        id: "x".into(), label: "x".into(), kind: "k".into(), scope: scope.into(), broker_url: url.into(),
        management_url: url.into(), auth: Auth::default(), capabilities: vec![],
    };
    assert_eq!(registry::endpoint_hint(&mk("local", "http://user:pw@127.0.0.1:8001/path?q=1")).as_deref(), Some("127.0.0.1:8001"));
    assert_eq!(registry::endpoint_hint(&mk("local", "http://localhost")).as_deref(), Some("localhost"));
    assert_eq!(registry::endpoint_hint(&mk("local", "http://[fd00::1]:99")).as_deref(), Some("fd00::1:99"));
    assert_eq!(registry::endpoint_hint(&mk("remote", "http://127.0.0.1:1")), None);
}

// ---- persisted endpoints ----------------------------------------------------------------

#[test]
fn persisted_endpoints_are_applied_only_when_safe_local_and_known() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("provider-endpoints.json"),
        json!({
            "lmstudio-local": "http://192.168.1.9:1234",
            "plexar-vllm": "http://evil.example:8760",   // hostname: refused
            "ghost": "http://127.0.0.1:5",              // unknown provider
            "vllm-local": "http://169.254.169.254:80"   // link-local: refused
        })
        .to_string(),
    )
    .unwrap();
    let keys = KeyResolver::new(Arc::new(SettingsStore::new(dir.path()))).with_env(env_of(&[("COCKPIT_VLLM_DIRECT", "1")]));
    let p = Providers::with_options(keys, dir.path().to_path_buf(), Options { windows: Some(false), ..Options::default() });
    let lm = p.get_provider("lmstudio-local").unwrap();
    assert_eq!((lm.management_url.as_str(), lm.broker_url.as_str()), ("http://192.168.1.9:1234", "http://192.168.1.9:1234"));
    assert_ne!(p.get_provider("plexar-vllm").unwrap().broker_url, "http://evil.example:8760");
    assert_eq!(p.get_provider("vllm-local").unwrap().management_url, "http://127.0.0.1:8001");
    assert!(p.get_provider("ghost").is_none());
}

#[test]
fn a_corrupt_endpoints_file_never_blocks_startup() {
    let dir = tempfile::tempdir().unwrap();
    for body in ["{broken", "[1,2]", ""] {
        std::fs::write(dir.path().join("provider-endpoints.json"), body).unwrap();
        let keys = KeyResolver::new(Arc::new(SettingsStore::new(dir.path()))).with_env(env_of(&[]));
        let p = Providers::with_options(keys, dir.path().to_path_buf(), Options::default());
        assert_eq!(p.provider_ids().len(), 2);
    }
}

// ---- scope narrowing (test_plexar_scope_caps.py) -------------------------------------------

#[test]
fn scope_narrowing_table() {
    let declared: Vec<String> = ["models", "health", "instances", "reports", "gpus", "timeseries", "model-control", "identity"].iter().map(|s| s.to_string()).collect();
    let all = capabilities_for_scope(&declared, Some("owner"));
    assert_eq!(all, declared, "owner reaches everything declared");
    assert_eq!(capabilities_for_scope(&declared, Some("model-control")), vec!["models", "health", "instances", "model-control", "identity"]);
    assert_eq!(capabilities_for_scope(&declared, Some("guest")), vec!["models", "health", "identity"]);
    // UNKNOWN (None) and a scope this build has never heard of narrow NOTHING.
    assert_eq!(capabilities_for_scope(&declared, None), declared);
    assert_eq!(capabilities_for_scope(&declared, Some("brand-new-scope")), declared);
    assert_eq!(capabilities_for_scope(&declared, Some("")), declared);
}

#[test]
fn scope_comes_from_me_identity_and_only_when_stated() {
    assert_eq!(Providers::scope_from_me(&json!({"identity": {"scope": " guest "}})).as_deref(), Some("guest"));
    assert_eq!(Providers::scope_from_me(&json!({"identity": null})), None);
    assert_eq!(Providers::scope_from_me(&json!({"identity": {"scope": ""}})), None);
    assert_eq!(Providers::scope_from_me(&json!({})), None);
}

#[tokio::test]
async fn a_cold_scope_cache_narrows_nothing_and_never_dials() {
    let f = fake(vec![]).await;
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": f.base}}})), ..RigOpts::default() });
    let before = f.seen.lock().unwrap().len();
    let p = r.p.require_provider("plexar-vllm").await.unwrap();
    assert_eq!(p.capabilities.len(), 8, "unknown scope narrows nothing");
    assert_eq!(f.seen.lock().unwrap().len(), before, "require_provider is cache-only: it must never do network I/O");
}

#[tokio::test]
async fn scope_refresh_narrows_per_credential_and_a_new_key_reprobes() {
    let f = fake(vec![("GET", "/api/me", 200, json!({"authenticated": true, "identity": {"scope": "guest"}, "scopes": {}}))]).await;
    let r = rig(RigOpts {
        settings: Some(json!({"providers": {"plexar": {"base_url": f.base}}})),
        config: Some(json!({"plexar_api_key": "plx_key_one_0123456789"})),
        ..RigOpts::default()
    });
    let raw = r.p.require_provider("plexar-vllm").await.unwrap();
    r.p.plexar_scope_refresh(&raw, None).await;
    let narrowed = r.p.require_provider("plexar-vllm").await.unwrap();
    assert_eq!(narrowed.capabilities, vec!["models", "health", "identity"]);
    // The REGISTRY's declared list is untouched (the view is per call).
    assert_eq!(caps(&r.p, "plexar-vllm").len(), 8);
    // Entering a NEW key must not inherit the previous key's scope.
    std::fs::write(r.dir.path().join("config.json"), json!({"plexar_api_key": "plx_key_two_0123456789"}).to_string()).unwrap();
    let again = r.p.require_provider("plexar-vllm").await.unwrap();
    assert_eq!(again.capabilities.len(), 8, "cache keyed on the bearer");
}

#[tokio::test]
async fn reactive_403_demotion_withdraws_only_that_capability_and_never_on_401() {
    let r = plain_rig();
    let forbidden = json!({"available": false, "reason": "forbidden", "detail": "x"});
    let out = r.p.demote_forbidden("plexar-vllm", "reports", forbidden.clone());
    assert_eq!(out, forbidden, "payload handed back unchanged");
    let c = caps(&r.p, "plexar-vllm");
    assert!(!c.contains(&"reports".to_string()));
    assert!(c.contains(&"gpus".to_string()) && c.contains(&"timeseries".to_string()), "only the refused capability goes");
    // 401 is a credential problem: the remedy is the key, not hiding the feature.
    r.p.demote_forbidden("plexar-vllm", "gpus", json!({"available": false, "reason": "unauthorized"}));
    assert!(caps(&r.p, "plexar-vllm").contains(&"gpus".to_string()));
    // Anything else is ignored.
    r.p.demote_forbidden("plexar-vllm", "gpus", json!({"available": true}));
    r.p.demote_forbidden("nope", "gpus", forbidden);
}

// ---- the Responses-API probe -------------------------------------------------------------------

#[tokio::test]
async fn responses_probe_three_valued_unknown_is_not_false() {
    for (status, want) in [(200u16, Some(true)), (405, Some(true)), (404, Some(false)), (500, None), (401, None), (403, None), (302, None)] {
        let f = fake(vec![("GET", "/v1/responses", status, json!({}))]).await;
        let r = rig(RigOpts { env: vec![("COCKPIT_LMSTUDIO_URL", &f.base)], ..RigOpts::default() });
        let lm = r.p.get_provider("lmstudio-local").unwrap();
        assert_eq!(r.p.probe_responses_api(&lm).await, want, "HTTP {status}");
    }
    // Nothing listening at all is UNKNOWN: we learned nothing about its protocols.
    let r = rig(RigOpts { env: vec![("COCKPIT_LMSTUDIO_URL", "http://127.0.0.1:1")], ..RigOpts::default() });
    let lm = r.p.get_provider("lmstudio-local").unwrap();
    assert_eq!(r.p.probe_responses_api(&lm).await, None);
}

#[tokio::test]
async fn responses_probe_is_cached_and_sends_the_credential() {
    let f = fake(vec![("GET", "/v1/responses", 405, json!({}))]).await;
    let r = rig(RigOpts {
        settings: Some(json!({"providers": {"plexar": {"base_url": f.base}}})),
        config: Some(json!({"plexar_api_key": "plx_abc"})),
        ..RigOpts::default()
    });
    let pl = r.p.require_provider("plexar-vllm").await.unwrap();
    assert_eq!(r.p.probe_responses_api(&pl).await, Some(true));
    assert_eq!(r.p.probe_responses_api(&pl).await, Some(true));
    assert_eq!(f.count("GET", "/v1/responses"), 1, "cached for 5 minutes");
    assert_eq!(f.last("GET", "/v1/responses").unwrap().headers["authorization"], "Bearer plx_abc");
    // The probe is a GET: a POST would bill a real generation to learn a route exists.
    assert_eq!(f.seen.lock().unwrap()[0].method, "GET");
}

// ---- seams for pty_manager --------------------------------------------------------------------

#[test]
fn resolve_local_base_url_points_claude_at_our_own_shims_with_session_attribution() {
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_DIRECT", "1"), ("PLEXAR_STUDIO_RUST_PORT", "8520")], ..RigOpts::default() });
    assert_eq!(r.p.resolve_local_base_url("lmstudio-local", None).as_deref(), Some("http://127.0.0.1:8520/shim/lmstudio"));
    assert_eq!(r.p.resolve_local_base_url("lmstudio-local", Some("abc-123_X")).as_deref(), Some("http://127.0.0.1:8520/shim/lmstudio/s/abc-123_X"));
    assert_eq!(r.p.resolve_local_base_url("vllm-local", Some("t1")).as_deref(), Some("http://127.0.0.1:8520/shim/vllm/s/t1"));
    // An id that fails the allowlist is NEVER interpolated into the URL.
    for bad in ["../x", "a/b", "a b", "", &"x".repeat(65)] {
        assert_eq!(r.p.resolve_local_base_url("lmstudio-local", Some(bad)).as_deref(), Some("http://127.0.0.1:8520/shim/lmstudio"), "{bad:?}");
    }
    assert_eq!(r.p.resolve_local_base_url("nope", None), None);
}

#[test]
fn resolve_local_urls_follow_a_settings_entered_plexar_address_at_call_time() {
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": "https://rig.example.com/"}}})), ..RigOpts::default() });
    assert_eq!(r.p.resolve_local_base_url("plexar-vllm", Some("t")).as_deref(), Some("https://rig.example.com"));
    // Codex wants the engine's OWN OpenAI surface, never our Anthropic shims.
    assert_eq!(r.p.resolve_local_openai_base_url("plexar-vllm").as_deref(), Some("https://rig.example.com/v1"));
    assert_eq!(r.p.resolve_local_openai_base_url("lmstudio-local").as_deref(), Some("http://127.0.0.1:1234/v1"));
    assert_eq!(r.p.resolve_local_openai_base_url("nope"), None);
}

#[test]
fn resolve_local_auth_token_none_means_none_needed() {
    let r = rig(RigOpts { config: Some(json!({"plexar_api_key": "plx_secret_value"})), ..RigOpts::default() });
    assert_eq!(r.p.resolve_local_auth_token("plexar-vllm").as_deref(), Some("plx_secret_value"));
    assert_eq!(r.p.resolve_local_auth_token("lmstudio-local"), None);
    assert_eq!(r.p.resolve_local_auth_token("nope"), None);
}

// ---- Plexar client (test_plexar_client.py) -------------------------------------------------------

#[test]
fn auth_headers_carry_both_layers_and_a_non_urllib_user_agent() {
    let h = |a: Option<&Auth>| -> HashMap<String, String> { plexar_client::auth_headers(a).into_iter().collect() };
    let none = h(None);
    assert_eq!(none["Accept"], "application/json");
    assert!(none["User-Agent"].starts_with("PlexarStudio/"), "Cloudflare 1010s the stock urllib UA");
    assert!(!none.contains_key("Authorization"));
    let both = h(Some(&Auth { bearer: "plx_b".into(), cf_client_id: "id".into(), cf_client_secret: "sec".into() }));
    assert_eq!(both["Authorization"], "Bearer plx_b");
    assert_eq!((both["CF-Access-Client-Id"].as_str(), both["CF-Access-Client-Secret"].as_str()), ("id", "sec"));
    // Half of a Cloudflare token is malformed, not partial: not sent at all.
    for a in [
        Auth { bearer: "b".into(), cf_client_id: "id".into(), cf_client_secret: "".into() },
        Auth { bearer: "b".into(), cf_client_id: "".into(), cf_client_secret: "sec".into() },
    ] {
        let m = h(Some(&a));
        assert!(!m.contains_key("CF-Access-Client-Id") && !m.contains_key("CF-Access-Client-Secret"));
        assert_eq!(m["Authorization"], "Bearer b");
    }
    // A service token alone is not an identity.
    let cf_only = h(Some(&Auth { bearer: "".into(), cf_client_id: "id".into(), cf_client_secret: "sec".into() }));
    assert!(!cf_only.contains_key("Authorization"));
}

#[test]
fn detail_prose_always_reduces_to_a_sentence() {
    use plexar_client::detail_prose;
    assert_eq!(detail_prose(&json!("plain")).as_deref(), Some("plain"));
    assert_eq!(detail_prose(&json!("")), None);
    assert_eq!(detail_prose(&Value::Null), None);
    // OpenAI-shaped refusals: the sentence is `message`. Handing the object to the
    // browser once blanked Reports.
    assert_eq!(detail_prose(&json!({"message": "bad range", "type": "invalid_request_error", "code": 400})).as_deref(), Some("bad range"));
    assert_eq!(detail_prose(&json!({"detail": "d"})).as_deref(), Some("d"));
    assert_eq!(detail_prose(&json!({"error": "e"})).as_deref(), Some("e"));
    // Nothing parseable is still evidence, stringified like Python's str(dict).
    assert_eq!(detail_prose(&json!({"code": 5})).as_deref(), Some("{'code': 5}"));
    assert_eq!(detail_prose(&json!(42)).as_deref(), Some("42"));
}

#[test]
fn refused_keeps_401_403_and_the_rest_apart() {
    let r401 = plexar_client::refused(401, b"{}");
    assert_eq!(r401["reason"], "unauthorized");
    assert!(r401["detail"].as_str().unwrap().contains("COCKPIT_PLEXAR_KEY"));
    let r403 = plexar_client::refused(403, br#"{"detail":{"message":"This route is outside that scope."}}"#);
    assert_eq!(r403["reason"], "forbidden");
    assert_eq!(r403["detail"], "This route is outside that scope.");
    let r400 = plexar_client::refused(400, br#"{"error":"range too wide"}"#);
    assert_eq!((r400["reason"].as_str().unwrap(), r400["detail"].as_str().unwrap()), ("refused", "range too wide"));
    let r500 = plexar_client::refused(500, b"not json");
    assert_eq!(r500["reason"], "refused");
    assert_eq!(r500["detail"], "Plexar refused the request (HTTP 500).");
    // detail that is falsy falls back to error, as `detail or error` did.
    assert_eq!(plexar_client::refused(400, br#"{"detail":"","error":"from error"}"#)["detail"], "from error");
    assert_eq!(r400["available"], false);
}

fn instance(state: &str) -> Value {
    json!({"id": "m", "plexar": {"state": state, "available": state == "serving", "reason": format!("because {state}"), "action": "act", "eta_seconds": 12, "instance_id": "i1"}})
}

#[test]
fn engine_summary_worst_state_wins_and_serving_is_counted() {
    let s = plexar_client::engine_summary(&json!({"data": [instance("serving"), instance("loading"), instance("degraded")]}));
    assert_eq!(s["total"], 3);
    assert_eq!(s["serving"], 2, "serving and degraded can take a request");
    assert_eq!(s["state"], "loading");
    assert_eq!(s["available"], true);
    assert_eq!(s["reason"], "because loading");
    assert_eq!(s["eta_seconds"], 12);
    let dead = plexar_client::engine_summary(&json!({"data": [instance("failed"), instance("stopped")]}));
    assert_eq!(dead["state"], "failed", "worst across instances");
    assert_eq!(dead["available"], false, "the gateway being up is not the engine being able to serve");
    let none = plexar_client::engine_summary(&json!({"data": []}));
    assert_eq!((none["state"].as_str().unwrap(), none["available"].clone(), none["total"].clone()), ("no_instances", json!(false), json!(0)));
    // Entries without an envelope are counted in `total` only.
    let mixed = plexar_client::engine_summary(&json!({"data": [{"id": "plain"}, instance("serving")]}));
    assert_eq!((mixed["total"].clone(), mixed["serving"].clone()), (json!(2), json!(1)));
    let bad = plexar_client::engine_summary(&json!({"nope": 1}));
    assert_eq!(bad["reason"], "bad_response");
    assert_eq!(bad["available"], false);
}

#[tokio::test]
async fn fetch_status_shapes_instances_and_keeps_the_container_reason_beside_a_null() {
    let f = fake(vec![(
        "GET",
        "/api/status",
        200,
        json!({"bind": "127.0.0.1:8760", "runtime": "docker", "auth_required": true, "version": "1.2", "instances": [
            {"id": "i1", "served_model_name": "qwen", "model_path": "/m", "gpu_uuid": "GPU-1", "image": "img", "started_at": "t",
             "external": true, "container": null, "container_reason": "could not identify", "in_flight": 2, "drift": null,
             "live": {"running": 1}, "state": "serving", "available": true, "reason": null, "action": null, "eta_seconds": null, "since": "s", "extra": "dropped"},
            "not an object"
        ]}),
    )])
    .await;
    let c = reqwest::Client::new();
    let out = plexar_client::fetch_status(&c, &f.base, None).await;
    assert_eq!(out["available"], true);
    assert_eq!(out["bind"], "127.0.0.1:8760");
    assert_eq!(out["auth_required"], true);
    let i = &out["instances"][0];
    assert_eq!(out["instances"].as_array().unwrap().len(), 1);
    assert_eq!(i["container"], Value::Null);
    assert_eq!(i["container_reason"], "could not identify", "a null with no reason cannot be told from 'no container'");
    assert_eq!(i["external"], true);
    assert_eq!(i["state"], "serving");
    assert_eq!(i["since"], "s");
    assert!(i.get("extra").is_none());
}

#[tokio::test]
async fn reads_report_a_refusal_as_a_refusal_never_as_unreachable() {
    let c = reqwest::Client::new();
    for (status, reason) in [(401u16, "unauthorized"), (403, "forbidden"), (400, "refused"), (500, "refused")] {
        let f = fake(vec![("*", "/api/status", status, json!({"detail": {"message": "said no"}}))]).await;
        let out = plexar_client::fetch_status(&c, &f.base, None).await;
        assert_eq!(out["available"], false);
        assert_eq!(out["reason"], reason, "HTTP {status}");
        assert_eq!(out["detail"], "said no");
    }
    // Nothing listening: that is the only unreachable.
    let out = plexar_client::fetch_status(&c, "http://127.0.0.1:1", None).await;
    assert_eq!(out["reason"], "unreachable");
    assert_eq!(out["detail"], "Plexar is not answering on its address.");
    // Answered 200 with the wrong shape / not JSON: bad_response.
    let f = fake(vec![("GET", "/api/status", 200, json!({"no": "instances"}))]).await;
    assert_eq!(plexar_client::fetch_status(&c, &f.base, None).await["reason"], "bad_response");
    let f = fake(vec![("GET", "/api/status", 200, Value::String("<html>".into()))]).await;
    assert_eq!(plexar_client::fetch_status(&c, &f.base, None).await["reason"], "bad_response");
}

#[tokio::test]
async fn fetch_reports_validates_the_range_before_any_network_call() {
    let c = reqwest::Client::new();
    let out = plexar_client::fetch_reports(&c, "http://127.0.0.1:1", "1h", None).await;
    assert_eq!(out["reason"], "bad_range", "1h is a TIMESERIES range, not a summary range");
    assert_eq!(out["detail"], "range must be one of ['lifetime', '24h', '7d', '30d']");
}

#[tokio::test]
async fn fetch_reports_passes_both_sources_through_with_their_labels() {
    let f = fake(vec![(
        "GET",
        "/api/reports/summary",
        200,
        json!({"range": "24h", "generated": "g", "figures": [{"name": "tps", "value": 3, "source": "gateway-requests", "window_exact": true},
              {"name": "kv", "value": null, "source": "vllm-prometheus", "window_exact": false}],
              "sources": {"gateway-requests": {"exact": true}}, "engine_unknown": "prometheus down"}),
    )])
    .await;
    let out = plexar_client::fetch_reports(&reqwest::Client::new(), &f.base, "24h", None).await;
    assert_eq!(out["available"], true);
    assert_eq!(out["figures"][0]["source"], "gateway-requests");
    assert_eq!(out["figures"][1]["window_exact"], false);
    assert_eq!(out["figures"][1]["value"], Value::Null, "a null stays null, never 0");
    assert_eq!(out["engine_unknown"], "prometheus down");
    assert_eq!(f.last("GET", "/api/reports/summary").unwrap().path_query, "/api/reports/summary?range=24h");
    let f = fake(vec![("GET", "/api/reports/summary", 200, json!({"range": "24h"}))]).await;
    assert_eq!(plexar_client::fetch_reports(&reqwest::Client::new(), &f.base, "24h", None).await["reason"], "bad_response");
}

#[tokio::test]
async fn fetch_timeseries_validation_query_and_passthrough() {
    let c = reqwest::Client::new();
    let bad = plexar_client::fetch_timeseries(&c, "http://127.0.0.1:1", "2h", None, None, None).await;
    assert_eq!(bad["reason"], "bad_range");
    assert_eq!(bad["detail"], "range must be one of ['1h', '6h', '24h', '7d', '30d', 'lifetime']");
    let bad = plexar_client::fetch_timeseries(&c, "http://127.0.0.1:1", "1h", Some("2m"), None, None).await;
    assert_eq!(bad["reason"], "bad_bucket");
    assert_eq!(bad["detail"], "bucket must be one of ['1m', '5m', '1h', '6h', '1d']");

    let f = fake(vec![(
        "GET",
        "/api/reports/timeseries",
        200,
        json!({"range": "1h", "bucket": "1m", "bucket_seconds": 60, "generated": "g", "truncated": true,
               "series": {"gateway-requests": {"window_exact": true, "points": [{"requests": 0, "ttft_ms": null}]}}}),
    )])
    .await;
    let out = plexar_client::fetch_timeseries(&c, &f.base, "1h", Some("1m"), Some("inst/1 x"), None).await;
    assert_eq!(out["available"], true);
    assert_eq!(out["truncated"], true, "a retention-clipped series must not be presented as complete");
    assert_eq!(out["series"]["gateway-requests"]["points"][0]["requests"], 0);
    assert_eq!(out["series"]["gateway-requests"]["points"][0]["ttft_ms"], Value::Null, "measured zero beside an unknown null");
    assert_eq!(f.last("GET", "/api/reports/timeseries").unwrap().path_query, "/api/reports/timeseries?range=1h&bucket=1m&instance_id=inst/1%20x");
    // No bucket is invented: Plexar derives it and owns the >720-point rule.
    plexar_client::fetch_timeseries(&c, &f.base, "24h", None, None, None).await;
    assert_eq!(f.last("GET", "/api/reports/timeseries").unwrap().path_query, "/api/reports/timeseries?range=24h");
}

#[tokio::test]
async fn a_plexar_400_on_timeseries_is_a_refusal_not_an_outage() {
    let f = fake(vec![("GET", "/api/reports/timeseries", 400, json!({"detail": {"message": "series would be truncated; pick a wider bucket"}}))]).await;
    let out = plexar_client::fetch_timeseries(&reqwest::Client::new(), &f.base, "30d", Some("1m"), None, None).await;
    assert_eq!(out["reason"], "refused");
    assert_eq!(out["detail"], "series would be truncated; pick a wider bucket");
}

#[tokio::test]
async fn fetch_me_unauthenticated_is_an_answer() {
    let f = fake(vec![("GET", "/api/me", 200, json!({"authenticated": false, "identity": null, "scopes": {"guest": "inference only"}}))]).await;
    let out = plexar_client::fetch_me(&reqwest::Client::new(), &f.base, None).await;
    assert_eq!(out["available"], true);
    assert_eq!(out["authenticated"], false);
    assert_eq!(out["identity"], Value::Null, "not a fabricated anonymous identity");
    assert_eq!(out["scopes"], json!({"guest": "inference only"}), "the server's own prose, verbatim");
    let f = fake(vec![("GET", "/api/me", 200, json!({"identity": {}}))]).await;
    assert_eq!(plexar_client::fetch_me(&reqwest::Client::new(), &f.base, None).await["reason"], "bad_response");
}

#[tokio::test]
async fn control_instance_load_unload_and_its_failure_shapes() {
    let c = reqwest::Client::new();
    let auth = Auth { bearer: "plx_x".into(), ..Auth::default() };
    let f = fake(vec![("POST", "/api/instances/a%20b/load", 200, json!({"state": "loading"}))]).await;
    let ok = plexar_client::control_instance(&c, &f.base, "a b", "load", Some(&auth)).await;
    assert_eq!(ok, json!({"ok": true, "action": "load", "instance_id": "a b", "result": {"state": "loading"}}));
    let seen = f.last("POST", "/api/instances/a%20b/load").unwrap();
    assert_eq!(seen.headers["authorization"], "Bearer plx_x");
    assert_eq!(seen.headers["content-type"], "application/json");
    // A non-object body is `result: null`.
    let f = fake(vec![("POST", "/api/instances/i/unload", 200, json!([1]))]).await;
    assert_eq!(plexar_client::control_instance(&c, &f.base, "i", "unload", None).await["result"], Value::Null);
    // Refusals keep their reason and detail; they never raise.
    let f = fake(vec![("POST", "/api/instances/i/load", 403, json!({"detail": "scope"}))]).await;
    assert_eq!(plexar_client::control_instance(&c, &f.base, "i", "load", None).await, json!({"ok": false, "reason": "forbidden", "detail": "scope"}));
    assert_eq!(plexar_client::control_instance(&c, "http://127.0.0.1:1", "i", "load", None).await["reason"], "unreachable");
    // DELETE (and anything else) is NEVER sent.
    let bad = plexar_client::control_instance(&c, "http://127.0.0.1:1", "i", "delete", None).await;
    assert_eq!(bad, json!({"ok": false, "reason": "bad_action", "detail": "unknown action 'delete'"}));
    assert_eq!(plexar_client::CONTROL_ACTIONS, ["load", "unload"]);
}

#[tokio::test]
async fn fetch_gpus_passes_plexars_own_availability_envelope() {
    let c = reqwest::Client::new();
    let f = fake(vec![("GET", "/api/planner/gpus", 200, json!({"available": false, "reason": "nvidia-smi missing"}))]).await;
    let out = plexar_client::fetch_gpus(&c, &f.base, None).await;
    assert_eq!((out["reason"].as_str().unwrap(), out["detail"].as_str().unwrap()), ("unavailable", "nvidia-smi missing"));
    let f = fake(vec![("GET", "/api/planner/gpus", 200, json!({"gpus": [{"name": "3090", "vram_total": 24}]}))]).await;
    let out = plexar_client::fetch_gpus(&c, &f.base, None).await;
    assert_eq!(out["available"], true);
    assert_eq!(out["gpus"][0]["name"], "3090");
    let f = fake(vec![("GET", "/api/planner/gpus", 200, json!([1]))]).await;
    assert_eq!(plexar_client::fetch_gpus(&c, &f.base, None).await["reason"], "bad_response");
}

// ---- model normalisation ---------------------------------------------------------------------------

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}
use serde_json::Map;

#[test]
fn vllm_entries_are_loaded_by_definition_and_mirror_the_window() {
    let out = models::normalize_vllm_model(&obj(json!({"id": "qwen-awq", "root": "/models/Qwen3-AWQ", "max_model_len": 49152})));
    assert_eq!(out["state"], "loaded");
    assert_eq!(out["max_context_length"], 49152);
    assert_eq!(out["loaded_context_length"], 49152);
    assert_eq!(out["container_path"], "/models/Qwen3-AWQ");
    assert_eq!(out["quantization"], "awq");
    // A genuine value already present is never overwritten.
    let out = models::normalize_vllm_model(&obj(json!({"id": "m", "state": "x", "max_model_len": 10, "max_context_length": 99, "quantization": "fp8"})));
    assert_eq!((out["state"].clone(), out["max_context_length"].clone(), out["quantization"].clone()), (json!("x"), json!(99), json!("fp8")));
    assert_eq!(out["container_path"], Value::Null);
}

#[test]
fn plexar_entries_map_serving_and_degraded_to_loaded_and_nothing_else() {
    for (state, mapped) in [("serving", "loaded"), ("degraded", "loaded"), ("loading", "loading"), ("stopped", "stopped"), ("failed", "failed"), ("down", "down")] {
        let out = models::normalize_plexar_model(&obj(json!({"id": "q", "plexar": {"state": state, "reason": "r", "eta_seconds": 5, "instance_id": "i9"}})));
        assert_eq!(out["state"], mapped, "{state}");
        assert_eq!(out["reason"], "r");
        assert_eq!(out["eta_seconds"], 5);
        assert_eq!(out["instance_id"], "i9");
    }
}

#[test]
fn plexar_published_window_is_no_longer_dropped() {
    // Measured 2026-09-22: the rig publishes 131072 and the route reported null,
    // so Codex displayed 72.6K/258.4K, roughly twice the real window.
    let out = models::normalize_plexar_model(&obj(json!({"id": "Qwen/Qwen4-35B-A3B", "max_model_len": 131072, "plexar": {"state": "serving"}})));
    assert_eq!(out["max_context_length"], 131072);
    assert_eq!(out["loaded_context_length"], 131072);
    let out = models::normalize_plexar_model(&obj(json!({"id": "m", "max_model_len": 5, "loaded_context_length": 4})));
    assert_eq!(out["loaded_context_length"], 4, "never overwrite a real value");
}

#[test]
fn only_an_explicit_non_llm_kind_is_dropped() {
    assert!(!models::is_plexar_non_llm(&json!({"id": "a", "plexar": {"state": "serving"}})), "absent kind is an LLM");
    assert!(!models::is_plexar_non_llm(&json!({"id": "a", "plexar": {"kind": "llm"}})));
    assert!(models::is_plexar_non_llm(&json!({"id": "plexar-signal", "plexar": {"kind": "classifier"}})));
    assert!(!models::is_plexar_non_llm(&json!("not a dict")));
}

#[test]
fn loaded_count_reads_all_three_catalog_dialects() {
    // LM Studio: lists models it COULD load.
    assert_eq!(models::loaded_count(&json!({"data": [{"state": "loaded"}, {"state": "not-loaded"}, {"state": "loaded"}]})), 2);
    // Plexar: only serving/degraded can take a request.
    assert_eq!(models::loaded_count(&json!({"data": [{"plexar": {"state": "serving"}}, {"plexar": {"state": "degraded"}}, {"plexar": {"state": "loading"}}, {"plexar": {"state": "failed"}}]})), 2);
    // Plain OpenAI (vLLM direct): listed means served; 0 here would call a serving engine broken.
    assert_eq!(models::loaded_count(&json!({"data": [{"id": "a"}, {"id": "b"}]})), 2);
    assert_eq!(models::loaded_count(&json!({"data": []})), 0);
    assert_eq!(models::loaded_count(&json!({})), 0);
    assert_eq!(models::loaded_count(&json!([1])), 0);
}

#[test]
fn quantization_is_sniffed_from_names() {
    assert_eq!(models::sniff_quantization("Qwen3-Coder-AWQ").as_deref(), Some("awq"));
    assert_eq!(models::sniff_quantization("llama-Q4_K_M").as_deref(), Some("q4"));
    assert_eq!(models::sniff_quantization("plain"), None);
}

#[test]
fn models_dir_path_derivation_for_windows_and_wsl() {
    assert_eq!(models::derive_models_dir_paths("/home/u/models", false, None), ("/home/u/models".into(), "/home/u/models".into()));
    assert_eq!(models::derive_models_dir_paths("/home/u/models", true, Some("Ubuntu")), ("/home/u/models".into(), "\\\\wsl$\\Ubuntu\\home\\u\\models".into()));
    assert_eq!(models::derive_models_dir_paths("/home/u/models", true, None), ("/home/u/models".into(), "".into()));
    assert_eq!(models::derive_models_dir_paths("C:\\Models\\sub", true, None), ("/mnt/c/Models/sub".into(), "C:\\Models\\sub".into()));
}

#[test]
fn models_dir_validation_rules() {
    let d = tempfile::tempdir().unwrap();
    let ok = d.path().display().to_string();
    let v = models::validate_models_dir(&json!(ok), cfg!(windows), None).unwrap();
    assert!(!v.scan_path.is_empty());
    for (raw, msg) in [
        (json!(""), "path must be a non-empty string"),
        (json!(5), "path must be a non-empty string"),
        (Value::Null, "path must be a non-empty string"),
        (json!("a\u{0}b"), "path must not contain a NUL byte"),
        (json!("x".repeat(5000)), "path must be at most 4096 characters"),
    ] {
        assert_eq!(models::validate_models_dir(&raw, false, None).unwrap_err(), msg);
    }
    assert_eq!(models::validate_models_dir(&json!("relative/dir"), false, None).unwrap_err(), "path must be absolute");
    assert_eq!(models::validate_models_dir(&json!("relative\\dir"), true, None).unwrap_err(), "path must be absolute");
    let missing = d.path().join("nope").display().to_string();
    assert_eq!(models::validate_models_dir(&json!(missing), cfg!(windows), None).unwrap_err(), "path does not exist or is not a directory");
    // A WSL-style path whose distro is undetectable is ACCEPTED unverified: the mount may still be valid.
    let v = models::validate_models_dir(&json!("/home/u/models"), true, None).unwrap();
    assert_eq!((v.mount_path.as_str(), v.scan_path.as_str()), ("/home/u/models", ""));
}

#[test]
fn models_dir_scan_lists_subdirectories_as_container_paths() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("Qwen3-AWQ")).unwrap();
    std::fs::create_dir(d.path().join("plain")).unwrap();
    std::fs::write(d.path().join("a-file.txt"), "x").unwrap();
    let rows = models::scan_models_dir(&d.path().display().to_string());
    assert_eq!(rows.len(), 2, "files are not models");
    assert_eq!(rows[0]["id"], "/models/Qwen3-AWQ");
    assert_eq!(rows[0]["container_path"], "/models/Qwen3-AWQ", "what a vLLM --model restart needs");
    assert_eq!(rows[0]["name"], "Qwen3-AWQ");
    assert_eq!(rows[0]["state"], "available");
    assert_eq!(rows[0]["quantization"], "awq");
    assert!(rows[0]["host_path"].as_str().unwrap().ends_with("Qwen3-AWQ"));
    assert_eq!(models::scan_models_dir("").len(), 0);
    assert_eq!(models::scan_models_dir("/no/such/dir/anywhere").len(), 0);
}

#[test]
fn persisted_models_dir_is_revalidated_at_startup() {
    let models_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("vllm-models-dir.json"), json!({"path": models_dir.path().display().to_string()}).to_string()).unwrap();
    let keys = KeyResolver::new(Arc::new(SettingsStore::new(dir.path()))).with_env(env_of(&[]));
    let p = Providers::with_options(keys, dir.path().to_path_buf(), Options { windows: Some(cfg!(windows)), wsl_distro: Some(None), ..Options::default() });
    let v = p.vllm.lock().unwrap();
    assert_eq!(v.models_dir_raw, models_dir.path().display().to_string());
    assert!(!v.models_dir_scan.is_empty());
    drop(v);
    // A stale path (the directory is gone) must not be silently trusted.
    drop(models_dir);
    let keys = KeyResolver::new(Arc::new(SettingsStore::new(dir.path()))).with_env(env_of(&[]));
    let p = Providers::with_options(keys, dir.path().to_path_buf(), Options { windows: Some(cfg!(windows)), wsl_distro: Some(None), ..Options::default() });
    assert_eq!(p.vllm.lock().unwrap().models_dir_raw, "");
}

// ---- metrics adapter (test_vllm_metrics.py) ----------------------------------------------------------

const SCRAPE: &str = r#"# HELP vllm:request_success_total x
# TYPE vllm:request_success_total counter
vllm:request_success_total{model_name="qwen3-coder-30b-awq",finished_reason="stop"} 10.0
vllm:request_success_total{model_name="qwen3-coder-30b-awq",finished_reason="length"} 2.0
vllm:prompt_tokens_total{model_name="qwen3-coder-30b-awq"} 15000.0
vllm:generation_tokens_total{model_name="qwen3-coder-30b-awq"} 600.0
vllm:e2e_request_latency_seconds_sum{model_name="m"} 50.0
vllm:e2e_request_latency_seconds_count{model_name="m"} 12.0
vllm:e2e_request_latency_seconds_bucket{le="1.0",model_name="m"} 4.0
vllm:e2e_request_latency_seconds_bucket{le="2.0",model_name="m"} 10.0
vllm:e2e_request_latency_seconds_bucket{le="+Inf",model_name="m"} 12.0
vllm:time_per_output_token_seconds_sum{model_name="m"} 6.0
vllm:time_per_output_token_seconds_count{model_name="m"} 540.0
vllm:time_to_first_token_seconds_bucket{le="0.1",model_name="m"} 6.0
vllm:time_to_first_token_seconds_bucket{le="1.0",model_name="m"} 12.0
vllm:time_to_first_token_seconds_bucket{le="+Inf",model_name="m"} 12.0
vllm:num_requests_running{model_name="m"} 1.0
vllm:num_requests_waiting{model_name="m"} 3.0
vllm:kv_cache_usage_perc{model_name="m"} 0.8234
vllm:cache_config_info{kv_cache_size_tokens="120000",kv_cache_max_concurrency="2.45",x="a,b"} 1.0
vllm:request_prompt_tokens_sum{model_name="m"} 15000.0
vllm:request_prompt_tokens_count{model_name="m"} 12.0
vllm:request_prompt_tokens_bucket{le="1000.0",model_name="m"} 2.0
vllm:request_prompt_tokens_bucket{le="2000.0",model_name="m"} 12.0
vllm:request_prompt_tokens_bucket{le="+Inf",model_name="m"} 12.0
vllm:request_generation_tokens_sum{model_name="m"} 600.0
vllm:request_generation_tokens_count{model_name="m"} 12.0
"#;

#[test]
fn prometheus_parser_respects_quotes_and_skips_junk() {
    let s = metrics::parse_prometheus("# c\n\nfoo{a=\"x,y\",b=\"2\"} 3.5\nbar 7\nbad line here\nbaz{q=\"1\"} notanumber\nqux{} 1e3 123456\n");
    assert_eq!(s["foo"][0].0["a"], "x,y", "a comma inside a quoted value does not split");
    assert_eq!(s["foo"][0].0["b"], "2");
    assert_eq!(s["foo"][0].1, 3.5);
    assert_eq!(s["bar"][0].1, 7.0);
    assert!(!s.contains_key("baz"), "malformed values are skipped, not raised");
    assert_eq!(s["qux"][0].1, 1000.0, "a trailing timestamp is ignored");
}

#[test]
fn histogram_quantile_interpolates_and_is_none_when_empty() {
    let s = metrics::parse_prometheus(SCRAPE);
    // 12 observations; p50 target 6 falls in (1.0, 2.0]: 1.0 + (6-4)/(10-4) = 1.3333
    let p50 = metrics::hist_quantile(&s, "vllm:e2e_request_latency_seconds", 0.5).unwrap();
    assert!((p50 - 1.3333333).abs() < 1e-6, "{p50}");
    // p95 lands in the +Inf bucket: the previous finite bound is the floor.
    assert_eq!(metrics::hist_quantile(&s, "vllm:e2e_request_latency_seconds", 0.95), Some(2.0));
    assert_eq!(metrics::hist_quantile(&s, "vllm:missing", 0.5), None);
}

#[test]
fn vllm_text_is_reshaped_into_the_metrics_contract() {
    let m = metrics::vllm_metrics_from_text(SCRAPE, "lifetime");
    assert_eq!(m["runs_total"], 12);
    assert_eq!(m["prompts_total"], 12);
    assert_eq!(m["tokens_total"], json!({"prompt": 15000, "completion": 600}));
    assert_eq!(m["served_model"], "qwen3-coder-30b-awq");
    assert_eq!(m["source"], "vllm-prometheus");
    assert_eq!(m["window_exact"], true);
    assert_eq!(m["persisted"], false);
    assert_eq!(m["tokens_per_sec"]["avg"], 12.0, "600 / 50");
    assert_eq!(m["decode_tokens_per_sec"]["avg"], 90.0, "540 / 6 (the older histogram name is accepted)");
    assert_eq!(m["engine"]["running"], 1);
    assert_eq!(m["engine"]["waiting"], 3);
    assert_eq!(m["engine"]["kv_cache_pct"], 82.3);
    assert_eq!(m["engine"]["kv_cache_tokens"], 120000);
    assert_eq!(m["engine"]["max_concurrency"], 2.45);
    assert_eq!(m["context"]["in"]["avg"], 1250);
    assert_eq!(m["context"]["out"]["avg"], 50);
    assert_eq!(m["context"]["model_max"], Value::Null, "filled by the caller from /v1/models");
    assert_eq!(m["ttft_ms"]["p50"], 100.0);
    assert_eq!(m["by_session"], json!([]));
    assert_eq!(metrics::vllm_metrics_from_text(SCRAPE, "24h")["window_exact"], false, "cumulative since start: only lifetime is exact");
    // An empty scrape is all-zero counters and null latencies, never a crash.
    let empty = metrics::vllm_metrics_from_text("", "lifetime");
    assert_eq!(empty["runs_total"], 0);
    assert_eq!(empty["tokens_per_sec"]["avg"], Value::Null);
    assert_eq!(empty["engine"]["kv_cache_pct"], Value::Null);
}

#[test]
fn effective_counters_survive_a_restart_even_before_the_sampler_banks_it() {
    let rollup = json!({"carried": {"runs": 100, "prompt": 1000, "completion": 500}, "last_raw": {"runs": 7, "prompt": 70, "completion": 35}});
    // Normal growth: raw + carried.
    assert_eq!(metrics::vllm_effective([9, 90, 45], &rollup), [109, 1090, 545]);
    // Counter dropped (restart) but not yet banked: add the pre-reset total so the number never dips.
    assert_eq!(metrics::vllm_effective([1, 10, 5], &rollup), [1 + 100 + 7, 10 + 1000 + 70, 5 + 500 + 35]);
    // No history at all.
    assert_eq!(metrics::vllm_effective([3, 4, 5], &json!({"carried": {"runs": 0, "prompt": 0, "completion": 0}, "last_raw": null})), [3, 4, 5]);
}

#[test]
fn record_sample_banks_pre_restart_totals_and_appends_a_dataset_line() {
    let r = plain_rig();
    let m = |runs: i64, p: i64, c: i64| json!({"runs_total": runs, "tokens_total": {"prompt": p, "completion": c}, "tokens_per_sec": {"avg": 1.5}, "decode_tokens_per_sec": {"avg": 9.0}});
    r.p.record_vllm_sample(&m(10, 100, 50));
    let after = r.p.record_vllm_sample(&m(14, 140, 70));
    assert_eq!(after["carried"], json!({"runs": 0, "prompt": 0, "completion": 0}), "no reset yet");
    // Container restarted: counters dropped. The last-seen totals are banked.
    let after = r.p.record_vllm_sample(&m(2, 20, 10));
    assert_eq!(after["carried"], json!({"runs": 14, "prompt": 140, "completion": 70}));
    assert_eq!(after["last_raw"], json!({"runs": 2, "prompt": 20, "completion": 10}));
    let log = std::fs::read_to_string(r.dir.path().join("vllm-metrics.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 3);
    let line: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!((line["runs"].clone(), line["prompt_tokens"].clone(), line["tps_avg"].clone()), (json!(10), json!(100), json!(1.5)));
    // The read-side overlay: live 5 on top of the banked 14.
    let overlay = metrics::vllm_apply_persistence(&m(5, 50, 25), &after);
    assert_eq!(overlay["runs_total"], 19);
    assert_eq!(overlay["persisted"], true);
    assert_eq!(overlay["live_session"]["runs"], 5);
}

#[test]
fn offline_snapshot_needs_history_and_is_marked_stale() {
    assert!(metrics::offline_snapshot_from(&json!({"carried": {"runs": 0, "prompt": 0, "completion": 0}, "last_raw": null})).is_none());
    let s = metrics::offline_snapshot_from(&json!({"carried": {"runs": 5, "prompt": 50, "completion": 25}, "last_raw": {"runs": 2, "prompt": 20, "completion": 10}})).unwrap();
    assert_eq!(s["stale"], true);
    assert_eq!(s["reachable"], true);
    assert_eq!(s["source"], "vllm-persisted");
    assert_eq!(s["runs_total"], 7, "offline: the banked total plus the last-seen live total (raw 0 < last_raw is a visible reset)");
    assert_eq!(s["tokens_total"], json!({"prompt": 70, "completion": 35}));
}

// ---- prometheus exporter (test_prometheus_export.py) --------------------------------------------------

fn pv(id: &str, kind: &str) -> Provider {
    Provider { id: id.into(), label: id.into(), kind: kind.into(), scope: "local".into(), broker_url: String::new(), management_url: String::new(), auth: Auth::default(), capabilities: vec![] }
}

#[test]
fn render_prometheus_shape_and_labels() {
    let vllm = json!({
        "reachable": true, "runs_total": 1459, "tokens_total": {"prompt": 15000, "completion": 687},
        "tokens_per_sec": {"avg": 11.4}, "decode_tokens_per_sec": {"avg": 90.0},
        "ttft_ms": {"p50": 100, "p95": 900}, "run_time_ms": {"p50": 1000, "p95": 2000},
        "engine": {"running": 1, "waiting": 9, "kv_cache_pct": 82.0},
        "context": {"in": {"avg": 16000, "p95": 20000}, "out": {"avg": 100, "p95": 460}},
    });
    let broker = json!({"reachable": true, "runs_total": 5, "tokens_total": {"prompt": 100, "completion": 50}});
    let pairs = vec![
        (pv("vllm-local", "vllm"), json!({"up": true, "metrics": vllm, "model_max": 49152})),
        (pv("lmstudio-local", "lmstudio"), json!({"up": true, "metrics": broker})),
    ];
    let text = metrics::render_prometheus(&pairs);
    assert_eq!(text.matches("# TYPE cockpit_provider_runs_total gauge").count(), 1, "HELP/TYPE once per metric");
    assert!(text.contains("cockpit_provider_runs_total{provider=\"vllm-local\",kind=\"vllm\"} 1459.0"));
    assert!(text.contains("cockpit_provider_runs_total{provider=\"lmstudio-local\",kind=\"lmstudio\"} 5.0"));
    assert!(text.contains("cockpit_provider_ttft_p50_seconds{provider=\"vllm-local\",kind=\"vllm\"} 0.1"), "ms -> seconds");
    assert!(text.contains("cockpit_provider_waiting{provider=\"vllm-local\",kind=\"vllm\"} 9.0"));
    assert!(text.contains("cockpit_provider_kv_cache_pct{provider=\"vllm-local\",kind=\"vllm\"} 82.0"));
    // `queue_depth` came from the lane broker and is NOT emitted; an alias of
    // `waiting` under the retired name would be a different measurement.
    assert!(!text.contains("cockpit_provider_queue_depth"));
    assert!(text.contains("cockpit_provider_req_prompt_tokens_avg{provider=\"vllm-local\",kind=\"vllm\"} 16000.0"));
    assert!(text.contains("cockpit_provider_model_max_tokens{provider=\"vllm-local\",kind=\"vllm\"} 49152.0"));
    assert!(text.ends_with('\n'));
}

#[test]
fn render_prometheus_skips_nulls_and_marks_a_down_provider_zero() {
    let pairs = vec![
        (pv("down", "vllm"), json!({"up": false, "metrics": null})),
        (pv("partial", "vllm"), json!({"up": true, "metrics": {"runs_total": 3, "tokens_per_sec": {"avg": null, "current": 2.5}, "engine": {"running": null}}})),
        (pv("unreachable", "vllm"), json!({"up": false, "metrics": {"reachable": false, "runs_total": 99}})),
    ];
    let t = metrics::render_prometheus(&pairs);
    assert!(t.contains("cockpit_provider_up{provider=\"down\",kind=\"vllm\"} 0.0"));
    assert!(t.contains("cockpit_provider_up{provider=\"partial\",kind=\"vllm\"} 1.0"));
    assert!(t.contains("cockpit_provider_tps{provider=\"partial\",kind=\"vllm\"} 2.5"), "avg null falls back to current");
    assert!(!t.contains("cockpit_provider_running{provider=\"partial\""), "null is skipped, never a misleading zero");
    assert!(!t.contains("provider=\"unreachable\",kind=\"vllm\"} 99"), "reachable:false metrics are not exported");
}

#[test]
fn render_prometheus_strips_label_breaking_characters() {
    let t = metrics::render_prometheus(&[(pv("a\"b\\c", "k\"d"), json!({"up": true, "metrics": null}))]);
    assert!(t.contains("provider=\"abc\",kind=\"kd\""));
}

// ---- fleet history (test_fleet_history.py) -------------------------------------------------------------

#[test]
fn fleet_record_flattens_a_snapshot_and_converts_ms_to_seconds() {
    let snap = json!({"up": true, "metrics": {
        "runs_total": 9, "tokens_per_sec": {"avg": null, "current": 4.0}, "decode_tokens_per_sec": {"avg": 80.5},
        "ttft_ms": {"p95": 1234.0}, "run_time_ms": {"p95": 60000}, "engine": {"running": 1, "waiting": 2, "kv_cache_pct": 50.0},
        "context": {"in": {"p95": 900}, "out": {"p95": 100}}}});
    let r = metrics::fleet_record(&pv("vllm-local", "vllm"), &snap, 1000);
    assert_eq!(r["ts"], 1000);
    assert_eq!(r["provider"], "vllm-local");
    assert_eq!(r["kind"], "vllm");
    assert_eq!(r["up"], true);
    assert_eq!(r["tps"], 4.0, "avg null falls back to current");
    assert_eq!(r["decode"], 80.5);
    assert_eq!(r["ttft_p95"], 1.234);
    assert_eq!(r["run_time_p95"], 60.0);
    assert_eq!((r["prompt_p95"].clone(), r["completion_p95"].clone(), r["kv"].clone()), (json!(900), json!(100), json!(50.0)));
    // An unreachable provider records `up` and nulls, nothing invented.
    let down = metrics::fleet_record(&pv("x", "k"), &json!({"up": false, "metrics": {"reachable": false, "runs_total": 5}}), 5);
    assert_eq!((down["up"].clone(), down["runs"].clone(), down["tps"].clone()), (json!(false), Value::Null, Value::Null));
}

#[test]
fn fleet_append_then_query_filters_window_provider_and_downsamples() {
    let r = plain_rig();
    let now = metrics::unix_now() as i64;
    let mut recs = vec![];
    for i in 0..500 {
        recs.push(json!({"ts": now - 100 + i / 10, "provider": "a", "kind": "vllm", "tps": i as f64}));
    }
    recs.push(json!({"ts": now - 10, "provider": "b", "kind": "lmstudio", "tps": 1.0}));
    recs.push(json!({"ts": now - 90000, "provider": "a", "kind": "vllm", "tps": 7.0})); // outside 24h
    recs.push(json!({"ts": now - 5, "provider": "a", "kind": "vllm", "tps": null}));   // not numeric: skipped
    r.p.append_fleet_samples(&recs);
    let path = r.p.fleet_log_path();
    let all = metrics::query_fleet_history(&path, "tps", "all", 86400, 240);
    assert_eq!(all.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    assert!(all[0].2.len() <= 240, "downsampled to at most 240 points");
    assert!(all[0].2.len() > 100, "by striding, not truncation: {}", all[0].2.len());
    assert!(!all[0].2.iter().any(|p| p[1] == json!(7.0)), "outside the window");
    assert_eq!(all[1].1, "lmstudio");
    let only_b = metrics::query_fleet_history(&path, "tps", "b", 86400, 240);
    assert_eq!(only_b.len(), 1);
    assert_eq!(metrics::query_fleet_history(&path, "tps", "nobody", 86400, 240).len(), 0);
    assert_eq!(metrics::query_fleet_history(&r.dir.path().join("nope.jsonl"), "tps", "all", 86400, 240).len(), 0);
}

#[test]
fn fleet_trim_drops_old_lines_but_only_once_per_interval() {
    let r = plain_rig();
    let now = metrics::unix_now() as i64;
    let old = json!({"ts": now - 46 * 86400, "provider": "a", "tps": 1});
    let fresh = json!({"ts": now, "provider": "a", "tps": 2});
    std::fs::write(r.p.fleet_log_path(), format!("{old}\n{fresh}\n")).unwrap();
    r.p.trim_fleet_log();
    let text = std::fs::read_to_string(r.p.fleet_log_path()).unwrap();
    assert_eq!(text.lines().count(), 1, "older than the 45-day retention is dropped");
    assert!(text.contains("\"tps\":2"));
    // Measured 2026-11-25: a pass on every 60 s tick rewrote 31 MB each time.
    std::fs::write(r.p.fleet_log_path(), format!("{old}\n{fresh}\n")).unwrap();
    r.p.trim_fleet_log();
    assert_eq!(std::fs::read_to_string(r.p.fleet_log_path()).unwrap().lines().count(), 2, "second pass inside the hour is skipped");
}

#[test]
fn fleet_log_hard_caps_lines() {
    let r = plain_rig();
    let now = metrics::unix_now() as i64;
    let line = json!({"ts": now, "provider": "a", "tps": 1}).to_string();
    let body: String = std::iter::repeat_n(format!("{line}\n"), metrics::FLEET_MAX_LINES + 5).collect();
    std::fs::write(r.p.fleet_log_path(), body).unwrap();
    r.p.trim_fleet_log();
    assert_eq!(std::fs::read_to_string(r.p.fleet_log_path()).unwrap().lines().count(), metrics::FLEET_MAX_LINES);
}

// ---- managed vLLM (test_managed_vllm.py) -------------------------------------------------------------------

#[test]
fn docker_argv_windows_is_one_wsl_shell_string_and_posix_is_separate_args() {
    let env = vec![("COCKPIT_VLLM_GPU_UUID", "GPU-abc"), ("COCKPIT_VLLM_MODELS_DIR", "/home/u/models"), ("COCKPIT_VLLM_PORT", "8123")];
    let win = rig(RigOpts { env: env.clone(), options: Options { windows: Some(true), wsl_distro: Some(None), ..Options::default() }, ..RigOpts::default() });
    let argv = win.p.docker_argv("run");
    assert_eq!(&argv[..4], ["wsl", "-e", "bash", "-lc"]);
    assert_eq!(argv.len(), 5);
    assert_eq!(
        argv[4],
        "docker run -d --rm --name cockpit-vllm --ipc=host -p 8123:8001 --gpus \"device=GPU-abc\" -e CUDA_DEVICE_ORDER=PCI_BUS_ID -e CUDA_VISIBLE_DEVICES=GPU-abc \
-v /home/u/models:/models vllm/vllm-openai:latest --model /models/Qwen3-Coder-30B-A3B-AWQ --served-model-name qwen3-coder-30b-awq --quantization awq_marlin --dtype half \
--enable-auto-tool-choice --tool-call-parser qwen3_coder --max-model-len 49152 --gpu-memory-utilization 0.90 --max-num-seqs 2 --port 8001"
    );
    assert_eq!(win.p.docker_argv("rm"), vec!["wsl", "-e", "bash", "-lc", "docker rm -f cockpit-vllm"]);

    let posix = rig(RigOpts { env, ..RigOpts::default() });
    let a = posix.p.docker_argv("run");
    assert_eq!(a[0], "docker");
    let i = a.iter().position(|x| x == "--gpus").unwrap();
    assert_eq!(a[i + 1], "device=GPU-abc", "docker needs separate argv elements off Windows");
    assert!(a.windows(2).any(|w| w == ["-v", "/home/u/models:/models"]));
    assert_eq!(posix.p.docker_argv("rm"), vec!["docker", "rm", "-f", "cockpit-vllm"]);
    // No GPU pin, no models dir: neither flag appears.
    let bare = plain_rig().p.docker_argv("run");
    assert!(bare.windows(2).any(|w| w == ["--gpus", "all"]));
    assert!(!bare.iter().any(|x| x == "-v" || x == "CUDA_VISIBLE_DEVICES"));
}

#[tokio::test]
async fn managed_vllm_is_opt_in_and_launches_exactly_once() {
    let (runner, log) = recording_runner(0);
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_PORT", "1")], options: Options { runner: Some(runner.clone()), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert!(!r.p.start_managed_vllm().await, "off by default");
    assert!(log.lock().unwrap().is_empty());

    let (runner, log) = recording_runner(0);
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1"), ("COCKPIT_VLLM_PORT", "1")], options: Options { runner: Some(runner), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert!(r.p.start_managed_vllm().await);
    assert!(r.p.start_managed_vllm().await, "already started: still true");
    assert_eq!(log.lock().unwrap().len(), 1, "launched ONCE");
    assert_eq!(log.lock().unwrap()[0][..3], ["docker", "run", "-d"]);
    assert!(!r.p.vllm.lock().unwrap().external);
    assert!(r.p.is_managed());
    // Stop removes only OUR container, and only because we started one.
    r.p.stop_managed_vllm().await;
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(log.lock().unwrap()[1], vec!["docker", "rm", "-f", "cockpit-vllm"]);
    r.p.stop_managed_vllm().await;
    assert_eq!(log.lock().unwrap().len(), 2, "stop is a no-op when nothing was started");
}

#[tokio::test]
async fn an_external_vllm_already_answering_is_never_launched_over_or_stopped() {
    let f = fake(vec![("GET", "/v1/models", 200, json!({"data": []}))]).await;
    let (runner, log) = recording_runner(0);
    let port = f.port.to_string();
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1"), ("COCKPIT_VLLM_PORT", &port)], options: Options { runner: Some(runner), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert!(caps(&r.p, "vllm-local").contains(&"model-control".to_string()), "before the probe, intent says model-control");
    assert!(!r.p.start_managed_vllm().await);
    assert!(log.lock().unwrap().is_empty(), "the double-bind guard overrides the config");
    assert!(r.p.vllm.lock().unwrap().external);
    assert!(!r.p.is_managed());
    assert!(!caps(&r.p, "vllm-local").contains(&"model-control".to_string()), "the UI must not offer a restart we are not entitled to perform");
    r.p.stop_managed_vllm().await;
    assert!(log.lock().unwrap().is_empty(), "never stops a container it did not launch");
}

#[tokio::test]
async fn a_failed_docker_launch_is_logged_not_fatal() {
    let runner: Runner = Arc::new(|_| Box::pin(async { Err("docker is not installed".to_string()) }));
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1"), ("COCKPIT_VLLM_PORT", "1")], options: Options { runner: Some(runner), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert!(!r.p.start_managed_vllm().await, "best-effort: never blocks startup");
    assert!(!r.p.vllm.lock().unwrap().proc_started);
}

#[test]
fn restart_model_regex_blocks_shell_metacharacters() {
    for ok in ["/models/Qwen3-AWQ", "qwen:7b", "a.b_c-d/e", &"x".repeat(256)] {
        assert!(managed::model_re().is_match(ok), "{ok}");
    }
    for bad in ["", "a b", "a;rm -rf /", "$(x)", "a`b`", "a|b", "a&b", "a\nb", "a\"b", &"x".repeat(257)] {
        assert!(!managed::model_re().is_match(bad), "{bad:?}");
    }
    assert!(managed::local_model_id_re().is_match("lmstudio-community/Qwen@v1"));
    assert!(!managed::local_model_id_re().is_match("-leading-dash"));
    assert!(!managed::local_model_id_re().is_match("a\n"));
}
