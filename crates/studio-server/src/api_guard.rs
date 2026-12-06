//! The origin-guard middleware for sub-routers wired in `lib.rs`.
//!
//! Same two clauses and the same CORS answer as the M1 middleware in
//! `routes.rs` (whose function is private to that file): every HTTP route of a
//! sub-router gets this layer. WebSocket routes do NOT: they apply
//! `origin_guard::check_websocket` themselves, before the upgrade, because the
//! WS rule differs (absent Origin is REFUSED there).

use axum::{
    extract::Request,
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::origin_guard::{self, GuardEnv};

pub async fn origin_guard_mw(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if origin_guard::is_origin_exempt(&path) {
        return next.run(req).await;
    }
    let env = GuardEnv::from_env();
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let origin: Option<String> = req
        .headers()
        .get(header::ORIGIN)
        .map(|v| v.to_str().map(str::to_string).unwrap_or_else(|_| "<non-utf8>".to_string()));
    if let Some(reason) = origin_guard::check_http(&env, &host, origin.as_deref()) {
        tracing::warn!(target: "studio.server", "Refused {} {} -- {}", req.method(), path, reason);
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden", "reason": reason}))).into_response();
    }
    let preflight = req.method() == Method::OPTIONS && req.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let wants_private_network = req.headers().contains_key("access-control-request-private-network");
    let mut resp = if preflight { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    if let Some(o) = origin {
        if let Ok(v) = HeaderValue::from_str(&o) {
            let h = resp.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
            h.insert(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
            h.append(header::VARY, HeaderValue::from_static("Origin"));
            if preflight {
                h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"));
                h.insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static("Content-Type, Authorization, X-Plexar-Session-Token"),
                );
                h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
                if wants_private_network {
                    h.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
                }
            }
        }
    }
    resp
}
