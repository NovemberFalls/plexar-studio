//! Spend guardrails (port of `web/spend_guard.py`): the one place that decides
//! whether Studio refuses work.
//!
//! WIRING (one line, in whatever builds the main router; `S` is the app state):
//!
//! ```ignore
//! let spend = std::sync::Arc::new(crate::spend::SpendGuard::new(
//!     tracker.clone(), pricing.clone(),
//!     std::sync::Arc::new(move || settings_store.read())));
//! let app = app.merge(crate::spend::router(spend.clone()));
//! // enforcement points: `spend.check_start("bridges" | "new_sessions")`
//! //   -> Some(payload) means answer 409 {"error": spend_error_text(&p), "spend": p}
//! ```
//!
//! Three refusals are the POINT of this module, not incidental hardening:
//!
//! 1. The UI interlock is not a security boundary: an equivalent block is
//!    refused server-side whenever `mode == "subscription"`.
//! 2. Never hard-block on a number we made up: untrustworthy pricing (no
//!    OpenRouter snapshot, or a window that is <= 50% `exact`) DOWNGRADES a
//!    block to an alert.
//! 3. A `None` cap never blocks.
//!
//! STANDING INVARIANT (pinned by an exhaustive test): if a class's
//! `enforcement_available` is false, `caveats` contains a line naming that
//! class and the reason.

use std::sync::Arc;

use axum::{extract::State, response::IntoResponse, routing::get, Json, Router};
use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use serde_json::{json, Map, Value};

use crate::m3_support::{iso, round_to};
use crate::pricing::{PricingStore, SOURCE_OPENROUTER};
use crate::usage::{classify_anthropic_side, UsageTracker};

pub const MODES: [&str; 2] = ["subscription", "api"];
pub const PERIODS: [&str; 3] = ["daily", "weekly", "monthly"];

pub const STATE_OK: &str = "ok";
pub const STATE_ALERT: &str = "alert";
pub const STATE_OVER: &str = "over";

/// Share of a window's events that must be `exact`-priced before a hard block
/// is trustworthy; AT OR BELOW this the block downgrades to an alert.
const EXACT_SHARE_FLOOR: f64 = 0.5;

// ---------------------------------------------------------------------------
// Settings access
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SpendSettings {
    pub mode: String,
    pub period: String,
    pub monthly_reset_day: i64,
    pub cap_real: Option<f64>,
    pub cap_equivalent: Option<f64>,
    pub alert_at_percent: f64,
    pub block_real: bool,
    pub block_equivalent: bool,
    pub enforce_bridges: bool,
    pub enforce_new_sessions: bool,
}

/// A cap as a positive float, or None. Non-numeric or <= 0 is "no cap": the
/// only safe reading of a hand-edited nonsense value.
fn cap_of(v: Option<&Value>) -> Option<f64> {
    let n = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if n.is_finite() && n > 0.0 { Some(n) } else { None }
}

fn py_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

fn py_float(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(*b as i64 as f64),
        _ => None,
    }
}

/// The effective `spend` sub-tree, defaults filled in, never failing. A
/// hand-edited settings.json can hold a non-dict anywhere, so every nested read
/// is defensive: garbage degrades to defaults rather than failing a status
/// read or silently disabling enforcement.
pub fn spend_settings(settings: &Value) -> SpendSettings {
    let defaults = crate::settings::default_settings();
    let d = &defaults["spend"];
    let empty = Map::new();
    let raw = settings.get("spend").and_then(Value::as_object).unwrap_or(&empty);

    // `_sub`: defaults overlaid with the raw dict's keys that the defaults know.
    let sub = |key: &str| -> Map<String, Value> {
        let mut base = d[key].as_object().cloned().unwrap_or_default();
        if let Some(v) = raw.get(key).and_then(Value::as_object) {
            for (k, val) in v {
                if base.contains_key(k) {
                    base.insert(k.clone(), val.clone());
                }
            }
        }
        base
    };

    let mode = raw
        .get("mode")
        .and_then(Value::as_str)
        .filter(|m| MODES.contains(m))
        .unwrap_or_else(|| d["mode"].as_str().unwrap_or("subscription"))
        .to_string();
    let period = raw
        .get("period")
        .and_then(Value::as_str)
        .filter(|p| PERIODS.contains(p))
        .unwrap_or_else(|| d["period"].as_str().unwrap_or("monthly"))
        .to_string();
    let reset_day = py_int(raw.get("monthly_reset_day"))
        .unwrap_or_else(|| d["monthly_reset_day"].as_i64().unwrap_or(1))
        .clamp(1, 28);
    let alert = py_float(raw.get("alert_at_percent"))
        .unwrap_or_else(|| d["alert_at_percent"].as_f64().unwrap_or(80.0))
        .clamp(1.0, 100.0);

    let caps = sub("caps");
    let block = sub("block");
    let enforce_on = sub("enforce_on");
    SpendSettings {
        mode,
        period,
        monthly_reset_day: reset_day,
        cap_real: cap_of(caps.get("real_usd")),
        cap_equivalent: cap_of(caps.get("equivalent_usd")),
        alert_at_percent: alert,
        block_real: block.get("real") == Some(&Value::Bool(true)),
        block_equivalent: block.get("equivalent") == Some(&Value::Bool(true)),
        // bridges: anything but an explicit `false` is on; new_sessions: only `true`.
        enforce_bridges: enforce_on.get("bridges") != Some(&Value::Bool(false)),
        enforce_new_sessions: enforce_on.get("new_sessions") == Some(&Value::Bool(true)),
    }
}

