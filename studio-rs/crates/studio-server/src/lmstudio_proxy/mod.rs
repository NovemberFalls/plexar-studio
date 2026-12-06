//! Thin attributing proxy so LM Studio traffic can be attributed to the Studio
//! session that caused it (port of `web/lmstudio_proxy.py`).
//!
//! WIRING: `crate::lmstudio_proxy::router(shim.clone())` with the SAME
//! `Arc<vllm_shim::ShimApi>` the vLLM shim uses (see `vllm_shim` for the line).
//!
//! The `claude` CLI cannot be told to send custom HTTP headers, so every session
//! gets a SESSION-SCOPED base URL (`/shim/lmstudio/s/<terminal_id>`) and **the URL
//! itself is the attribution**: `session_id` comes off the path and is what
//! `record_local_run` keys on.
//!
//! THIS POSTS DIRECT TO LM STUDIO's own address (`provider["lmstudio-local"]
//! .management_url`, default `http://127.0.0.1:1234`). There is no intermediary;
//! the three `X-Lane-Class` / `X-Client-Id` / `X-Agent-Id` headers went with the
//! lane broker and LM Studio never read them, so removing them cost no attribution.
//!
//! This is a NON-TRANSLATING passthrough: LM Studio speaks the Anthropic
//! `/v1/messages` shape directly. The request body is forwarded BYTE-VERBATIM and
//! so is the response body, status and content-type; streaming is a raw byte relay
//! with usage/model SNIFFED for recording only, never altering a byte. Only
//! `Content-Type: application/json` is forwarded upstream.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{Map, Value};

use crate::vllm_shim::translate::anthropic_error;
use crate::vllm_shim::ShimApi;

#[cfg(test)]
mod tests;

pub fn router(api: Arc<ShimApi>) -> Router {
    Router::new()
        .route("/shim/lmstudio/v1/messages", post(messages))
        .route("/shim/lmstudio/s/{session_id}/v1/messages", post(messages_scoped))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

async fn messages(State(api): State<Arc<ShimApi>>, body: Bytes) -> Response {
    handle(api, body, None).await
}

async fn messages_scoped(State(api): State<Arc<ShimApi>>, Path(session_id): Path<String>, body: Bytes) -> Response {
    handle(api, body, Some(session_id)).await
}

fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

async fn handle(api: Arc<ShimApi>, body: Bytes, session_id: Option<String>) -> Response {
    // Model and stream are read LENIENTLY: a truthy non-JSON body is still
    // forwarded verbatim, and an invalid or non-object body just reads as `{}`.
    let obj: Map<String, Value> = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let model: Option<String> = obj.get("model").and_then(|m| m.as_str()).map(str::to_string);
    let stream = truthy(obj.get("stream"));
    let upstream_url = format!("{}/v1/messages", api.providers.lmstudio_base_url());
    if stream {
        proxy_stream(api, upstream_url, body, model, session_id)
    } else {
        proxy_non_stream(api, upstream_url, body, model, session_id).await
    }
}

async fn proxy_non_stream(api: Arc<ShimApi>, url: String, body: Bytes, model: Option<String>, session_id: Option<String>) -> Response {
    let start = Instant::now();
    // Byte-verbatim forward: the exact bytes we received, no re-encoding.
    let resp = match api.client.post(&url).header(header::CONTENT_TYPE, "application/json").body(body).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(target: "studio.lmstudio_proxy", "lmstudio_proxy: failed to reach LM Studio at {url}: {e}");
            return (StatusCode::SERVICE_UNAVAILABLE, Json(anthropic_error(&format!("Could not reach LM Studio at {url}"), "api_error"))).into_response();
        }
    };
    let status = resp.status();
    let content_type = resp.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(target: "studio.lmstudio_proxy", "lmstudio_proxy: failed reading LM Studio at {url}: {e}");
            return (StatusCode::SERVICE_UNAVAILABLE, Json(anthropic_error(&format!("Could not reach LM Studio at {url}"), "api_error"))).into_response();
        }
    };
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    let resp_obj: Value = if bytes.is_empty() { Value::Object(Map::new()) } else { serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::Object(Map::new())) };
    if status.as_u16() < 400 {
        // Anthropic /v1/messages responses carry usage at top level: no translation.
        let usage = resp_obj.get("usage").filter(|u| u.is_object());
        let resp_model = resp_obj.get("model").and_then(|m| m.as_str()).filter(|m| !m.is_empty()).map(str::to_string);
        api.record_local_run(
            "lmstudio-local",
            session_id.as_deref(),
            resp_model.as_deref().or(model.as_deref()),
            int(usage.and_then(|u| u.get("input_tokens"))),
            int(usage.and_then(|u| u.get("output_tokens"))),
            wall_ms,
        )
        .await;
    }
    // Byte-verbatim relay of the body too: no JSON round-trip.
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = status;
    out.headers_mut().insert(header::CONTENT_TYPE, content_type.unwrap_or_else(|| HeaderValue::from_static("application/json")));
    out
}

fn proxy_stream(api: Arc<ShimApi>, url: String, body: Bytes, model: Option<String>, session_id: Option<String>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(64);
    tokio::spawn(async move {
        let start = Instant::now();
        let mut buf: Vec<u8> = Vec::new();
        let mut final_usage: Map<String, Value> = Map::new();
        let mut seen_model = model;
        match api.client.post(&url).header(header::CONTENT_TYPE, "application/json").body(body).send().await {
            Err(e) => {
                // A transport error just ends the stream (no error frame).
                tracing::error!(target: "studio.lmstudio_proxy", "lmstudio_proxy: failed to reach LM Studio at {url} during streaming: {e}");
            }
            Ok(mut resp) => loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        // Raw byte passthrough: no re-encoding of SSE frames.
                        if tx.send(Ok(chunk.clone())).await.is_err() {
                            break;
                        }
                        // Best-effort usage/model extraction for RECORDING only; it never
                        // changes what was yielded to the client.
                        buf.extend_from_slice(&chunk);
                        while let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                            let frame: Vec<u8> = buf.drain(..pos + 2).collect();
                            for line in frame[..frame.len() - 2].split(|b| *b == b'\n') {
                                let Some(data) = line.strip_prefix(b"data:") else { continue };
                                let data = String::from_utf8_lossy(data);
                                let data = data.trim();
                                if data.is_empty() || data == "[DONE]" {
                                    continue;
                                }
                                let Ok(Value::Object(evt)) = serde_json::from_str::<Value>(data) else { continue };
                                if let Some(m) = evt.get("message").and_then(|m| m.get("model")).and_then(|m| m.as_str()).filter(|m| !m.is_empty()) {
                                    seen_model = Some(m.to_string());
                                }
                                if let Some(u) = evt.get("usage").and_then(|u| u.as_object()) {
                                    for (k, v) in u {
                                        final_usage.insert(k.clone(), v.clone());
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!(target: "studio.lmstudio_proxy", "lmstudio_proxy: LM Studio stream failed: {e}");
                        break;
                    }
                }
            },
        }
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        api.record_local_run(
            "lmstudio-local",
            session_id.as_deref(),
            seen_model.as_deref(),
            int(final_usage.get("input_tokens")),
            int(final_usage.get("output_tokens")),
            wall_ms,
        )
        .await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
