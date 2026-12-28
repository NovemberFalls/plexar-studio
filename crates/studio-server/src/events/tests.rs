use super::*;
use crate::{
    agents::AgentApi,
    attention::AttentionApi,
    mailbox::MailboxApi,
    pty_manager::{PtyManager, TerminalSession},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    middleware,
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
    Router,
};
use futures_util::stream::unfold;
use http_body_util::BodyExt;
use std::{
    collections::VecDeque,
    convert::Infallible,
    sync::Arc,
    time::Duration,
};
use studio_protocol::events::StudioEvent;
use tokio::sync::broadcast::error::RecvError;
use tower::ServiceExt;

fn setup() -> (tempfile::TempDir, Arc<PtyManager>, Arc<EventBus>) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(PtyManager::new(dir.path(), 8520));
    let agents = Arc::new(AgentApi::new(mgr.clone()));
    let mailbox = Arc::new(MailboxApi::new(mgr.clone()));
    let attention = Arc::new(AttentionApi::new(mgr.clone(), agents.clone(), mailbox));
    let bus = EventBus::new(mgr.clone(), agents, attention, None);
    (dir, mgr, bus)
}

#[tokio::test]
async fn tick_diff_emits_only_deltas() {
    let (_dir, mgr, bus) = setup();
    let mut rx = bus.subscribe();

    let s1 = Arc::new(TerminalSession::bare("s1", "claude-code", "C:/repo"));
    mgr.insert(s1.clone());

    // Prime with one tick_diff and drain
    bus.tick_diff();
    while rx.try_recv().is_ok() {}

    // Idle: no changes
    assert_eq!(bus.tick_diff(), 0);
    assert!(rx.try_recv().is_err());

    // Rename s1
    s1.meta.lock().unwrap().name = "Renamed".into();
    assert_eq!(bus.tick_diff(), 1);
    let ev = rx.try_recv().unwrap();
    match ev {
        StudioEvent::TerminalUpdated { terminal, .. } => {
            assert_eq!(terminal.id, "s1");
            assert_eq!(terminal.name, "Renamed");
        }
        _ => panic!("Expected TerminalUpdated"),
    }

    // Set attention state
    s1.tracker.lock().unwrap().state = "waiting";
    let count = bus.tick_diff();
    assert!(count >= 1);
    // After setting state to "waiting", the terminal record changes (activity_state)
    // and the attention count should change from 0 to 1.
    let mut found_updated = false;
    while let Ok(ev) = rx.try_recv() {
        if let StudioEvent::TerminalUpdated { .. } = ev {
            found_updated = true;
        }
    }
    assert!(found_updated, "expected TerminalUpdated after state change");
    assert_eq!(bus.tick_diff(), 0);

    // Kill s1
    assert!(mgr.kill_terminal("s1"));
    let count = bus.tick_diff();
    assert!(count >= 1);
    // After killing, the terminal is removed and attention count goes to 0.
    let mut found_removed = false;
    while let Ok(ev) = rx.try_recv() {
        if let StudioEvent::TerminalRemoved { id, .. } = ev {
            assert_eq!(id, "s1");
            found_removed = true;
        }
    }
    assert!(found_removed, "expected TerminalRemoved after kill");
    assert_eq!(bus.tick_diff(), 0);
}

#[tokio::test]
async fn sse_endpoint_streams_snapshot_then_live_update() {
    let (_dir, mgr, bus) = setup();
    let s1 = Arc::new(TerminalSession::bare("s1", "claude-code", "C:/repo"));
    s1.meta.lock().unwrap().name = "Initial".into();
    mgr.insert(s1.clone());

    let router = Router::new()
        .route("/api/events", get({
            let bus = bus.clone();
            move || {
                let bus = bus.clone();
                async move {
                    let rx = bus.subscribe();
                    let snap = tokio::task::spawn_blocking({
                        let bus = bus.clone();
                        move || bus.snapshot_events()
                    })
                    .await
                    .unwrap_or_default();

                    let mut queue = VecDeque::new();
                    let mut max_snap_seq = 0;
                    for ev in snap {
                        max_snap_seq = max_snap_seq.max(ev.seq());
                        queue.push_back(ev);
                    }

                    Sse::new(
                        unfold((bus, rx, queue, max_snap_seq), |mut st| async move {
                            loop {
                                let ev = match st.2.pop_front() {
                                    Some(ev) => ev,
                                    None => match st.1.recv().await {
                                        Ok(ev) if ev.seq() > st.3 => ev,
                                        Ok(_) => continue,
                                        Err(RecvError::Lagged(_)) => {
                                            let bus = st.0.clone();
                                            let fresh = tokio::task::spawn_blocking(move || bus.snapshot_events())
                                                .await
                                                .unwrap_or_default();
                                            st.3 = fresh.iter().map(StudioEvent::seq).max().unwrap_or(st.3);
                                            st.2.extend(fresh);
                                            continue;
                                        }
                                        Err(RecvError::Closed) => return None,
                                    },
                                };
                                if let Ok(d) = serde_json::to_string(&ev) {
                                    return Some((Ok::<_, Infallible>(Event::default().data(d)), st));
                                }
                            }
                        }),
                    )
                    .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("heartbeat"))
                }
            }
        }))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw));

    let req = Request::builder()
        .uri("/api/events")
        .header("host", "127.0.0.1:8520")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));

    let mut body = resp.into_body();
    let mut accumulated = String::new();

    // Read until we see snapshot
    for _ in 0..10 {
        if let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_secs(2), body.frame()).await {
            if let Ok(data) = frame.into_data() {
                let s = String::from_utf8_lossy(&data).to_string();
                accumulated.push_str(&s);
                if accumulated.contains("data:") && accumulated.contains("\"kind\":\"snapshot\"") && accumulated.contains("\"agent_approvals\"") {
                    break;
                }
            }
        }
    }
    assert!(accumulated.contains("\"kind\":\"snapshot\""));
    assert!(accumulated.contains("\"agent_approvals\""));

    // Rename s1 to trigger live update
    s1.meta.lock().unwrap().name = "Live".into();
    assert!(bus.tick_diff() >= 1);

    // Read until we see the live update
    for _ in 0..10 {
        if let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_secs(2), body.frame()).await {
            if let Ok(data) = frame.into_data() {
                let s = String::from_utf8_lossy(&data).to_string();
                accumulated.push_str(&s);
                if accumulated.contains("\"kind\":\"terminal_updated\"") && accumulated.contains("\"Live\"") {
                    break;
                }
            }
        }
    }
    assert!(accumulated.contains("\"kind\":\"terminal_updated\""));
    assert!(accumulated.contains("\"Live\""));
}