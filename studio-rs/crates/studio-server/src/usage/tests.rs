//! Ports of web/tests/test_usage_tracker.py, test_usage_report.py,
//! test_usage_summary.py, test_usage_daily_range.py, plus the Python-parity gate.

use super::*;
use chrono::TimeZone;
use std::io::Write;

fn tracker_in(dir: &Path) -> UsageTracker {
    UsageTracker::open(&dir.join("usage.sqlite3"), None).unwrap()
}

fn asst(uuid: &str, ts: &str, model: &str, usage: Option<Value>, tools: &[&str]) -> String {
    let mut content = vec![json!({"type": "text", "text": "x"})];
    for t in tools {
        content.push(json!({"type": "tool_use", "id": format!("tu_{uuid}"), "name": t}));
    }
    let mut msg = json!({"model": model, "content": content});
    if let Some(u) = usage {
        msg["usage"] = u;
    }
    json!({"type": "assistant", "uuid": uuid, "timestamp": ts, "message": msg}).to_string()
}

fn u(i: i64, o: i64, cw: i64, cr: i64) -> Value {
    json!({"input_tokens": i, "output_tokens": o, "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr})
}

fn write_lines(path: &Path, lines: &[String]) {
    let mut f = std::fs::File::create(path).unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
}

fn ingest(t: &UsageTracker, dir: &Path, tid: &str, lines: &[String]) -> usize {
    let p = dir.join(format!("{tid}.jsonl"));
    write_lines(&p, lines);
    t.ingest_jsonl(tid, p.to_str().unwrap(), Some("/w/proj"))
}

fn count(t: &UsageTracker, table: &str) -> i64 {
    lock(&t.conn).query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap()
}

// -- cost math ---------------------------------------------------------------

fn opus_price() -> PriceRow {
    PriceRow {
        model: "claude-opus".into(),
        provider: "anthropic".into(),
        input_per_mtok: Some(5.0),
        output_per_mtok: Some(25.0),
        cache_read_per_mtok: None,
        cache_write_per_mtok: None,
        effective_from: pricing::EPOCH.into(),
        source: "default".into(),
    }
}

#[test]
fn cost_math_opus_1m_in_1m_out() {
    assert_eq!(cost_from_price(Some(&opus_price()), 1_000_000, 1_000_000, 0, 0), 30.0);
}

#[test]
fn cost_math_cache_rates_derive_from_input_unless_published() {
    let p = opus_price();
    // write 1.25x = 6.25, read 0.1x = 0.5
    assert!((cost_from_price(Some(&p), 0, 0, 1_000_000, 1_000_000) - 6.75).abs() < 1e-9);
    let mut free = p.clone();
    free.cache_read_per_mtok = Some(0.0); // a published "free", NOT "derive"
    assert!((cost_from_price(Some(&free), 0, 0, 0, 1_000_000)).abs() < 1e-12);
}

#[test]
fn no_price_is_zero_never_invented() {
    assert_eq!(cost_from_price(None, 10, 10, 10, 10), 0.0);
}

#[test]
fn classify_and_repo_helpers() {
    assert_eq!(classify_anthropic_side("deepseek/deepseek-v4-pro").0, "openrouter");
    assert_eq!(classify_anthropic_side("claude-OPUS-5"), ("anthropic", "Opus".into()));
    assert_eq!(classify_anthropic_side("weird"), ("anthropic", "Other".into()));
    assert_eq!(repo_from_workdir(Some(r"C:\Code\foo")), "foo");
    assert_eq!(repo_from_workdir(Some("/home/x/bar/")), "bar");
    assert_eq!(repo_from_workdir(Some(r"C:\")), "unknown");
    assert_eq!(repo_from_workdir(None), "unknown");
    assert_eq!(repo_from_workdir(Some("")), "unknown");
}

// -- ingestion ---------------------------------------------------------------

#[test]
fn tool_use_block_persisted_with_name_and_distinct_block_index() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(&t, d.path(), "t", &[asst("m1", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &["Read", "Bash"])]);
    let g = lock(&t.conn);
    let rows: Vec<(i64, String)> = g
        .prepare("SELECT block_index, tool_name FROM tool_events ORDER BY block_index")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    // block 0 is the text block, so the tool blocks sit at 1 and 2.
    assert_eq!(rows, vec![(1, "Read".to_string()), (2, "Bash".to_string())]);
}

#[test]
fn tool_reingest_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let lines = [asst("m1", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &["Read"])];
    assert_eq!(ingest(&t, d.path(), "t", &lines), 1);
    lock(&t.offsets).clear(); // simulate offset loss / file rotation
    assert_eq!(ingest(&t, d.path(), "t", &lines), 0);
    assert_eq!(count(&t, "tool_events"), 1);
    assert_eq!(count(&t, "usage_events"), 1);
}

#[test]
fn tool_use_without_usage_still_recorded_and_usage_without_tools_too() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let n = ingest(
        &t,
        d.path(),
        "t",
        &[
            asst("m1", "2026-07-19T10:00:00Z", "claude-opus-5", None, &["Read"]),
            asst("m2", "2026-07-19T10:01:00Z", "claude-opus-5", Some(u(5, 5, 0, 0)), &[]),
        ],
    );
    assert_eq!(n, 1);
    assert_eq!(count(&t, "tool_events"), 1);
    assert_eq!(count(&t, "usage_events"), 1);
}

#[test]
fn malformed_blocks_and_content_do_not_abort_the_line() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let line = json!({"type": "assistant", "uuid": "m1", "timestamp": "2026-07-19T10:00:00Z",
        "message": {"model": "claude-opus-5", "usage": u(1, 1, 0, 0),
          "content": ["junk", 5, null, {"type": "tool_use", "name": "Good"}, {"type": "text"}]}})
    .to_string();
    let not_list = json!({"type": "assistant", "uuid": "m2", "timestamp": "2026-07-19T10:00:01Z",
        "message": {"model": "claude-opus-5", "usage": u(1, 1, 0, 0), "content": "just text"}})
    .to_string();
    assert_eq!(ingest(&t, d.path(), "t", &[line, not_list]), 2);
    assert_eq!(count(&t, "tool_events"), 1);
}

#[test]
fn missing_or_blank_tool_name_becomes_unknown() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let line = json!({"type": "assistant", "uuid": "m1", "timestamp": "2026-07-19T10:00:00Z",
        "message": {"model": "m", "content": [{"type": "tool_use"}, {"type": "tool_use", "name": "   "}]}})
    .to_string();
    ingest(&t, d.path(), "t", &[line]);
    let names: Vec<String> = lock(&t.conn)
        .prepare("SELECT tool_name FROM tool_events")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(names, vec!["unknown", "unknown"]);
}