// ---------------------------------------------------------------------------
// Period math
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Period {
    pub start: String,
    pub end: String,
    pub label: String,
}

impl Period {
    pub fn to_json(&self) -> Value {
        json!({"start": self.start, "end": self.end, "label": self.label})
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let first_next = chrono::NaiveDate::from_ymd_opt(ny, nm, 1).unwrap();
    (first_next - Duration::days(1)).day()
}

fn with_day(reference: DateTime<Utc>, year: i32, month: u32, day: u32) -> DateTime<Utc> {
    let d = day.min(days_in_month(year, month));
    Utc.with_ymd_and_hms(year, month, d, reference.hour(), reference.minute(), reference.second()).unwrap()
}

fn same_day_previous_month(reference: DateTime<Utc>, day: u32) -> DateTime<Utc> {
    let (y, m) = if reference.month() == 1 { (reference.year() - 1, 12) } else { (reference.year(), reference.month() - 1) };
    with_day(reference, y, m, day)
}

fn same_day_next_month(reference: DateTime<Utc>, day: u32) -> DateTime<Utc> {
    let (y, m) = if reference.month() == 12 { (reference.year() + 1, 1) } else { (reference.year(), reference.month() + 1) };
    with_day(reference, y, m, day)
}

/// `{start, end, label}` for `period`, as ISO-8601 UTC strings.
///
/// * daily: the current UTC calendar day;
/// * weekly: the trailing 7 days ending now (rolling, not an ISO week);
/// * monthly: from `monthly_reset_day` of this month if it has arrived, else of
///   the previous month, to the same day of the following month.
pub fn resolve_period(period: &str, monthly_reset_day: i64, now: DateTime<Utc>) -> Period {
    let day = monthly_reset_day.clamp(1, 28) as u32;
    match period {
        "daily" => {
            let start = Utc.with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0).unwrap();
            let end = start + Duration::days(1);
            Period { start: iso(start), end: iso(end), label: format!("today ({} UTC)", start.date_naive()) }
        }
        "weekly" => Period { start: iso(now - Duration::days(7)), end: iso(now), label: "last 7 days (UTC)".into() },
        _ => {
            let anchor = Utc.with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0).unwrap();
            let start = if now.day() >= day {
                with_day(anchor, anchor.year(), anchor.month(), day)
            } else {
                same_day_previous_month(anchor, day)
            };
            let end = same_day_next_month(start, day);
            Period {
                start: iso(start),
                end: iso(end),
                label: format!("{} \u{2192} {} (resets day {day})", start.date_naive(), end.date_naive()),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Window spend
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowSpend {
    pub real: f64,
    pub equivalent: f64,
    pub real_events: i64,
    pub equivalent_events: i64,
    pub real_exact: i64,
    pub equivalent_exact: i64,
    pub local_runs: i64,
    pub openrouter_events: i64,
    pub unavailable: bool,
}

/// Split one window's frozen-at-ingest cost into the two cost classes.
/// `real` = OpenRouter always + native Anthropic ONLY when `mode == "api"`;
/// `equivalent` = every API-equivalent dollar. Local runs are $0 and count
/// toward neither (only their number is reported). Never recomputes cost.
pub fn window_spend(period: &Period, mode: &str, tracker: &UsageTracker) -> WindowSpend {
    let (api, local, _tools) = match tracker.window_rows(Some(&period.start), Some(&period.end)) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed reading usage rows for spend window: {e}");
            return WindowSpend { unavailable: true, ..Default::default() };
        }
    };
    let mut w = WindowSpend::default();
    for row in &api {
        let cost = row.cost_usd.unwrap_or(0.0);
        let exact = row.price_source.as_deref() == Some("exact");
        // Provider classification is NOT reinvented here: the SAME function the
        // reports use, so a cap can never disagree with the dashboard.
        let (provider, _) = classify_anthropic_side(&row.model);
        if provider == "openrouter" {
            w.openrouter_events += 1;
        }
        w.equivalent += cost;
        w.equivalent_events += 1;
        if exact {
            w.equivalent_exact += 1;
        }
        if provider == "openrouter" || mode == "api" {
            w.real += cost;
            w.real_events += 1;
            if exact {
                w.real_exact += 1;
            }
        }
    }
    w.real = round_to(w.real, 4);
    w.equivalent = round_to(w.equivalent, 4);
    w.local_runs = local.len() as i64;
    w
}

/// True when the price store holds at least one OpenRouter snapshot.
pub fn has_openrouter_snapshot(pricing: &PricingStore) -> bool {
    pricing.latest_prices().iter().any(|r| r.source == SOURCE_OPENROUTER)
}

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ClassView {
    pub spent: f64,
    pub cap: Option<f64>,
    pub percent: Option<f64>,
    pub state: &'static str,
}

/// `{spent, cap, percent, state}`; `percent` is None (not 0, not 100) with no cap.
pub fn class_view(spent: f64, cap: Option<f64>, alert_at_percent: f64) -> ClassView {
    let Some(cap) = cap else {
        return ClassView { spent: round_to(spent, 4), cap: None, percent: None, state: STATE_OK };
    };
    let percent = round_to((spent / cap) * 100.0, 2);
    let state = if spent >= cap {
        STATE_OVER
    } else if percent >= alert_at_percent {
        STATE_ALERT
    } else {
        STATE_OK
    };
    ClassView { spent: round_to(spent, 4), cap: Some(round_to(cap, 4)), percent: Some(percent), state }
}

fn view_json(v: &ClassView, available: bool, trusted: bool) -> Value {
    json!({
        "spent": v.spent, "cap": v.cap, "percent": v.percent, "state": v.state,
        "enforcement_available": available, "pricing_trusted": trusted,
    })
}

/// Whether a hard block on a class's figure is defensible, plus the why-not.
/// `openrouter_snapshot` is passed `true` by the equivalent class (opt out).
pub fn pricing_trust(
    label: &str,
    events: i64,
    exact_events: i64,
    openrouter_snapshot: bool,
    unavailable: bool,
) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    if unavailable {
        notes.push(format!("The window's {label} usage rows could not be read."));
        return (false, notes);
    }
    if !openrouter_snapshot {
        notes.push(
            "No OpenRouter price snapshot has been recorded yet, so real-spend figures \
             cannot be trusted for a hard stop: OpenRouter is the main real-money path \
             and its rates have never been polled, leaving every real total provisional. \
             The first successful price refresh (the daily pricing poll, or Refresh \
             prices in Settings) makes this cap enforceable."
                .to_string(),
        );
        return (false, notes);
    }
    if events == 0 {
        // No events: spend is 0 and cannot exceed a positive cap; nothing to distrust.
        return (true, notes);
    }
    if (exact_events as f64 / events as f64) <= EXACT_SHARE_FLOOR {
        notes.push(format!(
            "Only {exact_events} of {events} {label} events in this window were priced \
             at ingest with the rate then in effect; the rest were backfilled or \
             unpriced, so the total is an estimate."
        ));
        return (false, notes);
    }
    (true, notes)
}

