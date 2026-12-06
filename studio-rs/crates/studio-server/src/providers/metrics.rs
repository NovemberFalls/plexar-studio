//! vLLM `/metrics` adapter (Prometheus text -> the metrics contract), its
//! reset-aware persistence, the fleet history log, and the unified `/metrics`
//! exporter (port of `web/server.py` 4965-5560 and 7260-7390).
//!
//! HONESTY BOUNDARIES (surfaced in the payload, not hidden): vLLM counters are
//! cumulative SINCE SERVER START, so `window_exact` is true only for `lifetime`;
//! `by_session`/`by_agent`/`by_lane_class` are empty (vLLM tags by model only).

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::http::{self, FetchError};
use super::{lock, py_float, Provider, Providers};
use crate::m3_support::round_to;

pub const COUNTER_KEYS: [&str; 3] = ["runs", "prompt", "completion"];
pub const FLEET_MAX_LINES: usize = 200_000;
const FLEET_TRIM_INTERVAL: Duration = Duration::from_secs(3600);
/// History metric key -> record field. `queue_depth` is REMOVED, not re-pointed:
/// aliasing it to `waiting` would answer a question about a lane queue with a
/// number about vLLM's scheduler, a different measurement wearing the old name.
pub const FLEET_METRICS: [(&str, &str); 10] = [
    ("throughput_tps", "tps"),
    ("decode_tps", "decode"),
    ("running", "running"),
    ("waiting", "waiting"),
    ("kv_cache_pct", "kv"),
    ("ttft_p95_seconds", "ttft_p95"),
    ("run_time_p95_seconds", "run_time_p95"),
    ("prompt_tokens_p95", "prompt_p95"),
    ("completion_tokens_p95", "completion_p95"),
    ("runs_total", "runs"),
];
pub const FLEET_WINDOW_S: [(&str, i64); 4] = [("session", 3600), ("24h", 86400), ("7d", 604800), ("lifetime", 2592000)];
/// metric key -> PromQL template (`%s` = provider label regex).
pub const TSDB_METRICS: [(&str, &str); 10] = [
    ("throughput_tps", "cockpit_provider_tps{provider=~\"%s\"}"),
    ("decode_tps", "cockpit_provider_decode_tps{provider=~\"%s\"}"),
    ("running", "cockpit_provider_running{provider=~\"%s\"}"),
    ("waiting", "cockpit_provider_waiting{provider=~\"%s\"}"),
    ("kv_cache_pct", "cockpit_provider_kv_cache_pct{provider=~\"%s\"}"),
    ("ttft_p95_seconds", "cockpit_provider_ttft_p95_seconds{provider=~\"%s\"}"),
    ("run_time_p95_seconds", "cockpit_provider_run_time_p95_seconds{provider=~\"%s\"}"),
    ("prompt_tokens_p95", "cockpit_provider_req_prompt_tokens_p95{provider=~\"%s\"}"),
    ("completion_tokens_p95", "cockpit_provider_req_completion_tokens_p95{provider=~\"%s\"}"),
    ("runs_total", "cockpit_provider_runs_total{provider=~\"%s\"}"),
];
/// window -> (range seconds, step seconds).
pub const TSDB_WINDOWS: [(&str, i64, i64); 4] = [("session", 3600, 15), ("24h", 86400, 300), ("7d", 604800, 3600), ("lifetime", 2592000, 21600)];

// ---- Prometheus text ----------------------------------------------------------

pub type Labels = HashMap<String, String>;
pub type Samples = HashMap<String, Vec<(Labels, f64)>>;

/// Split `a="1",b="2"` on commas OUTSIDE quotes (a comma inside a model path
/// must not break a label).
fn split_labels(label_str: &str) -> Vec<String> {
    let mut pairs = Vec::new();
    let mut buf = String::new();
    let mut in_q = false;
    for ch in label_str.chars() {
        match ch {
            '"' => {
                in_q = !in_q;
                buf.push(ch);
            }
            ',' if !in_q => pairs.push(std::mem::take(&mut buf)),
            _ => buf.push(ch),
        }
    }
    if !buf.trim().is_empty() {
        pairs.push(buf);
    }
    pairs
}

