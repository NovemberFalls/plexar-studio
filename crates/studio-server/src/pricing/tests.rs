//! Ports of web/tests/test_pricing_store.py.

use super::*;
use crate::m3_support::testsrv::{self, Canned};
use axum::{body::Body, http::Request};
use chrono::TimeZone;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn store() -> (tempfile::TempDir, PricingStore) {
    let d = tempfile::tempdir().unwrap();
    let s = PricingStore::open(&d.path().join("pricing.sqlite3")).unwrap();
    (d, s)
}

fn row(model: &str, input: Option<f64>, output: Option<f64>) -> PriceInput {
    PriceInput {
        model: model.into(),
        provider: "p".into(),
        input_per_mtok: input,
        output_per_mtok: output,
        cache_read_per_mtok: None,
        cache_write_per_mtok: None,
    }
}

#[test]
fn unchanged_price_on_second_poll_writes_no_row() {
    let (_d, s) = store();
    assert_eq!(s.record_snapshot(&[row("m", Some(1.0), Some(2.0))], "openrouter", Some("2026-07-01T00:00:00+00:00")), 1);
    assert_eq!(s.record_snapshot(&[row("m", Some(1.0), Some(2.0))], "openrouter", Some("2026-07-02T00:00:00+00:00")), 0);
    assert_eq!(s.count_rows(), 1);
}

#[test]
fn changed_price_appends_and_never_moves_an_old_timestamps_price() {
    let (_d, s) = store();
    s.record_snapshot(&[row("m", Some(1.0), Some(2.0))], "openrouter", Some("2026-07-01T00:00:00+00:00"));
    s.record_snapshot(&[row("m", Some(9.0), Some(2.0))], "openrouter", Some("2026-07-10T00:00:00+00:00"));
    assert_eq!(s.count_rows(), 2);
    assert_eq!(s.price_for("m", "2026-07-05T00:00:00+00:00").unwrap().input_per_mtok, Some(1.0));
    assert_eq!(s.price_for("m", "2026-07-11T00:00:00+00:00").unwrap().input_per_mtok, Some(9.0));
    // Same answer asked again after later writes: append-only.
    s.record_snapshot(&[row("m", Some(100.0), Some(2.0))], "openrouter", Some("2026-08-01T00:00:00+00:00"));
    assert_eq!(s.price_for("m", "2026-07-05T00:00:00+00:00").unwrap().input_per_mtok, Some(1.0));
    assert_eq!(s.price_history("m").len(), 3);
}

#[test]
fn price_for_before_any_snapshot_or_unknown_model_is_none() {
    let (_d, s) = store();
    assert!(s.price_for("m", "2026-07-01T00:00:00+00:00").is_none());
    s.record_snapshot(&[row("m", Some(1.0), Some(2.0))], "x", Some("2026-07-10T00:00:00+00:00"));
    assert!(s.price_for("m", "2026-07-01T00:00:00+00:00").is_none(), "not yet in effect");
    assert!(s.price_for("other", "2027-01-01T00:00:00+00:00").is_none());
    assert!(s.price_for("", "2027-01-01T00:00:00+00:00").is_none());
}

#[test]
fn none_to_zero_is_a_change() {
    let (_d, s) = store();
    s.record_snapshot(&[row("m", None, None)], "x", Some("2026-07-01T00:00:00+00:00"));
    assert_eq!(s.record_snapshot(&[row("m", Some(0.0), Some(0.0))], "x", Some("2026-07-02T00:00:00+00:00")), 1);
    assert_eq!(s.record_snapshot(&[row("m", Some(0.0), Some(0.0))], "x", Some("2026-07-03T00:00:00+00:00")), 0);
}