/// The line that closes the invariant: this class cannot hard-stop, and why.
pub fn unenforceable_caveat(kind: &str, view: &ClassView) -> String {
    let noun = if kind == "real" { "Real spend" } else { "API-equivalent spend" };
    let word = if kind == "real" { "real" } else { "equivalent" };
    if let (Some(cap), STATE_OVER) = (view.cap, view.state) {
        return format!(
            "{noun} (${:.2}) has passed its ${cap:.2} cap, but the {word} block was DOWNGRADED TO AN ALERT \
             because that figure does not rest on trustworthy prices. A hard stop computed from fallback \
             rates is worse than no stop.",
            view.spent
        );
    }
    format!(
        "The {word} hard stop is switched on but CANNOT FIRE: {} for this window does not rest on \
         trustworthy prices, so reaching the cap will raise an alert instead of blocking. Cockpit will not \
         hard-stop on a number it had to estimate.",
        noun.to_lowercase()
    )
}

/// Pure decision core: everything `evaluate` does after the data is gathered.
/// Exposed so the invariant can be checked exhaustively without a database.
pub fn decide(cfg: &SpendSettings, period: &Period, spend: &WindowSpend, or_snapshot: bool) -> Value {
    let mut caveats: Vec<String> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();

    if spend.unavailable {
        caveats.push(
            "Usage data could not be read, so this window's spend is unknown. \
             Nothing is being blocked on an unknown number."
                .into(),
        );
    }

    let real = class_view(spend.real, cfg.cap_real, cfg.alert_at_percent);
    let equivalent = class_view(spend.equivalent, cfg.cap_equivalent, cfg.alert_at_percent);

    let (real_trusted, real_caveats) =
        pricing_trust("real", spend.real_events, spend.real_exact, or_snapshot, spend.unavailable);
    let (equivalent_trusted, equivalent_caveats) = pricing_trust(
        "equivalent",
        spend.equivalent_events,
        spend.equivalent_exact,
        // Dominated by native turns priced from the checked-in seed table; a
        // missing OpenRouter poll says nothing about its trustworthiness.
        true,
        spend.unavailable,
    );

    let real_block_wanted = cfg.block_real;
    let equivalent_block_wanted = cfg.block_equivalent;

    // REFUSAL 1.
    let mut equivalent_blockable = true;
    if equivalent_block_wanted && cfg.mode == "subscription" {
        equivalent_blockable = false;
        caveats.push(
            "Blocking on API-equivalent spend is refused while the billing mode is \
             \"subscription\": another Claude turn on a monthly plan costs nothing \
             extra, so a hard stop there would refuse free work. The cap still \
             alerts. Switch the mode to \"api\" to make it enforceable."
                .into(),
        );
    }

    // REFUSAL 3.
    if real_block_wanted && real.cap.is_none() {
        caveats.push(
            "Real-spend blocking is switched on but no real cap is set, so nothing \
             can be blocked. Set a cap or turn the switch off."
                .into(),
        );
    }
    if equivalent_block_wanted && equivalent.cap.is_none() {
        caveats.push(
            "API-equivalent blocking is switched on but no equivalent cap is set, so \
             nothing can be blocked. Set a cap or turn the switch off."
                .into(),
        );
    }

    // THE INVARIANT: emitted from the same condition that sets the flag.
    if real_block_wanted && !real_trusted {
        caveats.extend(real_caveats);
        caveats.push(unenforceable_caveat("real", &real));
    }
    if equivalent_block_wanted && equivalent_blockable && !equivalent_trusted {
        caveats.extend(equivalent_caveats);
        caveats.push(unenforceable_caveat("equivalent", &equivalent));
    }

    let mut blocking = false;
    let real_would_block = real_block_wanted && real.cap.is_some() && real.state == STATE_OVER;
    if real_would_block && real_trusted {
        blocking = true;
        reasons.push(format!(
            "Real spend ${:.2} has reached the ${:.2} cap for {}.",
            real.spent,
            real.cap.unwrap_or(0.0),
            period.label
        ));
    }
    let equivalent_would_block =
        equivalent_block_wanted && equivalent_blockable && equivalent.cap.is_some() && equivalent.state == STATE_OVER;
    if equivalent_would_block && equivalent_trusted {
        blocking = true;
        reasons.push(format!(
            "API-equivalent spend ${:.2} has reached the ${:.2} cap for {}.",
            equivalent.spent,
            equivalent.cap.unwrap_or(0.0),
            period.label
        ));
    }

    // "A block the user CONFIGURED cannot fire": true when the switch is off.
    let real_available = real_trusted || !real_block_wanted;
    let equivalent_available = (equivalent_blockable && equivalent_trusted) || !equivalent_block_wanted;

    let mut enforcement_available = true;
    if real_block_wanted && !real_available {
        enforcement_available = false;
    }
    if equivalent_block_wanted && !equivalent_available {
        enforcement_available = false;
    }

    if spend.local_runs > 0 {
        caveats.push(format!(
            "{} local model run(s) in this window are $0 and count toward neither cap.",
            spend.local_runs
        ));
    }

    json!({
        "period": period.to_json(),
        "mode": cfg.mode,
        "real": view_json(&real, real_available, real_trusted),
        "equivalent": view_json(&equivalent, equivalent_available, equivalent_trusted),
        "blocking": blocking,
        "reasons": reasons,
        "enforcement_available": enforcement_available,
        "caveats": caveats,
        "enforce_on": {"bridges": cfg.enforce_bridges, "new_sessions": cfg.enforce_new_sessions},
    })
}