/// Parse Prometheus text exposition into `{name: [(labels, value)]}`. Minimal and
/// dependency-free: comment lines are skipped and malformed lines are skipped
/// rather than raising (a scrape is best-effort telemetry).
pub fn parse_prometheus(text: &str) -> Samples {
    let mut out: Samples = HashMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, label_str, val_str): (String, String, String) = if let Some((name, rest)) = line.split_once('{') {
            match rest.rsplit_once('}') {
                Some((labels, val)) => (name.to_string(), labels.to_string(), val.to_string()),
                None => (name.to_string(), String::new(), rest.to_string()),
            }
        } else {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            (parts[0].to_string(), String::new(), parts[1].to_string())
        };
        let val_tok = val_str.split_whitespace().next().unwrap_or("");
        let Ok(value) = val_tok.parse::<f64>() else { continue };
        let mut labels = Labels::new();
        for pair in split_labels(&label_str) {
            if let Some((k, v)) = pair.split_once('=') {
                labels.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
            }
        }
        out.entry(name.trim().to_string()).or_default().push((labels, value));
    }
    out
}

fn sum(s: &Samples, name: &str) -> f64 {
    s.get(name).map(|v| v.iter().map(|(_, x)| x).sum()).unwrap_or(0.0)
}

/// `(sum, count)` of a histogram, totalled across label sets.
fn hist_sum_count(s: &Samples, base: &str) -> (f64, f64) {
    (sum(s, &format!("{base}_sum")), sum(s, &format!("{base}_count")))
}

/// Approximate the `q`-quantile of a histogram by linear interpolation across the
/// cumulative `_bucket{le=...}` counts, summed across label sets. `None` when the
/// histogram is absent or empty (or a bucket bound does not parse).
pub fn hist_quantile(s: &Samples, base: &str, q: f64) -> Option<f64> {
    let le_val = |x: &str| -> Option<f64> {
        if x == "+Inf" || x == "Inf" {
            Some(f64::INFINITY)
        } else {
            x.parse::<f64>().ok()
        }
    };
    let mut buckets: Vec<(String, f64)> = Vec::new();
    for (labels, v) in s.get(&format!("{base}_bucket"))? {
        let Some(le) = labels.get("le") else { continue };
        match buckets.iter_mut().find(|(k, _)| k == le) {
            Some((_, acc)) => *acc += v,
            None => buckets.push((le.clone(), *v)),
        }
    }
    if buckets.is_empty() {
        return None;
    }
    let mut ordered: Vec<(f64, f64)> = Vec::new();
    for (le, c) in &buckets {
        ordered.push((le_val(le)?, *c));
    }
    ordered.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let total = ordered.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let target = q * total;
    let (mut prev_le, mut prev_c) = (0.0f64, 0.0f64);
    for (le, cum) in ordered {
        if cum >= target {
            if le.is_infinite() {
                return if prev_le != 0.0 { Some(prev_le) } else { None };
            }
            if cum == prev_c {
                return Some(le);
            }
            let frac = (target - prev_c) / (cum - prev_c);
            return Some(prev_le + frac * (le - prev_le));
        }
        prev_le = le;
        prev_c = cum;
    }
    None
}

fn first_label(s: &Samples, names: &[&str], label: &str) -> Option<String> {
    for n in names {
        for (labels, _) in s.get(*n).into_iter().flatten() {
            if let Some(v) = labels.get(label).filter(|v| !v.is_empty()) {
                return Some(v.clone());
            }
        }
    }
    None
}

