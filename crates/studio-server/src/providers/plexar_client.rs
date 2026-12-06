//! Client for Plexar (the vLLM face), port of `web/plexar_client.py`.
//!
//! THE GATEWAY BEING UP IS NOT THE ENGINE BEING ABLE TO SERVE. Plexar answers
//! `200` on `/v1/models` while the engine behind it is restarting or dead, so
//! every read here preserves `state` / `available` / `reason` / `action` /
//! `eta_seconds` verbatim and never invents them. Two data sources are NEVER
//! merged (`gateway-requests` and `vllm-prometheus`): each figure keeps its own
//! `source` and `window_exact` labels.
//!
//! Every fallible read returns an availability envelope (never raises): a down
//! Plexar is an expected state. `HTTPError` is kept apart from "unreachable": a
//! Plexar that ANSWERED with a refusal is up and said no.

use serde_json::{json, Map, Value};

use super::http::{self, FetchError, Headers};
use super::registry::Auth;
use crate::usage::py_list_repr;

pub const REPORT_RANGES: [&str; 4] = ["lifetime", "24h", "7d", "30d"];
/// A WIDER set than the summary route (it adds the two short ones).
pub const TIMESERIES_RANGES: [&str; 6] = ["1h", "6h", "24h", "7d", "30d", "lifetime"];
pub const TIMESERIES_BUCKETS: [&str; 5] = ["1m", "5m", "1h", "6h", "1d"];
pub const CONTROL_ACTIONS: [&str; 2] = ["load", "unload"];
const SERVABLE: [&str; 2] = ["serving", "degraded"];
const ENVELOPE_KEYS: [&str; 6] = ["state", "available", "reason", "action", "eta_seconds", "since"];

/// Identifies Studio to Plexar and, more importantly, is NOT the default that
/// Cloudflare blocks outright (error 1010 "Access denied" before the request
/// reaches the tunnel, which `refused()` would then mis-read as `forbidden` and
/// send the user to widen a key that was never wrong).
pub const USER_AGENT: &str = "PlexarStudio/1.0 (+https://github.com/NovemberFalls/plexar-studio)";

/// Request headers for `auth` (None is allowed).
///
/// TWO INDEPENDENT LAYERS, neither substitutes for the other: a Cloudflare
/// Access service token gets a request past the tunnel and no further; the
/// `Authorization: Bearer plx_...` is Plexar's actual identity. The CF pair is
/// sent BOTH-OR-NEITHER: a lone half is malformed and produces a 302-to-login
/// instead of a clean refusal. None of these values ever reach the browser.
pub fn auth_headers(auth: Option<&Auth>) -> Headers {
    let mut h: Headers = vec![("Accept".into(), "application/json".into()), ("User-Agent".into(), USER_AGENT.into())];
    let Some(a) = auth else { return h };
    if !a.bearer.is_empty() {
        h.push(("Authorization".into(), format!("Bearer {}", a.bearer)));
    }
    if !a.cf_client_id.is_empty() && !a.cf_client_secret.is_empty() {
        h.push(("CF-Access-Client-Id".into(), a.cf_client_id.clone()));
        h.push(("CF-Access-Client-Secret".into(), a.cf_client_secret.clone()));
    }
    h
}

/// The shape every fallible read returns when it could not read.
pub fn unavailable(reason: &str, detail: &str) -> Value {
    json!({"available": false, "reason": reason, "detail": detail})
}

