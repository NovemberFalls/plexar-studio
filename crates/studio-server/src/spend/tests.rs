//! Ports of web/tests/test_spend_guard.py.

use super::*;
use crate::pricing::PriceInput;
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use std::io::Write;
use std::sync::Mutex;
use tower::ServiceExt;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap()
}

fn cfg(f: impl FnOnce(&mut SpendSettings)) -> SpendSettings {
    let mut c = spend_settings(&json!({}));
    f(&mut c);
    c
}

fn period() -> Period {
    resolve_period("monthly", 1, now())
}

fn ws(real: f64, equivalent: f64, real_events: i64, real_exact: i64, eq_events: i64, eq_exact: i64) -> WindowSpend {
    WindowSpend {
        real,
        equivalent,
        real_events,
        real_exact,
        equivalent_events: eq_events,
        equivalent_exact: eq_exact,
        ..Default::default()
    }
}

// -- settings ----------------------------------------------------------------

#[test]
fn defaults_shape_matches_settings_defaults() {
    let c = spend_settings(&json!({}));
    assert_eq!((c.mode.as_str(), c.period.as_str(), c.monthly_reset_day), ("subscription", "monthly", 1));
    assert_eq!((c.cap_real, c.cap_equivalent), (None, None));
    assert_eq!(c.alert_at_percent, 80.0);
    assert!(!c.block_real && !c.block_equivalent);
    assert!(c.enforce_bridges && !c.enforce_new_sessions);
}

#[test]
fn garbage_settings_degrade_to_defaults_and_zero_cap_reads_as_no_cap() {
    let c = spend_settings(&json!({"spend": {
        "mode": "bogus", "period": 5, "monthly_reset_day": "x", "alert_at_percent": [],
        "caps": "no", "block": 7, "enforce_on": null}}));
    assert_eq!(spend_settings(&json!({})), c);
    for cap in [json!(0), json!(-5), json!("abc"), json!(true), json!(null)] {
        let c = spend_settings(&json!({"spend": {"caps": {"real_usd": cap}}}));
        assert_eq!(c.cap_real, None);
    }
    let c = spend_settings(&json!({"spend": {"caps": {"real_usd": 12.5, "equivalent_usd": "30"}, "monthly_reset_day": 99, "alert_at_percent": 1000}}));
    assert_eq!((c.cap_real, c.cap_equivalent, c.monthly_reset_day, c.alert_at_percent), (Some(12.5), Some(30.0), 28, 100.0));
    // Non-garbage but not-in-defaults keys are ignored by the sub-dict overlay.
    let c = spend_settings(&json!({"spend": {"block": {"real": true, "extra": 1}}}));
    assert!(c.block_real);
    let c = spend_settings(&json!({"spend": {"enforce_on": {"bridges": false, "new_sessions": true}}}));
    assert!(!c.enforce_bridges && c.enforce_new_sessions);
}

// -- period math ----------------------------------------------------------------

#[test]
fn period_daily_weekly_monthly() {
    let p = resolve_period("daily", 1, now());
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-07-20T00:00:00+00:00", "2026-07-21T00:00:00+00:00"));
    assert_eq!(p.label, "today (2026-07-20 UTC)");
    let p = resolve_period("weekly", 1, now());
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-07-13T12:00:00+00:00", "2026-07-20T12:00:00+00:00"));
    assert_eq!(p.label, "last 7 days (UTC)");
    // reset day already arrived -> this month
    let p = resolve_period("monthly", 15, now());
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-07-15T00:00:00+00:00", "2026-08-15T00:00:00+00:00"));
    assert_eq!(p.label, "2026-07-15 \u{2192} 2026-08-15 (resets day 15)");
    // not yet -> previous month
    let p = resolve_period("monthly", 25, now());
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-06-25T00:00:00+00:00", "2026-07-25T00:00:00+00:00"));
}

#[test]
fn period_monthly_february_and_year_boundary() {
    let feb = Utc.with_ymd_and_hms(2027, 2, 10, 0, 0, 0).unwrap();
    let p = resolve_period("monthly", 28, feb);
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2027-01-28T00:00:00+00:00", "2027-02-28T00:00:00+00:00"));
    let jan = Utc.with_ymd_and_hms(2027, 1, 5, 0, 0, 0).unwrap();
    let p = resolve_period("monthly", 20, jan);
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-12-20T00:00:00+00:00", "2027-01-20T00:00:00+00:00"));
    let dec = Utc.with_ymd_and_hms(2026, 12, 25, 0, 0, 0).unwrap();
    let p = resolve_period("monthly", 20, dec);
    assert_eq!((p.start.as_str(), p.end.as_str()), ("2026-12-20T00:00:00+00:00", "2027-01-20T00:00:00+00:00"));
    // A hand-edited out-of-range day is clamped, not trusted.
    assert!(resolve_period("monthly", 99, feb).label.contains("resets day 28"));
}

