//! Every `/api/local/*` route, `/metrics`, `/api/tsdb/*` and `/api/history/*`
//! (port of the handlers in `web/server.py` 4745-7500).
//!
//! Provider-keyed gate order (most routes): unknown id -> 404 `unknown provider`;
//! capability not offered -> 404 `capability not available`; then route-specific
//! checks. All routes are origin-guarded (`api_guard::origin_guard_mw`).

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use super::http::{self, FetchError};
use super::managed::{local_model_id_re, model_re};
use super::metrics::{self, FLEET_METRICS, FLEET_WINDOW_S, TSDB_METRICS, TSDB_WINDOWS};
use super::{models, plexar_client, registry, Provider, Providers};
use crate::usage::py_list_repr;

pub const METRICS_WINDOWS: [&str; 3] = ["lifetime", "24h", "session"];

type P = State<Arc<Providers>>;

pub fn router(p: Arc<Providers>) -> Router {
    Router::new()
        .route("/api/local/providers", get(get_providers))
        .route("/api/local/vllm/ownership", get(get_ownership))
        .route("/api/local/metrics", get(get_local_metrics))
        .route("/api/local/{provider_id}/metrics", get(get_provider_metrics))
        .route("/api/local/{provider_id}/endpoint", post(set_endpoint))
        .route("/api/local/{provider_id}/models-dir", get(get_models_dir).put(set_models_dir))
        .route("/api/local/{provider_id}/models", get(get_models))
        .route("/api/local/{provider_id}/health", get(get_health))
        .route("/api/local/{provider_id}/instances", get(get_instances))
        .route("/api/local/{provider_id}/reports", get(get_reports))
        .route("/api/local/{provider_id}/identity", get(get_identity))
        .route("/api/local/{provider_id}/timeseries", get(get_timeseries))
        .route("/api/local/{provider_id}/gpus", get(get_gpus))
        .route("/api/local/{provider_id}/models/{*rest}", post(model_control))
        .route("/api/local/{provider_id}/restart", post(restart))
        .route("/metrics", get(prometheus))
        .route("/api/tsdb/status", get(tsdb_status))
        .route("/api/tsdb/query_range", get(tsdb_query_range))
        .route("/api/history/status", get(history_status))
        .route("/api/history/query", get(history_query))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(p)
}

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

fn err(status: StatusCode, msg: &str) -> Response {
    jr(status, json!({"error": msg}))
}

fn unknown_provider() -> Response {
    err(StatusCode::NOT_FOUND, "unknown provider")
}

fn no_capability() -> Response {
    err(StatusCode::NOT_FOUND, "capability not available")
}

/// LM Studio exposes its richer catalog at `/api/v0/models`; everything else
/// (vLLM and any OpenAI-compatible server) uses `/v1/models`.
pub(super) fn models_path(p: &Provider) -> &'static str {
    if p.kind == "lmstudio" {
        "/api/v0/models"
    } else {
        "/v1/models"
    }
}