/// Reduce whatever Plexar put in `detail`/`error` to a SENTENCE. Plexar's
/// refusals are OpenAI-shaped, so `detail` arrives as an object; handing that to
/// the browser blanked Reports once (React refuses to render an object). The
/// sentence lives at `message`; anything else is stringified, not dropped (an
/// empty reason reads as "no problem").
pub fn detail_prose(raw: &Value) -> Option<String> {
    match raw {
        Value::Null => None,
        Value::String(s) => (!s.is_empty()).then(|| s.clone()),
        Value::Object(o) => {
            for key in ["message", "detail", "error", "reason"] {
                if let Some(Value::String(s)) = o.get(key) {
                    if !s.is_empty() {
                        return Some(s.clone());
                    }
                }
            }
            Some(http::py_repr(raw))
        }
        other => Some(http::py_repr(other)),
    }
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

/// Plexar answered, and its answer was a refusal. 401 and 403 are DIFFERENT
/// problems with different remedies: 401 = the credential is missing or bad,
/// 403 = the credential is fine and this route is not theirs.
pub fn refused(code: u16, body: &[u8]) -> Value {
    let detail = serde_json::from_slice::<Value>(body).ok().and_then(|b| {
        let obj = b.as_object()?;
        let raw = if truthy(obj.get("detail")) { obj.get("detail") } else { obj.get("error") };
        detail_prose(raw.unwrap_or(&Value::Null))
    });
    match code {
        401 => unavailable("unauthorized", &detail.unwrap_or_else(|| "Plexar did not accept the credential. Check COCKPIT_PLEXAR_KEY.".into())),
        403 => unavailable("forbidden", &detail.unwrap_or_else(|| "This key is valid but not permitted to read this.".into())),
        _ => unavailable("refused", &detail.unwrap_or_else(|| format!("Plexar refused the request (HTTP {code})."))),
    }
}

/// Map a failed read to its envelope; `what` names the read in the log.
fn failure(e: FetchError, what: &str) -> Value {
    match e {
        FetchError::Http { code, body } => refused(code, &body),
        FetchError::Transport(why) => {
            tracing::debug!(target: "studio.plexar", "Plexar {what} unreachable: {why}");
            unavailable("unreachable", "Plexar is not answering on its address.")
        }
        FetchError::Bad(why) => {
            tracing::warn!(target: "studio.plexar", "Plexar {what} read failed: {why}");
            unavailable("bad_response", "Plexar returned something unreadable.")
        }
    }
}

async fn get(client: &reqwest::Client, base: &str, path: &str, auth: Option<&Auth>) -> Result<Value, FetchError> {
    http::get_json(client, &format!("{base}{path}"), &auth_headers(auth), http::PLEXAR_TIMEOUT).await
}

fn envelope(src: &Map<String, Value>) -> Vec<(String, Value)> {
    ENVELOPE_KEYS.iter().map(|k| (k.to_string(), src.get(*k).cloned().unwrap_or(Value::Null))).collect()
}

fn field(m: &Map<String, Value>, k: &str) -> Value {
    m.get(k).cloned().unwrap_or(Value::Null)
}

/// `/api/status`: bind, instances (with state and live gauges), runtime.
pub async fn fetch_status(client: &reqwest::Client, base: &str, auth: Option<&Auth>) -> Value {
    let data = match get(client, base, "/api/status", auth).await {
        Ok(d) => d,
        Err(e) => return failure(e, "status"),
    };
    let Some(obj) = data.as_object().filter(|o| o.contains_key("instances")) else {
        return unavailable("bad_response", "Plexar status was not status-shaped.");
    };
    let mut instances = Vec::new();
    if let Some(list) = obj.get("instances").and_then(|i| i.as_array()) {
        for inst in list.iter().filter_map(|i| i.as_object()) {
            let mut entry = Map::new();
            for k in [
                "id",
                "served_model_name",
                "model_path",
                "gpu_uuid",
                "image",
                "started_at",
                // `external`: Plexar adopted an engine it did not start and will
                // not stop; surfacing it explains an absent restart control.
                "external",
                // A null `container` is "could not identify", NEVER "there is no
                // container", so `container_reason` must travel with it.
                "container",
                "container_reason",
                "in_flight",
                "drift",
                "live",
            ] {
                entry.insert(k.to_string(), field(inst, k));
            }
            for (k, v) in envelope(inst) {
                entry.insert(k, v);
            }
            instances.push(Value::Object(entry));
        }
    }
    json!({
        "available": true, "reason": null, "detail": null,
        "bind": field(obj, "bind"), "runtime": field(obj, "runtime"),
        "auth_required": field(obj, "auth_required"), "version": field(obj, "version"),
        "instances": instances,
    })
}

/// Aggregate engine health from a `/v1/models` body: the single WORST state across
/// instances, because "can I use this" is about the thing that will stop you.
pub fn engine_summary(models_payload: &Value) -> Value {
    let Some(data) = models_payload.get("data").and_then(|d| d.as_array()) else {
        return json!({"serving": 0, "total": 0, "state": null, "available": false, "reason": "bad_response", "action": null, "eta_seconds": null});
    };
    let rank = |s: Option<&str>| match s {
        Some("serving") => 0,
        Some("degraded") => 1,
        Some("loading") => 2,
        Some("unreachable") => 3,
        Some("stopped") => 4,
        Some("failed") => 5,
        _ => 9,
    };
    let mut serving = 0;
    let mut worst: Option<&Map<String, Value>> = None;
    for entry in data.iter().filter_map(|e| e.as_object()) {
        let Some(env) = entry.get("plexar").and_then(|e| e.as_object()) else { continue };
        let state = env.get("state").and_then(|s| s.as_str());
        if state.is_some_and(|s| SERVABLE.contains(&s)) {
            serving += 1;
        }
        let replace = match worst {
            None => true,
            Some(w) => rank(state) > rank(w.get("state").and_then(|s| s.as_str())),
        };
        if replace {
            worst = Some(env);
        }
    }
    let total = data.iter().filter(|e| e.is_object()).count();
    let Some(w) = worst else {
        // A gateway with no instances is a real, reportable state, not "broken".
        return json!({
            "serving": 0, "total": total, "state": "no_instances", "available": false,
            "reason": "Plexar has no engine instances configured.", "action": "Create an instance in Plexar.", "eta_seconds": null,
        });
    };
    json!({
        "serving": serving, "total": total, "state": field(w, "state"),
        // `available` is whether a request can be served RIGHT NOW, which is not
        // the same as the gateway being reachable.
        "available": serving > 0,
        "reason": field(w, "reason"), "action": field(w, "action"), "eta_seconds": field(w, "eta_seconds"),
    })
}

/// `/api/reports/summary`: both sources, each figure labelled.
pub async fn fetch_reports(client: &reqwest::Client, base: &str, range: &str, auth: Option<&Auth>) -> Value {
    if !REPORT_RANGES.contains(&range) {
        return unavailable("bad_range", &format!("range must be one of {}", py_list_repr(&REPORT_RANGES)));
    }
    let data = match get(client, base, &format!("/api/reports/summary?range={range}"), auth).await {
        Ok(d) => d,
        Err(e) => return failure(e, "reports"),
    };
    let Some(obj) = data.as_object().filter(|o| o.contains_key("figures")) else {
        return unavailable("bad_response", "Plexar reports were not report-shaped.");
    };
    let or = |k: &str, empty: Value| if truthy(obj.get(k)) { field(obj, k) } else { empty };
    json!({
        "available": true, "reason": null, "detail": null,
        "range": field(obj, "range"), "generated": field(obj, "generated"),
        "figures": or("figures", json!([])), "sources": or("sources", json!({})),
        // Present when Prometheus could not be read; reported, never zero-filled.
        "engine_unknown": field(obj, "engine_unknown"),
    })
}

/// `/api/reports/timeseries`: bucketed history, two series, never summed. Empty
/// buckets are emitted (a gap and a zero mean different things), a null is
/// unknown and never zero, and a percentile below its sample floor is null.
/// Studio never invents a `bucket`: Plexar derives it and owns the >720-point rule.
pub async fn fetch_timeseries(client: &reqwest::Client, base: &str, range: &str, bucket: Option<&str>, instance_id: Option<&str>, auth: Option<&Auth>) -> Value {
    if !TIMESERIES_RANGES.contains(&range) {
        return unavailable("bad_range", &format!("range must be one of {}", py_list_repr(&TIMESERIES_RANGES)));
    }
    if let Some(b) = bucket {
        if !TIMESERIES_BUCKETS.contains(&b) {
            return unavailable("bad_bucket", &format!("bucket must be one of {}", py_list_repr(&TIMESERIES_BUCKETS)));
        }
    }
    let mut query = format!("?range={}", http::quote(range));
    if let Some(b) = bucket.filter(|b| !b.is_empty()) {
        query.push_str(&format!("&bucket={}", http::quote(b)));
    }
    if let Some(i) = instance_id.filter(|i| !i.is_empty()) {
        query.push_str(&format!("&instance_id={}", http::quote(i)));
    }
    let data = match get(client, base, &format!("/api/reports/timeseries{query}"), auth).await {
        Ok(d) => d,
        // A 400 here is Plexar refusing a series it would have to truncate: a
        // real answer that must not read as "Plexar is down".
        Err(e) => return failure(e, "timeseries"),
    };
    let Some(obj) = data.as_object().filter(|o| o.get("series").is_some_and(Value::is_object)) else {
        return unavailable("bad_response", "Plexar timeseries was not series-shaped.");
    };
    json!({
        "available": true, "reason": null, "detail": null,
        "range": field(obj, "range"), "bucket": field(obj, "bucket"), "bucket_seconds": field(obj, "bucket_seconds"),
        "generated": field(obj, "generated"),
        // `lifetime` is bounded by Plexar's retention; dropping this would
        // present a retention-clipped series as complete.
        "truncated": field(obj, "truncated"),
        "series": field(obj, "series"),
    })
}

/// `/api/me`: who Studio authenticates as. Contracted to answer 200 even when
/// nobody is authenticated, so `authenticated: false` is an ANSWER (a 401 would
/// merge "wrong credential" and "server down", whose remedies are opposite).
/// `scopes` and the scope prose are Plexar's own and are never replaced.
pub async fn fetch_me(client: &reqwest::Client, base: &str, auth: Option<&Auth>) -> Value {
    let data = match get(client, base, "/api/me", auth).await {
        Ok(d) => d,
        Err(e) => return failure(e, "identity"),
    };
    let Some(obj) = data.as_object().filter(|o| o.contains_key("authenticated")) else {
        return unavailable("bad_response", "Plexar identity was not identity-shaped.");
    };
    json!({
        "available": true, "reason": null, "detail": null,
        "authenticated": truthy(obj.get("authenticated")),
        // Null when unauthenticated: NOT a fabricated anonymous identity.
        "identity": field(obj, "identity"),
        "scopes": if truthy(obj.get("scopes")) { field(obj, "scopes") } else { json!({}) },
    })
}

/// `POST /api/instances/{id}/{load|unload}`. Unlike the reads this is a WRITE, so
/// it never returns a soft envelope: `ok` says which happened. `DELETE` is
/// deliberately never called (it forgets the instance and its whole config).
pub async fn control_instance(client: &reqwest::Client, base: &str, instance_id: &str, action: &str, auth: Option<&Auth>) -> Value {
    if !CONTROL_ACTIONS.contains(&action) {
        return json!({"ok": false, "reason": "bad_action", "detail": format!("unknown action {}", http::py_repr(&json!(action)))});
    }
    let url = format!("{base}/api/instances/{}/{action}", http::quote(instance_id));
    let mut headers = auth_headers(auth);
    headers.push(("Content-Type".into(), "application/json".into()));
    // Loading pulls a model onto the GPU and unloading drains in-flight requests
    // first, so neither fits the 6 s read timeout.
    match http::post_empty_json(client, &url, &headers, std::time::Duration::from_secs(120)).await {
        Ok(body) => {
            tracing::info!(target: "studio.plexar", "Plexar {action} instance {instance_id}");
            json!({"ok": true, "action": action, "instance_id": instance_id, "result": if body.is_object() { body } else { Value::Null }})
        }
        Err(FetchError::Http { code, body }) => {
            let r = refused(code, &body);
            json!({"ok": false, "reason": r["reason"], "detail": r["detail"]})
        }
        Err(FetchError::Transport(_)) => json!({"ok": false, "reason": "unreachable", "detail": "Plexar is not answering on its address."}),
        Err(FetchError::Bad(why)) => {
            tracing::warn!(target: "studio.plexar", "Plexar {action} of {instance_id} failed: {why}");
            json!({"ok": false, "reason": "bad_response", "detail": "Plexar returned something unreadable."})
        }
    }
}

/// `/api/planner/gpus`: physical cards, VRAM, display usage.
pub async fn fetch_gpus(client: &reqwest::Client, base: &str, auth: Option<&Auth>) -> Value {
    let data = match get(client, base, "/api/planner/gpus", auth).await {
        Ok(d) => d,
        Err(e) => return failure(e, "GPU"),
    };
    let Some(obj) = data.as_object() else {
        return unavailable("bad_response", "Plexar GPU payload was not an object.");
    };
    // Plexar already answers with its own availability envelope here.
    if obj.get("available") == Some(&Value::Bool(false)) {
        let reason = if truthy(obj.get("reason")) { detail_prose(&field(obj, "reason")).unwrap_or_default() } else { "GPU data unavailable.".into() };
        return unavailable("unavailable", &reason);
    }
    json!({"available": true, "reason": null, "detail": null, "gpus": if truthy(obj.get("gpus")) { field(obj, "gpus") } else { json!([]) }})
}
