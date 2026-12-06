//! Port of `web/tests/test_settings_endpoints.py` and `test_plexar_settings.py`.
//! No test touches the real network or the process environment.

use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use std::collections::HashMap;
use std::sync::Mutex;
use tower::ServiceExt;

struct Rig {
    dir: tempfile::TempDir,
    app: Router,
    env: Arc<Mutex<HashMap<String, String>>>,
}

async fn fake_openrouter(status: u16, body: &'static str) -> String {
    let app = Router::new().route(
        "/credits",
        get(move || async move { (StatusCode::from_u16(status).unwrap(), [("content-type", "application/json")], body) }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.ok();
    });
    format!("http://{addr}/credits")
}

fn rig_with(credits_url: Option<&str>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let env: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let e2 = env.clone();
    let envfn: EnvFn = Arc::new(move |k: &str| e2.lock().unwrap().get(k).cloned());
    let mut api = KeysApi::new(Arc::new(SettingsStore::new(dir.path()))).with_env(envfn);
    if let Some(u) = credits_url {
        api = api.with_credits_url(u);
    }
    Rig { dir, app: router(Arc::new(api)), env }
}

async fn call(r: &Rig, method: &str, uri: &str, body: Option<&str>) -> (StatusCode, Value) {
    call_h(r, method, uri, body, &[]).await
}

async fn call_h(r: &Rig, method: &str, uri: &str, body: Option<&str>, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8520");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(s) => b.header("content-type", "application/json").body(Body::from(s.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = r.app.clone().oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn config(r: &Rig) -> Value {
    std::fs::read_to_string(r.dir.path().join("config.json"))
        .map(|s| serde_json::from_str(&s).unwrap())
        .unwrap_or(Value::Null)
}

// ---- mask --------------------------------------------------------------

#[test]
fn mask_shows_head_and_tail_and_hides_short_keys() {
    assert_eq!(mask_key("sk-or-v1-abcdefghijklmnop"), "sk-or-v1\u{2026}mnop");
    assert_eq!(mask_key("short-key"), "\u{2026}");
    assert_eq!(mask_key(""), "");
    // 13 chars is masked entirely, 14 is the first length that can be split.
    assert_eq!(mask_key("1234567890123"), "\u{2026}");
    assert_eq!(mask_key("12345678901234"), "12345678\u{2026}1234");
}

// ---- openrouter ---------------------------------------------------------

#[tokio::test]
async fn openrouter_unconfigured_reports_nothing() {
    let r = rig_with(None);
    let (st, b) = call(&r, "GET", "/api/settings/openrouter", None).await;
    assert_eq!(st, 200);
    assert_eq!(b, json!({"configured": false, "source": null, "masked": null}));
}

#[tokio::test]
async fn openrouter_save_validates_live_then_stores_in_config_json_only() {
    let url = fake_openrouter(200, r#"{"data":{"total_credits":10,"total_usage":4}}"#).await;
    let r = rig_with(Some(&url));
    let (st, b) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"  sk-or-v1-abcdefghijklmnop "}"#)).await;
    assert_eq!(st, 200);
    assert_eq!(b["ok"], true);
    assert_eq!(b["masked"], "sk-or-v1\u{2026}mnop");
    assert_eq!(b["credits_remaining"], 6);
    assert_eq!(config(&r), json!({"openrouter_api_key": "sk-or-v1-abcdefghijklmnop"}));
    assert!(!r.dir.path().join("settings.json").exists(), "a key must never land in settings.json");
    // The key is never in a GET body.
    let (_, g) = call(&r, "GET", "/api/settings/openrouter", None).await;
    assert_eq!(g, json!({"configured": true, "source": "ui", "masked": "sk-or-v1\u{2026}mnop"}));
    assert!(!g.to_string().contains("abcdefghijkl"));
}

