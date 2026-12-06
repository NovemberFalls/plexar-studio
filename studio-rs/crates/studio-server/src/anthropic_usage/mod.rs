//! Anthropic subscription usage limits: the 5-hour / weekly bars from
//! `claude /status` (port of `web/anthropic_usage.py`).
//!
//! WIRING (one line, in whatever builds the main router; `S` is the app state):
//!
//! ```ignore
//! let app = app.merge(crate::anthropic_usage::router(std::sync::Arc::new(
//!     crate::anthropic_usage::AnthropicUsage::new())));
//! ```
//!
//! Two hard rules, unchanged from Python:
//!
//! 1. The token never reaches the browser; only derived percentages and reset
//!    times do.
//! 2. NEVER refresh the token. The credentials file holds a refresh token that
//!    belongs to the CLI; rotating it would log the user out of their own
//!    terminal. A 401/403 reports `expired` and tells the user to run any
//!    `claude` command.
//!
//! `available: false` plus a machine-readable `reason` (`no_credentials`,
//! `expired`, `unreachable`, `bad_response`, `rate_limited`) is how every gap is
//! reported; a percentage is never manufactured, and a limit whose `percent` is
//! null is dropped, not coerced to 0.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};

use crate::m3_support::lock;

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// OAuth beta header the CLI sends; the endpoint rejects the token without it.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";
pub const CREDENTIALS_ENV: &str = "COCKPIT_CLAUDE_CREDENTIALS";

const CACHE_TTL: Duration = Duration::from_secs(300);
/// Failures are cached briefly: long enough to stop hammering on a persistent
/// error, short enough that a transient blip does not pin the panel.
const FAILURE_CACHE_TTL: Duration = Duration::from_secs(30);
/// Backoff after a 429 (honours Retry-After when sent). Outranks `force`.
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(900);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

fn kind_label(kind: &str) -> String {
    match kind {
        "session" => "Current session".into(),
        "weekly_all" => "Current week (all models)".into(),
        "weekly_scoped" => "Current week (scoped)".into(),
        "weekly_opus" => "Current week (Opus)".into(),
        "weekly_sonnet" => "Current week (Sonnet)".into(),
        "weekly_fable" => "Current week (Fable)".into(),
        other => {
            if let Some(rest) = other.strip_prefix("weekly_") {
                // "weekly_cowork" -> "Current week (Cowork)"
                format!("Current week ({})", title_case(&rest.replace('_', " ")))
            } else {
                let s = other.replace('_', " ");
                let mut c = s.chars();
                match c.next() {
                    Some(h) => h.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                    None => String::new(),
                }
            }
        }
    }
}

/// Python `str.title()` for the ASCII-ish labels we see.
fn title_case(s: &str) -> String {
    let mut out = String::new();
    let mut start = true;
    for ch in s.chars() {
        if ch.is_alphabetic() {
            if start {
                out.extend(ch.to_uppercase());
            } else {
                out.extend(ch.to_lowercase());
            }
            start = false;
        } else {
            out.push(ch);
            start = true;
        }
    }
    out
}

fn unavailable(reason: &str, detail: &str) -> Value {
    json!({
        "available": false,
        "reason": reason,
        "detail": detail,
        "limits": [],
        "fetched_at": null,
    })
}