/// Reshape a scraped vLLM `/metrics` body into the broker's metrics contract.
pub fn vllm_metrics_from_text(text: &str, window: &str) -> Value {
    let s = parse_prometheus(text);
    let runs = sum(&s, "vllm:request_success_total") as i64;
    let pt = sum(&s, "vllm:prompt_tokens_total") as i64;
    let ct = sum(&s, "vllm:generation_tokens_total") as i64;
    // The served model name rides on every counter's labels; surface it so the
    // reporting UI can subtitle the vLLM backend column.
    let served_model = first_label(&s, &["vllm:generation_tokens_total", "vllm:prompt_tokens_total", "vllm:request_success_total"], "model_name");

    let (e2e_sum, _e2e_count) = hist_sum_count(&s, "vllm:e2e_request_latency_seconds");
    // The per-output-token histogram was renamed across vLLM versions.
    let (mut tpot_sum, mut tpot_count) = hist_sum_count(&s, "vllm:request_time_per_output_token_seconds");
    if tpot_count == 0.0 {
        (tpot_sum, tpot_count) = hist_sum_count(&s, "vllm:time_per_output_token_seconds");
    }
    let tps_avg = if e2e_sum > 0.0 && ct != 0 { Some(round_to(ct as f64 / e2e_sum, 2)) } else { None };
    let decode_avg = if tpot_sum > 0.0 { Some(round_to(tpot_count / tpot_sum, 2)) } else { None };
    let ms = |name: &str, q: f64| hist_quantile(&s, name, q).map(|v| round_to(v * 1000.0, 1));

    // In-engine queue depth and KV headroom (vLLM's own scheduler, NOT a lane queue).
    let kv_pct = s.get("vllm:kv_cache_usage_perc").and_then(|v| v.first()).map(|(_, x)| round_to(x * 100.0, 1));
    let (mut kv_tokens, mut max_conc) = (None, None);
    if let Some((labels, _)) = s.get("vllm:cache_config_info").and_then(|v| v.first()) {
        if let Some(t) = labels.get("kv_cache_size_tokens").filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())) {
            kv_tokens = t.parse::<i64>().ok();
        }
        max_conc = labels.get("kv_cache_max_concurrency").and_then(|v| v.parse::<f64>().ok()).map(|v| round_to(v, 2));
    }
    let engine = json!({
        "running": sum(&s, "vllm:num_requests_running") as i64,
        "waiting": sum(&s, "vllm:num_requests_waiting") as i64,
        "kv_cache_pct": kv_pct,
        "kv_cache_tokens": kv_tokens,
        "max_concurrency": max_conc,
    });
    let avg = |base: &str| {
        let (tot, cnt) = hist_sum_count(&s, base);
        if cnt != 0.0 {
            Some((tot / cnt).round_ties_even() as i64)
        } else {
            None
        }
    };
    let p95 = |base: &str| hist_quantile(&s, base, 0.95).map(|v| v.round_ties_even() as i64);
    let context = json!({
        "in": {"avg": avg("vllm:request_prompt_tokens"), "p95": p95("vllm:request_prompt_tokens")},
        "out": {"avg": avg("vllm:request_generation_tokens"), "p95": p95("vllm:request_generation_tokens")},
        "model_max": null, // filled by the caller from /v1/models (the ceiling)
    });
    json!({
        "window": window,
        "engine": engine,
        "context": context,
        "window_exact": window == "lifetime",
        "source": "vllm-prometheus",
        "served_model": served_model,
        "note": "vLLM counters are cumulative since server start; time windows are not applied.",
        "persisted": false,
        "runs_total": runs,
        "prompts_total": runs, // vLLM has no distinct X-Trace-Id / prompt concept
        "tokens_total": {"prompt": pt, "completion": ct},
        "tokens_per_sec": {"current": null, "avg": tps_avg},
        "decode_tokens_per_sec": {"current": null, "avg": decode_avg, "p50": null},
        "ttft_ms": {"p50": ms("vllm:time_to_first_token_seconds", 0.50), "p95": ms("vllm:time_to_first_token_seconds", 0.95)},
        "queue_wait_ms": {"p50": ms("vllm:request_queue_time_seconds", 0.50), "p95": ms("vllm:request_queue_time_seconds", 0.95)},
        "run_time_ms": {"p50": ms("vllm:e2e_request_latency_seconds", 0.50), "p95": ms("vllm:e2e_request_latency_seconds", 0.95)},
        "by_session": [],
        "by_agent": [],
        "by_lane_class": [],
    })
}

// ---- persistence (reset-aware lifetime counters) ------------------------------
//
// vLLM's counters reset to zero on every container restart. The rollup "banks" the
// last-seen totals whenever a counter drops (= restart), so the reported lifetime
// survives restarts and downtime. SINGLE WRITER: the sampler loop. The read path
// only OVERLAYS the persisted baseline (read-only) and honours an un-banked reset
// so the number never dips before the next sample.

fn now_iso_secs() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn raw_counters(m: &Value) -> [i64; 3] {
    let tt = m.get("tokens_total");
    let int = |v: Option<&Value>| v.and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))).unwrap_or(0);
    [int(m.get("runs_total")), int(tt.and_then(|t| t.get("prompt"))), int(tt.and_then(|t| t.get("completion")))]
}

fn counters_of(v: Option<&Value>) -> [i64; 3] {
    let int = |k: &str| v.and_then(|o| o.get(k)).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))).unwrap_or(0);
    [int("runs"), int("prompt"), int("completion")]
}

pub fn load_rollup(path: &Path) -> Value {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) if v.is_object() => return v,
            Ok(_) => {}
            Err(e) => tracing::warn!(target: "studio.providers", "Failed to read {}; starting fresh: {e}", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(target: "studio.providers", "Failed to read {}; starting fresh: {e}", path.display()),
    }
    json!({"carried": {"runs": 0, "prompt": 0, "completion": 0}, "last_raw": null})
}

