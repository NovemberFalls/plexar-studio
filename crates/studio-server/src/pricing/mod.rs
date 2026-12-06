//! Append-only model price snapshots (port of `web/pricing_store.py`).
//!
//! WIRING (one line, in whatever builds the main router; `S` is the app state):
//!
//! ```ignore
//! let pricing_api = std::sync::Arc::new(crate::pricing::PricingApi::new(store.clone()));
//! let app = app.merge(crate::pricing::router(pricing_api.clone()));
//! // and, once at startup, inside the runtime:
//! tokio::spawn(crate::pricing::refresh_loop(pricing_api));
//! ```
//!
//! The guarantee, unchanged from Python: rows in `model_prices` are only ever
//! INSERTed. A price change is a NEW row with a later `effective_from`;
//! `price_for(model, at)` is therefore stable for any fixed `at`. Timestamps
//! are ISO-8601 strings compared lexicographically in SQL, exactly as in
//! Python, so the same database file works in both apps.
//!
//! Routes (`GET /api/pricing/models`, `GET /api/pricing`, `POST
//! /api/pricing/refresh`) follow `docs/rust-port/contract/server-routes.md` s5.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use serde_json::{json, Value};

use crate::m3_support::{iso, lock, now_iso, parse_iso, StoreError};

/// Seeded reference rates carry no known change date: treated as applying
/// since the beginning of time so already-ingested events are not unpriced.
pub const EPOCH: &str = "1970-01-01T00:00:00+00:00";
const FUTURE: &str = "9999-12-31T23:59:59+00:00";

pub const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
pub const OPENROUTER_TIMEOUT: Duration = Duration::from_secs(15);

pub const SOURCE_OPENROUTER: &str = "openrouter";
pub const SOURCE_JSON: &str = "pricing_models.json";
pub const SOURCE_DEFAULT: &str = "default";

/// The loop wakes often but only polls when the cadence has elapsed.
pub const PRICING_LOOP_TICK: Duration = Duration::from_secs(900);

pub const PRICE_FIELDS: [&str; 4] = [
    "input_per_mtok",
    "output_per_mtok",
    "cache_read_per_mtok",
    "cache_write_per_mtok",
];

/// The checked-in seed list, embedded (Python reads it beside the module).
const EMBEDDED_PRICING_MODELS: &str = include_str!("pricing_models.json");

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Poll cadence in hours from a raw env value: non-numeric or <= 0 -> 24.
pub fn refresh_hours_from(raw: Option<&str>) -> f64 {
    let raw = raw.unwrap_or("24");
    match raw.trim().parse::<f64>() {
        Ok(v) if v > 0.0 && v.is_finite() => v,
        Ok(_) => 24.0,
        Err(_) => {
            tracing::warn!("Invalid COCKPIT_PRICING_REFRESH_HOURS={raw:?} -- using 24");
            24.0
        }
    }
}

pub fn refresh_hours() -> f64 {
    refresh_hours_from(std::env::var("COCKPIT_PRICING_REFRESH_HOURS").ok().as_deref())
}

/// Convert an OpenRouter per-TOKEN price to per-MILLION-token.
///
/// Missing -> None (we were not told; NOT free). `"0"` -> 0.0 (genuinely
/// free). Unparsable, bool or negative (OpenRouter's variable-pricing
/// sentinel) -> None.
pub fn per_mtok(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Null | Value::Bool(_) => return None,
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            t.parse::<f64>().ok()?
        }
        _ => value.to_string().trim().parse::<f64>().ok()?,
    };
    if number < 0.0 {
        return None;
    }
    Some(number * 1_000_000.0)
}

/// One price snapshot to append.
#[derive(Debug, Clone, PartialEq)]
pub struct PriceInput {
    pub model: String,
    pub provider: String,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
    pub cache_read_per_mtok: Option<f64>,
    pub cache_write_per_mtok: Option<f64>,
}

impl PriceInput {
    fn values(&self) -> [Option<f64>; 4] {
        [
            self.input_per_mtok,
            self.output_per_mtok,
            self.cache_read_per_mtok,
            self.cache_write_per_mtok,
        ]
    }
}