/// FastAPI's 422 for a missing required query parameter.
fn missing_query(name: &str) -> Response {
    jr(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": [{"type": "missing", "loc": ["query", name], "msg": "Field required", "input": null}]}))
}

/// Gate: the provider exists (via `require_provider`) and offers `cap`.
async fn gate(p: &Arc<Providers>, id: &str, cap: &str) -> Result<Provider, Response> {
    let Some(provider) = p.require_provider(id).await else { return Err(unknown_provider()) };
    if !provider.has_cap(cap) {
        return Err(no_capability());
    }
    Ok(provider)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

fn internal() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

// ---- providers ------------------------------------------------------------------

async fn provider_row(p: &Arc<Providers>, raw: Provider) -> Value {
    // Refreshed first so a plexar entry carries the URL and credential the user
    // configured: the probe below dials it.
    let mut resolved = p.require_provider(&raw.id).await.unwrap_or_else(|| raw.clone());
    if raw.kind == "plexar" {
        p.plexar_scope_refresh(&resolved, None).await;
        resolved = p.require_provider(&raw.id).await.unwrap_or_else(|| raw.clone());
    }
    let responses_api = if raw.scope == "local" { p.probe_responses_api(&resolved).await } else { None };
    let (needs_key, configured) = if raw.scope != "local" {
        (false, true)
    } else if raw.kind == "plexar" {
        let this = p.clone();
        let bearer = blocking(move || this.plexar_config().1.bearer).await.unwrap_or_default();
        (true, !bearer.is_empty())
    } else {
        (false, true)
    };
    json!({
        "id": raw.id,
        "label": raw.label,
        "kind": raw.kind,
        "scope": raw.scope,
        // The NARROWED view: publishing the declared set would re-offer every page
        // the credential cannot use.
        "capabilities": resolved.capabilities,
        // From the REFRESHED entry: Python mutated the registry dict in place, so a
        // plexar row shows the address the user configured, not the import-time one.
        "endpoint_hint": registry::endpoint_hint(&resolved),
        "managed": raw.scope == "local" && raw.kind == "vllm" && p.is_managed(),
        // true / false / null: null is UNKNOWN and must never be rendered as "no".
        "responses_api": responses_api,
        "needs_key": needs_key,
        "configured": configured,
    })
}

/// List registered providers. URLs and auth are NEVER sent to the browser.
async fn get_providers(State(p): P) -> Response {
    let rows = futures_util::future::join_all(p.all_providers().into_iter().map(|raw| provider_row(&p, raw))).await;
    jr(StatusCode::OK, json!({"providers": rows}))
}

async fn get_ownership(State(p): P) -> Response {
    jr(StatusCode::OK, p.ownership())
}

// ---- metrics --------------------------------------------------------------------

fn looks_like_metrics(v: &Value) -> bool {
    v.as_object().is_some_and(|o| ["runs_total", "prompts_total", "tokens_total", "tokens_per_sec"].iter().any(|k| o.contains_key(*k)))
}

async fn provider_metrics(p: &Arc<Providers>, provider_id: &str, window: &str) -> Response {
    let Some(provider) = p.require_provider(provider_id).await else { return unknown_provider() };
    if !provider.has_cap("metrics") {
        return no_capability();
    }
    if !METRICS_WINDOWS.contains(&window) {
        return err(StatusCode::BAD_REQUEST, &format!("window must be one of {}", py_list_repr(&METRICS_WINDOWS)));
    }
    let live: Result<Value, FetchError> = if provider.kind == "vllm" {
        p.vllm_metrics_persisted(&provider.broker_url, window).await
    } else {
        p.broker_get(&provider.broker_url, "/metrics", &format!("window={window}")).await
    };
    match live {
        Ok(data) => {
            if !looks_like_metrics(&data) {
                return jr(StatusCode::BAD_GATEWAY, json!({"reachable": true, "compatible": false}));
            }
            jr(StatusCode::OK, data)
        }
        Err(e) => {
            tracing::debug!(target: "studio.providers", "Provider {provider_id} /metrics unreachable: {e}");
            // vLLM offline: serve persisted lifetime so the backend stays in reports
            // (stale) instead of vanishing when the GPU runs the other engine.
            if provider.kind == "vllm" {
                if let Some(snap) = p.vllm_offline_snapshot().await {
                    return jr(StatusCode::OK, snap);
                }
            }
            jr(StatusCode::SERVICE_UNAVAILABLE, json!({"reachable": false}))
        }
    }
}

async fn get_provider_metrics(State(p): P, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    provider_metrics(&p, &id, q.get("window").map(String::as_str).unwrap_or("lifetime")).await
}

/// Legacy route: delegates to the DEFAULT provider (LM Studio), which no longer
/// has a `metrics` capability, so this answers 404 in the shipped configuration.
async fn get_local_metrics(State(p): P, Query(q): Query<HashMap<String, String>>) -> Response {
    let default = p.default_provider_id();
    provider_metrics(&p, &default, q.get("window").map(String::as_str).unwrap_or("lifetime")).await
}

// ---- endpoint -------------------------------------------------------------------

/// Reconfigure a LOCAL provider's endpoint. SECURITY-CRITICAL: whatever URL is
/// stored here is fetched server-side, so this is an SSRF surface. Only
/// loopback/RFC-1918 IP literals (plus the literal `localhost`) are accepted.
async fn set_endpoint(State(p): P, Path(id): Path<String>, body: Bytes) -> Response {
    let Some(provider) = p.get_provider(&id) else { return unknown_provider() };
    if provider.scope != "local" {
        return err(StatusCode::FORBIDDEN, "endpoint config is local-only");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return err(StatusCode::BAD_REQUEST, "body must be JSON") };
    let Some(obj) = v.as_object() else { return err(StatusCode::BAD_REQUEST, "body must be a JSON object") };
    let host = obj.get("host").and_then(|h| h.as_str());
    // `isinstance(port, int)` and not bool: a JSON float is NOT an int.
    let port = obj.get("port").and_then(|n| if n.is_i64() || n.is_u64() { n.as_i64() } else { None });
    let (Some(host), Some(port)) = (host, port) else {
        return err(StatusCode::BAD_REQUEST, "body must carry host (str) and port (int)");
    };
    if !(1..=65535).contains(&port) {
        return err(StatusCode::BAD_REQUEST, "port must be in 1..65535");
    }
    let host = host.trim();
    if host.is_empty() {
        return err(StatusCode::BAD_REQUEST, "host must not be empty");
    }
    // The reject-first allowlist lives in one place so the persistence loader makes
    // the SAME decision.
    if !registry::is_allowed_local_host(host) {
        return err(StatusCode::BAD_REQUEST, "host must be 'localhost' or a loopback/private IP address");
    }
    let host_for_url = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    let url = format!("http://{host_for_url}:{port}");
    {
        let mut reg = p.reg.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = reg.providers.get_mut(&id) {
            entry.management_url = url.clone();
            entry.broker_url = url.clone();
        }
    }
    let this = p.clone();
    let (pid, u2) = (id.clone(), url.clone());
    let _ = blocking(move || {
        let mut map = this.load_provider_endpoints();
        map.insert(pid, Value::String(u2));
        this.save_provider_endpoints(&map);
    })
    .await;
    tracing::info!(target: "studio.providers", "Provider {id} endpoint set to {url}");
    jr(StatusCode::OK, json!({"ok": true, "endpoint_hint": format!("{host}:{port}")}))
}

// ---- models dir -----------------------------------------------------------------

fn models_dir_body(p: &Providers) -> Value {
    let v = p.vllm.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "path": v.models_dir_raw,
        "mount_path": v.models_dir_mount,
        "scan_path": v.models_dir_scan,
        "exists": !v.models_dir_scan.is_empty() && std::path::Path::new(&v.models_dir_scan).is_dir(),
        "writable_config": true,
        "current_model": v.runtime_model,
    })
}