/// A one-line human reason for a spend refusal, taken from the payload (the
/// text of the contract's 409 `error`).
pub fn spend_error_text(spend: &Value) -> String {
    let reasons: Vec<String> = spend
        .get("reasons")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|r| r.as_str().map(str::to_string).unwrap_or_else(|| r.to_string())).collect())
        .unwrap_or_default();
    if reasons.is_empty() {
        "Spend cap reached".to_string()
    } else {
        format!("Spend cap reached: {}", reasons.join("; "))
    }
}

// ---------------------------------------------------------------------------
// The guard (deps bundle) and routes
// ---------------------------------------------------------------------------

/// Settings provider: effective settings (`SettingsStore::read`).
pub type SettingsFn = Arc<dyn Fn() -> Value + Send + Sync>;

pub struct SpendGuard {
    pub tracker: Arc<UsageTracker>,
    pub pricing: Arc<PricingStore>,
    pub settings: SettingsFn,
}

impl SpendGuard {
    pub fn new(tracker: Arc<UsageTracker>, pricing: Arc<PricingStore>, settings: SettingsFn) -> Self {
        SpendGuard { tracker, pricing, settings }
    }

    /// Decide the current spend posture. Never fails. Blocking: call from
    /// `spawn_blocking` in async code.
    pub fn evaluate(&self) -> Value {
        self.evaluate_at(Utc::now(), None)
    }