/// Reduce the upstream payload to what the UI renders. Only limits with a
/// usable numeric `percent` are kept ("not reported" and "zero used" are
/// different claims).
pub fn normalize(raw: &Value) -> Value {
    let mut limits: Vec<(i32, String, Value)> = Vec::new();
    for entry in raw.get("limits").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let Some(o) = entry.as_object() else { continue };
        let Some(percent) = o.get("percent").and_then(Value::as_f64) else { continue };
        let kind = match o.get("kind") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => "unknown".to_string(),
        };
        let group = o.get("group").cloned().unwrap_or(Value::Null);
        let severity = match o.get("severity") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            _ => json!("normal"),
        };
        let is_active = match o.get("is_active") {
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) | None => false,
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
        };
        let rank = match group.as_str() {
            Some("session") => 0,
            Some("weekly") => 1,
            _ => 2,
        };
        limits.push((
            rank,
            kind.clone(),
            json!({
                "kind": kind,
                "label": kind_label(&kind),
                "group": group,
                "percent": percent,
                "severity": severity,
                "resets_at": o.get("resets_at").cloned().unwrap_or(Value::Null),
                "is_active": is_active,
            }),
        ));
    }
    limits.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    let extra_usage = match raw.get("extra_usage").and_then(Value::as_object) {
        Some(e) if e.get("is_enabled").map_or(false, truthy) => {
            let g = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
            json!({
                "utilization": g("utilization"),
                "monthly_limit": g("monthly_limit"),
                "used_credits": g("used_credits"),
                "currency": g("currency"),
                "spend_limit_reached": e.get("spend_limit_reached").map_or(false, truthy),
            })
        }
        _ => Value::Null,
    };

    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    json!({
        "available": true,
        "reason": null,
        "detail": null,
        "limits": limits.into_iter().map(|l| l.2).collect::<Vec<_>>(),
        "extra_usage": extra_usage,
        "fetched_at": fetched_at,
    })
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Read `claudeAiOauth.accessToken` from a credentials file. Never logs the
/// token. A missing/malformed file is an expected state, reported as None.
pub fn read_token_from_path(path: &std::path::Path) -> Option<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("No Claude credentials file at {}", path.display());
            return None;
        }
        Err(e) => {
            tracing::warn!("Could not read Claude credentials at {}: {e}", path.display());
            return None;
        }
    };
    let data: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!("Could not read Claude credentials at {}", path.display());
            return None;
        }
    };
    data.get("claudeAiOauth")
        .and_then(Value::as_object)?
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

struct State_ {
    at: Option<Instant>,
    payload: Option<Value>,
    ttl: Duration,
    /// Monotonic time before which NO request may be made (set by a 429).
    blocked_until: Option<Instant>,
}

pub struct AnthropicUsage {
    state: Mutex<State_>,
    credentials_path: Option<PathBuf>,
    url: String,
}

impl Default for AnthropicUsage {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicUsage {
    pub fn new() -> Self {
        AnthropicUsage {
            state: Mutex::new(State_ { at: None, payload: None, ttl: CACHE_TTL, blocked_until: None }),
            credentials_path: None,
            url: USAGE_URL.to_string(),
        }
    }