async fn get_models_dir(State(p): P, Path(id): Path<String>) -> Response {
    let Some(provider) = p.require_provider(&id).await else { return unknown_provider() };
    if provider.scope != "local" || provider.kind != "vllm" {
        return err(StatusCode::NOT_FOUND, "models-dir config is vLLM-local-only");
    }
    let this = p.clone();
    match blocking(move || models_dir_body(&this)).await {
        Some(b) => jr(StatusCode::OK, b),
        None => internal(),
    }
}

/// Reconfigure the HOST directory scanned for on-disk vLLM models. SECURITY: a
/// browser-supplied filesystem path, validated defensively (absolute, resolves to
/// an existing directory, no NUL, capped length).
async fn set_models_dir(State(p): P, Path(id): Path<String>, body: Bytes) -> Response {
    let Some(provider) = p.require_provider(&id).await else { return unknown_provider() };
    if provider.scope != "local" || provider.kind != "vllm" {
        // 409 here versus 404 on the GET: the contract's asymmetry.
        return err(StatusCode::CONFLICT, "models-dir config is vLLM-local-only");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return err(StatusCode::BAD_REQUEST, "body must be JSON") };
    let Some(obj) = v.as_object() else { return err(StatusCode::BAD_REQUEST, "body must be a JSON object") };
    let raw = obj.get("path").cloned().unwrap_or(Value::Null);
    let this = p.clone();
    let out = blocking(move || {
        let valid = this.validate_models_dir(&raw)?;
        let raw_s = raw.as_str().unwrap_or_default().to_string();
        {
            let mut vs = this.vllm.lock().unwrap_or_else(|e| e.into_inner());
            vs.models_dir_scan = valid.scan_path.clone();
            vs.models_dir_mount = valid.mount_path.clone();
            vs.models_dir_raw = raw_s.clone();
        }
        // Persist the RAW value as typed: mount and scan are re-derived from it at
        // startup, which also re-runs WSL distro detection.
        this.save_models_dir(&raw_s);
        tracing::info!(
            target: "studio.providers",
            "Provider models dir set: raw={raw_s} mount={} scan={}",
            valid.mount_path, valid.scan_path
        );
        Ok::<Value, String>(models_dir_body(&this))
    })
    .await;
    match out {
        Some(Ok(b)) => jr(StatusCode::OK, b),
        Some(Err(e)) => err(StatusCode::BAD_REQUEST, &e),
        None => internal(),
    }
}

// ---- models ---------------------------------------------------------------------