#[test]
fn longest_prefix_resolution_and_exact_wins() {
    let (_d, s) = store();
    s.seed(&[row("claude-opus", Some(5.0), Some(25.0)), row("claude-opus-4", Some(15.0), Some(75.0))], "default");
    assert_eq!(s.price_for("claude-opus-4-20260101", "2026-01-01T00:00:00Z").unwrap().model, "claude-opus-4");
    assert_eq!(s.price_for("claude-opus-5-x", "2026-01-01T00:00:00Z").unwrap().model, "claude-opus");
    assert_eq!(s.price_for("claude-opus", "2026-01-01T00:00:00Z").unwrap().model, "claude-opus");
    // OpenRouter ids stay exact: no prefix of "deepseek/x" is stored.
    assert!(s.price_for("deepseek/x", "2026-01-01T00:00:00Z").is_none());
}

#[test]
fn latest_prices_returns_one_current_row_per_model() {
    let (_d, s) = store();
    s.record_snapshot(&[row("a", Some(1.0), None), row("b", Some(2.0), None)], "x", Some("2026-07-01T00:00:00+00:00"));
    s.record_snapshot(&[row("a", Some(3.0), None)], "x", Some("2026-07-02T00:00:00+00:00"));
    let l = s.latest_prices();
    assert_eq!(l.len(), 2);
    assert_eq!((l[0].model.as_str(), l[0].input_per_mtok), ("a", Some(3.0)));
    assert_eq!(s.latest_price("a").unwrap().input_per_mtok, Some(3.0));
}

#[test]
fn seed_is_epoch_effective_and_idempotent() {
    let (_d, s) = store();
    assert_eq!(s.seed(&[row("m", Some(1.0), Some(2.0))], "default"), 1);
    assert_eq!(s.seed(&[row("m", Some(1.0), Some(2.0))], "default"), 0);
    assert_eq!(s.price_history("m")[0].effective_from, EPOCH);
    assert!(s.price_for("m", "1999-01-01T00:00:00+00:00").is_some());
}

#[test]
fn junk_rows_and_empty_input_are_ignored() {
    let (_d, s) = store();
    assert_eq!(s.record_snapshot(&[], "x", None), 0);
    assert_eq!(s.record_snapshot(&[row("   ", Some(1.0), None)], "x", None), 0);
    assert_eq!(s.count_rows(), 0);
}

// -- OpenRouter parsing -----------------------------------------------------------

#[test]
fn per_mtok_conversion_and_distinctions() {
    assert_eq!(per_mtok(&json!("0.000003")), Some(0.000003 * 1_000_000.0));
    assert_eq!(per_mtok(&json!("0")), Some(0.0), "an explicit 0 is FREE");
    assert_eq!(per_mtok(&json!(0)), Some(0.0));
    assert_eq!(per_mtok(&json!(0.000002)), Some(0.000002 * 1_000_000.0));
    for none in [json!(null), json!(""), json!("   "), json!("abc"), json!("-1"), json!(-1), json!(true), json!(false)] {
        assert_eq!(per_mtok(&none), None, "{none}");
    }
}

#[test]
fn parse_distinguishes_free_from_missing_and_reads_cache_and_provider() {
    let payload = json!({"data": [
        {"id": "x/free", "pricing": {"prompt": "0", "completion": "0"}},
        {"id": "x/partial", "pricing": {"prompt": "0.000001"}},
        {"id": "y/cache", "pricing": {"prompt": "0.000001", "completion": "0.000002",
            "input_cache_read": "0.0000001", "input_cache_write": "0.00000125"}},
        {"id": "bare", "pricing": {"prompt": "0.000001"}},
    ]});
    let rows = parse_openrouter_models(&payload);
    assert_eq!(rows.len(), 4);
    assert_eq!((rows[0].input_per_mtok, rows[0].output_per_mtok), (Some(0.0), Some(0.0)));
    assert_eq!((rows[1].input_per_mtok.is_some(), rows[1].output_per_mtok), (true, None));
    assert_eq!(rows[2].cache_read_per_mtok.map(|v| (v * 1e6).round()), Some(100000.0));
    assert!(rows[2].cache_write_per_mtok.is_some());
    assert_eq!(rows[0].provider, "x");
    assert_eq!(rows[3].provider, "openrouter");
}