/// A stored price row. Field order is the JSON key order Python emits.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriceRow {
    pub model: String,
    pub provider: String,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
    pub cache_read_per_mtok: Option<f64>,
    pub cache_write_per_mtok: Option<f64>,
    pub effective_from: String,
    pub source: String,
}

impl PriceRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(PriceRow {
            model: r.get(0)?,
            provider: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            input_per_mtok: r.get(2)?,
            output_per_mtok: r.get(3)?,
            cache_read_per_mtok: r.get(4)?,
            cache_write_per_mtok: r.get(5)?,
            effective_from: r.get(6)?,
            source: r.get(7)?,
        })
    }
}

const ROW_COLS: &str = "model, provider, input_per_mtok, output_per_mtok, \
cache_read_per_mtok, cache_write_per_mtok, effective_from, source";

/// Turn an OpenRouter `/v1/models` payload into snapshot rows. Never fails on
/// shape surprises: a wrong-shaped payload yields `[]`, a malformed entry is
/// skipped without discarding its siblings.
pub fn parse_openrouter_models(payload: &Value) -> Vec<PriceInput> {
    let Some(data) = payload.get("data").and_then(Value::as_array) else {
        return vec![];
    };
    let mut rows = Vec::new();
    for entry in data {
        let Some(obj) = entry.as_object() else { continue };
        let Some(model) = obj.get("id").and_then(Value::as_str) else { continue };
        let model = model.trim();
        if model.is_empty() {
            continue;
        }
        let empty = serde_json::Map::new();
        let pricing = obj.get("pricing").and_then(Value::as_object).unwrap_or(&empty);
        let get = |k: &str| pricing.get(k).map(per_mtok).unwrap_or(None);
        let row = PriceInput {
            model: model.to_string(),
            provider: match model.split_once('/') {
                Some((p, _)) => p.to_string(),
                None => SOURCE_OPENROUTER.to_string(),
            },
            input_per_mtok: get("prompt"),
            output_per_mtok: get("completion"),
            cache_read_per_mtok: get("input_cache_read"),
            cache_write_per_mtok: get("input_cache_write"),
        };
        if row.values().iter().all(Option::is_none) {
            // Nothing priced at all: a row would assert knowledge we lack.
            continue;
        }
        rows.push(row);
    }
    rows
}

/// Snapshot rows from a `pricing_models.json` document (`{"models":[..]}` or a
/// bare list). Never fails; cache rates stay None ("derive from input").
pub fn seed_rows_from_str(text: &str) -> Vec<PriceInput> {
    let data: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!("Could not parse pricing seed -- skipping seed");
            return vec![];
        }
    };
    let models = match &data {
        Value::Object(o) => o.get("models").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Some(models) = models.as_array() else { return vec![] };
    let mut rows = Vec::new();
    for entry in models {
        let Some(obj) = entry.as_object() else { continue };
        let Some(id) = obj.get("id").and_then(Value::as_str) else { continue };
        if id.trim().is_empty() {
            continue;
        }
        let num = |k: &str| obj.get(k).and_then(Value::as_f64);
        rows.push(PriceInput {
            model: id.trim().to_string(),
            provider: "anthropic".into(),
            input_per_mtok: num("input_per_mtok"),
            output_per_mtok: num("output_per_mtok"),
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        });
    }
    rows
}

/// The embedded seed list.
pub fn load_json_seed_rows() -> Vec<PriceInput> {
    seed_rows_from_str(EMBEDDED_PRICING_MODELS)
}

/// Seed rows from a file on disk; a missing/corrupt file yields `[]`.
pub fn load_json_seed_rows_from(path: &Path) -> Vec<PriceInput> {
    match std::fs::read_to_string(path) {
        Ok(t) => seed_rows_from_str(&t),
        Err(_) => {
            tracing::warn!("Could not read pricing seed {} -- skipping seed", path.display());
            vec![]
        }
    }
}

/// The raw `/api/pricing/models` array: the embedded file's models, else the
/// built-in default four. Always succeeds.
pub fn reference_models() -> Value {
    reference_models_from(EMBEDDED_PRICING_MODELS)
}

