//! Ports of web/tests/test_anthropic_usage.py.

use super::*;
use crate::m3_support::testsrv::{self, Canned};
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn creds(dir: &std::path::Path, body: &str) -> PathBuf {
    let p = dir.join(".credentials.json");
    std::fs::write(&p, body).unwrap();
    p
}

fn good_creds(dir: &std::path::Path) -> PathBuf {
    creds(dir, r#"{"claudeAiOauth": {"accessToken": "tok-123", "refreshToken": "ref-456"}}"#)
}

fn live_payload() -> String {
    json!({
        "limits": [
            {"kind": "weekly_all", "group": "weekly", "percent": 41.0, "severity": "normal", "resets_at": "2026-07-25T00:00:00Z", "is_active": true},
            {"kind": "session", "group": "session", "percent": 12, "severity": "warn", "resets_at": "2026-07-20T15:00:00Z", "is_active": true},
            {"kind": "weekly_sonnet", "group": "weekly", "percent": 7.5},
        ],
        "extra_usage": {"is_enabled": true, "utilization": 3.2, "monthly_limit": 100, "used_credits": 3.2, "currency": "USD", "spend_limit_reached": false},
    })
    .to_string()
}

fn svc(dir: &std::path::Path, url: &str) -> AnthropicUsage {
    AnthropicUsage::new().with_credentials_path(good_creds(dir)).with_url(url)
}

// -- credentials -------------------------------------------------------------------

#[test]
fn missing_malformed_and_api_key_only_credentials_are_none() {
    let d = tempfile::tempdir().unwrap();
    assert!(read_token_from_path(&d.path().join("nope.json")).is_none());
    assert!(read_token_from_path(&creds(d.path(), "{not json")).is_none());
    assert!(read_token_from_path(&creds(d.path(), r#"{"apiKey": "sk-x"}"#)).is_none());
    assert!(read_token_from_path(&creds(d.path(), r#"{"claudeAiOauth": {"accessToken": ""}}"#)).is_none());
    assert_eq!(read_token_from_path(&good_creds(d.path())).as_deref(), Some("tok-123"));
}

#[test]
fn credentials_path_precedence_is_override_then_env_then_home() {
    let d = tempfile::tempdir().unwrap();
    let s = AnthropicUsage::new().with_credentials_path(d.path().join("x.json"));
    assert_eq!(s.credentials_path(), d.path().join("x.json"));
    let home = AnthropicUsage::new().credentials_path();
    // Without an env override the default is under ~/.claude (the env var is
    // not set by the test harness; assert only the shape when it is unset).
    if std::env::var_os(CREDENTIALS_ENV).is_none() {
        assert!(home.ends_with(std::path::Path::new(".claude").join(".credentials.json")));
    }
}

// -- normalize ---------------------------------------------------------------------

#[test]
fn normalize_orders_session_first_labels_and_keeps_extra_usage() {
    let n = normalize(&serde_json::from_str(&live_payload()).unwrap());
    assert_eq!(n["available"], true);
    assert_eq!(n["reason"], Value::Null);
    let kinds: Vec<&str> = n["limits"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["session", "weekly_all", "weekly_sonnet"]);
    assert_eq!(n["limits"][0]["label"], "Current session");
    assert_eq!(n["limits"][0]["percent"], 12.0);
    assert_eq!(n["limits"][0]["severity"], "warn");
    assert_eq!(n["limits"][1]["label"], "Current week (all models)");
    assert_eq!(n["limits"][2]["severity"], "normal", "default severity");
    assert_eq!(n["limits"][2]["is_active"], false);
    assert_eq!(n["extra_usage"]["currency"], "USD");
    assert_eq!(n["extra_usage"]["spend_limit_reached"], false);
    assert!(n["fetched_at"].as_f64().unwrap() > 1.0e9);
}

#[test]
fn null_percent_is_dropped_not_coerced_to_zero() {
    let n = normalize(&json!({"limits": [
        {"kind": "session", "group": "session", "percent": null},
        {"kind": "weekly_all", "group": "weekly"},
        {"kind": "weekly_opus", "group": "weekly", "percent": "12"},
        {"kind": "weekly_fable", "group": "weekly", "percent": 0},
        "junk",
    ]}));
    let kinds: Vec<&str> = n["limits"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["weekly_fable"], "a measured 0 is kept; null/missing/string are not");
}

#[test]
fn unknown_limit_kinds_are_passed_through_with_a_derived_label() {
    let n = normalize(&json!({"limits": [
        {"kind": "weekly_cowork_beta", "group": "weekly", "percent": 1},
        {"kind": "monthly_thing", "group": "monthly", "percent": 2},
        {"percent": 3},
    ]}));
    let labels: Vec<&str> = n["limits"].as_array().unwrap().iter().map(|l| l["label"].as_str().unwrap()).collect();
    // sorted: weekly group first (rank 1), then unknown groups (rank 2) by kind
    assert_eq!(labels, ["Current week (Cowork Beta)", "Monthly thing", "Unknown"]);
}

#[test]
fn disabled_or_absent_extra_usage_is_null() {
    assert_eq!(normalize(&json!({"limits": [], "extra_usage": {"is_enabled": false}}))["extra_usage"], Value::Null);
    assert_eq!(normalize(&json!({"limits": []}))["extra_usage"], Value::Null);
}

// -- fetch -------------------------------------------------------------------------

#[tokio::test]
async fn no_credentials_reports_reason_and_is_not_cached() {
    let d = tempfile::tempdir().unwrap();
    let s = AnthropicUsage::new().with_credentials_path(d.path().join("none.json"));
    let r = s.fetch_usage(false).await;
    assert_eq!((r["available"].clone(), r["reason"].as_str()), (json!(false), Some("no_credentials")));
    assert_eq!(r["limits"], json!([]));
    // Logging in is picked up on the very next call.
    std::fs::write(d.path().join("none.json"), r#"{"claudeAiOauth": {"accessToken": "t"}}"#).unwrap();
    let srv = testsrv::spawn(vec![Canned::json(200, &live_payload())]).await;
    let s = s.with_url(srv.url.clone());
    assert_eq!(s.fetch_usage(false).await["available"], true);
}

#[tokio::test]
async fn fetch_sends_the_cli_headers_and_normalizes() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(200, &live_payload())]).await;
    let r = svc(d.path(), &srv.url).fetch_usage(false).await;
    assert_eq!(r["available"], true);
    assert_eq!(r["limits"].as_array().unwrap().len(), 3);
    let req = srv.requests()[0].to_lowercase();
    assert!(req.starts_with("get "), "{req}");
    assert!(req.contains("authorization: bearer tok-123"));
    assert!(req.contains("anthropic-beta: oauth-2025-04-20"));
}

#[tokio::test]
async fn a_401_reports_expired_and_never_refreshes_the_token() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(401, "{}")]).await;
    let r = svc(d.path(), &srv.url).fetch_usage(false).await;
    assert_eq!(r["reason"], "expired");
    assert!(r["detail"].as_str().unwrap().contains("Run any `claude` command"));
    assert_eq!(srv.hits(), 1, "exactly one request: no refresh round-trip");
    assert!(srv.requests().iter().all(|q| q.starts_with("GET ")), "no token POST was attempted");
    // The credentials file is untouched (the refresh token is the CLI's).
    assert!(std::fs::read_to_string(d.path().join(".credentials.json")).unwrap().contains("ref-456"));
    let srv2 = testsrv::spawn(vec![Canned::json(403, "{}")]).await;
    assert_eq!(svc(d.path(), &srv2.url).fetch_usage(false).await["reason"], "expired");
}

#[tokio::test]
async fn network_error_non_json_and_wrong_shape_are_reported() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(svc(d.path(), "http://127.0.0.1:1").fetch_usage(false).await["reason"], "unreachable");
    let srv = testsrv::spawn(vec![Canned::json(200, "<html>nope</html>")]).await;
    assert_eq!(svc(d.path(), &srv.url).fetch_usage(false).await["reason"], "bad_response");
    let srv = testsrv::spawn(vec![Canned::json(200, r#"{"hello": "world"}"#)]).await;
    assert_eq!(svc(d.path(), &srv.url).fetch_usage(false).await["reason"], "bad_response");
    let srv = testsrv::spawn(vec![Canned::json(200, r#"[1,2]"#)]).await;
    assert_eq!(svc(d.path(), &srv.url).fetch_usage(false).await["reason"], "bad_response");
    let srv = testsrv::spawn(vec![Canned::json(500, "{}")]).await;
    let r = svc(d.path(), &srv.url).fetch_usage(false).await;
    assert_eq!((r["reason"].as_str(), r["detail"].as_str()), (Some("bad_response"), Some("Usage API returned HTTP 500.")));
}

#[tokio::test]
async fn successes_are_cached_and_force_bypasses_the_cache() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(200, &live_payload())]).await;
    let s = svc(d.path(), &srv.url);
    let a = s.fetch_usage(false).await;
    let b = s.fetch_usage(false).await;
    assert_eq!(a, b);
    assert_eq!(srv.hits(), 1);
    s.fetch_usage(true).await;
    assert_eq!(srv.hits(), 2);
    s.reset_cache();
    s.fetch_usage(false).await;
    assert_eq!(srv.hits(), 3);
}

#[tokio::test]
async fn failures_are_cached_briefly_so_a_persistent_error_does_not_hammer() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(401, "{}")]).await;
    let s = svc(d.path(), &srv.url);
    s.fetch_usage(false).await;
    s.fetch_usage(false).await;
    s.fetch_usage(false).await;
    assert_eq!(srv.hits(), 1);
    // ...but only for the failure TTL, not the 5-minute success TTL.
    assert_eq!(lock(&s.state).ttl, FAILURE_CACHE_TTL);
}

#[tokio::test]
async fn a_429_backs_off_and_even_force_cannot_override_it() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(429, "{}")]).await;
    let s = svc(d.path(), &srv.url);
    let r = s.fetch_usage(false).await;
    assert_eq!(r["reason"], "rate_limited");
    assert_eq!(srv.hits(), 1);
    assert_eq!(s.fetch_usage(true).await["reason"], "rate_limited");
    assert_eq!(s.fetch_usage(false).await["reason"], "rate_limited");
    assert_eq!(srv.hits(), 1, "no further request while backed off");
    let until = lock(&s.state).blocked_until.unwrap();
    assert!(until > Instant::now() + Duration::from_secs(800), "default 900 s backoff");
}