// -- class view ------------------------------------------------------------------

#[test]
fn percent_is_null_with_no_cap_and_states_track_thresholds() {
    let v = class_view(50.0, None, 80.0);
    assert_eq!((v.percent, v.cap, v.state), (None, None, STATE_OK));
    assert_eq!(class_view(79.99, Some(100.0), 80.0).state, STATE_OK);
    assert_eq!(class_view(80.0, Some(100.0), 80.0).state, STATE_ALERT);
    assert_eq!(class_view(100.0, Some(100.0), 80.0).state, STATE_OVER);
    assert_eq!(class_view(33.333, Some(100.0), 80.0).percent, Some(33.33));
}

// -- decisions ---------------------------------------------------------------------

fn blocking(v: &Value) -> bool {
    v["blocking"].as_bool().unwrap()
}

fn caveats(v: &Value) -> String {
    v["caveats"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

#[test]
fn over_state_without_block_switch_does_not_block() {
    let c = cfg(|c| c.cap_real = Some(10.0));
    let v = decide(&c, &period(), &ws(20.0, 20.0, 4, 4, 4, 4), true);
    assert_eq!(v["real"]["state"], "over");
    assert!(!blocking(&v));
    assert_eq!(v["enforcement_available"], true, "nothing configured, nothing to warn about");
    assert_eq!(v["real"]["enforcement_available"], true);
}

#[test]
fn real_block_fires_when_prices_are_trustworthy() {
    let c = cfg(|c| {
        c.cap_real = Some(10.0);
        c.block_real = true;
    });
    let v = decide(&c, &period(), &ws(12.0, 12.0, 4, 4, 4, 4), true);
    assert!(blocking(&v));
    assert_eq!(
        v["reasons"][0],
        "Real spend $12.00 has reached the $10.00 cap for 2026-07-01 \u{2192} 2026-08-01 (resets day 1)."
    );
    assert_eq!(v["real"]["pricing_trusted"], true);
}

#[test]
fn equivalent_block_is_refused_under_subscription_but_fires_under_api() {
    let sub = cfg(|c| {
        c.cap_equivalent = Some(10.0);
        c.block_equivalent = true;
    });
    let v = decide(&sub, &period(), &ws(0.0, 50.0, 0, 0, 4, 4), true);
    assert!(!blocking(&v));
    assert_eq!(v["equivalent"]["state"], "over");
    assert_eq!(v["equivalent"]["enforcement_available"], false);
    assert_eq!(v["enforcement_available"], false);
    assert!(caveats(&v).contains("refused while the billing mode is \"subscription\""));

    let api = cfg(|c| {
        c.mode = "api".into();
        c.cap_equivalent = Some(10.0);
        c.block_equivalent = true;
    });
    let v = decide(&api, &period(), &ws(50.0, 50.0, 4, 4, 4, 4), true);
    assert!(blocking(&v));
    assert!(v["reasons"][0].as_str().unwrap().starts_with("API-equivalent spend $50.00 has reached the $10.00 cap"));
}

#[test]
fn real_block_downgrades_without_an_openrouter_snapshot_or_when_half_or_fewer_are_exact() {
    let c = cfg(|c| {
        c.cap_real = Some(10.0);
        c.block_real = true;
    });
    let no_snap = decide(&c, &period(), &ws(12.0, 12.0, 4, 4, 4, 4), false);
    assert!(!blocking(&no_snap));
    assert_eq!(no_snap["real"]["enforcement_available"], false);
    assert!(caveats(&no_snap).contains("No OpenRouter price snapshot"));
    assert!(caveats(&no_snap).contains("DOWNGRADED TO AN ALERT"));

    let half = decide(&c, &period(), &ws(12.0, 12.0, 4, 2, 4, 2), true);
    assert!(!blocking(&half), "exactly half exact is NOT enough");
    assert!(caveats(&half).contains("Only 2 of 4 real events"));
    let more = decide(&c, &period(), &ws(12.0, 12.0, 4, 3, 4, 3), true);
    assert!(blocking(&more));
}

#[test]
fn untrusted_pricing_explains_itself_even_under_the_cap_and_is_silent_when_off() {
    let on = cfg(|c| {
        c.cap_real = Some(100.0);
        c.block_real = true;
    });
    let v = decide(&on, &period(), &ws(1.0, 1.0, 4, 0, 4, 0), true);
    assert!(!blocking(&v));
    assert_eq!(v["real"]["enforcement_available"], false);
    assert!(caveats(&v).contains("CANNOT FIRE"));
    let off = cfg(|c| c.cap_real = Some(100.0));
    let v = decide(&off, &period(), &ws(1.0, 1.0, 4, 0, 4, 0), true);
    assert_eq!(v["real"]["enforcement_available"], true);
    assert_eq!(v["real"]["pricing_trusted"], false, "the raw signal is still reported");
    assert!(!caveats(&v).contains("CANNOT FIRE"));
}

#[test]
fn block_true_with_null_cap_does_not_block_and_says_so() {
    let c = cfg(|c| c.block_real = true);
    let v = decide(&c, &period(), &ws(1e6, 1e6, 4, 4, 4, 4), true);
    assert!(!blocking(&v));
    assert!(caveats(&v).contains("no real cap is set"));
    let c = cfg(|c| {
        c.mode = "api".into();
        c.block_equivalent = true;
    });
    assert!(caveats(&decide(&c, &period(), &ws(0.0, 0.0, 0, 0, 0, 0), true)).contains("no equivalent cap is set"));
}

#[test]
fn unavailable_usage_data_never_blocks_and_is_explained() {
    let c = cfg(|c| {
        c.cap_real = Some(1.0);
        c.block_real = true;
    });
    let w = WindowSpend { unavailable: true, ..Default::default() };
    let v = decide(&c, &period(), &w, true);
    assert!(!blocking(&v));
    assert!(caveats(&v).contains("could not be read"));
}

#[test]
fn local_runs_are_reported_as_a_caveat_only() {
    let c = cfg(|_| {});
    let mut w = ws(0.0, 0.0, 0, 0, 0, 0);
    w.local_runs = 3;
    assert!(caveats(&decide(&c, &period(), &w, true)).contains("3 local model run(s) in this window are $0"));
}

/// THE INVARIANT, checked over the whole product space rather than by
/// hand-written cases: a class with `enforcement_available == false` always
/// has a caveat naming it, and `blocking` is only ever true when a configured,
/// trusted, over-cap class justifies it.
#[test]
fn invariant_unenforceable_class_always_carries_a_caveat() {
    let mut checked = 0;
    for mode in ["subscription", "api"] {
        for (br, be) in [(false, false), (true, false), (false, true), (true, true)] {
            for cap_r in [None, Some(10.0)] {
                for cap_e in [None, Some(10.0)] {
                    for snapshot in [true, false] {
                        for (events, exact) in [(0, 0), (4, 4), (4, 3), (4, 2), (4, 0)] {
                            for spent in [0.0, 8.5, 10.0, 25.0] {
                                for unavailable in [false, true] {
                                    let c = cfg(|c| {
                                        c.mode = mode.into();
                                        c.block_real = br;
                                        c.block_equivalent = be;
                                        c.cap_real = cap_r;
                                        c.cap_equivalent = cap_e;
                                    });
                                    let mut w = ws(spent, spent, events, exact, events, exact);
                                    w.unavailable = unavailable;
                                    let v = decide(&c, &period(), &w, snapshot);
                                    let text = caveats(&v).to_lowercase();
                                    for (class, word) in [("real", "real"), ("equivalent", "equivalent")] {
                                        let cls = &v[class];
                                        if cls["enforcement_available"] == false {
                                            assert!(
                                                text.contains(word),
                                                "no caveat names {class}: mode={mode} br={br} be={be} caps={cap_r:?}/{cap_e:?} snap={snapshot} ev={events}/{exact} spent={spent} unavail={unavailable}\n{text}"
                                            );
                                        }
                                    }
                                    if blocking(&v) {
                                        assert!(!v["reasons"].as_array().unwrap().is_empty());
                                    }
                                    // The top-level flag is false exactly when a configured block cannot be honoured.
                                    let any_unavail = (br && v["real"]["enforcement_available"] == false)
                                        || (be && v["equivalent"]["enforcement_available"] == false);
                                    assert_eq!(v["enforcement_available"] == false, any_unavail);
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(checked > 1000);
}

#[test]
fn spend_error_text_matches_the_409_contract() {
    assert_eq!(spend_error_text(&json!({"reasons": []})), "Spend cap reached");
    assert_eq!(spend_error_text(&json!({})), "Spend cap reached");
    assert_eq!(spend_error_text(&json!({"reasons": ["a", "b"]})), "Spend cap reached: a; b");
}

// -- against a real tracker --------------------------------------------------------------

fn asst(uuid: &str, ts: &str, model: &str, input: i64) -> String {
    json!({"type": "assistant", "uuid": uuid, "timestamp": ts,
        "message": {"model": model, "usage": {"input_tokens": input, "output_tokens": 0}}})
    .to_string()
}

struct Rig {
    _d: tempfile::TempDir,
    tracker: Arc<UsageTracker>,
    pricing: Arc<PricingStore>,
    dir: std::path::PathBuf,
}

fn rig() -> Rig {
    let d = tempfile::tempdir().unwrap();
    let pricing = Arc::new(PricingStore::open(&d.path().join("pricing.sqlite3")).unwrap());
    let tracker = Arc::new(UsageTracker::open(&d.path().join("usage.sqlite3"), Some(pricing.clone())).unwrap());
    let dir = d.path().to_path_buf();
    Rig { _d: d, tracker, pricing, dir }
}

fn feed(r: &Rig, tid: &str, lines: &[String]) {
    let p = r.dir.join(format!("{tid}.jsonl"));
    let mut f = std::fs::File::create(&p).unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
    r.tracker.ingest_jsonl(tid, p.to_str().unwrap(), None);
}

fn or_snapshot(r: &Rig) {
    r.pricing.record_snapshot(
        &[PriceInput {
            model: "deepseek/v4".into(),
            provider: "deepseek".into(),
            input_per_mtok: Some(1.0),
            output_per_mtok: Some(2.0),
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        }],
        SOURCE_OPENROUTER,
        Some("2026-01-01T00:00:00+00:00"),
    );
}

#[test]
fn classification_subscription_real_is_openrouter_only_and_api_counts_anthropic() {
    let r = rig();
    or_snapshot(&r);
    feed(
        &r,
        "t",
        &[
            asst("a", "2026-07-10T00:00:00Z", "claude-opus-5", 1_000_000), // $5 anthropic
            asst("b", "2026-07-11T00:00:00Z", "deepseek/v4", 1_000_000),   // $1 openrouter
            asst("old", "2026-05-01T00:00:00Z", "claude-opus-5", 1_000_000), // outside the window
        ],
    );
    let p = period();
    let sub = window_spend(&p, "subscription", &r.tracker);
    assert_eq!((sub.real, sub.equivalent), (1.0, 6.0));
    assert_eq!((sub.real_events, sub.equivalent_events, sub.openrouter_events), (1, 2, 1));
    let api = window_spend(&p, "api", &r.tracker);
    assert_eq!((api.real, api.equivalent), (6.0, 6.0));
    assert_eq!((api.real_exact, api.equivalent_exact), (2, 2));
}

#[test]
fn local_run_alone_counts_toward_neither_class() {
    let r = rig();
    r.tracker.record_local_run(Some("t"), "vllm-local", Some("q"), Some(10), Some(10), None, None);
    let now = Utc::now();
    let p = resolve_period("daily", 1, now);
    let w = window_spend(&p, "api", &r.tracker);
    assert_eq!((w.real, w.equivalent, w.local_runs), (0.0, 0.0, 1));
}

#[test]
fn evaluate_end_to_end_and_check_start_scopes() {
    let r = rig();
    or_snapshot(&r);
    feed(&r, "t", &[asst("b", "2026-07-11T00:00:00Z", "deepseek/v4", 20_000_000)]); // $20 real
    let settings = Arc::new(Mutex::new(json!({"spend": {
        "caps": {"real_usd": 10}, "block": {"real": true}, "period": "monthly"}})));
    let s2 = settings.clone();
    let guard = SpendGuard::new(r.tracker.clone(), r.pricing.clone(), Arc::new(move || s2.lock().unwrap().clone()));
    let v = guard.evaluate_at(now(), Some(&settings.lock().unwrap().clone()));
    assert_eq!(v["real"]["spent"], 20.0);
    assert_eq!(v["real"]["state"], "over");
    assert!(blocking(&v));

    // check_start reads wall-clock now; make the window contain the data by spending "today".
    let today = Utc::now();
    let ts = crate::m3_support::iso(today - chrono::Duration::hours(1));
    feed(&r, "t2", &[asst("c", &ts, "deepseek/v4", 20_000_000)]);
    let hit = guard.check_start("bridges").expect("bridges enforced by default");
    assert_eq!(hit["blocking"], true);
    assert!(guard.check_start("new_sessions").is_none(), "off by default");
    assert!(guard.check_start("something_else").is_none());
    *settings.lock().unwrap() = json!({"spend": {"caps": {"real_usd": 10}, "block": {"real": true},
        "enforce_on": {"bridges": false, "new_sessions": true}}});
    assert!(guard.check_start("bridges").is_none());
    assert!(guard.check_start("new_sessions").is_some());
}

#[tokio::test]
async fn spend_status_endpoint_is_always_200() {
    let r = rig();
    let guard = Arc::new(SpendGuard::new(r.tracker.clone(), r.pricing.clone(), Arc::new(|| json!("not even an object"))));
    let app = router::<()>(guard);
    let resp = app
        .oneshot(Request::builder().uri("/api/spend/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let b: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    for k in ["period", "mode", "real", "equivalent", "blocking", "reasons", "enforcement_available", "caveats", "enforce_on"] {
        assert!(b.get(k).is_some(), "missing {k}");
    }
    assert_eq!(b["mode"], "subscription");
}
