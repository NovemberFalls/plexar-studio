//! Deterministic CLI lifecycle hook endpoint (`POST /api/hooks/session`).

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;

pub struct HooksApi {
    pub agents: Arc<crate::agents::AgentApi>,
    pub events: Arc<crate::events::EventBus>,
}

#[derive(Debug, Deserialize)]
pub struct HookPayload {
    pub event: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub context_percent: Option<i64>,
}

fn clean_opt(val: Option<String>) -> Option<String> {
    let s = val?;
    let trimmed = s.trim();
    (!trimmed.is_empty() && trimmed.chars().count() <= 120).then(|| trimmed.to_string())
}

async fn post_session_hook(
    State(api): State<Arc<HooksApi>>,
    headers: HeaderMap,
    Json(payload): Json<HookPayload>,
) -> Response {
    let Some(session) = api.agents.caller(&headers) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "missing or invalid X-Plexar-Session-Token"}))).into_response();
    };

    let next_state = match payload.event.as_str() {
        "turn_start" => Some("busy"),
        "turn_stop" => Some("idle"),
        "waiting_prompt" => Some("waiting"),
        "metadata" => None,
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error": "unknown hook event"}))).into_response(),
    };

    let model = clean_opt(payload.model);
    let effort = clean_opt(payload.effort);
    let ctx_pct = payload.context_percent.filter(|p| (0..=100).contains(p));

    {
        let mut tracker = session.tracker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(st) = next_state {
            tracker.apply_hook_state(st, Instant::now());
        }
        if let Some(ref m) = model {
            tracker.live_model = Some(m.clone());
        }
        if let Some(ref e) = effort {
            tracker.effort = Some(e.clone());
        }
        if let Some(pct) = ctx_pct {
            tracker.reported_context_percent = Some(pct);
        }
    }
    if model.is_some() || effort.is_some() {
        let mut meta = session.meta.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(m) = model {
            meta.live_model = Some(m);
        }
        if let Some(e) = effort {
            meta.effort = e;
        }
    }

    session.bump();
    if api.events.subscriber_count() > 0 {
        let bus = api.events.clone();
        tokio::task::spawn_blocking(move || bus.tick_diff()).await.ok();
    }

    (StatusCode::OK, Json(json!({"ok": true, "session_id": session.id, "state": session.activity_state()}))).into_response()
}

pub fn router(api: Arc<HooksApi>) -> Router {
    Router::new()
        .route("/api/hooks/session", post(post_session_hook))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agents::AgentApi, attention::AttentionApi, events::EventBus, mailbox::MailboxApi, pty_manager::{PtyManager, TerminalSession}};
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    fn test_world() -> (tempfile::TempDir, Arc<PtyManager>, Arc<TerminalSession>, Router) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = Arc::new(PtyManager::new(dir.path(), 8520));
        let mut sess = TerminalSession::bare("s1", "claude-code", "C:/repo");
        sess.spawn_token = "tok-valid-123".into();
        let sess = Arc::new(sess);
        mgr.insert(sess.clone());
        let agents = Arc::new(AgentApi::new(mgr.clone()));
        let mailbox = Arc::new(MailboxApi::new(mgr.clone()));
        let attention = Arc::new(AttentionApi::new(mgr.clone(), agents.clone(), mailbox));
        let events = EventBus::new(mgr.clone(), agents.clone(), attention, None);
        let app = router(Arc::new(HooksApi { agents, events }));
        (dir, mgr, sess, app)
    }

    async fn post_hook(app: &Router, headers: &[(&str, &str)], body: Value) -> (StatusCode, Value) {
        let mut req = Request::builder().method("POST").uri("/api/hooks/session").header("host", "127.0.0.1:8520").header("content-type", "application/json");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let code = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn auth_origin_validation_and_lifecycle_transitions() {
        let (_dir, mgr, sess, app) = test_world();

        let (code, body) = post_hook(&app, &[], json!({"event": "turn_start"})).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("missing or invalid X-Plexar-Session-Token")));

        let (code, body) = post_hook(&app, &[("x-plexar-session-token", "wrong")], json!({"event": "turn_start"})).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("missing or invalid X-Plexar-Session-Token")));

        let (code, _) = post_hook(&app, &[("origin", "https://evil.example"), ("x-plexar-session-token", "tok-valid-123")], json!({"event": "turn_start"})).await;
        assert_eq!(code, StatusCode::FORBIDDEN);

        let (code, body) = post_hook(&app, &[("x-plexar-session-token", "tok-valid-123")], json!({"event": "bogus"})).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("unknown hook event")));

        for (ev, expected) in [("turn_start", "busy"), ("waiting_prompt", "waiting"), ("turn_stop", "idle")] {
            let (code, body) = post_hook(&app, &[("x-plexar-session-token", "tok-valid-123")], json!({"event": ev})).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(body, json!({"ok": true, "session_id": "s1", "state": expected}));
            assert_eq!(sess.activity_state(), expected);
        }

        let (code, body) = post_hook(&app, &[("x-plexar-session-token", "tok-valid-123")], json!({"event": "metadata", "model": "  claude-opus-4-6  ", "effort": " high ", "context_percent": 64})).await;
        assert_eq!((code, body), (StatusCode::OK, json!({"ok": true, "session_id": "s1", "state": "idle"})));
        {
            let t = sess.tracker.lock().unwrap();
            let m = sess.meta.lock().unwrap();
            assert_eq!((t.live_model.as_deref(), m.live_model.as_deref(), t.effort.as_deref(), m.effort.as_str(), t.context_percent()), (Some("claude-opus-4-6"), Some("claude-opus-4-6"), Some("high"), "high", Some(64)));
        }
        let rec = mgr.session_to_record(&sess);
        assert_eq!((rec.live_model.as_deref(), rec.context_percent), (Some("claude-opus-4-6"), Some(64)));
    }
}