/// Effective lifetime counters = live raw + banked carried (+ an un-banked
/// pre-reset total when a restart is visible but the sampler has not banked it).
pub fn vllm_effective(raw: [i64; 3], rollup: &Value) -> [i64; 3] {
    let carried = counters_of(rollup.get("carried"));
    let last_v = rollup.get("last_raw").filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
    let last = counters_of(last_v);
    let reset_pending = last_v.is_some() && (0..3).any(|i| raw[i] < last[i]);
    let add = if reset_pending { last } else { [0; 3] };
    [raw[0] + carried[0] + add[0], raw[1] + carried[1] + add[1], raw[2] + carried[2] + add[2]]
}

/// Overlay the persisted lifetime baseline onto a live-scraped dict. Percentiles
/// stay live-session; only the cumulative counters carry across restarts.
pub fn vllm_apply_persistence(m: &Value, rollup: &Value) -> Value {
    let raw = raw_counters(m);
    let eff = vllm_effective(raw, rollup);
    let mut out = m.as_object().cloned().unwrap_or_default();
    out.insert("runs_total".into(), json!(eff[0]));
    out.insert("prompts_total".into(), json!(eff[0]));
    out.insert("tokens_total".into(), json!({"prompt": eff[1], "completion": eff[2]}));
    out.insert("persisted".into(), json!(true));
    out.insert("live_session".into(), json!({"runs": raw[0], "tokens": {"prompt": raw[1], "completion": raw[2]}}));
    Value::Object(out)
}

/// Metrics for a vLLM that is DOWN, built from the rollup alone so the backend
/// still appears in reports (marked stale) instead of vanishing when the GPU is
/// running the other engine. `None` when there is no persisted history.
pub fn offline_snapshot_from(rollup: &Value) -> Option<Value> {
    let eff = vllm_effective([0; 3], rollup);
    if eff[0] <= 0 {
        return None;
    }
    Some(json!({
        "reachable": true, "stale": true, "source": "vllm-persisted",
        "note": "vLLM is offline; showing persisted lifetime totals.",
        "window": "lifetime", "window_exact": true, "persisted": true,
        "runs_total": eff[0], "prompts_total": eff[0],
        "tokens_total": {"prompt": eff[1], "completion": eff[2]},
        "tokens_per_sec": {"current": null, "avg": null},
        "decode_tokens_per_sec": {"current": null, "avg": null, "p50": null},
        "ttft_ms": {"p50": null, "p95": null},
        "queue_wait_ms": {"p50": null, "p95": null},
        "run_time_ms": {"p50": null, "p95": null},
        "engine": null, "context": null,
        "by_session": [], "by_agent": [], "by_lane_class": [],
    }))
}

// ---- fleet history -------------------------------------------------------------

/// Flatten one provider snapshot into a compact time-series record.
pub fn fleet_record(provider: &Provider, snap: &Value, ts: i64) -> Value {
    let m = snap.get("metrics").filter(|m| m.is_object() && m.get("reachable") != Some(&Value::Bool(false)));
    let get = |m: Option<&Value>, k: &str| m.and_then(|m| m.get(k)).cloned().unwrap_or(Value::Null);
    let sub = |m: Option<&Value>, k: &str| -> Option<Value> { m.and_then(|m| m.get(k)).filter(|v| v.is_object()).cloned() };
    let tps = sub(m, "tokens_per_sec");
    let dec = sub(m, "decode_tokens_per_sec");
    let ttft = sub(m, "ttft_ms");
    let rt = sub(m, "run_time_ms");
    let eng = sub(m, "engine");
    let ctx = sub(m, "context");
    let cin = ctx.as_ref().and_then(|c| sub(Some(c), "in"));
    let cout = ctx.as_ref().and_then(|c| sub(Some(c), "out"));
    let avg_or_current = |o: &Option<Value>| {
        let a = get(o.as_ref(), "avg");
        if a.is_null() {
            get(o.as_ref(), "current")
        } else {
            a
        }
    };
    let secs = |v: Value| match v.as_f64() {
        Some(ms) if v.is_number() => json!(round_to(ms / 1000.0, 3)),
        _ => Value::Null,
    };
    json!({
        "ts": ts, "provider": provider.id, "kind": provider.kind,
        "up": snap.get("up").and_then(|u| u.as_bool()).unwrap_or(false),
        "runs": get(m, "runs_total"),
        "tps": avg_or_current(&tps),
        "decode": avg_or_current(&dec),
        "running": get(eng.as_ref(), "running"),
        "waiting": get(eng.as_ref(), "waiting"),
        "kv": get(eng.as_ref(), "kv_cache_pct"),
        "ttft_p95": secs(get(ttft.as_ref(), "p95")),
        "run_time_p95": secs(get(rt.as_ref(), "p95")),
        "prompt_p95": get(cin.as_ref(), "p95"),
        "completion_p95": get(cout.as_ref(), "p95"),
    })
}