async fn get_models(State(p): P, Path(id): Path<String>) -> Response {
    let provider = match gate(&p, &id, "models").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let scan = p.vllm.lock().unwrap_or_else(|e| e.into_inner()).models_dir_scan.clone();
    let disk_models: Vec<Value> = if provider.kind == "vllm" { blocking(move || models::scan_models_dir(&scan)).await.unwrap_or_default() } else { vec![] };

    let data = match p.mgmt_get(&provider, models_path(&provider)).await {
        Ok(d) => d,
        // THE PROVIDER ANSWERED. Reporting that as `unreachable` is a false claim
        // about machine state: a healthy, authenticated-and-refusing rig must not
        // render identically to a dead one. 401 and 403 stay separate: telling a
        // guest to re-enter a key that was never wrong sends them to fix the one
        // thing that is not broken.
        Err(FetchError::Http { code, .. }) => {
            if code == 401 || code == 403 {
                tracing::debug!(target: "studio.providers", "Provider {id} /models refused the credential (HTTP {code})");
                let unauthorized = code == 401;
                return jr(
                    StatusCode::OK,
                    json!({
                        // TRUE, and the whole point: the rig is up and talking to us.
                        "reachable": true,
                        "authorized": false,
                        "models": [],
                        "reason": if unauthorized { "unauthorized" } else { "forbidden" },
                        "action": if unauthorized {
                            "Plexar did not accept the credential. Set a key in Settings \u{25b8} Providers, or set COCKPIT_PLEXAR_KEY."
                        } else {
                            "This key is valid but not permitted to list models here. Ask the rig owner to widen its scope."
                        },
                    }),
                );
            }
            tracing::debug!(target: "studio.providers", "Provider {id} /models refused (HTTP {code})");
            if !disk_models.is_empty() {
                return jr(StatusCode::OK, json!({"reachable": true, "models": disk_models, "reason": "server_refused_disk_only"}));
            }
            return jr(StatusCode::BAD_GATEWAY, json!({"reachable": true, "reason": "refused", "detail": format!("HTTP {code}")}));
        }
        Err(e) => {
            tracing::debug!(target: "studio.providers", "Provider {id} /models unreachable: {e}");
            if !disk_models.is_empty() {
                // vLLM offline but its models dir is scannable: still useful ("load
                // this one"), so 200 rather than 503: a deliberate shape change.
                return jr(StatusCode::OK, json!({"reachable": false, "models": disk_models, "reason": "server_offline_disk_only"}));
            }
            return jr(StatusCode::SERVICE_UNAVAILABLE, json!({"reachable": false, "reason": "unreachable"}));
        }
    };

    let mut raw: Vec<Value> = data.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    match provider.kind.as_str() {
        "vllm" => {
            raw = raw.into_iter().map(|m| m.as_object().map(|o| Value::Object(models::normalize_vllm_model(o))).unwrap_or(m)).collect();
        }
        "plexar" => {
            raw = raw
                .into_iter()
                .filter(|m| !models::is_plexar_non_llm(m))
                .map(|m| m.as_object().map(|o| Value::Object(models::normalize_plexar_model(o))).unwrap_or(m))
                .collect();
        }
        _ => {}
    }
    let mut rows: Vec<Value> = raw.iter().map(models::shape_row).collect();

    if !disk_models.is_empty() {
        // De-dup by id, but a served model's id is typically the plain
        // --served-model-name, NOT the container path our scan reports, so also
        // match on the bare directory name.
        let served: Vec<Value> = rows.iter().map(|m| m["id"].clone()).collect();
        for entry in &disk_models {
            if served.contains(&entry["id"]) || served.contains(&entry["name"]) {
                continue;
            }
            rows.push(models::shape_row(entry));
        }
    }

    // Feed the resolver the windows this provider just published, so a session
    // running a LOCAL model gets a real context ring instead of an em dash.
    let hook = p.window_hook.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(h) = hook {
        h(&id, &rows);
    }
    jr(StatusCode::OK, json!({"reachable": true, "models": rows}))
}

// ---- health ---------------------------------------------------------------------