#[test]
fn parse_skips_junk_without_dropping_siblings_and_rejects_wrong_shapes() {
    let payload = json!({"data": [
        "junk", 5, null,
        {"id": 7, "pricing": {"prompt": "1"}},
        {"id": "  ", "pricing": {"prompt": "1"}},
        {"id": "nopricing"},
        {"id": "allnull", "pricing": {"prompt": null, "completion": "bad"}},
        {"id": "good/one", "pricing": {"prompt": "0.000001"}},
    ]});
    let rows = parse_openrouter_models(&payload);
    assert_eq!(rows.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["good/one"]);
    for bad in [json!([]), json!(null), json!("x"), json!({"data": "nope"}), json!({"nodata": []})] {
        assert!(parse_openrouter_models(&bad).is_empty());
    }
}

// -- refresh ------------------------------------------------------------------------

fn or_payload(prompt: &str) -> Value {
    json!({"data": [{"id": "a/m", "pricing": {"prompt": prompt, "completion": "0.000002"}}]})
}

#[test]
fn refresh_records_then_second_time_writes_no_rows_but_updates_last_refresh() {
    let (_d, s) = store();
    let r = s.apply_openrouter_fetch(Ok(or_payload("0.000001")), "2026-07-01T00:00:00+00:00");
    assert!(r.ok);
    assert_eq!((r.models_seen, r.rows_written), (1, 1));
    assert_eq!(s.last_refresh(SOURCE_OPENROUTER).as_deref(), Some("2026-07-01T00:00:00+00:00"));
    let r2 = s.apply_openrouter_fetch(Ok(or_payload("0.000001")), "2026-07-02T00:00:00+00:00");
    assert!(r2.ok);
    assert_eq!(r2.rows_written, 0);
    assert_eq!(s.last_refresh(SOURCE_OPENROUTER).as_deref(), Some("2026-07-02T00:00:00+00:00"));
    assert_eq!(s.count_rows(), 1);
}

#[test]
fn failures_change_nothing_and_leave_the_poll_due() {
    let (_d, s) = store();
    s.apply_openrouter_fetch(Ok(or_payload("0.000001")), "2026-07-01T00:00:00+00:00");
    let before = s.count_rows();
    for bad in [
        Err("network down".to_string()),
        Ok(json!({"data": []})),
        Ok(json!(["not", "an", "object"])),
    ] {
        let r = s.apply_openrouter_fetch(bad, "2026-07-03T00:00:00+00:00");
        assert!(!r.ok);
        assert!(r.error.is_some());
        assert_eq!((r.models_seen, r.rows_written), (0, 0));
    }
    assert_eq!(s.count_rows(), before);
    // last_success is NOT advanced by failures; last_attempt is.
    assert_eq!(s.last_refresh(SOURCE_OPENROUTER).as_deref(), Some("2026-07-01T00:00:00+00:00"));
    let log = s.refresh_log();
    assert_eq!(log["openrouter"]["last_attempt"], "2026-07-03T00:00:00+00:00");
    assert!(log["openrouter"]["last_error"].is_string());
}

#[test]
fn refresh_due_cadence_and_unparsable_timestamps() {
    let (_d, s) = store();
    let now = chrono::Utc.with_ymd_and_hms(2026, 7, 2, 0, 0, 0).unwrap();
    assert!(s.refresh_due_with(SOURCE_OPENROUTER, Some(now), 24.0), "fresh store is due");
    s.mark_refresh(SOURCE_OPENROUTER, "2026-07-01T20:00:00+00:00", true, 1, 1, None);
    assert!(!s.refresh_due_with(SOURCE_OPENROUTER, Some(now), 24.0), "4h old");
    assert!(s.refresh_due_with(SOURCE_OPENROUTER, Some(now), 3.0), "older than a 3h cadence");
    assert_eq!(
        s.next_refresh_with(SOURCE_OPENROUTER, 24.0).as_deref(),
        Some("2026-07-02T20:00:00+00:00")
    );
    s.mark_refresh(SOURCE_OPENROUTER, "garbage", true, 1, 1, None);
    assert!(s.refresh_due_with(SOURCE_OPENROUTER, Some(now), 24.0));
    assert_eq!(s.next_refresh_with(SOURCE_OPENROUTER, 24.0), None);
}