pub fn reference_models_from(text: &str) -> Value {
    let parsed: Option<Vec<Value>> = serde_json::from_str::<Value>(text).ok().and_then(|d| {
        let m = match d {
            Value::Object(mut o) => o.remove("models")?,
            other => other,
        };
        match m {
            Value::Array(a) if !a.is_empty() => Some(a),
            _ => None,
        }
    });
    match parsed {
        Some(a) => Value::Array(a),
        None => json!([
            {"id": "claude-sonnet", "label": "Claude Sonnet", "input_per_mtok": 3.0, "output_per_mtok": 15.0, "fetched_at": null},
            {"id": "claude-opus", "label": "Claude Opus", "input_per_mtok": 5.0, "output_per_mtok": 25.0, "fetched_at": null},
            {"id": "claude-haiku", "label": "Claude Haiku", "input_per_mtok": 1.0, "output_per_mtok": 5.0, "fetched_at": null},
            {"id": "fable", "label": "Fable", "input_per_mtok": 10.0, "output_per_mtok": 50.0, "fetched_at": null},
        ]),
    }
}

/// `None` (unknown) and `0.0` (free) are different facts.
fn same_price(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

struct Inner {
    conn: Connection,
    /// Distinct model ids, cached for prefix resolution; invalidated on write.
    models_cache: Option<Vec<String>>,
}

/// Outcome of one refresh attempt (the `refresh` object of the route).
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshResult {
    pub ok: bool,
    pub source: String,
    pub at: String,
    pub models_seen: usize,
    pub rows_written: usize,
    pub error: Option<String>,
}

impl RefreshResult {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok, "source": self.source, "at": self.at,
            "models_seen": self.models_seen, "rows_written": self.rows_written,
            "error": self.error,
        })
    }
}

pub struct PricingStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

pub const PRICING_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS model_prices (
  model TEXT NOT NULL,
  provider TEXT NOT NULL DEFAULT '',
  input_per_mtok REAL,
  output_per_mtok REAL,
  cache_read_per_mtok REAL,
  cache_write_per_mtok REAL,
  effective_from TEXT NOT NULL,
  source TEXT NOT NULL,
  PRIMARY KEY (model, effective_from)
);
CREATE INDEX IF NOT EXISTS idx_model_prices_model ON model_prices(model, effective_from);
CREATE INDEX IF NOT EXISTS idx_model_prices_source ON model_prices(source);

/* Bookkeeping only -- carries no prices. */
CREATE TABLE IF NOT EXISTS refresh_log (
  source TEXT PRIMARY KEY,
  last_attempt TEXT,
  last_success TEXT,
  models_seen INTEGER,
  rows_written INTEGER,
  last_error TEXT
);
";