#[test]
fn ingest_skips_malformed_and_duplicate_and_appends_incrementally() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let p = d.path().join("t.jsonl");
    write_lines(
        &p,
        &[
            "{bad".into(),
            asst("a", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &[]),
            asst("a", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &[]),
        ],
    );
    assert_eq!(t.ingest_jsonl("t", p.to_str().unwrap(), None), 1);
    assert_eq!(t.ingest_jsonl("t", p.to_str().unwrap(), None), 0, "no new bytes");
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    writeln!(f, "{}", asst("b", "2026-07-19T10:01:00Z", "claude-opus-5", Some(u(2, 2, 0, 0)), &[])).unwrap();
    assert_eq!(t.ingest_jsonl("t", p.to_str().unwrap(), None), 1);
    assert_eq!(count(&t, "usage_events"), 2);
}

#[test]
fn a_half_written_trailing_line_is_read_on_the_next_call_not_lost() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let p = d.path().join("t.jsonl");
    let full = asst("a", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &[]);
    let (head, tail) = full.split_at(full.len() / 2);
    std::fs::write(&p, head).unwrap();
    assert_eq!(t.ingest_jsonl("t", p.to_str().unwrap(), None), 0);
    std::fs::write(&p, format!("{head}{tail}\n")).unwrap();
    assert_eq!(t.ingest_jsonl("t", p.to_str().unwrap(), None), 1);
}

#[test]
fn missing_file_ingests_nothing() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert_eq!(t.ingest_jsonl("t", d.path().join("nope.jsonl").to_str().unwrap(), None), 0);
}

#[test]
fn value_coercions_match_python_int() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let line = json!({"type": "assistant", "uuid": "m", "timestamp": "2026-07-19T10:00:00Z",
        "message": {"model": "claude-opus-5", "usage": {"input_tokens": "12", "output_tokens": 7.9, "cache_read_input_tokens": null}}})
    .to_string();
    ingest(&t, d.path(), "t", &[line]);
    let s = t.session_summary("t");
    assert_eq!((s["input_tokens"].as_i64(), s["output_tokens"].as_i64()), (Some(12), Some(7)));
}

// -- persistence, summaries ----------------------------------------------------