async fn get_health(State(p): P, Path(id): Path<String>) -> Response {
    let provider = match gate(&p, &id, "health").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    // NOTHING IS BROKER-PROBED ANY MORE. `broker` is permanently
    // `{applicable: false, reachable: null}`; the KEY IS KEPT because it is on the
    // wire the frontend reads.
    //
    // A REFUSAL IS NOT UNREACHABILITY: an HTTP answer means reachable, with the
    // reason carried; only a non-answer is `reachable: false`.
    let (reachable, loaded, raw, refusal): (bool, usize, Option<Value>, Option<&str>) = match p.mgmt_get(&provider, models_path(&provider)).await {
        Ok(d) => (true, models::loaded_count(&d), Some(d), None),
        Err(FetchError::Http { code, .. }) => (true, 0, None, Some(if code == 403 { "forbidden" } else if code == 401 { "unauthorized" } else { "refused" })),
        Err(_) => (false, 0, None, None),
    };
    let mut prov = json!({"reachable": reachable, "models_loaded": loaded});
    if let Some(r) = refusal {
        prov["authorized"] = json!(false);
        prov["reason"] = json!(r);
    }
    let mut body = json!({
        "broker": {"applicable": false, "reachable": null},
        "provider": prov,
        // `ok` keeps meaning REACHABILITY, so a refusing rig is `ok: true`.
        "ok": reachable,
    });
    // Plexar is a GATEWAY: it answers 200 on /v1/models even while the engine behind
    // it is restarting or dead, so reporting only reachability would call a dead
    // engine healthy.
    if provider.kind == "plexar" {
        body["engine"] = match (&raw, refusal) {
            (Some(r), _) => plexar_client::engine_summary(r),
            // Two DIFFERENT situations with opposite remedies; collapsing them sent a
            // user to restart a rig that was already running.
            (None, Some(refusal)) => json!({
                "serving": 0, "total": 0, "state": null, "available": false,
                "reason": "Plexar is running but did not accept the credential.",
                "action": if refusal == "unauthorized" { "Set a key in Settings \u{25b8} Providers." } else { "This key is valid but not permitted here. Ask the rig owner to widen its scope." },
                "eta_seconds": null,
            }),
            (None, None) => json!({
                "serving": 0, "total": 0, "state": null, "available": false,
                "reason": "Plexar is not answering on its address.",
                "action": "Start Plexar, or check its base URL in Settings \u{25b8} Providers.",
                "eta_seconds": null,
            }),
        };
    }
    jr(StatusCode::OK, body)
}

// ---- Plexar reads ---------------------------------------------------------------
//
// Studio KEEPS its own reporting: these are a SECOND source beside it, every figure
// carries its own `source` and `window_exact`, and the two are never silently
// merged. All of them ALWAYS answer 200 with an availability envelope: an HTTP
// error would blank an inline panel rather than explain itself.

async fn get_instances(State(p): P, Path(id): Path<String>) -> Response {
    let provider = match gate(&p, &id, "instances").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let v = plexar_client::fetch_status(&p.clients.follow, &provider.management_url, Some(&provider.auth)).await;
    jr(StatusCode::OK, p.demote_forbidden(&id, "instances", v))
}

async fn get_reports(State(p): P, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let provider = match gate(&p, &id, "reports").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let range = q.get("range").map(String::as_str).unwrap_or("lifetime");
    // A bad range is a real client error and stays loud, not an envelope.
    if !plexar_client::REPORT_RANGES.contains(&range) {
        return err(StatusCode::BAD_REQUEST, &format!("range must be one of {}", py_list_repr(&plexar_client::REPORT_RANGES)));
    }
    let v = plexar_client::fetch_reports(&p.clients.follow, &provider.management_url, range, Some(&provider.auth)).await;
    jr(StatusCode::OK, p.demote_forbidden(&id, "reports", v))
}

/// Who Studio authenticates to the provider AS. ALWAYS 200: Plexar contracts
/// `/api/me` to answer 200 even unauthenticated, so this route reports the
/// answer, it does not become one. The scope prose is Plexar's, verbatim.
async fn get_identity(State(p): P, Path(id): Path<String>) -> Response {
    let provider = match gate(&p, &id, "identity").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    // /api/me IS the scope's source, so this call answers the route AND refreshes
    // the capability narrowing at no extra cost.
    let me = plexar_client::fetch_me(&p.clients.follow, &provider.management_url, Some(&provider.auth)).await;
    if provider.kind == "plexar" {
        p.plexar_scope_refresh(&provider, Some(&me)).await;
    }
    jr(StatusCode::OK, me)
}

