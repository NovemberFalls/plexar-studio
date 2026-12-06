//! HTTP-level tests for every provider route: gate order, the three-state
//! `/models` contract, health, scope narrowing, model control (409 on ambiguity),
//! the endpoint SSRF allowlist, metrics, TSDB, history and the origin guard. Port
//! of `test_local_broker`, `test_models_auth_states`, `test_plexar_provider`,
//! `test_plexar_scope_caps`, `test_model_control`, `test_provider_endpoint`,
//! `test_vllm_metrics`, `test_tsdb_proxy`, `test_fleet_history`, `test_vllm_models_dir`.
//! Plus ONE ignored live read against the real Plexar gateway.

use super::tests::{env_of, fake, plain_rig, recording_runner, rig, Fake, RigOpts};
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

struct Http {
    status: StatusCode,
    body: Value,
    text: String,
    content_type: String,
}

async fn send(app: &Router, method: &str, uri: &str, body: Option<&str>, origin: Option<&str>) -> Http {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let req = match body {
        Some(s) => b.header("content-type", "application/json").body(Body::from(s.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Http { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text, content_type }
}

async fn get(app: &Router, uri: &str) -> (u16, Value) {
    let r = send(app, "GET", uri, None, None).await;
    (r.status.as_u16(), r.body)
}

async fn post(app: &Router, uri: &str, body: Option<&str>) -> (u16, Value) {
    let r = send(app, "POST", uri, body, None).await;
    (r.status.as_u16(), r.body)
}

/// A Plexar rig whose gateway is `f` (settings + the plexar key in config.json).
fn plexar_rig(f: &Fake, key: Option<&str>) -> (super::tests::Rig, Router) {
    let r = rig(RigOpts {
        settings: Some(json!({"providers": {"plexar": {"base_url": f.base}}})),
        config: key.map(|k| json!({"plexar_api_key": k})),
        ..RigOpts::default()
    });
    let app = router(r.p.clone());
    (r, app)
}

fn catalog(entries: Vec<Value>) -> Value {
    json!({"object": "list", "data": entries})
}

fn plexar_entry(id: &str, state: &str, instance: &str) -> Value {
    json!({"id": id, "object": "model", "max_model_len": 131072,
           "plexar": {"state": state, "available": state == "serving", "reason": null, "eta_seconds": null, "instance_id": instance}})
}

// ---- /api/local/providers -------------------------------------------------------------

#[tokio::test]
async fn providers_list_shape_never_carries_urls_or_credentials() {
    let lm = fake(vec![("GET", "/v1/responses", 404, json!({}))]).await;
    let r = rig(RigOpts {
        env: vec![("COCKPIT_LMSTUDIO_URL", &lm.base), ("COCKPIT_PLEXAR_CF_CLIENT_ID", "cf-id-123"), ("COCKPIT_PLEXAR_CF_CLIENT_SECRET", "cf-secret-456")],
        settings: Some(json!({"providers": {"plexar": {"base_url": "http://127.0.0.1:1"}}})),
        config: Some(json!({"plexar_api_key": "plx_supersecretvalue"})),
        ..RigOpts::default()
    });
    let app = router(r.p.clone());
    let res = send(&app, "GET", "/api/local/providers", None, None).await;
    assert_eq!(res.status, 200);
    let rows = res.body["providers"].as_array().unwrap();
    assert_eq!(rows.iter().map(|p| p["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["lmstudio-local", "plexar-vllm"]);
    for forbidden in ["http://", "plx_supersecretvalue", "cf-id-123", "cf-secret-456", "bearer", "management_url", "broker_url", "auth"] {
        assert!(!res.text.contains(forbidden), "the browser must never learn {forbidden}: {}", res.text);
    }
    let lm_row = &rows[0];
    assert_eq!(lm_row["label"], "LM Studio (local)");
    assert_eq!(lm_row["kind"], "lmstudio");
    assert_eq!(lm_row["scope"], "local");
    assert_eq!(lm_row["endpoint_hint"], format!("127.0.0.1:{}", lm.port));
    assert_eq!(lm_row["managed"], false, "LM Studio has always been somebody else's process");
    assert_eq!(lm_row["responses_api"], false, "a measured 404 is a measured false");
    assert_eq!((lm_row["needs_key"].clone(), lm_row["configured"].clone()), (json!(false), json!(true)));
    let pl = &rows[1];
    assert_eq!((pl["needs_key"].clone(), pl["configured"].clone()), (json!(true), json!(true)), "a key is set");
    assert_eq!(pl["responses_api"], Value::Null, "nothing answered: UNKNOWN, never false");
    assert_eq!(pl["endpoint_hint"], "127.0.0.1:1");
    assert_eq!(pl["capabilities"].as_array().unwrap().len(), 8);
}

#[tokio::test]
async fn plexar_needs_a_key_but_an_unset_key_is_not_configured() {
    let r = plain_rig();
    let (_, b) = get(&router(r.p.clone()), "/api/local/providers").await;
    let pl = b["providers"].as_array().unwrap().iter().find(|p| p["id"] == "plexar-vllm").unwrap().clone();
    assert_eq!((pl["needs_key"].clone(), pl["configured"].clone()), (json!(true), json!(false)));
}

#[tokio::test]
async fn ownership_route_is_always_200_with_the_full_shape() {
    let app = router(plain_rig().p.clone());
    let (st, b) = get(&app, "/api/local/vllm/ownership").await;
    assert_eq!(st, 200);
    for k in ["effective", "configured", "external", "source", "pending_restart", "requires_restart", "env_set", "reason"] {
        assert!(b.get(k).is_some(), "{k}");
    }
    assert_eq!(b["effective"], false);
    assert_eq!(b["reason"], "vLLM is external \u{2014} start and stop it where you started it.");
}

// ---- gate order (all provider-keyed routes) --------------------------------------------

#[tokio::test]
async fn unknown_provider_then_missing_capability_then_route_checks() {
    let r = plain_rig();
    let app = router(r.p.clone());
    for path in ["models", "health", "instances", "reports", "identity", "timeseries", "gpus", "metrics"] {
        let (st, b) = get(&app, &format!("/api/local/ghost/{path}")).await;
        assert_eq!((st, b), (404, json!({"error": "unknown provider"})), "{path}");
    }
    // LM Studio has no instances/reports/timeseries/gpus/identity/metrics capability.
    for path in ["instances", "reports", "identity", "timeseries", "gpus", "metrics"] {
        let (st, b) = get(&app, &format!("/api/local/lmstudio-local/{path}")).await;
        assert_eq!((st, b), (404, json!({"error": "capability not available"})), "{path}");
    }
    // A bad range on a capable provider is loud, but only AFTER the gates.
    let f = fake(vec![]).await;
    let (_r2, app2) = plexar_rig(&f, None);
    let (st, b) = get(&app2, "/api/local/plexar-vllm/reports?range=1h").await;
    assert_eq!((st, b["error"].as_str().unwrap().to_string()), (400, "range must be one of ['lifetime', '24h', '7d', '30d']".to_string()));
    let (st, b) = get(&app2, "/api/local/plexar-vllm/timeseries?range=2h").await;
    assert_eq!((st, b["error"].as_str().unwrap().to_string()), (400, "range must be one of ['1h', '6h', '24h', '7d', '30d', 'lifetime']".to_string()));
    let (st, b) = get(&app2, "/api/local/plexar-vllm/timeseries?bucket=7m").await;
    assert_eq!((st, b["error"].as_str().unwrap().to_string()), (400, "bucket must be one of ['1m', '5m', '1h', '6h', '1d']".to_string()));
    assert_eq!(f.seen.lock().unwrap().len(), 0, "a bad parameter never reaches the rig");
}

// ---- /models: the three states never collapse (test_models_auth_states.py) -----------------

#[tokio::test]
async fn models_success_normalises_plexar_rows_and_feeds_the_window_hook() {
    let f = fake(vec![(
        "GET",
        "/v1/models",
        200,
        catalog(vec![
            plexar_entry("Qwen/Qwen4-35B-A3B", "serving", "i1"),
            plexar_entry("Qwen/Other-AWQ", "loading", "i2"),
            json!({"id": "plexar-signal", "plexar": {"kind": "classifier", "state": "serving"}}),
        ]),
    )])
    .await;
    let (r, app) = plexar_rig(&f, Some("plx_key"));
    let seen: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(vec![]));
    let s2 = seen.clone();
    r.p.set_context_window_hook(Arc::new(move |id, rows| s2.lock().unwrap().push((id.to_string(), rows.len()))));
    let res = send(&app, "GET", "/api/local/plexar-vllm/models", None, None).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body["reachable"], true);
    let m = res.body["models"].as_array().unwrap();
    assert_eq!(m.len(), 2, "the classifier is not a chat model");
    assert_eq!(m[0]["id"], "Qwen/Qwen4-35B-A3B");
    assert_eq!(m[0]["state"], "loaded");
    assert_eq!(m[0]["instance_id"], "i1");
    assert_eq!(m[0]["max_context_length"], 131072);
    assert_eq!(m[1]["state"], "loading", "not ready is not dressed up as ready");
    assert_eq!(m[1]["quantization"], "awq");
    for k in ["id", "type", "arch", "quantization", "state", "max_context_length", "loaded_context_length", "container_path", "instance_id", "name", "host_path"] {
        assert!(m[0].get(k).is_some(), "{k}");
    }
    assert_eq!(*seen.lock().unwrap(), vec![("plexar-vllm".to_string(), 2)]);
    // THE CREDENTIAL IS SENT on the management path too (it once was not: every route
    // through it reached an authenticated Plexar anonymously and read as UNREACHABLE).
    let hdr = f.last("GET", "/v1/models").unwrap().headers;
    assert_eq!(hdr["authorization"], "Bearer plx_key");
    assert!(hdr["user-agent"].starts_with("PlexarStudio/"));
}

#[tokio::test]
async fn models_a_refusal_is_reachable_true_and_401_and_403_are_different() {
    for (code, reason, action_has) in [(401u16, "unauthorized", "did not accept the credential"), (403, "forbidden", "not permitted to list models")] {
        let f = fake(vec![("GET", "/v1/models", code, json!({}))]).await;
        let (_r, app) = plexar_rig(&f, None);
        let (st, b) = get(&app, "/api/local/plexar-vllm/models").await;
        assert_eq!(st, 200, "a refusal is 200, never 503");
        assert_eq!(b["reachable"], true, "the rig is UP and refusing the credential: byte-identical to a dead rig is the bug");
        assert_eq!(b["authorized"], false);
        assert_eq!(b["models"], json!([]));
        assert_eq!(b["reason"], reason);
        assert!(b["action"].as_str().unwrap().contains(action_has), "{}", b["action"]);
    }
}

#[tokio::test]
async fn models_other_http_errors_are_502_refused_and_nothing_listening_is_503() {
    let f = fake(vec![("GET", "/v1/models", 500, json!({}))]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(get(&app, "/api/local/plexar-vllm/models").await, (502, json!({"reachable": true, "reason": "refused", "detail": "HTTP 500"})));
    // A 3xx is NOT followed (SSRF hardening) and is therefore a refusal, not a hop.
    let f = fake(vec![("GET", "/v1/models", 302, json!({}))]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(get(&app, "/api/local/plexar-vllm/models").await.0, 502);
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": "http://127.0.0.1:1"}}})), ..RigOpts::default() });
    assert_eq!(get(&router(r.p.clone()), "/api/local/plexar-vllm/models").await, (503, json!({"reachable": false, "reason": "unreachable"})));
    // 200 but not JSON is unreachable too (nothing usable answered).
    let f = fake(vec![("GET", "/v1/models", 200, Value::String("<html>".into()))]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(get(&app, "/api/local/plexar-vllm/models").await.0, 503);
}

#[tokio::test]
async fn lmstudio_models_use_the_richer_catalog_path() {
    let f = fake(vec![(
        "GET",
        "/api/v0/models",
        200,
        json!({"data": [{"id": "qwen", "type": "llm", "arch": "qwen3", "quantization": "Q4_K_M", "state": "loaded", "max_context_length": 32768, "loaded_context_length": 8192}]}),
    )])
    .await;
    let r = rig(RigOpts { env: vec![("COCKPIT_LMSTUDIO_URL", &f.base)], ..RigOpts::default() });
    let (st, b) = get(&router(r.p.clone()), "/api/local/lmstudio-local/models").await;
    assert_eq!(st, 200);
    assert_eq!(b["models"][0]["arch"], "qwen3");
    assert_eq!(b["models"][0]["loaded_context_length"], 8192);
    assert_eq!(b["models"][0]["instance_id"], Value::Null, "missing fields are null");
    assert_eq!(f.count("GET", "/api/v0/models"), 1);
}

fn vllm_rig(f: &Fake, models_dir: Option<&Path>) -> (super::tests::Rig, Router) {
    let port = f.port.to_string();
    let dir_s = models_dir.map(|d| d.display().to_string()).unwrap_or_default();
    let mut env = vec![("COCKPIT_VLLM_DIRECT", "1"), ("COCKPIT_VLLM_PORT", port.as_str())];
    if !dir_s.is_empty() {
        env.push(("COCKPIT_VLLM_MODELS_DIR", dir_s.as_str()));
    }
    let r = rig(RigOpts { env, ..RigOpts::default() });
    let app = router(r.p.clone());
    (r, app)
}

#[tokio::test]
async fn vllm_models_are_normalised_and_disk_models_are_appended_unless_served() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("served-awq")).unwrap();
    std::fs::create_dir(d.path().join("on-disk-only")).unwrap();
    let f = fake(vec![("GET", "/v1/models", 200, json!({"data": [{"id": "served-awq", "root": "/models/served-awq", "max_model_len": 4096}]}))]).await;
    let (_r, app) = vllm_rig(&f, Some(d.path()));
    let (st, b) = get(&app, "/api/local/vllm-local/models").await;
    assert_eq!(st, 200);
    let m = b["models"].as_array().unwrap();
    assert_eq!(m.len(), 2, "the served dir is matched by bare name and not listed twice");
    assert_eq!(m[0]["state"], "loaded");
    assert_eq!(m[0]["container_path"], "/models/served-awq");
    assert_eq!(m[1]["id"], "/models/on-disk-only");
    assert_eq!(m[1]["state"], "available");
}

#[tokio::test]
async fn vllm_disk_models_survive_an_offline_or_refusing_server() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("m1")).unwrap();
    let r = rig(RigOpts {
        env: vec![("COCKPIT_VLLM_DIRECT", "1"), ("COCKPIT_VLLM_PORT", "1"), ("COCKPIT_VLLM_MODELS_DIR", &d.path().display().to_string())],
        ..RigOpts::default()
    });
    let (st, b) = get(&router(r.p.clone()), "/api/local/vllm-local/models").await;
    assert_eq!(st, 200, "200 not 503: a deliberate shape change when disk models exist");
    assert_eq!((b["reachable"].clone(), b["reason"].clone()), (json!(false), json!("server_offline_disk_only")));
    assert_eq!(b["models"][0]["id"], "/models/m1");

    let f = fake(vec![("GET", "/v1/models", 500, json!({}))]).await;
    let (_r, app) = vllm_rig(&f, Some(d.path()));
    let (st, b) = get(&app, "/api/local/vllm-local/models").await;
    assert_eq!((st, b["reason"].clone(), b["reachable"].clone()), (200, json!("server_refused_disk_only"), json!(true)));
    // No disk models: a plain refusal / outage.
    let (_r, app) = vllm_rig(&f, None);
    assert_eq!(get(&app, "/api/local/vllm-local/models").await.0, 502);
}

// ---- /health (test_plexar_provider.py) -----------------------------------------------------------

#[tokio::test]
async fn health_gateway_up_is_not_engine_able_to_serve() {
    let f = fake(vec![("GET", "/v1/models", 200, catalog(vec![plexar_entry("m", "loading", "i1")]))]).await;
    let (_r, app) = plexar_rig(&f, None);
    let (st, b) = get(&app, "/api/local/plexar-vllm/health").await;
    assert_eq!(st, 200);
    assert_eq!(b["ok"], true, "`ok` is REACHABILITY for every provider");
    assert_eq!(b["broker"], json!({"applicable": false, "reachable": null}), "the key is kept: breaking a wire shape to say what it already says");
    assert_eq!((b["provider"]["reachable"].clone(), b["provider"]["models_loaded"].clone()), (json!(true), json!(0)));
    assert_eq!(b["engine"]["state"], "loading");
    assert_eq!(b["engine"]["available"], false, "a dead engine behind a live gateway must not read as healthy");
    // Serving.
    let f = fake(vec![("GET", "/v1/models", 200, catalog(vec![plexar_entry("m", "serving", "i1"), plexar_entry("m2", "degraded", "i2")]))]).await;
    let (_r, app) = plexar_rig(&f, None);
    let (_, b) = get(&app, "/api/local/plexar-vllm/health").await;
    assert_eq!((b["provider"]["models_loaded"].clone(), b["engine"]["serving"].clone(), b["engine"]["available"].clone()), (json!(2), json!(2), json!(true)));
}

#[tokio::test]
async fn health_a_refusing_rig_is_up_with_the_credential_remedy() {
    for (code, reason, action) in [(401u16, "unauthorized", "Set a key in Settings \u{25b8} Providers."), (403, "forbidden", "This key is valid but not permitted here. Ask the rig owner to widen its scope.")] {
        let f = fake(vec![("GET", "/v1/models", code, json!({}))]).await;
        let (_r, app) = plexar_rig(&f, None);
        let (st, b) = get(&app, "/api/local/plexar-vllm/health").await;
        assert_eq!(st, 200);
        assert_eq!(b["ok"], true, "up and refusing is NOT down");
        assert_eq!(b["provider"], json!({"reachable": true, "models_loaded": 0, "authorized": false, "reason": reason}));
        assert_eq!(b["engine"]["reason"], "Plexar is running but did not accept the credential.");
        assert_eq!(b["engine"]["action"], action, "opposite remedies: do not send a refused key's owner to restart the rig");
    }
    let f = fake(vec![("GET", "/v1/models", 500, json!({}))]).await;
    let (_r, app) = plexar_rig(&f, None);
    let (_, b) = get(&app, "/api/local/plexar-vllm/health").await;
    assert_eq!(b["provider"]["reason"], "refused");
}

#[tokio::test]
async fn health_unreachable_says_so_and_never_blames_the_credential() {
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": "http://127.0.0.1:1"}}})), ..RigOpts::default() });
    let (st, b) = get(&router(r.p.clone()), "/api/local/plexar-vllm/health").await;
    assert_eq!(st, 200, "always 200 after the gates");
    assert_eq!(b["ok"], false);
    assert_eq!(b["provider"], json!({"reachable": false, "models_loaded": 0}));
    assert_eq!(b["engine"]["reason"], "Plexar is not answering on its address.");
    assert_eq!(b["engine"]["action"], "Start Plexar, or check its base URL in Settings \u{25b8} Providers.");
}

#[tokio::test]
async fn health_non_plexar_has_no_engine_block_and_lmstudio_counts_loaded() {
    let f = fake(vec![("GET", "/api/v0/models", 200, json!({"data": [{"id": "a", "state": "loaded"}, {"id": "b", "state": "not-loaded"}]}))]).await;
    let r = rig(RigOpts { env: vec![("COCKPIT_LMSTUDIO_URL", &f.base)], ..RigOpts::default() });
    let (_, b) = get(&router(r.p.clone()), "/api/local/lmstudio-local/health").await;
    assert_eq!(b["provider"]["models_loaded"], 1);
    assert!(b.get("engine").is_none());
}

// ---- Plexar reads + scope ----------------------------------------------------------------------------------

#[tokio::test]
async fn plexar_read_routes_answer_200_envelopes() {
    let f = fake(vec![
        ("GET", "/api/status", 200, json!({"bind": "b", "instances": [{"id": "i1", "state": "serving"}]})),
        ("GET", "/api/reports/summary", 200, json!({"range": "7d", "figures": []})),
        ("GET", "/api/reports/timeseries", 200, json!({"range": "24h", "series": {}})),
        ("GET", "/api/planner/gpus", 200, json!({"gpus": [{"name": "3090"}]})),
        ("GET", "/api/me", 200, json!({"authenticated": true, "identity": {"scope": "owner"}, "scopes": {"owner": "all"}})),
    ])
    .await;
    let (_r, app) = plexar_rig(&f, Some("plx_k"));
    assert_eq!(get(&app, "/api/local/plexar-vllm/instances").await.1["instances"][0]["id"], "i1");
    assert_eq!(get(&app, "/api/local/plexar-vllm/reports?range=7d").await.1["range"], "7d");
    assert_eq!(get(&app, "/api/local/plexar-vllm/reports").await.1["available"], true);
    assert!(f.last("GET", "/api/reports/summary").unwrap().path_query.ends_with("range=lifetime"), "default range");
    assert_eq!(get(&app, "/api/local/plexar-vllm/timeseries").await.1["range"], "24h");
    assert!(f.last("GET", "/api/reports/timeseries").unwrap().path_query.ends_with("range=24h"), "default range, no invented bucket");
    assert_eq!(get(&app, "/api/local/plexar-vllm/gpus").await.1["gpus"][0]["name"], "3090");
    let (_, me) = get(&app, "/api/local/plexar-vllm/identity").await;
    assert_eq!(me["scopes"], json!({"owner": "all"}), "the server's own prose, verbatim");
    for p in ["/api/status", "/api/reports/summary", "/api/planner/gpus", "/api/me"] {
        assert_eq!(f.last("GET", p).unwrap().headers["authorization"], "Bearer plx_k", "{p}: the bearer rides every read");
    }
}

#[tokio::test]
async fn an_unreachable_rig_is_an_unavailable_envelope_not_a_5xx() {
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": "http://127.0.0.1:1"}}})), ..RigOpts::default() });
    let app = router(r.p.clone());
    for p in ["instances", "reports", "timeseries", "gpus", "identity"] {
        let (st, b) = get(&app, &format!("/api/local/plexar-vllm/{p}")).await;
        assert_eq!(st, 200, "{p}: an HTTP error would blank an inline panel rather than explain itself");
        assert_eq!((b["available"].clone(), b["reason"].clone()), (json!(false), json!("unreachable")), "{p}");
    }
}

#[tokio::test]
async fn a_403_withdraws_that_capability_once_and_a_401_does_not() {
    let f = fake(vec![
        ("GET", "/api/reports/summary", 403, json!({"detail": {"message": "outside that scope"}})),
        ("GET", "/api/planner/gpus", 401, json!({})),
    ])
    .await;
    let (r, app) = plexar_rig(&f, None);
    let (st, b) = get(&app, "/api/local/plexar-vllm/reports").await;
    assert_eq!(st, 200);
    assert_eq!((b["reason"].clone(), b["detail"].clone()), (json!("forbidden"), json!("outside that scope")));
    // The surface is no longer offered: the next call is the uniform gate, not another refusal.
    assert_eq!(get(&app, "/api/local/plexar-vllm/reports").await, (404, json!({"error": "capability not available"})));
    assert_eq!(f.count("GET", "/api/reports/summary"), 1, "the user sees at most one refusal");
    // Other capabilities are untouched, and the list route reports the narrowed set.
    let (_, rows) = get(&app, "/api/local/providers").await;
    let caps: Vec<String> = rows["providers"][1]["capabilities"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    assert!(!caps.contains(&"reports".to_string()) && caps.contains(&"gpus".to_string()));
    // 401 never hides a feature (the remedy is the key).
    let (_, b) = get(&app, "/api/local/plexar-vllm/gpus").await;
    assert_eq!(b["reason"], "unauthorized");
    assert!(r.p.get_provider("plexar-vllm").unwrap().has_cap("gpus"));
}

#[tokio::test]
async fn the_identity_route_teaches_the_scope_and_capabilities_narrow() {
    let f = fake(vec![("GET", "/api/me", 200, json!({"authenticated": true, "identity": {"scope": "guest"}, "scopes": {}}))]).await;
    let (_r, app) = plexar_rig(&f, Some("plx_guest"));
    // Before any probe: UNKNOWN narrows nothing.
    assert_eq!(get(&app, "/api/local/plexar-vllm/reports").await.0, 200);
    get(&app, "/api/local/plexar-vllm/identity").await;
    assert_eq!(get(&app, "/api/local/plexar-vllm/reports").await, (404, json!({"error": "capability not available"})), "a guest key never sees a page it cannot use");
    assert_eq!(get(&app, "/api/local/plexar-vllm/gpus").await.0, 404);
    assert_eq!(get(&app, "/api/local/plexar-vllm/models").await.0, 502, "models stays offered (the fake has no /v1/models, so a refusal)");
    // The providers list publishes the NARROWED set.
    let (_, rows) = get(&app, "/api/local/providers").await;
    assert_eq!(rows["providers"][1]["capabilities"], json!(["models", "health", "identity"]));
}

// ---- model control (test_model_control.py) ----------------------------------------------------------------------

fn instances_catalog() -> Value {
    catalog(vec![plexar_entry("Qwen/Qwen4-35B-A3B", "serving", "inst-1"), plexar_entry("other", "down", "inst-2")])
}

#[tokio::test]
async fn plexar_load_and_unload_are_keyed_by_model_and_resolved_to_the_instance() {
    let f = fake(vec![
        ("GET", "/v1/models", 200, instances_catalog()),
        ("POST", "/api/instances/inst-1/unload", 200, json!({"state": "stopped"})),
        ("POST", "/api/instances/inst-2/load", 200, json!({"state": "loading"})),
    ])
    .await;
    let (_r, app) = plexar_rig(&f, Some("plx_k"));
    // The model id contains a slash: it must survive the `{model_id:path}` split.
    let (st, b) = post(&app, "/api/local/plexar-vllm/models/Qwen/Qwen4-35B-A3B/unload", None).await;
    assert_eq!(st, 200);
    assert_eq!((b["ok"].clone(), b["action"].clone(), b["instance_id"].clone()), (json!(true), json!("unload"), json!("inst-1")));
    let (st, b) = post(&app, "/api/local/plexar-vllm/models/other/load", None).await;
    assert_eq!((st, b["instance_id"].clone()), (200, json!("inst-2")));
    assert_eq!(f.last("POST", "/api/instances/inst-2/load").unwrap().headers["authorization"], "Bearer plx_k");
    // DELETE is never sent: it forgets the instance and its whole config.
    assert!(f.seen.lock().unwrap().iter().all(|s| s.method != "DELETE"));
}

#[tokio::test]
async fn two_instances_serving_one_name_is_a_409_never_the_first_match() {
    let f = fake(vec![("GET", "/v1/models", 200, catalog(vec![plexar_entry("dup", "serving", "a"), plexar_entry("dup", "serving", "b")]))]).await;
    let (_r, app) = plexar_rig(&f, None);
    let (st, b) = post(&app, "/api/local/plexar-vllm/models/dup/unload", None).await;
    assert_eq!(st, 409);
    assert_eq!(b["error"], "2 instances serve 'dup'; Plexar Studio will not guess which one to control. Address it by instance in Plexar.");
    assert!(f.seen.lock().unwrap().iter().all(|s| s.method == "GET"), "nothing was toggled: they are different engines on different GPUs");
}

#[tokio::test]
async fn model_control_resolution_failures() {
    let f = fake(vec![("GET", "/v1/models", 200, instances_catalog())]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(post(&app, "/api/local/plexar-vllm/models/nobody/load", None).await, (404, json!({"error": "no Plexar instance serves 'nobody'"})));
    // An entry without an instance_id cannot be addressed.
    let f = fake(vec![("GET", "/v1/models", 200, catalog(vec![json!({"id": "x", "plexar": {"state": "serving"}})]))]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(post(&app, "/api/local/plexar-vllm/models/x/load", None).await.0, 404);
    // Catalog not catalog-shaped.
    let f = fake(vec![("GET", "/v1/models", 200, json!({"nope": 1}))]).await;
    let (_r, app) = plexar_rig(&f, None);
    assert_eq!(post(&app, "/api/local/plexar-vllm/models/x/load", None).await, (502, json!({"error": "Plexar catalog was not catalog-shaped."})));
    // Plexar not answering.
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": "http://127.0.0.1:1"}}})), ..RigOpts::default() });
    let (st, b) = post(&router(r.p.clone()), "/api/local/plexar-vllm/models/x/load", None).await;
    assert_eq!((st, b), (502, json!({"error": "Plexar is not answering, so the instance could not be identified."})));
}

#[tokio::test]
async fn a_control_that_did_not_take_is_502_never_a_moving_toggle() {
    let f = fake(vec![
        ("GET", "/v1/models", 200, instances_catalog()),
        ("POST", "/api/instances/inst-1/load", 403, json!({"detail": "model-control scope required"})),
    ])
    .await;
    let (_r, app) = plexar_rig(&f, None);
    let (st, b) = post(&app, "/api/local/plexar-vllm/models/Qwen/Qwen4-35B-A3B/load", None).await;
    assert_eq!(st, 502);
    assert_eq!(b, json!({"error": "model-control scope required", "reason": "forbidden"}));
}

#[tokio::test]
async fn model_control_gates_scope_id_and_kind_in_order() {
    // Remote scope: never controllable.
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.json");
    std::fs::write(
        &file,
        json!({"providers": [{"id": "far", "label": "Far", "kind": "lmstudio", "scope": "remote", "broker_url": "http://127.0.0.1:9", "capabilities": ["models", "model-control"]}]}).to_string(),
    )
    .unwrap();
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &file.display().to_string())], ..RigOpts::default() });
    let app = router(r.p.clone());
    assert_eq!(post(&app, "/api/local/far/models/x/load", None).await, (403, json!({"error": "control not available for remote providers"})));

    let r = plain_rig();
    let app = router(r.p.clone());
    // LM Studio without the lms CLI never advertised the capability: the uniform gate.
    assert_eq!(post(&app, "/api/local/lmstudio-local/models/x/load", None).await, (404, json!({"error": "capability not available"})));
    // Unknown provider first.
    assert_eq!(post(&app, "/api/local/ghost/models/x/load", None).await, (404, json!({"error": "unknown provider"})));
    // Plexar has model-control: a bad id is 400 before any network.
    for bad in ["-lead", "a%20b", "a%3Bb", "%24%28x%29"] {
        assert_eq!(post(&app, &format!("/api/local/plexar-vllm/models/{bad}/load"), None).await, (400, json!({"error": "invalid model id"})), "{bad}");
    }
    // The suffix split: anything that is not .../load or .../unload is the framework 404.
    assert_eq!(post(&app, "/api/local/plexar-vllm/models/x/reload", None).await, (404, json!({"detail": "Not Found"})));
    assert_eq!(post(&app, "/api/local/plexar-vllm/models/load", None).await, (404, json!({"detail": "Not Found"})));
}

#[tokio::test]
async fn vllm_cannot_hot_load_or_unload_a_single_model() {
    let f = fake(vec![]).await;
    let port = f.port.to_string();
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1"), ("COCKPIT_VLLM_PORT", &port)], ..RigOpts::default() });
    let app = router(r.p.clone());
    let (st, b) = post(&app, "/api/local/vllm-local/models/qwen/load", None).await;
    assert_eq!(st, 409);
    assert!(b["error"].as_str().unwrap().starts_with("vLLM cannot hot-load a model"));
    let (st, b) = post(&app, "/api/local/vllm-local/models/qwen/unload", None).await;
    assert_eq!(st, 409);
    assert!(b["error"].as_str().unwrap().starts_with("vLLM cannot unload a single model"));
}

#[tokio::test]
async fn lmstudio_load_is_background_and_unload_is_synchronous() {
    let (runner, log) = recording_runner(0);
    let r = rig(RigOpts { options: Options { lms_cli: Some("lms".into()), runner: Some(runner), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    let app = router(r.p.clone());
    let (st, b) = post(&app, "/api/local/lmstudio-local/models/qwen-7b/load", None).await;
    assert_eq!((st, b), (200, json!({"ok": true, "status": "loading", "model": "qwen-7b"})));
    for _ in 0..50 {
        if !log.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(log.lock().unwrap()[0], vec!["lms", "load", "qwen-7b", "--gpu", "max"]);
    assert_eq!(post(&app, "/api/local/lmstudio-local/models/qwen-7b/unload", None).await, (200, json!({"ok": true})));
    assert_eq!(log.lock().unwrap()[1], vec!["lms", "unload", "qwen-7b"]);

    // A non-zero exit and a crash are both 502 "unload failed".
    let (runner, _log) = recording_runner(3);
    let r = rig(RigOpts { options: Options { lms_cli: Some("lms".into()), runner: Some(runner), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert_eq!(post(&router(r.p.clone()), "/api/local/lmstudio-local/models/x/unload", None).await, (502, json!({"error": "unload failed"})));
    let crash: Runner = Arc::new(|_| Box::pin(async { Err("spawn failed".to_string()) }));
    let r = rig(RigOpts { options: Options { lms_cli: Some("lms".into()), runner: Some(crash), windows: Some(false), ..Options::default() }, ..RigOpts::default() });
    assert_eq!(post(&router(r.p.clone()), "/api/local/lmstudio-local/models/x/unload", None).await, (502, json!({"error": "unload failed"})));
}

// ---- restart (test_vllm_ownership.py / test_model_control.py) --------------------------------------------------------

#[tokio::test]
async fn restart_refusals_name_the_actual_cause() {
    let r = plain_rig();
    let app = router(r.p.clone());
    // Not the local vLLM provider at all.
    assert_eq!(post(&app, "/api/local/plexar-vllm/restart", Some(r#"{"model":"x"}"#)).await, (409, json!({"error": "restart is only supported for the local vLLM provider"})));
    assert_eq!(post(&app, "/api/local/ghost/restart", None).await, (404, json!({"error": "unknown provider"})));

    // vllm-local registered (direct) but not managed: "this vLLM is external".
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_DIRECT", "1")], ..RigOpts::default() });
    let (st, b) = post(&router(r.p.clone()), "/api/local/vllm-local/restart", Some(r#"{"model":"x"}"#)).await;
    assert_eq!(st, 409);
    assert_eq!((b["managed"].clone(), b["env"].clone()), (json!(false), json!("COCKPIT_MANAGED_VLLM")));
    assert!(b["error"].as_str().unwrap().contains("This vLLM is external."));
    assert_eq!(b["ownership"]["effective"], false);

    // Saved but not in effect yet.
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_DIRECT", "1")], settings: Some(json!({"providers": {"vllm": {"managed": false}}})), ..RigOpts::default() });
    r.p.managed_intent(false); // memoize off
    std::fs::write(r.dir.path().join("settings.json"), json!({"providers": {"vllm": {"managed": true}}}).to_string()).unwrap();
    let (_, b) = post(&router(r.p.clone()), "/api/local/vllm-local/restart", Some(r#"{"model":"x"}"#)).await;
    assert!(b["error"].as_str().unwrap().contains("saved but not in effect yet"), "{}", b["error"]);

    // An external server holds the port.
    let r = rig(RigOpts { env: vec![("COCKPIT_MANAGED_VLLM", "1")], ..RigOpts::default() });
    r.p.vllm.lock().unwrap().external = true;
    let (st, b) = post(&router(r.p.clone()), "/api/local/vllm-local/restart", Some(r#"{"model":"x"}"#)).await;
    assert_eq!(st, 409);
    assert!(b["error"].as_str().unwrap().contains("An external vLLM is already answering on this port"));
    assert_eq!(b["ownership"]["external"], true);
}

#[tokio::test]
async fn restart_validates_the_model_then_stops_and_starts_our_container() {
    let (runner, log) = recording_runner(0);
    let r = rig(RigOpts {
        env: vec![("COCKPIT_MANAGED_VLLM", "1"), ("COCKPIT_VLLM_PORT", "1")],
        options: Options { runner: Some(runner), windows: Some(false), ..Options::default() },
        ..RigOpts::default()
    });
    let app = router(r.p.clone());
    for body in [Some("not json"), Some(r#"{"model":"a b"}"#), Some(r#"{"model":"x; rm -rf /"}"#), Some(r#"{"model":""}"#), Some(r#"{"model":5}"#), Some(r#"[1]"#), Some("{}")] {
        let (st, b) = post(&app, "/api/local/vllm-local/restart", body).await;
        assert_eq!(st, 400, "{body:?}");
        assert!(b["error"].as_str().unwrap().contains("invalid"), "{body:?}");
    }
    assert!(log.lock().unwrap().is_empty(), "hard validation BEFORE any stop/start");
    // Launch once (as startup would), then restart with a new model.
    assert!(r.p.start_managed_vllm().await);
    let (st, b) = post(&app, "/api/local/vllm-local/restart", Some(r#"{"model":"  /models/Other-AWQ  "}"#)).await;
    assert_eq!((st, b), (200, json!({"ok": true, "status": "restarting", "model": "/models/Other-AWQ"})));
    let runs = log.lock().unwrap().clone();
    assert_eq!(runs.len(), 3, "run (startup), rm, run again: {runs:?}");
    assert_eq!(runs[1], vec!["docker", "rm", "-f", "cockpit-vllm"]);
    assert!(runs[2].windows(2).any(|w| w == ["--model", "/models/Other-AWQ"]), "the NEW model is what the container is started with");
    // models-dir GET shows the runtime model.
    let (_, d) = get(&app, "/api/local/vllm-local/models-dir").await;
    assert_eq!(d["current_model"], "/models/Other-AWQ");
}

// ---- endpoint (test_provider_endpoint.py) ------------------------------------------------------------------------------

#[tokio::test]
async fn endpoint_setter_accepts_only_loopback_or_private_literals_and_persists() {
    let r = plain_rig();
    let app = router(r.p.clone());
    let (st, b) = post(&app, "/api/local/lmstudio-local/endpoint", Some(r#"{"host":"192.168.1.20","port":1234}"#)).await;
    assert_eq!((st, b), (200, json!({"ok": true, "endpoint_hint": "192.168.1.20:1234"})));
    let lm = r.p.get_provider("lmstudio-local").unwrap();
    assert_eq!((lm.management_url.as_str(), lm.broker_url.as_str()), ("http://192.168.1.20:1234", "http://192.168.1.20:1234"));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("provider-endpoints.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({"lmstudio-local": "http://192.168.1.20:1234"}));
    // Trimmed, and `localhost` is allowed.
    let (st, b) = post(&app, "/api/local/lmstudio-local/endpoint", Some(r#"{"host":"  localhost ","port":1235}"#)).await;
    assert_eq!((st, b["endpoint_hint"].clone()), (200, json!("localhost:1235")));
    // A second provider is added, not overwritten.
    post(&app, "/api/local/plexar-vllm/endpoint", Some(r#"{"host":"10.0.0.2","port":8760}"#)).await;
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("provider-endpoints.json")).unwrap()).unwrap();
    assert_eq!(saved.as_object().unwrap().len(), 2);
}

#[tokio::test]
async fn endpoint_setter_rejections_in_order() {
    let r = plain_rig();
    let app = router(r.p.clone());
    let url = "/api/local/lmstudio-local/endpoint";
    let cases: Vec<(&str, &str, u16, &str)> = vec![
        ("not json", "", 400, "body must be JSON"),
        ("", "[1]", 400, "body must be a JSON object"),
        ("", r#"{"host":"127.0.0.1"}"#, 400, "body must carry host (str) and port (int)"),
        ("", r#"{"host":"127.0.0.1","port":"80"}"#, 400, "body must carry host (str) and port (int)"),
        ("", r#"{"host":"127.0.0.1","port":80.0}"#, 400, "body must carry host (str) and port (int)"),
        ("", r#"{"host":"127.0.0.1","port":true}"#, 400, "body must carry host (str) and port (int)"),
        ("", r#"{"host":5,"port":80}"#, 400, "body must carry host (str) and port (int)"),
        ("", r#"{"host":"127.0.0.1","port":0}"#, 400, "port must be in 1..65535"),
        ("", r#"{"host":"127.0.0.1","port":65536}"#, 400, "port must be in 1..65535"),
        ("", r#"{"host":"   ","port":80}"#, 400, "host must not be empty"),
        ("", r#"{"host":"evil.example.com","port":80}"#, 400, "host must be 'localhost' or a loopback/private IP address"),
        ("", r#"{"host":"169.254.169.254","port":80}"#, 400, "host must be 'localhost' or a loopback/private IP address"),
        ("", r#"{"host":"8.8.8.8","port":80}"#, 400, "host must be 'localhost' or a loopback/private IP address"),
        ("", r#"{"host":"0.0.0.0","port":80}"#, 400, "host must be 'localhost' or a loopback/private IP address"),
        ("", r#"{"host":"fe80::1","port":80}"#, 400, "host must be 'localhost' or a loopback/private IP address"),
    ];
    for (raw, json_body, code, msg) in cases {
        let body = if raw.is_empty() { json_body } else { raw };
        let (st, b) = post(&app, url, Some(body)).await;
        assert_eq!((st, b), (code, json!({"error": msg})), "{body}");
    }
    assert_eq!(r.p.get_provider("lmstudio-local").unwrap().management_url, "http://127.0.0.1:1234", "a rejected endpoint changes nothing");
    assert!(!r.dir.path().join("provider-endpoints.json").exists());
    assert_eq!(post(&app, "/api/local/ghost/endpoint", Some("{}")).await, (404, json!({"error": "unknown provider"})));
}

#[tokio::test]
async fn endpoint_setter_brackets_ipv6_and_refuses_remote_providers() {
    let r = plain_rig();
    let app = router(r.p.clone());
    let (st, b) = post(&app, "/api/local/lmstudio-local/endpoint", Some(r#"{"host":"fd00::5","port":1234}"#)).await;
    assert_eq!((st, b["endpoint_hint"].clone()), (200, json!("fd00::5:1234")));
    assert_eq!(r.p.get_provider("lmstudio-local").unwrap().management_url, "http://[fd00::5]:1234");
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.json");
    std::fs::write(&file, json!({"providers": [{"id": "far", "label": "Far", "kind": "vllm", "scope": "remote", "broker_url": "https://far.example.com", "capabilities": []}]}).to_string()).unwrap();
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &file.display().to_string())], ..RigOpts::default() });
    assert_eq!(post(&router(r.p.clone()), "/api/local/far/endpoint", Some(r#"{"host":"127.0.0.1","port":80}"#)).await, (403, json!({"error": "endpoint config is local-only"})));
}

// ---- models-dir (test_vllm_models_dir.py) ----------------------------------------------------------------------------------

#[tokio::test]
async fn models_dir_get_put_roundtrip_and_gates() {
    let f = fake(vec![]).await;
    let (r, app) = vllm_rig(&f, None);
    let (st, b) = get(&app, "/api/local/vllm-local/models-dir").await;
    assert_eq!(st, 200);
    assert_eq!((b["path"].clone(), b["scan_path"].clone(), b["exists"].clone(), b["writable_config"].clone()), (json!(""), json!(""), json!(false), json!(true)));
    assert_eq!(b["current_model"], "/models/Qwen3-Coder-30B-A3B-AWQ");
    let d = tempfile::tempdir().unwrap();
    let raw = d.path().display().to_string();
    let (st, b) = send(&app, "PUT", "/api/local/vllm-local/models-dir", Some(&json!({"path": raw}).to_string()), None).await.pair();
    assert_eq!(st, 200);
    assert_eq!(b["path"], raw);
    assert_eq!(b["exists"], true);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("vllm-models-dir.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({"path": raw}), "the RAW value as typed is persisted");
    // Rejections.
    let (st, b) = send(&app, "PUT", "/api/local/vllm-local/models-dir", Some(r#"{"path":"relative"}"#), None).await.pair();
    assert_eq!((st, b), (400, json!({"error": "path must be absolute"})));
    let (st, _) = send(&app, "PUT", "/api/local/vllm-local/models-dir", Some("nope"), None).await.pair();
    assert_eq!(st, 400);
    // LM Studio: GET is 404, PUT is 409 (the contract's asymmetry).
    assert_eq!(get(&app, "/api/local/lmstudio-local/models-dir").await, (404, json!({"error": "models-dir config is vLLM-local-only"})));
    let (st, b) = send(&app, "PUT", "/api/local/lmstudio-local/models-dir", Some(r#"{"path":"/x"}"#), None).await.pair();
    assert_eq!((st, b), (409, json!({"error": "models-dir config is vLLM-local-only"})));
}

impl Http {
    fn pair(self) -> (u16, Value) {
        (self.status.as_u16(), self.body)
    }
}

// ---- /api/local/{id}/metrics (test_vllm_metrics.py / test_local_broker.py) -----------------------------------------------------

const MINI_SCRAPE: &str = "vllm:request_success_total{model_name=\"m\"} 4.0\nvllm:prompt_tokens_total{model_name=\"m\"} 400.0\nvllm:generation_tokens_total{model_name=\"m\"} 40.0\n";

#[tokio::test]
async fn metrics_route_gates_then_scrapes_and_overlays_the_persisted_baseline() {
    let f = fake(vec![("GET", "/metrics", 200, Value::String(MINI_SCRAPE.into()))]).await;
    let (r, app) = vllm_rig(&f, None);
    assert_eq!(get(&app, "/api/local/lmstudio-local/metrics").await, (404, json!({"error": "capability not available"})), "LM Studio's /metrics was the BROKER's aggregate");
    let (st, b) = get(&app, "/api/local/vllm-local/metrics?window=weekly").await;
    assert_eq!((st, b["error"].as_str().unwrap().to_string()), (400, "window must be one of ['lifetime', '24h', 'session']".to_string()));
    assert_eq!(f.seen.lock().unwrap().len(), 0);

    // Seed a rollup (a prior run of 100/1000/500, last seen 4/400/40).
    std::fs::write(
        r.dir.path().join("vllm-metrics-rollup.json"),
        json!({"carried": {"runs": 100, "prompt": 1000, "completion": 500}, "last_raw": {"runs": 4, "prompt": 400, "completion": 40}}).to_string(),
    )
    .unwrap();
    let (st, b) = get(&app, "/api/local/vllm-local/metrics?window=24h").await;
    assert_eq!(st, 200);
    assert_eq!(b["runs_total"], 104, "live 4 on top of the banked 100: lifetime survives restarts");
    assert_eq!(b["persisted"], true);
    assert_eq!(b["window_exact"], false, "24h is not exact for cumulative counters");
    assert_eq!(b["live_session"]["runs"], 4);
    assert_eq!(f.last("GET", "/metrics").unwrap().headers["accept"], "text/plain");
}

#[tokio::test]
async fn metrics_vllm_offline_serves_the_persisted_snapshot_else_503() {
    let r = rig(RigOpts { env: vec![("COCKPIT_VLLM_DIRECT", "1"), ("COCKPIT_VLLM_PORT", "1")], ..RigOpts::default() });
    let app = router(r.p.clone());
    assert_eq!(get(&app, "/api/local/vllm-local/metrics").await, (503, json!({"reachable": false})));
    std::fs::write(r.dir.path().join("vllm-metrics-rollup.json"), json!({"carried": {"runs": 9, "prompt": 90, "completion": 45}, "last_raw": null}).to_string()).unwrap();
    let (st, b) = get(&app, "/api/local/vllm-local/metrics").await;
    assert_eq!(st, 200, "the idle engine must not drop off the report");
    assert_eq!((b["stale"].clone(), b["runs_total"].clone(), b["source"].clone()), (json!(true), json!(9), json!("vllm-persisted")));
}

#[tokio::test]
async fn metrics_wrong_shaped_body_is_502_compatible_false() {
    let d = tempfile::tempdir().unwrap();
    let f = fake(vec![("GET", "/metrics", 200, json!({"something": "else"}))]).await;
    let file = d.path().join("p.json");
    std::fs::write(
        &file,
        json!({"providers": [{"id": "gw", "label": "GW", "kind": "gateway", "scope": "local", "broker_url": f.base, "capabilities": ["metrics"]}]}).to_string(),
    )
    .unwrap();
    let r = rig(RigOpts { env: vec![("COCKPIT_PROVIDERS_FILE", &file.display().to_string())], ..RigOpts::default() });
    let app = router(r.p.clone());
    assert_eq!(get(&app, "/api/local/gw/metrics?window=session").await, (502, json!({"reachable": true, "compatible": false})));
    assert!(f.last("GET", "/metrics").unwrap().path_query.ends_with("window=session"));
    f.set("GET", "/metrics", 200, json!({"runs_total": 3}));
    assert_eq!(get(&app, "/api/local/gw/metrics").await, (200, json!({"runs_total": 3})));
    f.set("GET", "/metrics", 500, json!({}));
    assert_eq!(get(&app, "/api/local/gw/metrics").await, (503, json!({"reachable": false})));
    // The legacy route delegates to the DEFAULT provider (the first of the file here).
    assert_eq!(get(&app, "/api/local/metrics").await.0, 503);
}

#[tokio::test]
async fn legacy_local_metrics_is_404_in_the_shipped_configuration() {
    let r = plain_rig();
    assert_eq!(get(&router(r.p.clone()), "/api/local/metrics").await, (404, json!({"error": "capability not available"})));
}

// ---- /metrics exporter -------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn prometheus_route_exports_every_provider_with_text_plain() {
    let f = fake(vec![("GET", "/metrics", 200, Value::String(MINI_SCRAPE.into())), ("GET", "/v1/models", 200, json!({"data": [{"id": "m", "max_model_len": 8192}]}))]).await;
    let (_r, app) = vllm_rig(&f, None);
    let res = send(&app, "GET", "/metrics", None, None).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.content_type, "text/plain; version=0.0.4; charset=utf-8");
    assert!(res.text.contains("cockpit_provider_up{provider=\"vllm-local\",kind=\"vllm\"} 1.0"), "{}", res.text);
    assert!(res.text.contains("cockpit_provider_runs_total{provider=\"vllm-local\",kind=\"vllm\"} 4.0"));
    assert!(res.text.contains("cockpit_provider_model_max_tokens{provider=\"vllm-local\",kind=\"vllm\"} 8192.0"));
    // The other providers are down (nothing listening) but still present as up 0.
    assert!(res.text.contains("cockpit_provider_up{provider=\"lmstudio-local\",kind=\"lmstudio\"} 0.0"));
    assert!(!res.text.contains("queue_depth"));
}

// ---- TSDB proxy (test_tsdb_proxy.py) ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn tsdb_status_and_query_range() {
    let f = fake(vec![("GET", "/-/ready", 200, Value::String("ready".into())), ("GET", "/api/v1/query_range", 200, json!({"status": "success", "data": {"result": []}}))]).await;
    let r = rig(RigOpts { env: vec![("COCKPIT_PROMETHEUS_URL", &format!("{}/", f.base))], ..RigOpts::default() });
    let app = router(r.p.clone());
    assert_eq!(get(&app, "/api/tsdb/status").await, (200, json!({"reachable": true})));
    let (st, b) = get(&app, "/api/tsdb/query_range?metric=throughput_tps&provider=vllm-local&window=7d").await;
    assert_eq!((st, b["status"].clone()), (200, json!("success")), "the raw Prometheus JSON");
    let q = f.last("GET", "/api/v1/query_range").unwrap().path_query;
    assert!(q.contains("query=cockpit_provider_tps%7Bprovider%3D~%22vllm-local%22%7D"), "the SERVER owns the PromQL: {q}");
    assert!(q.contains("step=3600"), "{q}");
    // `all` becomes a match-everything regex.
    get(&app, "/api/tsdb/query_range?metric=running").await;
    let q = f.last("GET", "/api/v1/query_range").unwrap().path_query;
    assert!(q.contains("provider%3D~%22.%2A%22") && q.contains("step=300"), "default window 24h: {q}");
}

#[tokio::test]
async fn tsdb_validation_and_outage() {
    let r = plain_rig();
    let app = router(r.p.clone());
    let (st, b) = get(&app, "/api/tsdb/query_range").await;
    assert_eq!(st, 422, "a missing required query param is FastAPI's 422");
    assert_eq!(b["detail"][0]["loc"], json!(["query", "metric"]));
    assert_eq!(get(&app, "/api/tsdb/query_range?metric=queue_depth").await, (404, json!({"error": "unknown metric"})), "queue_depth is REMOVED, not aliased");
    assert_eq!(get(&app, "/api/tsdb/query_range?metric=running&window=1y").await, (400, json!({"error": "unknown window"})));
    for bad in ["a%20b", "a%7D", "%2E%2E%2Fx", "x%22y"] {
        assert_eq!(get(&app, &format!("/api/tsdb/query_range?metric=running&provider={bad}")).await, (400, json!({"error": "invalid provider"})), "{bad}: never interpolated into PromQL");
    }
    assert_eq!(get(&app, "/api/tsdb/query_range?metric=running&provider=ok").await, (503, json!({"reachable": false})), "nothing at the default Prometheus address");
    assert_eq!(get(&app, "/api/tsdb/status").await, (200, json!({"reachable": false})));
}

// ---- history (test_fleet_history.py) -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn history_status_and_query_from_the_fleet_log() {
    let r = plain_rig();
    let app = router(r.p.clone());
    assert_eq!(get(&app, "/api/history/status").await, (200, json!({"reachable": true, "samples": 0})));
    let now = metrics::unix_now() as i64;
    r.p.append_fleet_samples(&[
        json!({"ts": now - 50, "provider": "vllm-local", "kind": "vllm", "tps": 11.5, "kv": 40.0}),
        json!({"ts": now - 20, "provider": "vllm-local", "kind": "vllm", "tps": 12.5, "kv": 41.0}),
        json!({"ts": now - 20, "provider": "lmstudio-local", "kind": "lmstudio", "tps": 3.0}),
    ]);
    assert_eq!(get(&app, "/api/history/status").await, (200, json!({"reachable": true, "samples": 3})));
    let (st, b) = get(&app, "/api/history/query?metric=throughput_tps").await;
    assert_eq!(st, 200);
    assert_eq!(b["reachable"], true);
    let s = b["series"].as_array().unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!((s[0]["provider"].clone(), s[0]["kind"].clone()), (json!("vllm-local"), json!("vllm")));
    assert_eq!(s[0]["points"], json!([[now - 50, 11.5], [now - 20, 12.5]]));
    let (_, b) = get(&app, "/api/history/query?metric=kv_cache_pct&provider=vllm-local&window=session").await;
    assert_eq!(b["series"].as_array().unwrap().len(), 1);
    assert_eq!(b["series"][0]["points"][1], json!([now - 20, 41.0]));
    // Validation: same shapes as the TSDB proxy, different metric/window sets.
    assert_eq!(get(&app, "/api/history/query").await.0, 422);
    assert_eq!(get(&app, "/api/history/query?metric=queue_depth").await, (404, json!({"error": "unknown metric"})));
    assert_eq!(get(&app, "/api/history/query?metric=running&window=30d").await, (400, json!({"error": "unknown window"})));
    assert_eq!(get(&app, "/api/history/query?metric=running&provider=a%20b").await, (400, json!({"error": "invalid provider"})));
}

// ---- the origin guard on every route ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn every_route_is_origin_guarded_with_a_positive_twin() {
    let r = plain_rig();
    let app = router(r.p.clone());
    let routes: Vec<(&str, &str, Option<&str>)> = vec![
        ("GET", "/api/local/providers", None),
        ("GET", "/api/local/vllm/ownership", None),
        ("GET", "/api/local/metrics", None),
        ("GET", "/api/local/lmstudio-local/metrics", None),
        ("POST", "/api/local/lmstudio-local/endpoint", Some(r#"{"host":"127.0.0.1","port":1234}"#)),
        ("GET", "/api/local/vllm-local/models-dir", None),
        ("PUT", "/api/local/vllm-local/models-dir", Some(r#"{"path":"/"}"#)),
        ("GET", "/api/local/lmstudio-local/models", None),
        ("GET", "/api/local/lmstudio-local/health", None),
        ("GET", "/api/local/plexar-vllm/instances", None),
        ("GET", "/api/local/plexar-vllm/reports", None),
        ("GET", "/api/local/plexar-vllm/identity", None),
        ("GET", "/api/local/plexar-vllm/timeseries", None),
        ("GET", "/api/local/plexar-vllm/gpus", None),
        ("POST", "/api/local/plexar-vllm/models/x/load", None),
        ("POST", "/api/local/plexar-vllm/models/x/unload", None),
        ("POST", "/api/local/vllm-local/restart", Some("{}")),
        ("GET", "/metrics", None),
        ("GET", "/api/tsdb/status", None),
        ("GET", "/api/tsdb/query_range?metric=running", None),
        ("GET", "/api/history/status", None),
        ("GET", "/api/history/query?metric=running", None),
    ];
    for (m, p, body) in routes {
        let res = send(&app, m, p, body, Some("http://evil.example")).await;
        assert_eq!(res.status, 403, "{m} {p}");
        assert_eq!(res.body["error"], "forbidden", "{m} {p}");
        // Rebinding: a loopback-looking Origin with a foreign Host is refused by the Host clause.
        let req = Request::builder().method(m).uri(p).header("host", "evil.example:8520").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 403, "{m} {p} Host clause");
    }
    // Positive twin: the allowlisted origin gets through (to the route's own answer).
    for p in ["/api/local/providers", "/api/local/vllm/ownership", "/api/history/status", "/api/local/ghost/models"] {
        assert_ne!(send(&app, "GET", p, None, Some("http://localhost:8520")).await.status, 403, "{p}");
    }
    let _ = env_of(&[]);
}

// ---- LIVE: the real Plexar gateway (ignored by default) ---------------------------------------------------------------------------------
//
// Reads the gateway URL from `~/.plexar-studio/settings.json` providers.plexar.base_url
// (read-only; nothing is written there) and the key from PLEXAR_HARNESS_KEY, then
// asks the REAL gateway through this module's own `/api/local/plexar-vllm/models`.
//   cargo test --lib live_ -- --ignored --nocapture

#[tokio::test]
#[ignore = "talks to the real Plexar gateway; needs PLEXAR_HARNESS_KEY"]
async fn live_plexar_models_through_our_route() {
    let home = dirs::home_dir().expect("home dir");
    let py = std::fs::read_to_string(home.join(".plexar-studio").join("settings.json")).expect("python studio settings.json");
    let base = serde_json::from_str::<Value>(&py).unwrap()["providers"]["plexar"]["base_url"].as_str().expect("providers.plexar.base_url").to_string();
    let key = std::env::var("PLEXAR_HARNESS_KEY").expect("PLEXAR_HARNESS_KEY");
    let r = rig(RigOpts { settings: Some(json!({"providers": {"plexar": {"base_url": base}}})), config: Some(json!({"plexar_api_key": key})), ..RigOpts::default() });
    let app = router(r.p.clone());
    let res = send(&app, "GET", "/api/local/plexar-vllm/models", None, None).await;
    println!("GET /api/local/plexar-vllm/models -> {} {}", res.status, res.text);
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.body["reachable"], true);
    assert!(!res.text.contains(&key), "the key must never be echoed");
    let q = res.body["models"].as_array().unwrap().iter().find(|m| m["id"] == "Qwen/Qwen4-35B-A3B").unwrap_or_else(|| panic!("Qwen/Qwen4-35B-A3B not listed: {}", res.text));
    assert_eq!(q["state"], "loaded", "serving maps to loaded: {q}");
    let health = send(&app, "GET", "/api/local/plexar-vllm/health", None, None).await;
    println!("GET /api/local/plexar-vllm/health -> {} {}", health.status, health.text);
    assert_eq!(health.body["engine"]["available"], true);
}