#[test]
fn session_summary_totals_and_empty_terminal() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(
        &t,
        d.path(),
        "t",
        &[
            asst("a", "2026-07-19T10:00:00Z", "claude-opus-5-x", Some(u(1_000_000, 0, 0, 0)), &[]),
            asst("b", "2026-07-19T11:00:00Z", "claude-sonnet-5-x", Some(u(0, 1_000_000, 0, 0)), &[]),
        ],
    );
    let s = t.session_summary("t");
    assert_eq!(s["total_tokens"], 2_000_000);
    assert_eq!(s["est_cost_usd"], 5.0 + 15.0);
    assert_eq!(s["models"], json!(["claude-opus-5-x", "claude-sonnet-5-x"]));
    assert_eq!(s["last_event_ts"], "2026-07-19T11:00:00Z");
    let e = t.session_summary("nobody");
    assert_eq!(e["total_tokens"], 0);
    assert_eq!(e["est_cost_usd"], 0.0);
    assert_eq!(e["last_event_ts"], Value::Null);
    assert_eq!(e["models"], json!([]));
}

#[test]
fn history_survives_jsonl_deletion() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(&t, d.path(), "t", &[asst("a", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(10, 5, 0, 0)), &[])]);
    std::fs::remove_file(d.path().join("t.jsonl")).unwrap();
    assert_eq!(t.session_summary("t")["total_tokens"], 15);
}

#[test]
fn daily_summary_by_model_and_prefix_range() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(
        &t,
        d.path(),
        "t",
        &[
            asst("a", "2026-07-19T00:00:00Z", "claude-opus-5", Some(u(1_000_000, 0, 0, 0)), &[]),
            asst("b", "2026-07-19T23:59:59.999Z", "claude-sonnet-5", Some(u(0, 1_000_000, 0, 0)), &[]),
            asst("c", "2026-07-20T00:00:00Z", "claude-sonnet-5", Some(u(9, 9, 0, 0)), &[]),
            asst("z", "2026-07-18T23:59:59Z", "claude-sonnet-5", Some(u(9, 9, 0, 0)), &[]),
        ],
    );
    let day = t.daily_summary(Some("2026-07-19"));
    assert_eq!(day["est_cost_usd"], 20.0);
    assert_eq!(day["by_model"]["claude-opus-5"]["est_cost_usd"], 5.0);
    assert_eq!(day["by_terminal"]["t"], 20.0);
    // The range bound selects exactly the rows a LIKE 'day%' match would.
    let g = lock(&t.conn);
    let by_range: i64 = g
        .query_row(
            "SELECT COUNT(*) FROM usage_events WHERE ts >= ?1 AND ts < ?2",
            params!["2026-07-19", format!("2026-07-19{PREFIX_END}")],
            |r| r.get(0),
        )
        .unwrap();
    let by_like: i64 = g
        .query_row("SELECT COUNT(*) FROM usage_events WHERE ts LIKE '2026-07-19%'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(by_range, by_like);
    // ...and the index is used.
    let plan: String = g
        .query_row(
            "EXPLAIN QUERY PLAN SELECT * FROM usage_events WHERE ts >= '2026-07-19' AND ts < '2026-07-19z'",
            [],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("idx_usage_ts"), "{plan}");
}

#[test]
fn summary_windows_and_fallback() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(
        &t,
        d.path(),
        "t",
        &[
            asst("old", "2026-07-01T00:00:00Z", "claude-opus-5", Some(u(1_000_000, 0, 0, 0)), &[]),
            asst("new", "2026-07-20T06:00:00Z", "claude-sonnet-5", Some(u(0, 1_000_000, 0, 0)), &[]),
        ],
    );
    let all = t.summary_at("lifetime", fixed_now());
    assert_eq!(all["runs"], 2);
    assert_eq!(all["cost_usd"], 20.0);
    assert_eq!(all["ttft_ms"], json!({"p50": null, "p95": null}));
    assert_eq!(all["errors_total"], 0);
    assert_eq!(all["by_model"][0]["model"], "claude-opus-5"); // tokens tie -> insertion order kept
    let h24 = t.summary_at("24h", fixed_now());
    assert_eq!(h24["runs"], 1);
    assert_eq!(h24["tokens"], json!({"prompt": 0, "completion": 1_000_000}));
    assert_eq!(t.summary_at("bogus", fixed_now())["window"], "lifetime");
    // "session": nothing ingested before this tracker started survives the cutoff.
    assert_eq!(t.summary_at("session", fixed_now())["runs"], 0);
    let empty = tracker_in(tempfile::tempdir().unwrap().path());
    assert_eq!(empty.summary("lifetime")["runs"], 0);
}

// -- range report ----------------------------------------------------------------

