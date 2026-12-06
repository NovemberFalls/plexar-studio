//! Port of `web/tests/test_framework_routes.py`. A real fake framework (an axum
//! server on an ephemeral loopback port) stands in for `plexar up`.

use super::*;
use axum::body::Body;
use axum::extract::OriginalUri;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

type Table = Arc<Mutex<Vec<(String, u16, Value)>>>;
type Seen = Arc<Mutex<Vec<String>>>;

/// A fake framework: a table of `(path-prefix, status, body)`; first match wins,
/// anything else is 404. Records every request line (`METHOD path?query`).
async fn fake(rows: Vec<(&str, u16, Value)>) -> (String, Table, Seen) {
    let table: Table = Arc::new(Mutex::new(rows.into_iter().map(|(p, s, b)| (p.to_string(), s, b)).collect()));
    let seen: Seen = Arc::new(Mutex::new(vec![]));
    let (t2, s2) = (table.clone(), seen.clone());
    let app = Router::new().fallback(move |method: axum::http::Method, OriginalUri(uri): OriginalUri| {
        let (t, s) = (t2.clone(), s2.clone());
        async move {
            s.lock().unwrap().push(format!("{method} {}", uri));
            // `{"__seq": [a, b, ...]}` answers a then b, ... and repeats the last.
            let hit = {
                let mut g = t.lock().unwrap();
                g.iter_mut().find(|(p, _, _)| uri.path() == p).map(|(p, st, body)| {
                    if let Some(seq) = body.get_mut("__seq").and_then(|v| v.as_array_mut()) {
                        let next = if seq.len() > 1 { seq.remove(0) } else { seq[0].clone() };
                        (p.clone(), *st, next)
                    } else {
                        (p.clone(), *st, body.clone())
                    }
                })
            };
            match hit {
                Some((_, status, body)) => (StatusCode::from_u16(status).unwrap(), Json(body)).into_response(),
                None => (StatusCode::NOT_FOUND, Json(json!({"detail": "nf"}))).into_response(),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.ok();
    });
    (format!("http://{addr}"), table, seen)
}

fn api_for(dir: &std::path::Path, base: &str) -> Arc<FrameworkApi> {
    std::fs::write(dir.join("settings.json"), json!({"framework": {"url": base}}).to_string()).unwrap();
    Arc::new(FrameworkApi::new(Arc::new(SettingsStore::new(dir))))
}

async fn get(app: &Router, uri: &str, origin: Option<&str>) -> (StatusCode, Value) {
    let mut b = Request::builder().uri(uri).header("host", "127.0.0.1:8520");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// ---- client ---------------------------------------------------------------

#[tokio::test]
async fn bad_url_never_reaches_the_network() {
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    assert_eq!(api.fetch_summary("not-a-url").await, json!({"up": false, "base": "not-a-url", "reason": "bad url"}));
    assert_eq!(api.fetch_summary("ftp://127.0.0.1:8430").await["reason"], "bad url");
    assert_eq!(api.fetch_events("", None).await["reason"], "bad url");
    assert_eq!(api.fetch_orch_runs("nope").await["reason"], "bad url");
    assert_eq!(api.fetch_orch_events("nope", None).await["reason"], "bad url");
}

#[tokio::test]
async fn summary_up_merges_daemon_cwd_into_buckets() {
    let (base, _t, _s) = fake(vec![
        ("/api/summary", 200, json!({"pending_approvals": 1, "running": 1, "buckets": {"pilot": {"counts": {"held": 1}, "pending_approvals": 1}}})),
        ("/api/daemon", 200, json!({"config": {}, "buckets": {"pilot": {"cwd": "C:\\Code\\Personal\\plexar-pilot", "runnable": true, "why_not": null}}})),
    ])
    .await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_summary(&base).await;
    assert_eq!(r["up"], true);
    assert_eq!(r["orch"], false);
    assert_eq!(r["base"], base);
    assert_eq!(r["pending_approvals"], 1);
    assert_eq!(r["running"], 1);
    assert_eq!(r["buckets"], json!({"pilot": {"cwd": "C:\\Code\\Personal\\plexar-pilot", "pending_approvals": 1}}));
}

#[tokio::test]
async fn orch_era_summary_asks_orch_runs_first_and_degrades_to_empty_buckets() {
    let (base, _t, seen) = fake(vec![("/api/orch/runs", 200, json!({"runs": [{"run_id": "r1"}, {"run_id": "r2"}]}))]).await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_summary(&base).await;
    assert_eq!(r["up"], true);
    assert_eq!(r["orch"], true);
    assert_eq!(r["running"], 2);
    assert_eq!(r["pending_approvals"], 0);
    assert_eq!(r["buckets"], json!({}), "the shims are gone on a new framework; empty, not an error");
    assert!(seen.lock().unwrap()[0].contains("/api/orch/runs"));
}

#[tokio::test]
async fn summary_down_arms_report_the_right_reason() {
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    // Nothing listening: unreachable.
    let r = api.fetch_summary("http://127.0.0.1:1").await;
    assert_eq!(r, json!({"up": false, "base": "http://127.0.0.1:1", "reason": "unreachable"}));
    // HTTP error on the legacy probe: `http <code>`.
    let (base, _t, _s) = fake(vec![("/api/summary", 500, json!({})), ("/api/daemon", 200, json!({}))]).await;
    let r = api.fetch_summary(&base).await;
    assert_eq!((r["up"].clone(), r["reason"].clone()), (json!(false), json!("http 500")));
    // Unparseable shape: bad response.
    let (base, _t, _s) = fake(vec![("/api/summary", 200, json!({"pending_approvals": "not-a-number"})), ("/api/daemon", 200, json!({}))]).await;
    let r = api.fetch_summary(&base).await;
    assert_eq!(r["reason"], "bad response");
    // Not an object at all.
    let (base, _t, _s) = fake(vec![("/api/summary", 200, json!([1])), ("/api/daemon", 200, json!({}))]).await;
    assert_eq!(api.fetch_summary(&base).await["reason"], "bad response");
}

#[tokio::test]
async fn unreachable_is_logged_once_until_it_answers_again() {
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    api.fetch_summary("http://127.0.0.1:1").await;
    api.fetch_summary("http://127.0.0.1:1").await;
    assert_eq!(api.unreachable_logged.lock().unwrap().len(), 1, "one entry per outage, not per poll");
    // It answers: the outage clears, so the NEXT outage is logged again.
    let (base, _t, _s) = fake(vec![("/api/summary", 200, json!({})), ("/api/daemon", 200, json!({}))]).await;
    api.unreachable_logged.lock().unwrap().insert(base.clone());
    api.fetch_summary(&base).await;
    assert!(!api.unreachable_logged.lock().unwrap().contains(&base));
}

#[tokio::test]
async fn events_empty_session_id_normalises_to_null_and_cursor_falls_back() {
    let (base, _t, seen) = fake(vec![(
        "/api/events",
        200,
        json!({"events": [{"task_id": "T-1", "bucket": "pilot", "to": "done", "gate_exit": 0, "branch": "plexar/T-1", "session_id": ""}], "cursor": "c1"}),
    )])
    .await;
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    let r = api.fetch_events(&base, None).await;
    assert_eq!(r["up"], true);
    assert_eq!(r["events"][0]["session_id"], Value::Null);
    assert_eq!(r["events"][0]["task_id"], "T-1");
    assert_eq!(r["cursor"], "c1");
    assert!(seen.lock().unwrap()[0].ends_with("/api/events?limit=200"), "{:?}", seen.lock().unwrap());

    // since is passed through and survives as the cursor when the page has none.
    let (base, _t, seen) = fake(vec![("/api/events", 200, json!({"events": []}))]).await;
    let r = api.fetch_events(&base, Some("abc def")).await;
    assert_eq!(r["cursor"], "abc def");
    assert!(seen.lock().unwrap()[0].ends_with("limit=200&since=abc+def"));
}

#[tokio::test]
async fn events_paginate_while_full_and_cap_at_five_pages() {
    let full: Vec<Value> = (0..200).map(|i| json!({"task_id": format!("T-{i}")})).collect();
    let (base, _t, seen) = fake(vec![("/api/events", 200, json!({"events": full, "cursor": "next"}))]).await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_events(&base, None).await;
    assert_eq!(r["events"].as_array().unwrap().len(), 1000);
    assert_eq!(seen.lock().unwrap().len(), 5, "an endless full-page framework must not become an unbounded loop");
}

#[tokio::test]
async fn events_http_error_is_logged_once_and_never_a_5xx() {
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    let (base, _t, _s) = fake(vec![]).await;
    let r = api.fetch_events(&base, None).await;
    assert_eq!(r, json!({"up": false, "base": base, "reason": "http 404"}));
    api.fetch_events(&base, None).await;
    assert_eq!(api.events_refusal_logged.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn orch_events_without_since_seeds_the_cursor_and_returns_no_events() {
    let (base, _t, seen) = fake(vec![(
        "/api/orch/events",
        200,
        json!({"__seq": [
            {"events": [{"id": 1, "kind": "refusal"}], "cursor": 4},
            {"events": [{"id": 2, "kind": "refusal"}], "cursor": 7},
            {"events": [], "cursor": 7},
        ]}),
    )])
    .await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_orch_events(&base, None).await;
    assert_eq!(r["up"], true);
    assert_eq!(r["seeded"], true);
    assert_eq!(r["events"], json!([]), "history is never toasted");
    assert_eq!(r["cursor"], 7, "paged to the end, final cursor only");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].contains("since=0") && seen[0].contains("limit=500"));
    assert!(seen[1].contains("since=4") && seen[2].contains("since=7"));
}

#[tokio::test]
async fn orch_events_with_since_keeps_only_events_that_carry_a_kind() {
    let (base, _t, _s) = fake(vec![(
        "/api/orch/events",
        200,
        json!({"events": [
            {"id": 1, "ts": "t", "run_id": "r", "session_id": "", "step": "dispatch", "ok": true, "kind": null},
            {"id": 2, "ts": "t", "run_id": "r", "session_id": "", "step": "gate", "ok": false, "kind": "gate_failed", "detail": "x"},
        ], "cursor": 2}),
    )])
    .await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_orch_events(&base, Some(1)).await;
    assert_eq!(r["seeded"], false);
    assert_eq!(r["events"].as_array().unwrap().len(), 1);
    assert_eq!(r["events"][0]["id"], 2);
    assert_eq!(r["events"][0]["session_id"], Value::Null, "empty session id is null");
    assert_eq!(r["cursor"], 2);
    // Exactly the contract's eleven fields, nothing else.
    assert_eq!(r["events"][0].as_object().unwrap().len(), 11);
}

#[tokio::test]
async fn orch_runs_are_trimmed_to_the_fields_the_page_reads() {
    let (base, _t, _s) = fake(vec![(
        "/api/orch/runs",
        200,
        json!({"runs": [
            {"run_id": "r1", "state": "running", "stage": "build", "loop": 1, "task": "t", "cwd": "c", "started_at": "a", "updated_at": "b",
             "orchestrator_session_id": "", "orchestrator_session_name": "Orch", "gate": {"exit": 0}, "events": [1, 2, 3], "card": "p",
             "workers": [{"worker": "w1", "lane": "local", "status": "ok", "session_id": "", "session_name": "S"}]},
            {"state": "no run id: dropped"},
        ]}),
    )])
    .await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_orch_runs(&base).await;
    assert_eq!(r["runs"].as_array().unwrap().len(), 1);
    let run = &r["runs"][0];
    assert_eq!(run["orchestrator_session_id"], Value::Null);
    assert_eq!(run["orchestrator_session_name"], "Orch");
    assert_eq!(run["gate_exit"], 0);
    assert!(run.get("events").is_none() && run.get("card").is_none());
    assert_eq!(run["workers"][0], json!({"worker": "w1", "lane": "local", "status": "ok", "session_id": null, "session_name": "S"}));
}

#[tokio::test]
async fn orch_runs_http_404_is_up_false_http_404() {
    let (base, _t, _s) = fake(vec![]).await;
    let d = tempfile::tempdir().unwrap();
    let r = FrameworkApi::new(Arc::new(SettingsStore::new(d.path()))).fetch_orch_runs(&base).await;
    assert_eq!(r, json!({"up": false, "base": base, "reason": "http 404"}));
}

#[test]
fn session_directory_drops_bad_ids_and_caps_text() {
    let rows = vec![
        json!({"id": "good-1", "name": "n".repeat(300), "cwd": "c".repeat(400), "parent_id": "also.good"}),
        json!({"id": "bad id", "name": "x"}),
        json!({"id": "", "name": "x"}),
        json!({"id": 5}),
        json!({"id": "ok2", "parent_id": "bad parent!"}),
    ];
    let out = session_directory(&rows);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["name"].as_str().unwrap().len(), 100);
    assert_eq!(out[0]["cwd"].as_str().unwrap().len(), 300);
    assert_eq!(out[0]["parent_id"], "also.good");
    assert_eq!(out[1]["parent_id"], Value::Null);
    let many: Vec<Value> = (0..600).map(|i| json!({"id": format!("s{i}")})).collect();
    assert_eq!(session_directory(&many).len(), 500);
}

#[tokio::test]
async fn put_session_names_sends_only_valid_rows() {
    let (base, _t, seen) = fake(vec![("/api/orch/studio/sessions", 200, json!({"ok": true}))]).await;
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    let r = api.put_session_names(&base, &[json!({"id": "a1", "name": "A"}), json!({"id": "bad id"})]).await;
    assert_eq!(r, json!({"up": true, "base": base, "sent": 1}));
    assert!(seen.lock().unwrap()[0].starts_with("PUT /api/orch/studio/sessions"));
    // An older framework that answers 404 is `up:false`, which the caller treats as nothing to do.
    let (base, _t, _s) = fake(vec![]).await;
    assert_eq!(api.put_session_names(&base, &[]).await["reason"], "http 404");
}

// ---- routes ---------------------------------------------------------------

#[tokio::test]
async fn every_route_is_always_200_even_when_the_framework_is_down() {
    let d = tempfile::tempdir().unwrap();
    let api = api_for(d.path(), "http://127.0.0.1:1");
    let app = router(api);
    for uri in ["/api/framework/summary", "/api/framework/events", "/api/framework/orch-runs", "/api/framework/orch-events"] {
        let (st, b) = get(&app, uri, None).await;
        assert_eq!(st, 200, "{uri}");
        assert_eq!(b["up"], false, "{uri}");
        assert_eq!(b["reason"], "unreachable", "{uri}");
        assert_eq!(b["base"], "http://127.0.0.1:1");
    }
}

#[tokio::test]
async fn routes_use_the_url_in_settings_re_read_per_call() {
    let (base, _t, _s) = fake(vec![("/api/summary", 200, json!({"pending_approvals": 2, "running": 0})), ("/api/daemon", 200, json!({}))]).await;
    let d = tempfile::tempdir().unwrap();
    let api = api_for(d.path(), &base);
    let app = router(api);
    let (_, b) = get(&app, "/api/framework/summary", None).await;
    assert_eq!(b["pending_approvals"], 2);
    // Re-pointed: the very next call follows it, no restart.
    std::fs::write(d.path().join("settings.json"), json!({"framework": {"url": "http://127.0.0.1:1"}}).to_string()).unwrap();
    let (_, b) = get(&app, "/api/framework/summary", None).await;
    assert_eq!(b["up"], false);
}

#[tokio::test]
async fn default_url_is_the_documented_framework_port() {
    let d = tempfile::tempdir().unwrap();
    let api = FrameworkApi::new(Arc::new(SettingsStore::new(d.path())));
    assert_eq!(api.base_url(), "http://127.0.0.1:8430");
}

#[tokio::test]
async fn orch_events_since_query_semantics() {
    let (base, _t, seen) = fake(vec![("/api/orch/events", 200, json!({"events": [], "cursor": 0}))]).await;
    let d = tempfile::tempdir().unwrap();
    let app = router(api_for(d.path(), &base));
    // negative clamps to 0
    let (st, b) = get(&app, "/api/framework/orch-events?since=-5", None).await;
    assert_eq!(st, 200);
    assert_eq!(b["seeded"], false);
    assert!(seen.lock().unwrap()[0].starts_with("GET /api/orch/events?since=0&"));
    // junk is a 422 like FastAPI
    let (st, b) = get(&app, "/api/framework/orch-events?since=abc", None).await;
    assert_eq!(st, 422);
    assert_eq!(b["detail"][0]["loc"], json!(["query", "since"]));
}

#[tokio::test]
async fn routes_are_origin_guarded_with_a_positive_twin() {
    let d = tempfile::tempdir().unwrap();
    let app = router(api_for(d.path(), "http://127.0.0.1:1"));
    for uri in ["/api/framework/summary", "/api/framework/events", "/api/framework/orch-runs", "/api/framework/orch-events"] {
        let (st, b) = get(&app, uri, Some("http://evil.example")).await;
        assert_eq!(st, 403, "{uri}");
        assert_eq!(b["error"], "forbidden");
        let (st, _) = get(&app, uri, Some("http://localhost:8520")).await;
        assert_eq!(st, 200, "{uri}");
    }
}