#[test]
fn refresh_hours_env_parsing() {
    assert_eq!(refresh_hours_from(None), 24.0);
    assert_eq!(refresh_hours_from(Some("6")), 6.0);
    assert_eq!(refresh_hours_from(Some("0.5")), 0.5);
    for bad in ["abc", "0", "-3", ""] {
        assert_eq!(refresh_hours_from(Some(bad)), 24.0, "{bad:?}");
    }
}

#[test]
fn json_seed_rows_read_the_embedded_file_and_never_fail_on_bad_input() {
    let rows = load_json_seed_rows();
    let opus = rows.iter().find(|r| r.model == "opus").unwrap();
    assert_eq!((opus.input_per_mtok, opus.output_per_mtok), (Some(5.0), Some(25.0)));
    assert!(opus.cache_read_per_mtok.is_none());
    assert!(seed_rows_from_str("{not json").is_empty());
    assert!(seed_rows_from_str(r#"{"models": "x"}"#).is_empty());
    assert_eq!(seed_rows_from_str(r#"[{"id":"bare","input_per_mtok":1,"output_per_mtok":2}]"#).len(), 1);
    assert!(load_json_seed_rows_from(Path::new("/no/such/file.json")).is_empty());
}

#[test]
fn reference_models_falls_back_to_the_four_defaults() {
    assert_eq!(reference_models().as_array().unwrap().len(), 4);
    let fb = reference_models_from("garbage");
    assert_eq!(fb[0]["id"], "claude-sonnet");
    assert_eq!(fb[3]["id"], "fable");
    assert_eq!(fb[0]["fetched_at"], Value::Null);
    assert_eq!(reference_models_from(r#"{"models": []}"#)[1]["id"], "claude-opus");
}

#[test]
fn reopening_the_store_preserves_history() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("pricing.sqlite3");
    {
        let s = PricingStore::open(&p).unwrap();
        s.record_snapshot(&[row("m", Some(1.0), Some(2.0))], "x", Some("2026-07-01T00:00:00+00:00"));
    }
    let s = PricingStore::open(&p).unwrap();
    assert_eq!(s.count_rows(), 1);
}

#[test]
fn schema_matches_the_python_ddl_exactly() {
    let (_d, s) = store();
    let g = lock(&s.inner);
    let cols: Vec<(String, String)> = g
        .conn
        .prepare("PRAGMA table_info(model_prices)")
        .unwrap()
        .query_map([], |r| Ok((r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(
        names,
        ["model", "provider", "input_per_mtok", "output_per_mtok", "cache_read_per_mtok", "cache_write_per_mtok", "effective_from", "source"]
    );
    let idx: i64 = g
        .conn
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('idx_model_prices_model','idx_model_prices_source')", [], |r| r.get(0))
        .unwrap();
    assert_eq!(idx, 2);
    let mode: String = g.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
}

// -- network + routes --------------------------------------------------------------------

#[tokio::test]
async fn fetch_works_without_a_key_and_sends_one_when_configured() {
    let srv = testsrv::spawn(vec![Canned::json(200, &or_payload("0.000001").to_string())]).await;
    let v = fetch_openrouter(&srv.url, None).await.unwrap();
    assert!(v.get("data").is_some());
    assert!(!srv.requests()[0].to_lowercase().contains("authorization"));
    fetch_openrouter(&srv.url, Some("sk-test")).await.unwrap();
    assert!(srv.requests()[1].to_lowercase().contains("authorization: bearer sk-test"));
}

#[tokio::test]
async fn fetch_reports_http_errors_and_non_json() {
    let srv = testsrv::spawn(vec![Canned::json(500, "{}"), Canned::json(200, "not json")]).await;
    assert_eq!(fetch_openrouter(&srv.url, None).await.unwrap_err(), "HTTP Error 500");
    assert!(fetch_openrouter(&srv.url, None).await.is_err());
    assert!(fetch_openrouter("http://127.0.0.1:1", None).await.is_err());
}

async fn call(app: Router, method: &str, uri: &str) -> (axum::http::StatusCode, Value) {
    let req = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let st = resp.status();
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn routes_pricing_payload_manual_refresh_and_failure_is_200() {
    let (_d, s) = store();
    let s = Arc::new(s);
    let ok = testsrv::spawn(vec![Canned::json(200, &or_payload("0.000001").to_string())]).await;
    let api = Arc::new(PricingApi::new(s.clone()).with_url(ok.url.clone()).with_key(Arc::new(|| Some("k".into()))));
    let app = router::<()>(api);

    let (st, b) = call(app.clone(), "GET", "/api/pricing").await;
    assert_eq!(st, 200);
    assert_eq!(b["models"], json!([]));
    assert_eq!(b["last_refresh"], json!({"openrouter": null, "json": null}));
    assert_eq!(b["next_refresh"], Value::Null);
    assert!(b["refresh_hours"].is_number());

    let (st, b) = call(app.clone(), "POST", "/api/pricing/refresh").await;
    assert_eq!(st, 200);
    assert_eq!(b["refresh"]["ok"], true);
    assert_eq!(b["refresh"]["source"], "openrouter");
    assert_eq!((b["refresh"]["models_seen"].as_i64(), b["refresh"]["rows_written"].as_i64()), (Some(1), Some(1)));
    assert_eq!(b["models"][0]["model"], "a/m");
    assert!(b["last_refresh"]["openrouter"].is_string());
    assert!(ok.requests()[0].to_lowercase().contains("authorization: bearer k"));

    let (st, b) = call(app.clone(), "GET", "/api/pricing/models").await;
    assert_eq!((st.as_u16(), b.as_array().map(|a| a.len())), (200, Some(4)));

    // A failed poll is a reportable 200 that leaves prices untouched.
    let down = Arc::new(PricingApi::new(s.clone()).with_url("http://127.0.0.1:1"));
    let (st, b) = call(router::<()>(down), "POST", "/api/pricing/refresh").await;
    assert_eq!(st, 200);
    assert_eq!(b["refresh"]["ok"], false);
    assert!(b["refresh"]["error"].is_string());
    assert_eq!(b["models"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn refresh_loop_skips_when_not_due_and_polls_when_due() {
    let (_d, s) = store();
    let s = Arc::new(s);
    let srv = testsrv::spawn(vec![Canned::json(200, &or_payload("0.000001").to_string())]).await;
    let api = Arc::new(PricingApi::new(s.clone()).with_url(srv.url.clone()));

    // Recent success => not due => no request.
    s.mark_refresh(SOURCE_OPENROUTER, &now_iso(), true, 1, 1, None);
    let h = tokio::spawn(refresh_loop_with(api.clone(), Duration::from_millis(20)));
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.abort();
    assert_eq!(srv.hits(), 0);

    // Stale => due => polls.
    s.mark_refresh(SOURCE_OPENROUTER, "2000-01-01T00:00:00+00:00", true, 1, 1, None);
    let h = tokio::spawn(refresh_loop_with(api, Duration::from_millis(20)));
    for _ in 0..50 {
        if srv.hits() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    h.abort();
    assert!(srv.hits() >= 1);
    assert_eq!(s.price_history("a/m").len(), 1);
}

#[test]
fn copy_sqlite_readonly_never_overwrites_and_skips_missing() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    assert_eq!(
        import_pricing_from_python_data_dir(src.path(), dst.path()).unwrap(),
        ImportOutcome::SkippedMissingSource
    );
    {
        let s = PricingStore::open(&src.path().join("pricing.sqlite3")).unwrap();
        s.seed(&[row("m", Some(1.0), Some(2.0))], "default");
    }
    assert_eq!(import_pricing_from_python_data_dir(src.path(), dst.path()).unwrap(), ImportOutcome::Imported);
    let copy = PricingStore::open(&dst.path().join("pricing.sqlite3")).unwrap();
    assert_eq!(copy.count_rows(), 1);
    assert_eq!(
        import_pricing_from_python_data_dir(src.path(), dst.path()).unwrap(),
        ImportOutcome::SkippedDestinationExists
    );
}
