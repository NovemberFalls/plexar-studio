//! In-process Anthropic -> OpenAI translation shim so the `claude` CLI can drive a
//! local vLLM server (OpenAI protocol only) with no extra process (port of
//! `web/vllm_shim.py`).
//!
//! The CLI is pointed at `ANTHROPIC_BASE_URL=http://127.0.0.1:<port>/shim/vllm`
//! (or the session-scoped `/shim/vllm/s/<terminal_id>`, which is the ATTRIBUTION:
//! the CLI cannot send custom headers) and calls `POST .../v1/messages` exactly as
//! it would the real Anthropic API.
//!
//! WIRING (one line each in `app()`'s `sub_routers`; ONE shared `ShimApi`):
//!
//! ```ignore
//! let shim = Arc::new(crate::vllm_shim::ShimApi::new(
//!     providers.clone(),                                   // Arc<providers::Providers>
//!     svc.m3.as_ref().map(|m| m.tracker.clone()),          // local-run recording
//!     Arc::new(move |tid| mgr.get_terminal(tid).map(|s| s.working_dir.clone()).filter(|w| !w.is_empty())),
//! ));
//! crate::vllm_shim::router(shim.clone()),
//! crate::lmstudio_proxy::router(shim.clone()),
//! ```
//!
//! RULES: never queue or serialise requests (vLLM does its own continuous
//! batching). FIDELITY: tool arguments round-trip as exact JSON, never lossily.
//! The routes are origin-guarded (the `claude` CLI sends no Origin, which the
//! guard allows on HTTP). A request the guard refuses never reaches the upstream.
//!
//! DEVIATION FROM PYTHON, ON PURPOSE. Python fed `httpx`'s `aiter_lines()` (line
//! endings STRIPPED) into a re-buffering helper that only splits on `"\n"`, so
//! against a real upstream every SSE line fused into one string that failed to
//! parse and the stream carried no content (reproduced against httpx 0.28.1; the
//! Python tests masked it by appending `"\n"` in their fakes). This port splits the
//! raw byte stream on `\n` itself and decodes each complete line once.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Map, Value};

use crate::providers::Providers;
use crate::usage::UsageTracker;

pub mod translate;

#[cfg(test)]
pub(crate) mod tests;

use translate::{anthropic_error, anthropic_to_openai, estimate_tokens, openai_to_anthropic, sse, LineSplitter, StreamTranslator};

/// A terminal id's working directory, if the session is live.
pub type WorkdirLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(600);

/// Shared by the vLLM shim and the LM Studio proxy.
pub struct ShimApi {
    pub providers: Arc<Providers>,
    pub tracker: Option<Arc<UsageTracker>>,
    pub workdir: WorkdirLookup,
    pub client: reqwest::Client,
}

impl ShimApi {
    pub fn new(providers: Arc<Providers>, tracker: Option<Arc<UsageTracker>>, workdir: WorkdirLookup) -> ShimApi {
        // Generous read timeout (local generation can run long, especially for big
        // worker-card contexts); a tight connect timeout so a dead or unstarted
        // upstream fails fast rather than hanging the CLI. NEVER follows a redirect.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()
            .unwrap_or_default();
        ShimApi { providers, tracker, workdir, client }
    }

    /// Best-effort local-run recording: never raises into the request path. The
    /// workdir is denormalised at write time so the row survives the session being
    /// closed later.
    pub(crate) async fn record_local_run(&self, provider_id: &'static str, session_id: Option<&str>, model: Option<&str>, input: Option<i64>, output: Option<i64>, wall_ms: f64) {
        let Some(tracker) = self.tracker.clone() else { return };
        let workdir = session_id.and_then(|s| (self.workdir)(s));
        let (sid, model) = (session_id.map(str::to_string), model.map(str::to_string));
        let res = tokio::task::spawn_blocking(move || {
            tracker.record_local_run(sid.as_deref(), provider_id, model.as_deref(), input, output, Some(wall_ms), workdir.as_deref());
        })
        .await;
        if let Err(e) = res {
            tracing::error!(target: "studio.vllm_shim", "failed to record local run: {e}");
        }
    }
}

pub fn router(api: Arc<ShimApi>) -> Router {
    Router::new()
        .route("/shim/vllm/v1/messages", post(messages))
        .route("/shim/vllm/s/{session_id}/v1/messages", post(messages_scoped))
        .route("/shim/vllm/v1/messages/count_tokens", post(count_tokens))
        .route("/shim/vllm/s/{session_id}/v1/messages/count_tokens", post(count_tokens_scoped))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn err(status: StatusCode, message: &str, err_type: &str) -> Response {
    (status, Json(anthropic_error(message, err_type))).into_response()
}

fn invalid_json() -> Response {
    err(StatusCode::BAD_REQUEST, "Request body is not valid JSON", "invalid_request_error")
}

async fn messages(State(api): State<Arc<ShimApi>>, body: Bytes) -> Response {
    handle_messages(api, body, None).await
}

async fn messages_scoped(State(api): State<Arc<ShimApi>>, Path(session_id): Path<String>, body: Bytes) -> Response {
    handle_messages(api, body, Some(session_id)).await
}

async fn count_tokens(body: Bytes) -> Response {
    handle_count(body)
}

async fn count_tokens_scoped(Path(_session_id): Path<String>, body: Bytes) -> Response {
    handle_count(body)
}

/// Best-effort, non-proxying token estimate (chars / 4): `claude` may call this
/// before a request and vLLM has no equivalent endpoint.
fn handle_count(body: Bytes) -> Response {
    match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => (StatusCode::OK, Json(json!({"input_tokens": estimate_tokens(&m)}))).into_response(),
        _ => invalid_json(),
    }
}