#[test]
fn range_report_rejects_bad_range_with_python_text() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert_eq!(
        t.range_report("1y").unwrap_err(),
        "range must be one of ['24h', '7d', '30d', 'all']"
    );
    for k in RANGE_KEYS {
        assert!(t.range_report(k).is_ok());
    }
    assert_eq!(
        t.model_report("x").unwrap_err(),
        "window must be one of ['session', '24h', '7d', 'lifetime']"
    );
}

#[test]
fn by_day_is_gap_filled_and_all_starts_at_first_event() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(&t, d.path(), "t", &[asst("a", "2026-07-15T10:00:00Z", "claude-opus-5", Some(u(10, 0, 0, 0)), &[])]);
    let r = t.range_report_at("7d", fixed_now()).unwrap();
    let days: Vec<&str> = r["by_day"].as_array().unwrap().iter().map(|d| d["day"].as_str().unwrap()).collect();
    assert_eq!(days, ["2026-07-14", "2026-07-15", "2026-07-16", "2026-07-17", "2026-07-18", "2026-07-19", "2026-07-20"]);
    assert_eq!(r["by_day"][0]["total"], 0);
    let all = t.range_report_at("all", fixed_now()).unwrap();
    assert_eq!(all["by_day"][0]["day"], "2026-07-15");
    assert_eq!(all["previous"], json!({"available": false, "kpis": null}));
    // 30d gap-fills 30 days.
    assert_eq!(t.range_report_at("30d", fixed_now()).unwrap()["by_day"].as_array().unwrap().len(), 30);
}

#[test]
fn local_tokens_excluded_from_cost_but_counted_in_local_share() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(&t, d.path(), "t", &[asst("a", "2026-07-20T10:00:00Z", "claude-opus-5", Some(u(1_000_000, 0, 0, 0)), &[])]);
    lock(&t.conn)
        .execute(
            "INSERT INTO local_runs (ts, terminal_id, workdir, provider_id, model, input_tokens, output_tokens) \
             VALUES ('2026-07-20T10:30:00+00:00','t','/w/proj','vllm-local','qwen',500000,500000)",
            [],
        )
        .unwrap();
    let r = t.range_report_at("24h", fixed_now()).unwrap();
    assert_eq!(r["kpis"]["cost"], 5.0);
    assert_eq!(r["kpis"]["local_share"], 0.5);
    assert_eq!(r["kpis"]["turns"], 2);
    let local = r["by_model"].as_array().unwrap().iter().find(|m| m["is_local"] == true).unwrap();
    assert_eq!(local["provider"], "vllm-local");
    assert_eq!(local["cost"], 0.0);
}

#[test]
fn unpriced_model_keeps_tokens_and_openrouter_is_tagged() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(
        &t,
        d.path(),
        "t",
        &[
            asst("a", "2026-07-20T10:00:00Z", "mystery-model-1", Some(u(100, 100, 0, 0)), &[]),
            asst("b", "2026-07-20T10:01:00Z", "deepseek/deepseek-v4-pro", Some(u(10, 10, 0, 0)), &[]),
        ],
    );
    let r = t.range_report_at("24h", fixed_now()).unwrap();
    assert_eq!(r["cost_basis"], json!({"exact": 0, "backfilled": 0, "unpriced": 2}));
    assert_eq!(r["kpis"]["total_tokens"], 220);
    assert_eq!(r["kpis"]["cost"], 0.0);
    let providers: Vec<&str> = r["by_model"].as_array().unwrap().iter().map(|m| m["provider"].as_str().unwrap()).collect();
    assert!(providers.contains(&"openrouter") && providers.contains(&"anthropic"));
    let shares: f64 = r["by_model"].as_array().unwrap().iter().map(|m| m["share"].as_f64().unwrap()).sum();
    assert!((shares - 1.0).abs() < 1e-5);
}

#[test]
fn cache_hit_rate_formula_and_zero_denominator() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["kpis"]["cache_hit_rate"], 0.0);
    ingest(&t, d.path(), "t", &[asst("a", "2026-07-20T10:00:00Z", "claude-opus-5", Some(u(100, 5, 0, 300)), &[])]);
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["kpis"]["cache_hit_rate"], 0.75);
}