/// Series for one metric field: `{provider: (kind, [[ts, value]...])}` downsampled
/// to at most `max_points` per series by striding. Blocking.
pub fn query_fleet_history(path: &Path, field: &str, provider: &str, span_s: i64, max_points: usize) -> Vec<(String, String, Vec<Value>)> {
    let since = (unix_now() - span_s as f64) as i64;
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let mut series: Vec<(String, String, Vec<Value>)> = Vec::new();
    for ln in text.lines() {
        let Ok(r) = serde_json::from_str::<Value>(ln) else { continue };
        let Some(obj) = r.as_object() else { continue };
        let ts = obj.get("ts").and_then(|t| t.as_i64()).unwrap_or(0);
        if ts < since {
            continue;
        }
        let pid = obj.get("provider").and_then(|p| p.as_str());
        if provider != "all" && pid != Some(provider) {
            continue;
        }
        let Some(v) = obj.get(field).filter(|v| v.is_number()) else { continue };
        let key = pid.unwrap_or("?").to_string();
        let kind = obj.get("kind").and_then(|k| k.as_str()).unwrap_or("").to_string();
        let idx = match series.iter().position(|(p, _, _)| *p == key) {
            Some(i) => i,
            None => {
                series.push((key, kind, Vec::new()));
                series.len() - 1
            }
        };
        series[idx].2.push(json!([ts, v]));
    }
    for s in series.iter_mut() {
        if s.2.len() > max_points {
            let stride = s.2.len() / max_points + 1;
            s.2 = s.2.iter().step_by(stride).cloned().collect();
        }
    }
    series
}

// ---- Prometheus exporter -------------------------------------------------------