#[tokio::test]
async fn openrouter_float_credits_and_missing_credits() {
    let url = fake_openrouter(200, r#"{"data":{"total_credits":10.5,"total_usage":4}}"#).await;
    let r = rig_with(Some(&url));
    let (_, b) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"sk-or-v1-abcdefghijklmnop"}"#)).await;
    assert_eq!(b["credits_remaining"], 6.5);

    let url = fake_openrouter(200, r#"{"data":{}}"#).await;
    let r = rig_with(Some(&url));
    let (st, b) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"sk-or-v1-abcdefghijklmnop"}"#)).await;
    assert_eq!(st, 200);
    assert_eq!(b["credits_remaining"], Value::Null);
}

#[tokio::test]
async fn openrouter_rejected_key_is_400_and_not_saved() {
    for code in [401u16, 403] {
        let url = fake_openrouter(code, "{}").await;
        let r = rig_with(Some(&url));
        let (st, b) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"sk-or-v1-badbadbadbadbad"}"#)).await;
        assert_eq!(st, 400);
        assert_eq!(b, json!({"ok": false, "error": "OpenRouter rejected the key"}));
        assert_eq!(config(&r), Value::Null, "a rejected key must not be stored");
    }
}

#[tokio::test]
async fn openrouter_network_trouble_is_502_and_not_saved() {
    let url = fake_openrouter(500, "{}").await;
    let r = rig_with(Some(&url));
    let (st, b) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"sk-or-v1-abcdefghijklmnop"}"#)).await;
    assert_eq!(st, 502);
    assert_eq!(b, json!({"ok": false, "error": "Could not reach OpenRouter to validate the key"}));

    // Nothing listening at all.
    let r = rig_with(Some("http://127.0.0.1:1/credits"));
    let (st, _) = call(&r, "POST", "/api/settings/openrouter", Some(r#"{"key":"sk-or-v1-abcdefghijklmnop"}"#)).await;
    assert_eq!(st, 502);
    assert_eq!(config(&r), Value::Null);
}

#[tokio::test]
async fn key_body_validation_errors() {
    let r = rig_with(None);
    for (body, msg) in [
        (r#"{"key":123}"#, "key must be a string"),
        (r#"{"key":"   "}"#, "key must not be empty"),
        (r#"{}"#, "key must not be empty"),
        (r#"{"key":"has space inside"}"#, "key must not contain whitespace"),
    ] {
        for path in ["/api/settings/openrouter", "/api/settings/anthropic"] {
            let (st, b) = call(&r, "POST", path, Some(body)).await;
            assert_eq!(st, 400, "{path} {body}");
            assert_eq!(b, json!({"ok": false, "error": msg}), "{path} {body}");
        }
    }
    let (st, b) = call(&r, "POST", "/api/settings/anthropic", Some("not json")).await;
    assert_eq!((st.as_u16(), b["error"].as_str().unwrap()), (400, "body must be valid JSON"));
    let (st, b) = call(&r, "POST", "/api/settings/anthropic", Some("[1]")).await;
    assert_eq!((st.as_u16(), b["error"].as_str().unwrap()), (400, "body must be a JSON object"));
}

#[tokio::test]
async fn openrouter_ui_key_beats_env_and_delete_leaves_env() {
    let r = rig_with(None);
    r.env.lock().unwrap().insert("OPENROUTER_API_KEY".into(), "sk-or-env-key-0123456789".into());
    let (_, g) = call(&r, "GET", "/api/settings/openrouter", None).await;
    assert_eq!(g["source"], "env");
    // Save a UI key straight through the resolver (the POST validates live).
    KeyResolver::new(Arc::new(SettingsStore::new(r.dir.path()))).set_ui_key("openrouter", "sk-or-ui-key-0123456789").unwrap();
    let (_, g) = call(&r, "GET", "/api/settings/openrouter", None).await;
    assert_eq!(g["source"], "ui");
    let (st, d) = call(&r, "DELETE", "/api/settings/openrouter", None).await;
    assert_eq!(st, 200);
    assert_eq!(d, json!({"ok": true, "configured": true, "source": "env"}));
}

// ---- anthropic ----------------------------------------------------------

#[tokio::test]
async fn anthropic_roundtrip_and_env_delete_refusal() {
    let r = rig_with(None);
    let (st, b) = call(&r, "POST", "/api/settings/anthropic", Some(r#"{"key":"sk-ant-api03-abcdefghijklmnop"}"#)).await;
    assert_eq!(st, 200);
    assert_eq!(b, json!({"ok": true, "configured": true, "source": "ui", "masked": "sk-ant-a\u{2026}mnop"}));
    assert_eq!(config(&r), json!({"anthropic_api_key": "sk-ant-api03-abcdefghijklmnop"}));

    let (_, d) = call(&r, "DELETE", "/api/settings/anthropic", None).await;
    assert_eq!(d, json!({"ok": true, "removed": true, "configured": false, "source": null, "masked": null}));
    let (_, d) = call(&r, "DELETE", "/api/settings/anthropic", None).await;
    assert_eq!(d["removed"], false, "nothing to remove the second time");

    r.env.lock().unwrap().insert("ANTHROPIC_API_KEY".into(), "sk-ant-env-0123456789abcd".into());
    let (st, d) = call(&r, "DELETE", "/api/settings/anthropic", None).await;
    assert_eq!(st, 200);
    assert_eq!(d["ok"], false);
    assert_eq!(d["source"], "env");
    assert!(d["error"].as_str().unwrap().contains("ANTHROPIC_API_KEY"));
    assert!(!d.to_string().contains("env-0123456789"), "the env key must never be echoed unmasked");
}

// ---- plexar -------------------------------------------------------------

#[tokio::test]
async fn plexar_defaults_and_precedence_of_the_url() {
    let r = rig_with(None);
    let (_, g) = call(&r, "GET", "/api/settings/plexar", None).await;
    assert_eq!(g, json!({"base_url": "http://127.0.0.1:8760", "configured": false, "source": null, "masked": null, "cf_configured": false}));

    r.env.lock().unwrap().insert("COCKPIT_PLEXAR_URL".into(), "http://10.0.0.5:8760/".into());
    let (_, g) = call(&r, "GET", "/api/settings/plexar", None).await;
    assert_eq!(g["base_url"], "http://10.0.0.5:8760", "env URL, trailing slash stripped");

    // A stored settings value beats the env var.
    let (st, p) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"base_url":" https://llm.example.com// "}"#)).await;
    assert_eq!(st, 200);
    assert_eq!(p["base_url"], "https://llm.example.com");
    assert_eq!(p["ok"], true);

    // Empty clears the override and falls back to the environment.
    let (st, p) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"base_url":""}"#)).await;
    assert_eq!(st, 200);
    assert_eq!(p["base_url"], "http://10.0.0.5:8760");
}

#[tokio::test]
async fn plexar_cf_configured_needs_both_halves() {
    let r = rig_with(None);
    r.env.lock().unwrap().insert("COCKPIT_PLEXAR_CF_CLIENT_ID".into(), "id".into());
    let (_, g) = call(&r, "GET", "/api/settings/plexar", None).await;
    assert_eq!(g["cf_configured"], false);
    r.env.lock().unwrap().insert("COCKPIT_PLEXAR_CF_CLIENT_SECRET".into(), "secret".into());
    let (_, g) = call(&r, "GET", "/api/settings/plexar", None).await;
    assert_eq!(g["cf_configured"], true);
}

#[tokio::test]
async fn plexar_post_validation() {
    let r = rig_with(None);
    let (st, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"key":""}"#)).await;
    assert_eq!((st.as_u16(), b["error"].as_str().unwrap()), (400, "key must not be empty"));
    let (_, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"key":5}"#)).await;
    assert_eq!(b["error"], "key must not be empty");
    let (_, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"key":"a b"}"#)).await;
    assert_eq!(b["error"], "key must not contain whitespace");
    let (st, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"base_url":3}"#)).await;
    assert_eq!((st.as_u16(), b["error"].as_str().unwrap()), (400, "base_url must be a string"));
    let (_, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"base_url":"ftp://x"}"#)).await;
    assert_eq!(b["error"], "base_url must start with http:// or https://");
    let (st, b) = call(&r, "POST", "/api/settings/plexar", Some("[1]")).await;
    assert_eq!(st, 422);
    assert!(b["detail"].is_array());
}

#[tokio::test]
async fn plexar_key_survives_a_later_bad_base_url_and_is_never_returned() {
    let r = rig_with(None);
    let (st, b) = call(&r, "POST", "/api/settings/plexar", Some(r#"{"key":"plx_abcdefghijklmnop","base_url":"nope"}"#)).await;
    assert_eq!(st, 400);
    assert_eq!(b["error"], "base_url must start with http:// or https://");
    assert_eq!(config(&r), json!({"plexar_api_key": "plx_abcdefghijklmnop"}), "sequential, not atomic, as in Python");
    let (_, g) = call(&r, "GET", "/api/settings/plexar", None).await;
    assert_eq!(g["configured"], true);
    assert_eq!(g["source"], "ui");
    assert_eq!(g["masked"], "plx_abcd\u{2026}mnop");
    assert!(!g.to_string().contains("abcdefghijklm"));
}

#[tokio::test]
async fn plexar_delete_refuses_to_pretend_about_an_env_key() {
    let r = rig_with(None);
    call(&r, "POST", "/api/settings/plexar", Some(r#"{"key":"plx_abcdefghijklmnop"}"#)).await;
    let (_, d) = call(&r, "DELETE", "/api/settings/plexar", None).await;
    assert_eq!(d, json!({"ok": true, "configured": false, "source": null}));

    r.env.lock().unwrap().insert("COCKPIT_PLEXAR_KEY".into(), "plx_envkey_0123456789".into());
    let (st, d) = call(&r, "DELETE", "/api/settings/plexar", None).await;
    assert_eq!(st, 200);
    assert_eq!(d["ok"], false);
    assert_eq!(d["source"], "env");
    assert_eq!(d["configured"], true);
}

// ---- guard + reveal -----------------------------------------------------

#[tokio::test]
async fn every_route_is_origin_guarded() {
    let r = rig_with(None);
    for (m, p) in [
        ("GET", "/api/settings/openrouter"),
        ("DELETE", "/api/settings/openrouter"),
        ("GET", "/api/settings/anthropic"),
        ("GET", "/api/settings/plexar"),
        ("POST", "/api/settings/reveal"),
    ] {
        let (st, b) = call_h(&r, m, p, None, &[("origin", "http://evil.example")]).await;
        assert_eq!(st, 403, "{m} {p}");
        assert_eq!(b["error"], "forbidden");
        // Positive twin: the allowlisted origin gets through. (Not for reveal:
        // that would open a real file-manager window from a unit test.)
        if p != "/api/settings/reveal" {
            let (st, _) = call_h(&r, m, p, None, &[("origin", "http://localhost:8520")]).await;
            assert_ne!(st, 403, "{m} {p}");
        }
    }
}

// ----- import-keys --------------------------------------------------------

const SECRETS: [&str; 5] = ["sk-or-SECRETVALUE-1", "sk-ant-SECRETVALUE-2", "plx_SECRETVALUE-3", "hk-SECRETVALUE-4", "cf-SECRETVALUE-5"];

fn import_rig(source: Option<&Path>) -> Rig {
    let mut r = rig_with(None);
    let api = KeysApi::new(Arc::new(SettingsStore::new(r.dir.path()))).with_import_source(source.map(Path::to_path_buf));
    r.app = router(Arc::new(api));
    r
}

fn write_source(dir: &Path) {
    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string(&json!({
            "openrouter_api_key": SECRETS[0], "anthropic_api_key": SECRETS[1], "plexar_api_key": SECRETS[2],
            "plexar_harness_key": SECRETS[3], "cloudflare_tunnel_token": SECRETS[4],
            "peer_tokens": {"x": "NOT-A-PROVIDER-SECRET"}
        }))
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn import_keys_copies_only_provider_secrets_and_never_echoes_them() {
    let src = tempfile::tempdir().unwrap();
    write_source(src.path());
    let before = std::fs::read(src.path().join("config.json")).unwrap();
    let r = import_rig(Some(src.path()));
    let (st, body) = call(&r, "POST", "/api/settings/import-keys", Some("{}")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["imported"], json!(["openrouter", "anthropic", "plexar", "harness", "cloudflare_tunnel"]));
    let text = body.to_string();
    // The log line is built from the same names the body carries.
    let names: Vec<&str> = body["imported"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    let log = import_log_line(&names, &[], false);
    assert!(log.contains("openrouter"));
    for s in SECRETS {
        assert!(!text.contains(s), "value in response");
        assert!(!log.contains(s), "value in log");
    }
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["openrouter_api_key"], SECRETS[0]);
    assert_eq!(cfg["cloudflare_tunnel_token"], SECRETS[4]);
    assert!(cfg.get("peer_tokens").is_none(), "only the listed provider secrets are copied");
    assert_eq!(std::fs::read(src.path().join("config.json")).unwrap(), before, "source is read-only");
    assert!(!r.dir.path().join("settings.json").exists() || !std::fs::read_to_string(r.dir.path().join("settings.json")).unwrap().contains("SECRETVALUE"));
}

#[tokio::test]
async fn import_keys_keeps_existing_unless_overwrite() {
    let src = tempfile::tempdir().unwrap();
    write_source(src.path());
    let r = import_rig(Some(src.path()));
    std::fs::write(r.dir.path().join("config.json"), r#"{"openrouter_api_key":"mine","plexar_api_key":""}"#).unwrap();
    let (st, body) = call(&r, "POST", "/api/settings/import-keys", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["skipped_existing"], json!(["openrouter"]));
    assert!(body["imported"].as_array().unwrap().contains(&json!("plexar")), "an empty key is not 'set'");
    let cfg = |r: &Rig| -> Value { serde_json::from_str(&std::fs::read_to_string(r.dir.path().join("config.json")).unwrap()).unwrap() };
    assert_eq!(cfg(&r)["openrouter_api_key"], "mine");
    let (_, body) = call(&r, "POST", "/api/settings/import-keys", Some(r#"{"overwrite": true}"#)).await;
    assert!(body["imported"].as_array().unwrap().contains(&json!("openrouter")));
    assert_eq!(cfg(&r)["openrouter_api_key"], SECRETS[0]);
    assert!(!body.to_string().contains("SECRETVALUE"));
    assert_eq!(call(&r, "POST", "/api/settings/import-keys", Some(r#"{"overwrite":"yes"}"#)).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn import_keys_missing_source_is_a_clean_answer() {
    let src = tempfile::tempdir().unwrap();
    for r in [import_rig(None), import_rig(Some(src.path())), import_rig(Some(&src.path().join("nope")))] {
        let (st, body) = call(&r, "POST", "/api/settings/import-keys", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["source_found"], false);
        assert_eq!(body["imported"], json!([]));
        assert!(!r.dir.path().join("config.json").exists());
    }
    std::fs::write(src.path().join("config.json"), "not json").unwrap();
    let (st, body) = call(&import_rig(Some(src.path())), "POST", "/api/settings/import-keys", None).await;
    assert_eq!((st, body["source_found"].clone()), (StatusCode::OK, json!(false)));
}

#[tokio::test]
async fn import_keys_is_origin_guarded() {
    let src = tempfile::tempdir().unwrap();
    write_source(src.path());
    let r = import_rig(Some(src.path()));
    let (st, _) = call_h(&r, "POST", "/api/settings/import-keys", None, &[("origin", "http://evil.example")]).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(!r.dir.path().join("config.json").exists());
}