#[test]
fn sessions_tools_and_tool_events_since() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["tool_events_since"], Value::Null);
    ingest(
        &t,
        d.path(),
        "big",
        &[
            asst("a", "2026-07-20T10:00:00Z", "claude-opus-5", Some(u(1000, 0, 0, 0)), &["Read", "Read", "Bash"]),
            asst("b", "2026-07-20T09:00:00Z", "claude-sonnet-5", Some(u(10, 0, 0, 0)), &[]),
        ],
    );
    ingest(&t, d.path(), "small", &[asst("c", "2026-07-20T11:00:00Z", "claude-sonnet-5", Some(u(5, 0, 0, 0)), &["Grep"])]);
    let r = t.range_report_at("24h", fixed_now()).unwrap();
    let s: Vec<&str> = r["sessions"].as_array().unwrap().iter().map(|s| s["terminal_id"].as_str().unwrap()).collect();
    assert_eq!(s, ["big", "small"]);
    assert_eq!(r["sessions"][0]["model"], "claude-opus-5");
    assert_eq!(r["sessions"][0]["turns"], 2);
    assert_eq!(r["kpis"]["tool_calls"], 4);
    let by_tool = r["by_tool"].as_array().unwrap();
    assert_eq!(by_tool[0]["tool_name"], "Read");
    assert_eq!(by_tool[0]["calls"], 2);
    let share: f64 = by_tool.iter().map(|t| t["share"].as_f64().unwrap()).sum();
    assert!((share - 1.0).abs() < 1e-5);
    let per_session: i64 = r["sessions"].as_array().unwrap().iter().map(|s| s["tool_calls"].as_i64().unwrap()).sum();
    assert_eq!(per_session, r["kpis"]["tool_calls"]);
    assert_eq!(r["tool_events_since"], "2026-07-20T10:00:00Z");
}

#[test]
fn previous_window_is_exactly_the_preceding_period() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert_eq!(t.range_report_at("7d", fixed_now()).unwrap()["previous"]["available"], false);
    ingest(
        &t,
        d.path(),
        "t",
        &[
            // now=07-20T12; current window starts 07-13T12, prior is 07-06T12..07-13T12.
            asst("in_prior", "2026-07-10T00:00:00Z", "claude-opus-5", Some(u(100, 0, 0, 0)), &["Bash"]),
            asst("in_cur", "2026-07-14T00:00:00Z", "claude-opus-5", Some(u(7, 0, 0, 0)), &[]),
            asst("too_old", "2026-07-01T00:00:00Z", "claude-opus-5", Some(u(9999, 0, 0, 0)), &[]),
        ],
    );
    let r = t.range_report_at("7d", fixed_now()).unwrap();
    assert_eq!(r["kpis"]["total_tokens"], 7);
    assert_eq!(r["previous"]["available"], true);
    assert_eq!(r["previous"]["kpis"]["total_tokens"], 100);
    assert_eq!(r["previous"]["kpis"]["tool_calls"], 1);
}

#[test]
fn cost_is_frozen_at_ingest_and_survives_a_later_price_change() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    ingest(&t, d.path(), "t", &[asst("a", "2026-07-19T10:00:00Z", "claude-opus-5", Some(u(1_000_000, 0, 0, 0)), &[])]);
    let before = t.range_report_at("all", fixed_now()).unwrap()["kpis"]["cost"].clone();
    assert_eq!(before, 5.0);
    // A vendor price change appends a NEW snapshot effective later.
    t.pricing().record_snapshot(
        &[PriceInput {
            model: "claude-opus".into(),
            provider: "anthropic".into(),
            input_per_mtok: Some(50.0),
            output_per_mtok: Some(250.0),
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        }],
        "openrouter",
        Some("2026-07-19T12:00:00+00:00"),
    );
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["kpis"]["cost"], 5.0, "history must not move");
    // A turn AFTER the change uses the new price.
    ingest(
        &t,
        d.path(),
        "t2",
        &[asst("b", "2026-07-19T13:00:00Z", "claude-opus-5", Some(u(1_000_000, 0, 0, 0)), &[])],
    );
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["kpis"]["cost"], 55.0);
    assert_eq!(t.range_report_at("all", fixed_now()).unwrap()["cost_basis"]["exact"], 2);
}

// -- migration / backfill ----------------------------------------------------------

const OLD_USAGE_DDL: &str = "
CREATE TABLE usage_events (
  id INTEGER PRIMARY KEY, terminal_id TEXT NOT NULL, jsonl_path TEXT NOT NULL,
  message_uuid TEXT NOT NULL, ts TEXT NOT NULL, model TEXT NOT NULL,
  input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_creation_tokens INTEGER NOT NULL DEFAULT 0, cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  UNIQUE(jsonl_path, message_uuid));
INSERT INTO usage_events (terminal_id, jsonl_path, message_uuid, ts, model, input_tokens, output_tokens)
  VALUES ('t','p','m1','2026-07-19T10:00:00Z','claude-opus-5',1000000,0),
         ('t','p','m2','2026-07-19T10:00:00Z','totally-unknown',5,5);