/// Render `(provider, snapshot)` pairs as Prometheus text exposition: a stable
/// `cockpit_provider_*` gauge family labelled `provider` + `kind`; null
/// sub-values are skipped (no misleading zeros). `cockpit_provider_queue_depth`
/// is NOT emitted (it came from the lane broker and is gone).
pub fn render_prometheus(pairs: &[(Provider, Value)]) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut emit = |name: &str, help: &str, pid: &str, kind: &str, value: Option<f64>| {
        let Some(v) = value else { return };
        if !seen.iter().any(|n| n == name) {
            lines.push(format!("# HELP {name} {help}"));
            lines.push(format!("# TYPE {name} gauge"));
            seen.push(name.to_string());
        }
        let clean = |s: &str| s.replace(['\\', '"'], "");
        lines.push(format!("{name}{{provider=\"{}\",kind=\"{}\"}} {}", clean(pid), clean(kind), py_float(v)));
    };
    let num = |v: Option<&Value>| v.filter(|x| x.is_number()).and_then(|x| x.as_f64());
    for (provider, snap) in pairs {
        let (pid, kind) = (provider.id.as_str(), provider.kind.as_str());
        let up = snap.get("up").and_then(|u| u.as_bool()).unwrap_or(false);
        emit("cockpit_provider_up", "1 if the provider answered this scrape", pid, kind, Some(if up { 1.0 } else { 0.0 }));
        let Some(m) = snap.get("metrics").filter(|m| m.is_object() && m.get("reachable") != Some(&Value::Bool(false))) else { continue };
        let tt = m.get("tokens_total");
        emit("cockpit_provider_runs_total", "Completed runs (lifetime)", pid, kind, num(m.get("runs_total")));
        emit("cockpit_provider_prompt_tokens_total", "Prompt tokens (lifetime)", pid, kind, num(tt.and_then(|t| t.get("prompt"))));
        emit("cockpit_provider_completion_tokens_total", "Completion tokens (lifetime)", pid, kind, num(tt.and_then(|t| t.get("completion"))));
        let tps = m.get("tokens_per_sec");
        emit(
            "cockpit_provider_tps",
            "Tokens/sec (completion \u{f7} wall)",
            pid,
            kind,
            num(tps.and_then(|t| t.get("avg"))).or_else(|| num(tps.and_then(|t| t.get("current")))),
        );
        let dec = m.get("decode_tokens_per_sec");
        emit(
            "cockpit_provider_decode_tps",
            "Per-stream decode tokens/sec",
            pid,
            kind,
            num(dec.and_then(|t| t.get("avg"))).or_else(|| num(dec.and_then(|t| t.get("current")))),
        );
        let ttft = m.get("ttft_ms");
        emit("cockpit_provider_ttft_p50_seconds", "Time-to-first-token p50", pid, kind, num(ttft.and_then(|t| t.get("p50"))).map(|v| v / 1000.0));
        emit("cockpit_provider_ttft_p95_seconds", "Time-to-first-token p95", pid, kind, num(ttft.and_then(|t| t.get("p95"))).map(|v| v / 1000.0));
        let rt = m.get("run_time_ms");
        emit("cockpit_provider_run_time_p50_seconds", "Wall time per run p50", pid, kind, num(rt.and_then(|t| t.get("p50"))).map(|v| v / 1000.0));
        emit("cockpit_provider_run_time_p95_seconds", "Wall time per run p95", pid, kind, num(rt.and_then(|t| t.get("p95"))).map(|v| v / 1000.0));
        let eng = m.get("engine");
        emit("cockpit_provider_running", "Requests decoding now (in-engine)", pid, kind, num(eng.and_then(|t| t.get("running"))));
        emit("cockpit_provider_waiting", "Requests waiting (in-engine)", pid, kind, num(eng.and_then(|t| t.get("waiting"))));
        emit("cockpit_provider_kv_cache_pct", "KV-cache utilization %", pid, kind, num(eng.and_then(|t| t.get("kv_cache_pct"))));
        let ctx = m.get("context");
        let cin = ctx.and_then(|c| c.get("in"));
        let cout = ctx.and_then(|c| c.get("out"));
        emit("cockpit_provider_req_prompt_tokens_avg", "Avg prompt (input) tokens per request", pid, kind, num(cin.and_then(|t| t.get("avg"))));
        emit("cockpit_provider_req_prompt_tokens_p95", "p95 prompt (input) tokens per request", pid, kind, num(cin.and_then(|t| t.get("p95"))));
        emit("cockpit_provider_req_completion_tokens_avg", "Avg completion (output) tokens per request", pid, kind, num(cout.and_then(|t| t.get("avg"))));
        emit("cockpit_provider_req_completion_tokens_p95", "p95 completion (output) tokens per request", pid, kind, num(cout.and_then(|t| t.get("p95"))));
        emit("cockpit_provider_model_max_tokens", "Model max context window (ceiling)", pid, kind, num(snap.get("model_max")));
    }
    lines.join("\n") + "\n"
}

// ---- the stateful half ----------------------------------------------------------

impl Providers {
    fn rollup_path(&self) -> std::path::PathBuf {
        self.data_dir.join("vllm-metrics-rollup.json")
    }

    fn vllm_log_path(&self) -> std::path::PathBuf {
        self.data_dir.join("vllm-metrics.jsonl")
    }

    pub(crate) fn fleet_log_path(&self) -> std::path::PathBuf {
        self.data_dir.join("fleet-metrics.jsonl")
    }

    /// GET a generic provider URL expecting JSON (no redirect, 3 s).
    pub(crate) async fn broker_get(&self, base_url: &str, path: &str, query: &str) -> Result<Value, FetchError> {
        let mut url = format!("{base_url}{path}");
        if !query.is_empty() {
            url.push('?');
            url.push_str(query);
        }
        http::get_json(&self.clients.direct, &url, &http::accept_json(), http::LOCAL_TIMEOUT).await
    }

    /// GET the management plane (`<management_url><path>`), authenticated with the
    /// provider's credential via the SAME `auth_headers` builder the Plexar client
    /// uses, so the both-or-neither CF rule and the User-Agent hold on this path
    /// too (the two disagreeing was once the symptom of an anonymous 401).
    pub(crate) async fn mgmt_get(&self, provider: &Provider, path: &str) -> Result<Value, FetchError> {
        let url = format!("{}{path}", provider.management_url);
        http::get_json(&self.clients.direct, &url, &super::plexar_client::auth_headers(Some(&provider.auth)), http::LOCAL_TIMEOUT).await
    }

