//! The sidecar API for the Plexar account card (API.md), under the origin guard.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::{Account, ApiErr};

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_GATEWAY);
        (code, Json(json!({"error": self.error, "message": self.message}))).into_response()
    }
}

type Res = Result<Json<Value>, ApiErr>;

fn bad(msg: &str) -> ApiErr {
    ApiErr::new(400, "bad_request", msg)
}

async fn status(State(a): State<Arc<Account>>) -> Json<Value> {
    Json(a.status())
}

async fn signin(State(a): State<Arc<Account>>, body: Option<Json<Value>>) -> Res {
    let provider = match body.as_ref().map(|b| &b["provider"]) {
        None | Some(Value::Null) => "google",
        Some(Value::String(p)) if p == "google" || p == "github" => p.as_str(),
        _ => return Err(bad("provider must be google or github")),
    };
    Ok(Json(json!({"login_url": a.signin(provider).await?})))
}

async fn signout(State(a): State<Arc<Account>>) -> Res {
    a.signout().await?;
    Ok(Json(json!({"ok": true})))
}

async fn devices(State(a): State<Arc<Account>>) -> Res {
    Ok(Json(a.devices().await?))
}

async fn connect(State(a): State<Arc<Account>>, body: Option<Json<Value>>) -> Res {
    let id = body.as_ref().and_then(|b| b["device_id"].as_str()).ok_or_else(|| bad("device_id is required"))?;
    Ok(Json(json!({"request_id": a.connect(id).await?})))
}

async fn requests(State(a): State<Arc<Account>>) -> Json<Value> {
    Json(a.requests())
}

/// `{"accept": bool}` answers a pending incoming request (target side).
/// `{"confirm": bool}` on an accepted request, incoming or outgoing: true =
/// "Codes match" (the desktop issues the pairing token only after its own
/// true, the laptop adds the peer only after its own true), false = Cancel
/// (tears the pair and channel down on both sides).
async fn respond(State(a): State<Arc<Account>>, Path(id): Path<String>, body: Option<Json<Value>>) -> Res {
    let b = body.map(|Json(b)| b).unwrap_or_default();
    match (b["accept"].as_bool(), b["confirm"].as_bool()) {
        (Some(accept), None) => a.respond(&id, accept)?,
        (None, Some(yes)) => a.confirm(&id, yes).await?,
        _ => return Err(bad("send exactly one of accept (bool) or confirm (bool)")),
    }
    Ok(Json(json!({"ok": true})))
}

pub fn router(account: Arc<Account>) -> Router {
    Router::new()
        .route("/api/account", get(status))
        .route("/api/account/signin", post(signin))
        .route("/api/account/signout", post(signout))
        .route("/api/account/devices", get(devices))
        .route("/api/account/connect", post(connect))
        .route("/api/account/requests", get(requests))
        .route("/api/account/requests/{id}", post(respond))
        .with_state(account)
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
}