";

#[test]
fn pre_migration_db_upgrades_in_place_and_backfills_with_the_backfill_label() {
    let d = tempfile::tempdir().unwrap();
    {
        let c = Connection::open(d.path().join("usage.sqlite3")).unwrap();
        c.execute_batch(OLD_USAGE_DDL).unwrap();
    }
    let t = tracker_in(d.path());
    let cols: Vec<String> = lock(&t.conn)
        .prepare("PRAGMA table_info(usage_events)")
        .unwrap()
        .query_map([], |r| r.get(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(cols.last().unwrap(), "price_source");
    for c in ["workdir", "cost_usd", "price_source"] {
        assert!(cols.contains(&c.to_string()), "{c} missing in {cols:?}");
    }
    let r = t.range_report_at("all", fixed_now()).unwrap();
    assert_eq!(r["cost_basis"], json!({"exact": 0, "backfilled": 1, "unpriced": 1}));
    assert_eq!(r["kpis"]["cost"], 5.0);
    assert_eq!(r["kpis"]["total_tokens"], 1_000_010);
    // One-time: a second pass finds nothing to do, and new rows are exact.
    assert_eq!(t.backfill_costs(), 0);
}

#[test]
fn pricing_store_is_isolated_to_the_usage_db_directory() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    assert!(d.path().join("pricing.sqlite3").exists());
    assert_eq!(t.pricing().path(), d.path().join("pricing.sqlite3"));
}

#[test]
fn seeds_exist_and_are_epoch_effective() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let p = t.pricing().price_for("claude-opus-5-20260601", "2000-01-01T00:00:00+00:00").unwrap();
    assert_eq!(p.model, "claude-opus");
    assert_eq!(p.effective_from, pricing::EPOCH);
    // The json seed carries the bare family names too.
    assert!(t.pricing().price_for("opus", "2026-01-01T00:00:00Z").is_some());
}

// -- codex / local / recent workdirs --------------------------------------------------

#[test]
fn codex_events_ingest_dedupe_and_label() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let good = json!({"session_id": "s1", "uuid": "codex:s1:1", "timestamp": "2026-07-19T10:00:00Z", "model": "gpt-x",
        "input_tokens": 10, "output_tokens": 5, "cache_creation_tokens": 0, "cache_read_tokens": 0, "estimated_cost_usd": 0.25});
    let no_cost = json!({"session_id": "s1", "uuid": "codex:s1:2", "timestamp": "2026-07-19T10:01:00Z", "model": "gpt-x",
        "input_tokens": 1, "output_tokens": 1, "cache_creation_tokens": 0, "cache_read_tokens": 0});
    let bad_prefix = json!({"session_id": "s1", "uuid": "other:1", "timestamp": "t", "model": "m",
        "input_tokens": 1, "output_tokens": 1, "cache_creation_tokens": 0, "cache_read_tokens": 0});
    let negative = json!({"session_id": "s1", "uuid": "codex:s1:3", "timestamp": "t", "model": "m",
        "input_tokens": -1, "output_tokens": 1, "cache_creation_tokens": 0, "cache_read_tokens": 0});
    let evs = vec![good.clone(), no_cost, bad_prefix, negative, json!("junk")];
    assert_eq!(t.ingest_codex_events("t", "x", &evs, Some("/w")).unwrap(), 2);
    assert_eq!(t.ingest_codex_events("t2", "x", &[good], Some("/w")).unwrap(), 0, "deduped across a resumed pane");
    let r = t.range_report_at("all", fixed_now()).unwrap();
    assert_eq!(r["cost_basis"], json!({"exact": 0, "backfilled": 1, "unpriced": 1}));
    assert_eq!(r["kpis"]["cost"], 0.25);
}