async fn get_timeseries(State(p): P, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let provider = match gate(&p, &id, "timeseries").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let range = q.get("range").map(String::as_str).unwrap_or("24h");
    if !plexar_client::TIMESERIES_RANGES.contains(&range) {
        return err(StatusCode::BAD_REQUEST, &format!("range must be one of {}", py_list_repr(&plexar_client::TIMESERIES_RANGES)));
    }
    let bucket = q.get("bucket").map(String::as_str);
    if let Some(b) = bucket {
        if !plexar_client::TIMESERIES_BUCKETS.contains(&b) {
            return err(StatusCode::BAD_REQUEST, &format!("bucket must be one of {}", py_list_repr(&plexar_client::TIMESERIES_BUCKETS)));
        }
    }
    let v = plexar_client::fetch_timeseries(&p.clients.follow, &provider.management_url, range, bucket, q.get("instance_id").map(String::as_str), Some(&provider.auth)).await;
    jr(StatusCode::OK, p.demote_forbidden(&id, "timeseries", v))
}

async fn get_gpus(State(p): P, Path(id): Path<String>) -> Response {
    let provider = match gate(&p, &id, "gpus").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let v = plexar_client::fetch_gpus(&p.clients.follow, &provider.management_url, Some(&provider.auth)).await;
    jr(StatusCode::OK, p.demote_forbidden(&id, "gpus", v))
}

// ---- model control --------------------------------------------------------------

/// Resolve a served model name to the Plexar instance that serves it. Studio's
/// control routes are keyed by MODEL (a picker row); Plexar's by INSTANCE.
/// **Ambiguity is refused with 409, never resolved by picking the first match**:
/// two instances can share a served name only as a declared instance plus an
/// adopted stranger, and they are different engines on different GPUs.
async fn plexar_instance_for_model(p: &Arc<Providers>, provider: &Provider, model_id: &str) -> Result<String, Response> {
    let catalog = match p.mgmt_get(provider, "/v1/models").await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "studio.providers", "Plexar catalog unreadable during model control: {e}");
            return Err(err(StatusCode::BAD_GATEWAY, "Plexar is not answering, so the instance could not be identified."));
        }
    };
    let Some(entries) = catalog.get("data").and_then(|d| d.as_array()) else {
        return Err(err(StatusCode::BAD_GATEWAY, "Plexar catalog was not catalog-shaped."));
    };
    let matches: Vec<&Value> = entries
        .iter()
        .filter(|e| {
            e.get("id").and_then(|i| i.as_str()) == Some(model_id)
                && e.get("plexar").and_then(|pl| pl.as_object()).is_some_and(|pl| pl.get("instance_id").is_some_and(|i| !i.is_null() && i != &json!("")))
        })
        .collect();
    match matches.len() {
        0 => Err(err(StatusCode::NOT_FOUND, &format!("no Plexar instance serves {}", http::py_repr(&json!(model_id))))),
        1 => Ok(matches[0]["plexar"]["instance_id"].as_str().map(str::to_string).unwrap_or_else(|| matches[0]["plexar"]["instance_id"].to_string())),
        n => Err(err(
            StatusCode::CONFLICT,
            &format!(
                "{n} instances serve {}; Plexar Studio will not guess which one to control. Address it by instance in Plexar.",
                http::py_repr(&json!(model_id))
            ),
        )),
    }
}

async fn plexar_control(p: &Arc<Providers>, provider: &Provider, model_id: &str, action: &str) -> Response {
    let instance_id = match plexar_instance_for_model(p, provider, model_id).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    let result = plexar_client::control_instance(&p.clients.follow, &provider.management_url, &instance_id, action, Some(&provider.auth)).await;
    if result.get("ok") != Some(&Value::Bool(true)) {
        // A write that did not take must not answer 200: the UI would show a toggle
        // that moved while the GPU did nothing.
        let detail = result.get("detail").and_then(|d| d.as_str()).filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{action} failed"));
        return jr(StatusCode::BAD_GATEWAY, json!({"error": detail, "reason": result.get("reason").cloned().unwrap_or(Value::Null)}));
    }
    jr(StatusCode::OK, result)
}

