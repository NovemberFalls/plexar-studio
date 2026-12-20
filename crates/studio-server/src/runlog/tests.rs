use super::*;

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path().to_path_buf());
    (d, s)
}

fn e(id: &str, ts: f64, desc: &str) -> Value {
    json!({"id": id, "kind": "claude_agent", "parent_session_id": "p1", "description": desc, "status": "done", "ts": ts})
}

#[test]
fn record_dedupes_by_id_and_survives_reload() {
    let (d, s) = store();
    assert!(s.record(e("a", 10.0, "one")));
    assert!(!s.record(e("a", 11.0, "again")));
    assert!(!s.record(json!({"kind": "worker"})), "no id, no entry");
    assert!(s.wants("b") && !s.wants("a"));
    let again = Store::new(d.path().to_path_buf());
    assert!(!again.record(e("a", 12.0, "x")), "dedupe reads the file");
    assert_eq!(again.query("", "", "", 10, None).len(), 1);
}

#[test]
fn long_text_is_clipped() {
    let (_d, s) = store();
    s.record(json!({"id": "a", "result_preview": "x".repeat(5000)}));
    assert_eq!(s.get("a").unwrap()["result_preview"].as_str().unwrap().len(), 2000);
}

#[test]
fn prune_90_days_keeps_recent_and_zero_keeps_all() {
    assert_eq!(DEFAULT_RETENTION_DAYS, 90);
    let (_d, s) = store();
    let at = 1_000.0 * DAY_S;
    s.record(e("old", at - 91.0 * DAY_S, "old"));
    s.record(e("new", at - 89.0 * DAY_S, "new"));
    assert_eq!(s.retention_days(), 90);
    assert_eq!(s.prune(0, at), 0);
    assert_eq!(s.prune(90, at), 1);
    assert!(s.get("old").is_none() && s.get("new").is_some());
}

#[test]
fn query_filters_orders_and_pages() {
    let (_d, s) = store();
    s.record(e("a", 1.0, "Fix the Parser"));
    s.record(json!({"id": "b", "kind": "codex_exec", "parent_session_id": "p2", "description": "other", "ts": 2.0}));
    s.record(e("c", 3.0, "write docs"));
    let ids = |v: Vec<Value>| v.iter().map(|x| x["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids(s.query("", "", "", 10, None)), ["c", "b", "a"]);
    assert_eq!(ids(s.query("parser", "", "", 10, None)), ["a"]);
    assert_eq!(ids(s.query("", "p2", "", 10, None)), ["b"]);
    assert_eq!(ids(s.query("", "", "claude_agent", 10, None)), ["c", "a"]);
    assert_eq!(ids(s.query("", "", "", 10, Some(3.0))), ["b", "a"]);
    assert_eq!(ids(s.query("", "", "", 1, None)), ["c"]);
}

#[test]
fn clear_and_settings_round_trip() {
    let (_d, s) = store();
    s.record(e("a", 1.0, "x"));
    assert!(s.clear());
    assert!(s.query("", "", "", 10, None).is_empty());
    assert!(s.clear(), "clearing nothing is fine");
    assert!(s.set_retention_days(7));
    assert_eq!(s.retention_days(), 7);
}