#[test]
fn record_local_run_stores_nulls_not_zeros_and_recent_workdirs_orders() {
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    t.record_local_run(Some("t"), "vllm-local", Some("qwen"), None, None, None, Some("/w/a"));
    let (i, o): (Option<i64>, Option<i64>) = lock(&t.conn)
        .query_row("SELECT input_tokens, output_tokens FROM local_runs", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((i, o), (None, None));
    ingest(&t, d.path(), "t", &[asst("a", "2020-01-01T00:00:00Z", "claude-opus-5", Some(u(1, 1, 0, 0)), &[])]);
    let w = t.recent_workdirs(30);
    assert_eq!(w[0]["path"], "/w/a", "newest first (local run is 'now')");
    assert_eq!(w[1]["path"], "/w/proj");
    assert_eq!(t.latest_turn("t").unwrap()["model"], "claude-opus-5");
    assert!(t.latest_turn("nobody").is_none());
}

// -- importer -------------------------------------------------------------------------

fn sha(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[test]
fn importer_copies_read_only_and_accepts_a_pre_migration_source() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    {
        let c = Connection::open(src.path().join("usage.sqlite3")).unwrap();
        c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).unwrap();
        c.execute_batch(OLD_USAGE_DDL).unwrap();
        let p = PricingStore::open(&src.path().join("pricing.sqlite3")).unwrap();
        p.seed(&pricing_table_seed_rows(), SOURCE_DEFAULT);
    }
    let before = sha(&src.path().join("usage.sqlite3"));
    let rep = import_from_python_data_dir(src.path(), dst.path()).unwrap();
    assert_eq!(rep, ImportReport { usage: ImportOutcome::Imported, pricing: ImportOutcome::Imported });
    assert_eq!(before, sha(&src.path().join("usage.sqlite3")), "source file must be byte-identical");

    let pricing = Arc::new(PricingStore::open(&dst.path().join("pricing.sqlite3")).unwrap());
    let t = UsageTracker::open(&dst.path().join("usage.sqlite3"), Some(pricing)).unwrap();
    let r = t.range_report_at("all", fixed_now()).unwrap();
    assert_eq!(r["kpis"]["turns"], 2);
    assert_eq!(r["kpis"]["cost"], 5.0);

    // Never overwrites, never invents a missing source.
    let again = import_from_python_data_dir(src.path(), dst.path()).unwrap();
    assert_eq!(again.usage, ImportOutcome::SkippedDestinationExists);
    let empty = tempfile::tempdir().unwrap();
    let none = import_from_python_data_dir(empty.path(), tempfile::tempdir().unwrap().path()).unwrap();
    assert_eq!(none.usage, ImportOutcome::SkippedMissingSource);
}

// -- Python parity gate ----------------------------------------------------------------

fn approx_eq(a: &Value, b: &Value, path: &str, errs: &mut Vec<String>) {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            if (x - y).abs() > 1e-9 {
                errs.push(format!("{path}: rust {x} != python {y}"));
            }
        }
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys()) {
                match (x.get(k), y.get(k)) {
                    (Some(p), Some(q)) => approx_eq(p, q, &format!("{path}.{k}"), errs),
                    (p, q) => errs.push(format!("{path}.{k}: presence rust={} python={}", p.is_some(), q.is_some())),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                errs.push(format!("{path}: len rust={} python={}", x.len(), y.len()));
            }
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                approx_eq(p, q, &format!("{path}[{i}]"), errs);
            }
        }
        _ => {
            if a != b {
                errs.push(format!("{path}: rust {a} != python {b}"));
            }
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    // `M3_FIXTURE_DIR` lets the isolated harness (which is not the studio-server
    // crate) point at the same files.
    match std::env::var_os("M3_FIXTURE_DIR") {
        Some(d) => PathBuf::from(d).join(name),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("m3").join(name),
    }
}