/// `POST .../models/{model_id:path}/load|unload`. axum cannot put a literal after
/// a wildcard, so the suffix is split here; any other tail is the framework 404.
async fn model_control(State(p): P, Path((id, rest)): Path<(String, String)>) -> Response {
    let (model_id, action) = if let Some(m) = rest.strip_suffix("/unload") {
        (m.to_string(), "unload")
    } else if let Some(m) = rest.strip_suffix("/load") {
        (m.to_string(), "load")
    } else {
        return jr(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
    };
    let provider = match gate(&p, &id, "model-control").await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if provider.scope != "local" {
        return err(StatusCode::FORBIDDEN, "control not available for remote providers");
    }
    if !local_model_id_re().is_match(&model_id) {
        return err(StatusCode::BAD_REQUEST, "invalid model id");
    }
    match provider.kind.as_str() {
        // Plexar keeps an unloaded instance in /v1/models as `state: down`, so load
        // genuinely is a load, not a create. Unload frees the GPU but KEEPS the
        // declaration; deliberately never DELETE.
        "plexar" => return plexar_control(&p, &provider, &model_id, action).await,
        "vllm" => {
            return err(
                StatusCode::CONFLICT,
                if action == "load" {
                    "vLLM cannot hot-load a model \u{2014} it serves one model per process, fixed by --model at launch. Use POST /api/local/vllm-local/restart with a model instead (managed containers only)."
                } else {
                    "vLLM cannot unload a single model \u{2014} it serves one model per process. Stopping the process is the only unload, and Plexar Studio only does that for a container it owns (Settings \u{25b8} Providers \u{25b8} vLLM \u{25b8} \"Managed by Plexar Studio\", or COCKPIT_MANAGED_VLLM=1)."
                },
            )
        }
        _ => {}
    }
    let Some(cli) = p.lms_cli.clone() else { return err(StatusCode::SERVICE_UNAVAILABLE, "lms CLI not available") };
    if action == "load" {
        p.spawn_lms_load(model_id.clone());
        return jr(StatusCode::OK, json!({"ok": true, "status": "loading", "model": model_id}));
    }
    match (p.runner)(vec![cli, "unload".into(), model_id.clone()]).await {
        Ok(o) if o.code == 0 => jr(StatusCode::OK, json!({"ok": true})),
        Ok(o) => {
            tracing::error!(target: "studio.providers", "lms unload {model_id} failed rc={}: {}", o.code, o.stderr);
            err(StatusCode::BAD_GATEWAY, "unload failed")
        }
        Err(e) => {
            tracing::error!(target: "studio.providers", "lms unload {model_id} crashed: {e}");
            err(StatusCode::BAD_GATEWAY, "unload failed")
        }
    }
}

/// Restart the managed vLLM container with a new model (vLLM has no hot-swap).
/// An EXTERNAL vLLM is not ours to restart: killing a container the user started
/// by hand would be destructive, so the refusal names the ACTUAL cause.
async fn restart(State(p): P, Path(id): Path<String>, body: Bytes) -> Response {
    let Some(provider) = p.require_provider(&id).await else { return unknown_provider() };
    if provider.scope != "local" || provider.kind != "vllm" {
        return err(StatusCode::CONFLICT, "restart is only supported for the local vLLM provider");
    }
    // Ownership is checked BEFORE the capability gate, deliberately: a direct or
    // stale call deserves the explanation rather than a bare "not available".
    if !p.is_managed() {
        let ownership = p.ownership();
        let preamble = "vLLM has no model hot-swap API \u{2014} one model per process, fixed by --model at launch \u{2014} so changing model means restarting the process. Plexar Studio can only do that for a container it owns. ";
        let cause = if ownership["external"] == json!(true) {
            "An external vLLM is already answering on this port, so Plexar Studio defers to it. Restart it where you started it, with the new --model."
        } else if ownership["pending_restart"] == json!(true) {
            "\"Managed by Plexar Studio\" is saved but not in effect yet \u{2014} the container is started during Plexar Studio startup, so restart Plexar Studio first."
        } else {
            "This vLLM is external. Turn on Settings \u{25b8} Providers \u{25b8} vLLM \u{25b8} \"Managed by Plexar Studio\" (or start Plexar Studio with COCKPIT_MANAGED_VLLM=1) and restart Plexar Studio, or restart vLLM where you started it, with the new --model."
        };
        return jr(
            StatusCode::CONFLICT,
            json!({"error": format!("{preamble}{cause}"), "managed": false, "env": "COCKPIT_MANAGED_VLLM", "ownership": ownership}),
        );
    }
    // Reachable only if a COCKPIT_PROVIDERS_FILE entry strips the capability while
    // Studio still owns the container.
    if !provider.has_cap("model-control") {
        return no_capability();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return err(StatusCode::BAD_REQUEST, "invalid JSON body") };
    let model = v.as_object().and_then(|o| o.get("model")).and_then(|m| m.as_str()).map(str::trim).unwrap_or("").to_string();
    // Hard validation BEFORE any stop/start: the model becomes a docker --model arg
    // (WSL-shell-joined on Windows); only model-path characters are allowed.
    if !model_re().is_match(&model) {
        return err(StatusCode::BAD_REQUEST, "invalid model \u{2014} allowed: letters, digits, . _ : / -");
    }
    p.vllm.lock().unwrap_or_else(|e| e.into_inner()).runtime_model = model.clone();
    p.stop_managed_vllm().await;
    p.start_managed_vllm().await;
    jr(StatusCode::OK, json!({"ok": true, "status": "restarting", "model": model}))
}

// ---- Prometheus export, TSDB proxy, history -------------------------------------

/// Unified Prometheus scrape for ALL registered providers (fleet hub).
async fn prometheus(State(p): P) -> Response {
    let providers = p.all_providers();
    let snaps = futures_util::future::join_all(providers.iter().map(|pr| p.provider_snapshot(pr))).await;
    let pairs: Vec<(Provider, Value)> = providers.into_iter().zip(snaps).collect();
    let body = metrics::render_prometheus(&pairs);
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], body).into_response()
}