#[tokio::test]
async fn a_429_honours_retry_after_and_keeps_the_last_good_reading() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![
        Canned::json(200, &live_payload()),
        Canned { status: 429, headers: vec![("Retry-After", "7".into())], body: "{}".into() },
    ])
    .await;
    let s = svc(d.path(), &srv.url);
    let good = s.fetch_usage(false).await;
    assert_eq!(good["available"], true);
    let throttled = s.fetch_usage(true).await;
    assert_eq!(throttled, good, "being throttled says nothing about the quota");
    let until = lock(&s.state).blocked_until.unwrap();
    let left = until.saturating_duration_since(Instant::now());
    assert!(left <= Duration::from_secs(7) && left > Duration::from_secs(5), "{left:?}");
}

#[tokio::test]
async fn route_is_always_200_and_parses_refresh() {
    let d = tempfile::tempdir().unwrap();
    let srv = testsrv::spawn(vec![Canned::json(200, &live_payload())]).await;
    let app = router::<()>(Arc::new(svc(d.path(), &srv.url)));
    for (uri, expected_hits) in [("/api/anthropic/usage", 1), ("/api/anthropic/usage", 1), ("/api/anthropic/usage?refresh=true", 2)] {
        let resp = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), 200);
        let b: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(b["available"], true);
        assert_eq!(srv.hits(), expected_hits, "{uri}");
    }
    // No credentials at all: still 200.
    let none = router::<()>(Arc::new(AnthropicUsage::new().with_credentials_path(d.path().join("missing.json"))));
    let resp = none.oneshot(Request::builder().uri("/api/anthropic/usage").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), 200);
}

#[test]
fn the_token_never_appears_in_any_payload() {
    let n = normalize(&serde_json::from_str(&live_payload()).unwrap());
    assert!(!n.to_string().contains("tok-123"));
    assert!(!unavailable("expired", "x").to_string().contains("tok-"));
}