impl PricingStore {
    /// Open (or create) `pricing.sqlite3` at `db_path`, WAL, exact Python schema.
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        if let Err(e) = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            tracing::warn!("Failed to set WAL mode on {}: {e}", db_path.display());
        }
        if let Err(e) = conn.execute_batch(PRICING_SCHEMA) {
            tracing::error!("Failed initialising pricing schema at {}: {e}", db_path.display());
        }
        Ok(PricingStore {
            path: db_path.to_path_buf(),
            inner: Mutex::new(Inner { conn, models_cache: None }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn known_models(inner: &mut Inner) -> Vec<String> {
        if let Some(c) = &inner.models_cache {
            return c.clone();
        }
        let list = inner
            .conn
            .prepare("SELECT DISTINCT model FROM model_prices")
            .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
            .unwrap_or_else(|e| {
                tracing::warn!("Failed listing priced models: {e}");
                vec![]
            });
        inner.models_cache = Some(list.clone());
        list
    }

    /// Exact id, else the LONGEST stored id that is a prefix of `model`.
    fn resolve_model(inner: &mut Inner, model: &str) -> Option<String> {
        if model.is_empty() {
            return None;
        }
        let known = Self::known_models(inner);
        if known.iter().any(|k| k == model) {
            return Some(model.to_string());
        }
        let mut best: Option<&String> = None;
        for c in &known {
            if !c.is_empty() && model.starts_with(c.as_str()) && best.is_none_or(|b| c.len() > b.len()) {
                best = Some(c);
            }
        }
        best.cloned()
    }

    /// The price in effect for `model` at `at_iso`: the row with the greatest
    /// `effective_from <= at_iso`, else None.
    pub fn price_for(&self, model: &str, at_iso: &str) -> Option<PriceRow> {
        if model.is_empty() || at_iso.is_empty() {
            return None;
        }
        let mut g = lock(&self.inner);
        let key = Self::resolve_model(&mut g, model)?;
        let sql = format!(
            "SELECT {ROW_COLS} FROM model_prices WHERE model = ?1 AND effective_from <= ?2 \
             ORDER BY effective_from DESC LIMIT 1"
        );
        match g.conn.query_row(&sql, params![key, at_iso], PriceRow::from_row) {
            Ok(r) => Some(r),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                tracing::warn!("Price lookup failed for {model} @ {at_iso}: {e}");
                None
            }
        }
    }

    /// Newest price on file regardless of date (backfill ONLY).
    pub fn latest_price(&self, model: &str) -> Option<PriceRow> {
        self.price_for(model, FUTURE)
    }

    /// Current effective price per model (newest row each), for the UI.
    pub fn latest_prices(&self) -> Vec<PriceRow> {
        let g = lock(&self.inner);
        let sql = "SELECT mp.model, mp.provider, mp.input_per_mtok, mp.output_per_mtok, \
                   mp.cache_read_per_mtok, mp.cache_write_per_mtok, mp.effective_from, mp.source \
                   FROM model_prices mp \
                   WHERE mp.effective_from = (SELECT MAX(effective_from) FROM model_prices p2 WHERE p2.model = mp.model) \
                   ORDER BY mp.model";
        g.conn
            .prepare(sql)
            .and_then(|mut st| st.query_map([], PriceRow::from_row)?.collect::<Result<Vec<_>, _>>())
            .unwrap_or_else(|e| {
                tracing::warn!("Failed reading latest prices: {e}");
                vec![]
            })
    }

    /// Every snapshot for `model`, oldest first.
    pub fn price_history(&self, model: &str) -> Vec<PriceRow> {
        let g = lock(&self.inner);
        let sql = format!("SELECT {ROW_COLS} FROM model_prices WHERE model = ?1 ORDER BY effective_from");
        g.conn
            .prepare(&sql)
            .and_then(|mut st| st.query_map([model], PriceRow::from_row)?.collect::<Result<Vec<_>, _>>())
            .unwrap_or_else(|e| {
                tracing::warn!("Failed reading price history for {model}: {e}");
                vec![]
            })
    }

    pub fn count_rows(&self) -> usize {
        let g = lock(&self.inner);
        g.conn
            .query_row("SELECT COUNT(*) FROM model_prices", [], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
            .unwrap_or(0)
    }

    /// ISO timestamp of the last SUCCESSFUL refresh for `source`.
    pub fn last_refresh(&self, source: &str) -> Option<String> {
        let g = lock(&self.inner);
        g.conn
            .query_row("SELECT last_success FROM refresh_log WHERE source = ?1", [source], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// `{source: {last_attempt, last_success, models_seen, rows_written, last_error}}`.
    pub fn refresh_log(&self) -> Value {
        let g = lock(&self.inner);
        let mut out = serde_json::Map::new();
        let res = g
            .conn
            .prepare("SELECT source, last_attempt, last_success, models_seen, rows_written, last_error FROM refresh_log")
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        json!({
                            "last_attempt": r.get::<_, Option<String>>(1)?,
                            "last_success": r.get::<_, Option<String>>(2)?,
                            "models_seen": r.get::<_, Option<i64>>(3)?,
                            "rows_written": r.get::<_, Option<i64>>(4)?,
                            "last_error": r.get::<_, Option<String>>(5)?,
                        }),
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()
            });
        match res {
            Ok(rows) => {
                for (k, v) in rows {
                    out.insert(k, v);
                }
            }
            Err(e) => tracing::warn!("Failed reading refresh log: {e}"),
        }
        Value::Object(out)
    }

    fn latest_row_exact(conn: &Connection, model: &str) -> Option<[Option<f64>; 4]> {
        conn.query_row(
            "SELECT input_per_mtok, output_per_mtok, cache_read_per_mtok, cache_write_per_mtok \
             FROM model_prices WHERE model = ?1 ORDER BY effective_from DESC LIMIT 1",
            [model],
            |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
        )
        .ok()
    }

    /// Append rows for the models whose price actually CHANGED (change-only,
    /// INSERT OR IGNORE, never UPDATE). Returns rows written.
    pub fn record_snapshot(&self, rows: &[PriceInput], source: &str, now_iso_opt: Option<&str>) -> usize {
        if rows.is_empty() {
            return 0;
        }
        let stamp = now_iso_opt.map(str::to_string).unwrap_or_else(now_iso);
        let mut g = lock(&self.inner);
        let mut to_insert: Vec<(&PriceInput, String)> = Vec::new();
        for row in rows {
            let model = row.model.trim().to_string();
            if model.is_empty() {
                continue;
            }
            let values = row.values();
            if let Some(cur) = Self::latest_row_exact(&g.conn, &model) {
                if cur.iter().zip(values.iter()).all(|(a, b)| same_price(*a, *b)) {
                    continue;
                }
            }
            to_insert.push((row, model));
        }
        if to_insert.is_empty() {
            return 0;
        }
        let result = (|| -> rusqlite::Result<usize> {
            let tx = g.conn.transaction()?;
            let mut written = 0;
            {
                let mut st = tx.prepare(
                    "INSERT OR IGNORE INTO model_prices \
                     (model, provider, input_per_mtok, output_per_mtok, cache_read_per_mtok, \
                      cache_write_per_mtok, effective_from, source) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                )?;
                for (row, model) in &to_insert {
                    written += st.execute(params![
                        model,
                        row.provider,
                        row.input_per_mtok,
                        row.output_per_mtok,
                        row.cache_read_per_mtok,
                        row.cache_write_per_mtok,
                        stamp,
                        source
                    ])?;
                }
            }
            tx.commit()?;
            Ok(written)
        })();
        match result {
            Ok(n) => {
                g.models_cache = None;
                n
            }
            Err(e) => {
                tracing::warn!("Failed appending {} price snapshot(s): {e}", to_insert.len());
                0
            }
        }
    }

    /// Seeds are EPOCH-effective and idempotent.
    pub fn seed(&self, rows: &[PriceInput], source: &str) -> usize {
        self.record_snapshot(rows, source, Some(EPOCH))
    }

    /// Record a refresh attempt (bookkeeping only; no prices involved).
    pub fn mark_refresh(
        &self,
        source: &str,
        at_iso: &str,
        ok: bool,
        models_seen: usize,
        rows_written: usize,
        error: Option<&str>,
    ) {
        let g = lock(&self.inner);
        let res = g.conn.execute(
            "INSERT INTO refresh_log (source, last_attempt, last_success, models_seen, rows_written, last_error) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(source) DO UPDATE SET \
               last_attempt = excluded.last_attempt, \
               last_success = COALESCE(excluded.last_success, refresh_log.last_success), \
               models_seen = excluded.models_seen, \
               rows_written = excluded.rows_written, \
               last_error = excluded.last_error",
            params![
                source,
                at_iso,
                if ok { Some(at_iso) } else { None },
                models_seen as i64,
                rows_written as i64,
                error
            ],
        );
        if let Err(e) = res {
            tracing::warn!("Failed recording refresh for {source}: {e}");
        }
    }

    /// Apply the outcome of one OpenRouter fetch. The network half is separate
    /// (see `fetch_openrouter`) so this is the seam tests drive with a payload.
    /// Best-effort by contract: never raises and never mutates history on
    /// failure.
    pub fn apply_openrouter_fetch(&self, fetched: Result<Value, String>, stamp: &str) -> RefreshResult {
        let fail = |this: &Self, msg: String| {
            this.mark_refresh(SOURCE_OPENROUTER, stamp, false, 0, 0, Some(&msg));
            RefreshResult {
                ok: false,
                source: SOURCE_OPENROUTER.into(),
                at: stamp.into(),
                models_seen: 0,
                rows_written: 0,
                error: Some(msg),
            }
        };
        let payload = match fetched {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("OpenRouter pricing refresh failed: {e}");
                return fail(self, e.chars().take(400).collect());
            }
        };
        let rows = parse_openrouter_models(&payload);
        if rows.is_empty() {
            let msg = "OpenRouter response carried no usable pricing".to_string();
            tracing::warn!("{msg} -- nothing recorded");
            return fail(self, msg);
        }
        let written = self.record_snapshot(&rows, SOURCE_OPENROUTER, Some(stamp));
        self.mark_refresh(SOURCE_OPENROUTER, stamp, true, rows.len(), written, None);
        tracing::info!(
            "OpenRouter pricing refresh: {} model(s) seen, {} price change(s) recorded",
            rows.len(),
            written
        );
        RefreshResult {
            ok: true,
            source: SOURCE_OPENROUTER.into(),
            at: stamp.into(),
            models_seen: rows.len(),
            rows_written: written,
            error: None,
        }
    }

    /// True when the last successful refresh is older than the cadence. An
    /// unparsable stored timestamp is "due" (refresh, do not wedge).
    pub fn refresh_due(&self, source: &str, now: Option<DateTime<Utc>>) -> bool {
        self.refresh_due_with(source, now, refresh_hours())
    }

    pub fn refresh_due_with(&self, source: &str, now: Option<DateTime<Utc>>, hours: f64) -> bool {
        let Some(last) = self.last_refresh(source) else { return true };
        let Some(parsed) = parse_iso(&last) else {
            tracing::warn!("Unparsable last_refresh {last:?} for {source} -- refreshing");
            return true;
        };
        let reference = now.unwrap_or_else(Utc::now);
        let age_hours = (reference - parsed).num_milliseconds() as f64 / 3_600_000.0;
        age_hours >= hours
    }

    /// ISO timestamp of the next scheduled refresh, or None if due now.
    pub fn next_refresh(&self, source: &str) -> Option<String> {
        self.next_refresh_with(source, refresh_hours())
    }

    pub fn next_refresh_with(&self, source: &str, hours: f64) -> Option<String> {
        let last = self.last_refresh(source)?;
        let parsed = parse_iso(&last)?;
        let micros = (hours * 3_600_000_000.0) as i64;
        Some(iso(parsed + chrono::Duration::microseconds(micros)))
    }
}

/// Blocking-free network half of the poll: GET OpenRouter's public models list.
/// Auth is OPTIONAL (the endpoint is public).
pub async fn fetch_openrouter(url: &str, key: Option<&str>) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(OPENROUTER_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.get(url).header("Accept", "application/json");
    if let Some(k) = key.filter(|k| !k.is_empty()) {
        req = req.header("Authorization", format!("Bearer {k}"));
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP Error {}", status.as_u16()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// Dependencies of the pricing routes. `key` supplies the OPTIONAL OpenRouter
/// key (Python: `settings_store.resolve_openrouter_key()`); `url` is
/// overridable for tests.
pub struct PricingApi {
    pub store: Arc<PricingStore>,
    pub key: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub url: String,
}

impl PricingApi {
    pub fn new(store: Arc<PricingStore>) -> Self {
        PricingApi { store, key: Arc::new(|| None), url: OPENROUTER_MODELS_URL.to_string() }
    }

    pub fn with_key(mut self, key: Arc<dyn Fn() -> Option<String> + Send + Sync>) -> Self {
        self.key = key;
        self
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// Poll OpenRouter now (network off the store lock, DB write on a
    /// blocking thread).
    pub async fn refresh_now(&self) -> RefreshResult {
        let key = (self.key)();
        let fetched = fetch_openrouter(&self.url, key.as_deref()).await;
        let store = self.store.clone();
        let stamp = now_iso();
        let s2 = stamp.clone();
        match tokio::task::spawn_blocking(move || store.apply_openrouter_fetch(fetched, &s2)).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Manual pricing refresh failed: {e}");
                RefreshResult {
                    ok: false,
                    source: SOURCE_OPENROUTER.into(),
                    at: stamp,
                    models_seen: 0,
                    rows_written: 0,
                    error: Some("refresh failed".into()),
                }
            }
        }
    }

    /// The `GET /api/pricing` payload.
    pub fn payload(&self) -> Value {
        json!({
            "models": self.store.latest_prices(),
            "last_refresh": {
                "openrouter": self.store.last_refresh(SOURCE_OPENROUTER),
                "json": self.store.last_refresh(SOURCE_JSON),
            },
            "next_refresh": self.store.next_refresh(SOURCE_OPENROUTER),
            "refresh_hours": refresh_hours(),
        })
    }
}

/// Background poll: wakes every `PRICING_LOOP_TICK`, polls only when due.
/// Best-effort: never panics the task; cancellation is by dropping/aborting.
pub async fn refresh_loop(api: Arc<PricingApi>) {
    refresh_loop_with(api, PRICING_LOOP_TICK).await
}

pub async fn refresh_loop_with(api: Arc<PricingApi>, tick: Duration) {
    loop {
        let store = api.store.clone();
        let due = tokio::task::spawn_blocking(move || store.refresh_due(SOURCE_OPENROUTER, None))
            .await
            .unwrap_or(false);
        if due {
            api.refresh_now().await;
        }
        tokio::time::sleep(tick).await;
    }
}

async fn get_pricing_models() -> Response {
    Json(reference_models()).into_response()
}

async fn get_pricing(State(api): State<Arc<PricingApi>>) -> Response {
    let api2 = api.clone();
    match tokio::task::spawn_blocking(move || api2.payload()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            tracing::error!("Failed building pricing payload: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"reachable": false}))).into_response()
        }
    }
}

async fn post_pricing_refresh(State(api): State<Arc<PricingApi>>) -> Response {
    let result = api.refresh_now().await;
    let mut payload = serde_json::Map::new();
    payload.insert("refresh".into(), result.to_json());
    let api2 = api.clone();
    match tokio::task::spawn_blocking(move || api2.payload()).await {
        Ok(Value::Object(o)) => payload.extend(o),
        _ => tracing::error!("Failed building pricing payload after refresh"),
    }
    Json(Value::Object(payload)).into_response()
}

/// `GET /api/pricing/models`, `GET /api/pricing`, `POST /api/pricing/refresh`.
pub fn router<S>(api: Arc<PricingApi>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/pricing/models", get(get_pricing_models))
        .route("/api/pricing", get(get_pricing))
        .route("/api/pricing/refresh", post(post_pricing_refresh))
        .with_state(api)
}

// ---------------------------------------------------------------------------
// Importer (read-only copy from the Python data dir)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported,
    SkippedMissingSource,
    SkippedDestinationExists,
}

/// Copy ONE SQLite database from `src` to `dst` without ever writing to
/// `src`: the source is opened read-only and `VACUUM INTO` writes a fresh,
/// consistent file (WAL content included). A destination that already exists
/// is never overwritten.
pub fn copy_sqlite_readonly(src: &Path, dst: &Path) -> Result<ImportOutcome, StoreError> {
    if !src.is_file() {
        return Ok(ImportOutcome::SkippedMissingSource);
    }
    if dst.exists() {
        return Ok(ImportOutcome::SkippedDestinationExists);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    // VACUUM INTO takes a string literal path; escape quotes.
    let target = dst.to_string_lossy().replace('\'', "''");
    let res = conn.execute_batch(&format!("VACUUM INTO '{target}'"));
    drop(conn);
    if let Err(e) = res {
        let _ = std::fs::remove_file(dst);
        return Err(e.into());
    }
    Ok(ImportOutcome::Imported)
}

/// Import `pricing.sqlite3` from the Python data dir.
pub fn import_pricing_from_python_data_dir(src: &Path, dst: &Path) -> Result<ImportOutcome, StoreError> {
    copy_sqlite_readonly(&src.join("pricing.sqlite3"), &dst.join("pricing.sqlite3"))
}

// ---------------------------------------------------------------------------
// Tests (mirror web/tests/test_pricing_store.py)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