fn valid_provider_label(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Is the Prometheus history store reachable? (The History view gates on this.)
async fn tsdb_status(State(p): P) -> Response {
    let url = format!("{}/-/ready", p.env.prometheus_url);
    let ok = http::get_text(&p.clients.direct, &url, &[("Accept".to_string(), "text/plain".to_string())], http::LOCAL_TIMEOUT).await.is_ok();
    jr(StatusCode::OK, json!({"reachable": ok}))
}

/// Curated time-series for the History view. The SERVER owns the PromQL: the
/// browser sends a metric key + provider + window, never raw PromQL, and never
/// learns the Prometheus URL.
async fn tsdb_query_range(State(p): P, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(metric) = q.get("metric") else { return missing_query("metric") };
    let provider = q.get("provider").map(String::as_str).unwrap_or("all");
    let window = q.get("window").map(String::as_str).unwrap_or("24h");
    let Some((_, expr)) = TSDB_METRICS.iter().find(|(k, _)| k == metric) else { return err(StatusCode::NOT_FOUND, "unknown metric") };
    let Some((_, span, step)) = TSDB_WINDOWS.iter().find(|(k, _, _)| *k == window) else { return err(StatusCode::BAD_REQUEST, "unknown window") };
    if provider != "all" && !valid_provider_label(provider) {
        return err(StatusCode::BAD_REQUEST, "invalid provider");
    }
    let prov = if provider == "all" { ".*" } else { provider };
    let now = metrics::unix_now() as i64;
    let (start, end, step_s, promql) = ((now - span).to_string(), now.to_string(), step.to_string(), expr.replace("%s", prov));
    let query = http::urlencode(&[("query", &promql), ("start", &start), ("end", &end), ("step", &step_s)]);
    match p.broker_get(&p.env.prometheus_url, "/api/v1/query_range", &query).await {
        Ok(data) => jr(StatusCode::OK, data),
        Err(e) => {
            tracing::debug!(target: "studio.providers", "TSDB query_range unreachable (metric={metric}): {e}");
            jr(StatusCode::SERVICE_UNAVAILABLE, json!({"reachable": false}))
        }
    }
}

/// History derived from Studio's OWN JSONL: always "reachable"; reports how many
/// samples have accrued so the UI can show an empty-until-warm state.
async fn history_status(State(p): P) -> Response {
    let path = p.fleet_log_path();
    let n = blocking(move || std::fs::read_to_string(path).map(|s| s.lines().count()).unwrap_or(0)).await.unwrap_or(0);
    jr(StatusCode::OK, json!({"reachable": true, "samples": n}))
}

async fn history_query(State(p): P, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(metric) = q.get("metric") else { return missing_query("metric") };
    let provider = q.get("provider").map(String::as_str).unwrap_or("all").to_string();
    let window = q.get("window").map(String::as_str).unwrap_or("24h");
    let Some((_, field)) = FLEET_METRICS.iter().find(|(k, _)| k == metric) else { return err(StatusCode::NOT_FOUND, "unknown metric") };
    let Some((_, span)) = FLEET_WINDOW_S.iter().find(|(k, _)| *k == window) else { return err(StatusCode::BAD_REQUEST, "unknown window") };
    if provider != "all" && !valid_provider_label(&provider) {
        return err(StatusCode::BAD_REQUEST, "invalid provider");
    }
    let (path, field, span, prov) = (p.fleet_log_path(), field.to_string(), *span, provider);
    let grouped = blocking(move || metrics::query_fleet_history(&path, &field, &prov, span, 240)).await.unwrap_or_default();
    let series: Vec<Value> = grouped.into_iter().map(|(pid, kind, points)| json!({"provider": pid, "kind": kind, "points": points})).collect();
    jr(StatusCode::OK, json!({"reachable": true, "series": series}))
}