/// Same synthetic transcripts, same numbers as the PYTHON usage_tracker.
/// `tests/fixtures/m3/gen_fixture.py` produced expected.json by running
/// `web/usage_tracker.py`; this test ingests the same JSONL with the Rust
/// tracker and compares every report.
#[test]
fn python_parity() {
    let exp: Value = serde_json::from_slice(&std::fs::read(fixture("expected.json")).unwrap()).unwrap();
    let d = tempfile::tempdir().unwrap();
    let t = tracker_in(d.path());
    let win = ["C:", "Code", "Personal", "alpha"].join("\\");
    for (name, tid, wd) in [
        ("t1.jsonl", "t1", Some(win.as_str())),
        ("t2.jsonl", "t2", Some("/home/x/beta")),
        ("t3.jsonl", "t3", None),
    ] {
        t.ingest_jsonl(tid, fixture(name).to_str().unwrap(), wd);
    }
    let local: Vec<Value> = serde_json::from_slice(&std::fs::read(fixture("local_runs.json")).unwrap()).unwrap();
    {
        let g = lock(&t.conn);
        for r in &local {
            // workdir in the file for t1 is the Windows path (constructed the same way here).
            let wd = r[2].as_str().map(str::to_string);
            g.execute(
                "INSERT INTO local_runs (ts, terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    r[0].as_str(),
                    r[1].as_str(),
                    wd,
                    r[3].as_str(),
                    r[4].as_str(),
                    r[5].as_i64(),
                    r[6].as_i64(),
                    r[7].as_f64()
                ],
            )
            .unwrap();
        }
    }
    let now = parse_fixed(exp["fixed_now"].as_str().unwrap());
    let mut errs = Vec::new();
    for rk in ["all", "7d", "30d", "24h"] {
        let got = t.range_report_at(rk, now).unwrap();
        approx_eq(&got, &exp[format!("report_{rk}")], &format!("report_{rk}"), &mut errs);
    }
    for w in ["lifetime", "24h", "7d"] {
        approx_eq(&t.summary_at(w, now), &exp[format!("summary_{w}")], &format!("summary_{w}"), &mut errs);
        approx_eq(
            &t.model_report_at(w, now).unwrap(),
            &exp[format!("model_report_{w}")],
            &format!("model_report_{w}"),
            &mut errs,
        );
    }
    approx_eq(&t.daily_summary(Some("2026-07-19")), &exp["daily_2026-07-19"], "daily", &mut errs);
    approx_eq(&t.session_summary("t1"), &exp["session_t1"], "session_t1", &mut errs);
    approx_eq(&t.session_summary("t2"), &exp["session_t2"], "session_t2", &mut errs);
    approx_eq(&t.latest_turn("t1").unwrap(), &exp["latest_turn_t1"], "latest_turn_t1", &mut errs);
    approx_eq(&Value::Array(t.recent_workdirs(30)), &exp["recent_workdirs"], "recent_workdirs", &mut errs);
    assert!(errs.is_empty(), "Rust differs from Python in {} place(s):\n{}", errs.len(), errs.join("\n"));
    // Sanity: the fixture is not vacuous.
    assert_eq!(exp["report_all"]["kpis"]["turns"], 13);
}

fn parse_fixed(s: &str) -> DateTime<Utc> {
    crate::m3_support::parse_iso(s).unwrap()
}

// -- routes ------------------------------------------------------------------------------

mod routes {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
        let resp = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn app(t: Arc<UsageTracker>) -> Router {
        let api = Arc::new(UsageApi::new(t).with_names(Arc::new(|tid| (tid == "t").then(|| "Live name".to_string()))));
        router::<()>(api)
    }

    #[tokio::test]
    async fn bad_window_and_range_are_400_with_python_text() {
        let d = tempfile::tempdir().unwrap();
        let t = Arc::new(tracker_in(d.path()));
        let (s, b) = get(app(t.clone()), "/api/usage/summary?window=1y").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"], "window must be one of ['session', '24h', '7d', 'lifetime']");
        let (s, b) = get(app(t.clone()), "/api/reporting/models?window=x").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"], "window must be one of ['session', '24h', '7d', 'lifetime']");
        let (s, b) = get(app(t), "/api/usage/report?range=1y").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"], "range must be one of ['24h', '7d', '30d', 'all']");
    }

    #[tokio::test]
    async fn report_defaults_to_7d_and_enriches_live_names_only() {
        let d = tempfile::tempdir().unwrap();
        let t = Arc::new(tracker_in(d.path()));
        let now = Utc::now();
        let ts = iso(now - Duration::hours(1));
        ingest(&t, d.path(), "t", &[asst("a", &ts, "claude-opus-5", Some(u(1, 1, 0, 0)), &[])]);
        ingest(&t, d.path(), "gone", &[asst("b", &ts, "claude-opus-5", Some(u(1, 1, 0, 0)), &[])]);
        let (s, b) = get(app(t.clone()), "/api/usage/report").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["range"], "7d");
        for k in ["kpis", "cost_basis", "tool_events_since", "previous", "by_day", "by_model", "by_tool", "sessions"] {
            assert!(b.get(k).is_some(), "missing {k}");
        }
        let names: HashMap<String, Value> = b["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["terminal_id"].as_str().unwrap().to_string(), s["name"].clone()))
            .collect();
        assert_eq!(names["t"], "Live name");
        assert_eq!(names["gone"], Value::Null);
    }

    #[tokio::test]
    async fn daily_summary_and_models_endpoints_answer() {
        let d = tempfile::tempdir().unwrap();
        let t = Arc::new(tracker_in(d.path()));
        let (s, b) = get(app(t.clone()), "/api/usage/daily?day=2026-07-19").await;
        assert_eq!((s, b["day"].as_str()), (StatusCode::OK, Some("2026-07-19")));
        let (s, b) = get(app(t.clone()), "/api/reporting/models").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["totals"], json!({"runs": 0, "tokens": null, "cost_usd": null}));
        let (s, b) = get(app(t), "/api/usage/summary").await;
        assert_eq!((s, b["window"].as_str()), (StatusCode::OK, Some("lifetime")));
    }
}
