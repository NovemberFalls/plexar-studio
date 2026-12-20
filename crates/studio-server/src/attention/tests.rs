use super::*;

fn sess(id: &str, waiting: bool, prompt: Option<Value>) -> SessionIn {
    SessionIn { id: id.into(), title: format!("T-{id}"), waiting, prompt }
}

fn inputs() -> Inputs {
    Inputs { machine: "box".into(), sessions: vec![], approvals: vec![], mailboxes: vec![] }
}

fn run(i: &Inputs, now: f64) -> Vec<Value> {
    build(i, &mut HashMap::new(), now)
}

#[test]
fn approval_item_carries_the_approval_id() {
    let mut i = inputs();
    i.approvals = vec![json!({"id": "ab12", "kind": "adopt", "caller_id": "c1", "caller_name": "impl", "target_name": "world", "created_at": 1000.0})];
    let r = run(&i, 5000.0);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["kind"], "approval");
    assert_eq!(r[0]["approval_id"], "ab12");
    assert_eq!(r[0]["session_id"], "c1");
    assert_eq!(r[0]["machine"], "box");
    assert_eq!(r[0]["since"], iso(1000.0));
    assert_eq!(r[0]["summary"], "impl wants to take over world");
}

#[test]
fn screen_prompts_map_to_trust_question_and_approval() {
    let mut i = inputs();
    i.sessions = vec![
        sess("t", true, Some(json!({"kind": "permission", "question": "Do you trust the files in this folder?"}))),
        sess("q", true, Some(json!({"kind": "question", "question": "Which db?"}))),
        sess("p", true, Some(json!({"kind": "permission", "question": "Do you want to proceed?"}))),
        sess("n", true, None),
        sess("idle", false, None),
    ];
    let r = run(&i, 10.0);
    let kind = |id: &str| r.iter().find(|v| v["session_id"] == id).unwrap()["kind"].clone();
    assert_eq!(r.len(), 4);
    assert_eq!(kind("t"), "trust_prompt");
    assert_eq!(kind("q"), "question");
    assert_eq!(kind("p"), "approval");
    assert_eq!(kind("n"), "question");
}

#[test]
fn mailbox_only_when_awaiting_human() {
    let mut i = inputs();
    i.sessions = vec![sess("lead", false, None)];
    i.mailboxes = vec![
        json!({"mailbox_id": "m1", "state": "awaiting_human", "topic": "plan", "lead_id": "lead"}),
        json!({"mailbox_id": "m2", "state": "active", "topic": "x", "lead_id": "lead"}),
    ];
    let r = run(&i, 10.0);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["kind"], "mail");
    assert_eq!(r[0]["session_title"], "T-lead");
    assert_eq!(r[0]["session_id"], "lead");
}

#[test]
fn newest_first_and_first_seen_is_remembered() {
    let mut i = inputs();
    i.approvals = vec![json!({"id": "old", "kind": "adopt", "caller_id": "a", "caller_name": "a", "target_name": "b", "created_at": 100.0})];
    let mut seen = HashMap::new();
    i.sessions = vec![sess("s", true, None)];
    let r1 = build(&i, &mut seen, 500.0);
    assert_eq!(r1[0]["id"], "session:s");
    assert_eq!(r1[1]["id"], "approval:old");
    // A later poll keeps the first-seen time instead of resetting it.
    let r2 = build(&i, &mut seen, 900.0);
    assert_eq!(r2[0]["since"], iso(500.0));
    // Gone items are pruned.
    i.sessions.clear();
    build(&i, &mut seen, 1000.0);
    assert!(seen.is_empty());
}

#[test]
fn empty_when_nothing_waits() {
    assert!(run(&inputs(), 1.0).is_empty());
}