    /// Scrape vLLM's Prometheus `/metrics` and reshape it.
    pub async fn vllm_metrics(&self, base_url: &str, window: &str) -> Result<Value, FetchError> {
        let text = http::get_text(&self.clients.direct, &format!("{base_url}/metrics"), &[("Accept".to_string(), "text/plain".to_string())], http::LOCAL_TIMEOUT).await?;
        Ok(vllm_metrics_from_text(&text, window))
    }

    /// Live scrape + persisted-baseline overlay.
    pub async fn vllm_metrics_persisted(self: &Arc<Self>, base_url: &str, window: &str) -> Result<Value, FetchError> {
        let m = self.vllm_metrics(base_url, window).await?;
        let path = self.rollup_path();
        let rollup = tokio::task::spawn_blocking(move || load_rollup(&path)).await.unwrap_or_else(|_| load_rollup(Path::new("")));
        Ok(vllm_apply_persistence(&m, &rollup))
    }

    pub async fn vllm_offline_snapshot(self: &Arc<Self>) -> Option<Value> {
        let path = self.rollup_path();
        tokio::task::spawn_blocking(move || offline_snapshot_from(&load_rollup(&path))).await.ok().flatten()
    }

    /// Reset-aware accumulate + append. SINGLE WRITER (the sampler loop only).
    /// Banks pre-restart totals into `carried` when any counter dropped since the
    /// last sample. Blocking.
    pub fn record_vllm_sample(&self, m: &Value) -> Value {
        let raw = raw_counters(m);
        let rollup = load_rollup(&self.rollup_path());
        let last_v = rollup.get("last_raw").filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let mut carried = counters_of(rollup.get("carried"));
        if let Some(last_v) = last_v {
            let last = counters_of(Some(last_v));
            if (0..3).any(|i| raw[i] < last[i]) {
                for i in 0..3 {
                    carried[i] += last[i];
                }
                tracing::info!(target: "studio.providers", "vLLM counter reset detected; banked pre-restart totals into rollup");
            }
        }
        let ts = now_iso_secs();
        let new = json!({
            "carried": {"runs": carried[0], "prompt": carried[1], "completion": carried[2]},
            "last_raw": {"runs": raw[0], "prompt": raw[1], "completion": raw[2]},
            "updated": ts,
        });
        if let Err(e) = super::write_pretty(&self.rollup_path(), &new) {
            tracing::error!(target: "studio.providers", "Failed to persist vLLM rollup to {}: {e}", self.rollup_path().display());
        }
        let line = json!({
            "ts": ts, "runs": raw[0], "prompt_tokens": raw[1], "completion_tokens": raw[2],
            "decode_tps_avg": m.get("decode_tokens_per_sec").and_then(|d| d.get("avg")).cloned().unwrap_or(Value::Null),
            "tps_avg": m.get("tokens_per_sec").and_then(|d| d.get("avg")).cloned().unwrap_or(Value::Null),
        });
        let append = || -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.vllm_log_path())?;
            writeln!(f, "{line}")
        };
        if let Err(e) = append() {
            tracing::error!(target: "studio.providers", "Failed to append vLLM metrics sample: {e}");
        }
        new
    }

    /// Append records then age/size-trim. Best-effort; never fails the caller.
    pub fn append_fleet_samples(&self, records: &[Value]) {
        let path = self.fleet_log_path();
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            for r in records {
                writeln!(f, "{r}")?;
            }
            Ok(())
        };
        if let Err(e) = write() {
            tracing::error!(target: "studio.providers", "Failed to append fleet samples: {e}");
            return;
        }
        self.trim_fleet_log();
    }

    /// Drop lines older than retention (and hard-cap total lines), at most one pass
    /// per `FLEET_TRIM_INTERVAL`. Measured 2026-11-25: once the file was as old as
    /// the retention window its first line was stale on every tick, so all 31 MB
    /// were read, parsed and rewritten every 60 s.
    pub fn trim_fleet_log(&self) {
        {
            let mut last = lock(&self.fleet_last_trim);
            let now = Instant::now();
            if last.is_some_and(|l| now.duration_since(l) < FLEET_TRIM_INTERVAL) {
                return;
            }
            *last = Some(now);
        }
        let path = self.fleet_log_path();
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        if lines.is_empty() {
            return;
        }
        let cutoff = (unix_now() - self.env.fleet_retention_s) as i64;
        let ts_of = |l: &str| serde_json::from_str::<Value>(l).ok().and_then(|v| v.get("ts").and_then(|t| t.as_i64())).unwrap_or(0);
        let first_ts = serde_json::from_str::<Value>(lines[0]).ok().map(|v| v.get("ts").and_then(|t| t.as_i64()).unwrap_or(0)).unwrap_or(0);
        if lines.len() <= FLEET_MAX_LINES && first_ts >= cutoff {
            return;
        }
        let start = lines.len().saturating_sub(FLEET_MAX_LINES);
        let kept: String = lines[start..]
            .iter()
            .filter(|l| serde_json::from_str::<Value>(l).is_ok() && ts_of(l) >= cutoff)
            .copied()
            .collect();
        if let Err(e) = std::fs::write(&path, kept) {
            tracing::error!(target: "studio.providers", "Failed to trim fleet log: {e}");
        }
    }

    /// Normalised `{metrics, up, model_max}` for one provider (or `up: false`).
    pub async fn provider_snapshot(self: &Arc<Self>, provider: &Provider) -> Value {
        let mut out = Map::new();
        out.insert("up".into(), json!(false));
        out.insert("metrics".into(), Value::Null);
        if provider.has_cap("metrics") {
            let live = if provider.kind == "vllm" {
                self.vllm_metrics(&provider.broker_url, "lifetime").await
            } else {
                self.broker_get(&provider.broker_url, "/metrics", "window=lifetime").await
            };
            match live {
                Ok(m) => {
                    out.insert("metrics".into(), m);
                    out.insert("up".into(), json!(true));
                }
                Err(e) => {
                    tracing::debug!(target: "studio.providers", "Prometheus export: {} metrics unreachable: {e}", provider.id);
                    // vLLM offline: keep exporting persisted lifetime so the series
                    // stays continuous (up=0 but counters do not drop to nothing).
                    if provider.kind == "vllm" {
                        out.insert("metrics".into(), self.vllm_offline_snapshot().await.unwrap_or(Value::Null));
                    }
                }
            }
        }
        if provider.has_cap("models") {
            match self.mgmt_get(provider, super::routes::models_path(provider)).await {
                Ok(md) => {
                    let rows = ["data", "models"].iter().find_map(|k| md.get(*k).and_then(|v| v.as_array()).filter(|a| !a.is_empty()));
                    let ceilings: Vec<f64> = rows
                        .into_iter()
                        .flatten()
                        .filter_map(|m| m.get("max_model_len").filter(|v| !v.is_null()).or_else(|| m.get("max_context_length")))
                        .filter_map(|c| c.as_f64())
                        .filter(|c| *c > 0.0)
                        .collect();
                    out.insert("model_max".into(), ceilings.iter().cloned().fold(None, |a: Option<f64>, c| Some(a.map_or(c, |a| a.max(c)))).map(|m| json!(m)).unwrap_or(Value::Null));
                }
                Err(e) => tracing::debug!(target: "studio.providers", "Prometheus export: {} models unreachable: {e}", provider.id),
            }
        }
        Value::Object(out)
    }

    /// Background samplers: the vLLM counter sampler and the fleet history log.
    /// Both are best-effort (a failed tick is skipped) and end when the returned
    /// handles are aborted.
    pub fn spawn_background(self: &Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let a = self.clone();
        let sampler = tokio::spawn(async move {
            // Absent at start means no loop at all (as in Python); present, the address is
            // re-read every tick so the endpoint setter takes effect without a restart.
            if a.get_provider("vllm-local").is_none() {
                return;
            }
            loop {
                tokio::time::sleep(Duration::from_secs_f64(a.env.vllm_sample_interval.max(0.001))).await;
                let Some(provider) = a.get_provider("vllm-local") else { continue };
                match a.vllm_metrics(&provider.broker_url, "lifetime").await {
                    Ok(m) => {
                        let b = a.clone();
                        let _ = tokio::task::spawn_blocking(move || b.record_vllm_sample(&m)).await;
                    }
                    Err(e) => tracing::debug!(target: "studio.providers", "vLLM metrics sample skipped (provider unreachable?): {e}"),
                }
            }
        });
        let a = self.clone();
        let fleet = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs_f64(a.env.fleet_interval.max(0.001))).await;
                let providers = a.all_providers();
                let snaps = futures_util::future::join_all(providers.iter().map(|p| a.provider_snapshot(p))).await;
                let ts = unix_now() as i64;
                let records: Vec<Value> = providers.iter().zip(snaps.iter()).map(|(p, s)| fleet_record(p, s, ts)).collect();
                let b = a.clone();
                let _ = tokio::task::spawn_blocking(move || b.append_fleet_samples(&records)).await;
            }
        });
        vec![sampler, fleet]
    }
}