async fn handle_messages(api: Arc<ShimApi>, body: Bytes, session_id: Option<String>) -> Response {
    let obj: Map<String, Value> = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m,
        _ => return invalid_json(),
    };
    let model = obj.get("model").cloned().unwrap_or_else(|| json!("vllm"));
    let stream = obj.get("stream").is_some_and(|s| match s {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    });
    let openai_body = anthropic_to_openai(&obj);
    let upstream_url = format!("{}/v1/chat/completions", api.providers.vllm_base_url());
    if stream {
        proxy_stream(api, upstream_url, openai_body, model, session_id)
    } else {
        proxy_non_stream(api, upstream_url, openai_body, model, session_id).await
    }
}

fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
}

async fn proxy_non_stream(api: Arc<ShimApi>, url: String, openai_body: Value, model: Value, session_id: Option<String>) -> Response {
    let start = Instant::now();
    let payload = serde_json::to_vec(&openai_body).unwrap_or_default();
    let resp = match api.client.post(&url).header(header::CONTENT_TYPE, "application/json").body(payload).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(target: "studio.vllm_shim", "vllm_shim: failed to reach upstream vLLM at {url}: {e}");
            return err(StatusCode::SERVICE_UNAVAILABLE, &format!("Could not reach vLLM upstream at {url}"), "api_error");
        }
    };
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        tracing::error!(target: "studio.vllm_shim", "vllm_shim: upstream vLLM returned an error status {code}");
        return err(StatusCode::BAD_GATEWAY, &format!("Upstream vLLM error: {code}"), "api_error");
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(target: "studio.vllm_shim", "vllm_shim: failed reading upstream vLLM at {url}: {e}");
            return err(StatusCode::SERVICE_UNAVAILABLE, &format!("Could not reach vLLM upstream at {url}"), "api_error");
        }
    };
    let Ok(oa_resp) = serde_json::from_slice::<Value>(&bytes) else {
        tracing::error!(target: "studio.vllm_shim", "vllm_shim: upstream vLLM response was not valid JSON");
        return err(StatusCode::BAD_GATEWAY, "Upstream vLLM returned a malformed response", "api_error");
    };
    let anthropic = openai_to_anthropic(&oa_resp, &model);
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    let usage = oa_resp.get("usage");
    api.record_local_run(
        "vllm-local",
        session_id.as_deref(),
        model.as_str(),
        int(usage.and_then(|u| u.get("prompt_tokens"))),
        int(usage.and_then(|u| u.get("completion_tokens"))),
        wall_ms,
    )
    .await;
    (StatusCode::OK, Json(anthropic)).into_response()
}

fn proxy_stream(api: Arc<ShimApi>, url: String, openai_body: Value, model: Value, session_id: Option<String>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(64);
    tokio::spawn(async move {
        let start = Instant::now();
        let mut tr = StreamTranslator::new(model.clone());
        let send = |tx: &tokio::sync::mpsc::Sender<Result<Bytes, Infallible>>, s: String| {
            let tx = tx.clone();
            async move { tx.send(Ok(Bytes::from(s))).await.is_ok() }
        };
        let error_frame = |message: String| sse("error", &json!({"type": "error", "error": {"type": "api_error", "message": message}}));

        let payload = serde_json::to_vec(&openai_body).unwrap_or_default();
        match api.client.post(&url).header(header::CONTENT_TYPE, "application/json").body(payload).send().await {
            Err(e) => {
                tracing::error!(target: "studio.vllm_shim", "vllm_shim: failed to reach upstream vLLM at {url} during streaming: {e}");
                send(&tx, error_frame(format!("Could not reach vLLM upstream at {url}"))).await;
            }
            Ok(resp) if !resp.status().is_success() => {
                tracing::error!(target: "studio.vllm_shim", "vllm_shim: upstream vLLM returned an error status during streaming: {}", resp.status());
                send(&tx, error_frame(format!("Upstream vLLM error: {}", resp.status().as_u16()))).await;
            }
            Ok(mut resp) => {
                let mut splitter = LineSplitter::default();
                let mut client_gone = false;
                let mut failed = false;
                'read: loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            for line in splitter.push(&chunk) {
                                for ev in tr.feed_line(&line) {
                                    if !send(&tx, ev).await {
                                        client_gone = true;
                                        break 'read;
                                    }
                                }
                                if tr.is_done() {
                                    break 'read;
                                }
                            }
                        }
                        Ok(None) => {
                            if let Some(tail) = splitter.finish() {
                                for ev in tr.feed_line(&tail) {
                                    if !send(&tx, ev).await {
                                        client_gone = true;
                                        break 'read;
                                    }
                                }
                            }
                            break 'read;
                        }
                        Err(e) => {
                            tracing::error!(target: "studio.vllm_shim", "vllm_shim: failed to read upstream vLLM at {url} during streaming: {e}");
                            failed = true;
                            break 'read;
                        }
                    }
                }
                if failed {
                    // The translator's tail does NOT run when the upstream dies mid-stream
                    // (the exception propagated through it in Python too).
                    send(&tx, error_frame(format!("Could not reach vLLM upstream at {url}"))).await;
                } else if !client_gone {
                    for ev in tr.finish() {
                        if !send(&tx, ev).await {
                            break;
                        }
                    }
                }
            }
        }
        // The `finally`: the run is recorded however the stream ended.
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        api.record_local_run("vllm-local", session_id.as_deref(), model.as_str(), tr.prompt_tokens, tr.completion_tokens, wall_ms).await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