    /// Override the credentials file (tests; otherwise the env var, then
    /// `~/.claude/.credentials.json`).
    pub fn with_credentials_path(mut self, p: impl Into<PathBuf>) -> Self {
        self.credentials_path = Some(p.into());
        self
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    fn credentials_path(&self) -> PathBuf {
        if let Some(p) = &self.credentials_path {
            return p.clone();
        }
        if let Some(v) = std::env::var_os(CREDENTIALS_ENV).filter(|v| !v.is_empty()) {
            return PathBuf::from(v);
        }
        dirs::home_dir().unwrap_or_default().join(".claude").join(".credentials.json")
    }

    /// The CLI's Claude OAuth access token, or None.
    pub fn read_access_token(&self) -> Option<String> {
        read_token_from_path(&self.credentials_path())
    }

    /// Drop the cached payload and any rate-limit backoff.
    pub fn reset_cache(&self) {
        let mut s = lock(&self.state);
        s.at = None;
        s.payload = None;
        s.ttl = CACHE_TTL;
        s.blocked_until = None;
    }

    fn cache_failure(&self, reason: &str, detail: &str) -> Value {
        let payload = unavailable(reason, detail);
        let mut s = lock(&self.state);
        s.at = Some(Instant::now());
        s.payload = Some(payload.clone());
        s.ttl = FAILURE_CACHE_TTL;
        payload
    }

    /// Fetch (and cache) the account's real utilization limits. Always returns
    /// a payload; never fails.
    pub async fn fetch_usage(&self, force: bool) -> Value {
        let now = Instant::now();
        {
            let s = lock(&self.state);
            if !force {
                if let (Some(p), Some(at)) = (&s.payload, s.at) {
                    if now.duration_since(at) < s.ttl {
                        return p.clone();
                    }
                }
            }
            // A 429 backoff outranks force=.
            if let Some(b) = s.blocked_until {
                if now < b {
                    return s.payload.clone().unwrap_or_else(|| {
                        unavailable("rate_limited", "Anthropic is rate-limiting usage checks. Retrying shortly.")
                    });
                }
            }
        }

        let path_for_read = self.credentials_path();
        let token = tokio::task::spawn_blocking(move || read_token_from_path(&path_for_read))
            .await
            .ok()
            .flatten();
        let Some(token) = token else {
            // Not cached: if the user logs in, the next call picks it up.
            return unavailable("no_credentials", "No Claude subscription login found on this machine.");
        };

        let client = match reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TOTAL_TIMEOUT)
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Anthropic usage client build failed: {e}");
                return self.cache_failure("unreachable", "Could not reach the Anthropic usage API.");
            }
        };
        let resp = client
            .get(&self.url)
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", OAUTH_BETA)
            .header("Accept", "application/json")
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Anthropic usage fetch failed: {e}");
                return self.cache_failure("unreachable", "Could not reach the Anthropic usage API.");
            }
        };

        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            // Deliberately not refreshing: see the module docs.
            return self.cache_failure("expired", "Claude login has expired. Run any `claude` command to refresh it.");
        }
        if status == 429 {
            // Only the delta-seconds form of Retry-After is honoured.
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok())
                .map(|s| s.max(0.0))
                .filter(|s| *s > 0.0)
                .map(Duration::from_secs_f64)
                .unwrap_or(RATE_LIMIT_BACKOFF);
            tracing::warn!("Anthropic usage rate-limited (429) - backing off {:.0}s", retry_after.as_secs_f64());
            let mut s = lock(&self.state);
            s.blocked_until = Some(Instant::now() + retry_after);
            // Keep showing the last good reading: being throttled says
            // nothing about the user's quota.
            return s.payload.clone().unwrap_or_else(|| {
                unavailable("rate_limited", "Anthropic is rate-limiting usage checks. Retrying shortly.")
            });
        }
        if status >= 400 {
            tracing::warn!("Anthropic usage returned HTTP {status}");
            return self.cache_failure("bad_response", &format!("Usage API returned HTTP {status}."));
        }

        let raw: Value = match resp.bytes().await.ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            Some(v) => v,
            None => return self.cache_failure("bad_response", "Usage API returned a non-JSON body."),
        };
        if !raw.is_object() || raw.get("limits").is_none() {
            return self.cache_failure("bad_response", "Usage API response was not usage-shaped.");
        }
        let payload = normalize(&raw);
        let mut s = lock(&self.state);
        s.at = Some(Instant::now());
        s.payload = Some(payload.clone());
        s.ttl = CACHE_TTL;
        payload
    }
}

/// Python `bool` query parsing (FastAPI): true/1/yes/on, anything else false.
fn parse_bool(v: Option<&String>) -> bool {
    matches!(v.map(|s| s.to_lowercase()).as_deref(), Some("true" | "1" | "yes" | "on" | "t" | "y"))
}

/// `GET /api/anthropic/usage?refresh=`: ALWAYS 200.
async fn get_anthropic_usage(
    State(svc): State<Arc<AnthropicUsage>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    Json(svc.fetch_usage(parse_bool(q.get("refresh"))).await).into_response()
}

pub fn router<S>(svc: Arc<AnthropicUsage>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new().route("/api/anthropic/usage", get(get_anthropic_usage)).with_state(svc)
}

#[cfg(test)]
mod tests;