    pub fn evaluate_at(&self, now: DateTime<Utc>, settings: Option<&Value>) -> Value {
        let owned;
        let settings = match settings {
            Some(s) => s,
            None => {
                owned = (self.settings)();
                &owned
            }
        };
        let cfg = spend_settings(settings);
        let period = resolve_period(&cfg.period, cfg.monthly_reset_day, now);
        let spend = window_spend(&period, &cfg.mode, &self.tracker);
        let snapshot = has_openrouter_snapshot(&self.pricing);
        decide(&cfg, &period, &spend, snapshot)
    }

    /// The `evaluate()` payload IF `scope` ("bridges" | "new_sessions") must be
    /// refused, else None. Best-effort by contract: any failure allows (a
    /// guardrail that fails closed would make a sqlite blip look like a cap).
    pub fn check_start(&self, scope: &str) -> Option<Value> {
        let cfg = spend_settings(&(self.settings)());
        let enforced = match scope {
            "bridges" => cfg.enforce_bridges,
            "new_sessions" => cfg.enforce_new_sessions,
            _ => false,
        };
        if !enforced {
            return None;
        }
        let result = self.evaluate();
        (result.get("blocking") == Some(&Value::Bool(true))).then_some(result)
    }
}

/// `GET /api/spend/status`: ALWAYS 200.
async fn get_spend_status(State(guard): State<Arc<SpendGuard>>) -> impl IntoResponse {
    let v = match tokio::task::spawn_blocking(move || guard.evaluate()).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("spend evaluate failed: {e}");
            json!({"enforcement_available": false, "blocking": false, "caveats": ["Spend status could not be computed."]})
        }
    };
    Json(v)
}

pub fn router<S>(guard: Arc<SpendGuard>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new().route("/api/spend/status", get(get_spend_status)).with_state(guard)
}

#[cfg(test)]
mod tests;
