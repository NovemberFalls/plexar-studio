//! Persistent per-session token/cost tracking (port of `web/usage_tracker.py`).
//!
//! WIRING (one line, in whatever builds the main router; `S` is the app state):
//!
//! ```ignore
//! let usage_api = std::sync::Arc::new(crate::usage::UsageApi::new(tracker.clone())
//!     .with_names(std::sync::Arc::new(move |tid| live_session_name(tid))));
//! let app = app.merge(crate::usage::router(usage_api));
//! ```
//!
//! `tracker` is `Arc<UsageTracker>` from `UsageTracker::open(path, Some(pricing_store))`.
//! `GET /api/terminals/{id}/usage` belongs to the terminals module; it calls
//! `UsageTracker::session_summary`.
//!
//! Claude Code JSONL is ingested into SQLite so history survives transcript
//! deletion. Cost is FROZEN at ingest with the price in effect at the event's
//! timestamp; every report SUMs the stored `cost_usd` and never recomputes from
//! current prices. The schema is the EXACT Python schema (`contract/storage.md`
//! s2.1) so `usage.sqlite3` imports unchanged.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use indexmap::IndexMap;
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Map, Value};

use crate::m3_support::{iso, lock, now_iso, prefix_chars, round4, round_to, StoreError};
use crate::pricing::{
    self, ImportOutcome, PriceInput, PriceRow, PricingStore, SOURCE_DEFAULT, SOURCE_JSON,
};

pub const SUMMARY_WINDOWS: [&str; 4] = ["session", "24h", "7d", "lifetime"];
pub const RANGE_KEYS: [&str; 4] = ["24h", "7d", "30d", "all"];

/// Appended to a date prefix to form the exclusive upper bound of a ts range.
const PREFIX_END: char = '\u{10FFFF}';

pub const PRICE_SOURCE_EXACT: &str = "exact";
pub const PRICE_SOURCE_BACKFILL: &str = "backfill";
pub const PRICE_SOURCE_UNPRICED: &str = "unpriced";

const CACHE_WRITE_MULT: f64 = 1.25;
const CACHE_READ_MULT: f64 = 0.1;

/// Anthropic family list prices, USD per 1M tokens (`usage_tracker.PRICING`).
/// The single source for the `default` seed rows.
pub const PRICING: [(&str, f64, f64); 5] = [
    ("claude-fable-5", 10.0, 50.0),
    ("claude-mythos", 10.0, 50.0),
    ("claude-opus", 5.0, 25.0),
    ("claude-sonnet", 3.0, 15.0),
    ("claude-haiku", 1.0, 5.0),
];

/// `[repr]` of a str slice the way Python prints `list(tuple_of_str)`.
pub fn py_list_repr(items: &[&str]) -> String {
    let inner: Vec<String> = items.iter().map(|s| format!("'{s}'")).collect();
    format!("[{}]", inner.join(", "))
}

// ---------------------------------------------------------------------------
// Cost math
// ---------------------------------------------------------------------------

/// Cost in USD from a specific price snapshot. `None` price -> 0.0 (never
/// invent a rate). A None cache rate is DERIVED from input (write 1.25x, read
/// 0.1x); a cache rate of 0.0 is a real "free" and is used as-is.
pub fn cost_from_price(price: Option<&PriceRow>, input: i64, output: i64, cache_write: i64, cache_read: i64) -> f64 {
    let Some(p) = price else { return 0.0 };
    let in_price = p.input_per_mtok.unwrap_or(0.0);
    let out_price = p.output_per_mtok.unwrap_or(0.0);
    let write_price = p.cache_write_per_mtok.unwrap_or(in_price * CACHE_WRITE_MULT);
    let read_price = p.cache_read_per_mtok.unwrap_or(in_price * CACHE_READ_MULT);
    let total = input as f64 * in_price
        + output as f64 * out_price
        + cache_write as f64 * write_price
        + cache_read as f64 * read_price;
    total / 1_000_000.0
}

/// The in-module PRICING table as price-store snapshot rows.
pub fn pricing_table_seed_rows() -> Vec<PriceInput> {
    PRICING
        .iter()
        .map(|(model, i, o)| PriceInput {
            model: (*model).into(),
            provider: "anthropic".into(),
            input_per_mtok: Some(*i),
            output_per_mtok: Some(*o),
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Classification helpers
// ---------------------------------------------------------------------------

/// Basename of `workdir` as the repo label; null/empty -> "unknown". Both
/// Windows (`C:\Code\foo`) and POSIX paths resolve regardless of host OS.
pub fn repo_from_workdir(workdir: Option<&str>) -> String {
    let Some(w) = workdir.filter(|w| !w.is_empty()) else { return "unknown".into() };
    let name = if w.contains('\\') {
        // PureWindowsPath(...).name: last non-empty component, but a bare
        // drive (`C:`) is an anchor, not a name.
        let parts: Vec<&str> = w.split(['\\', '/']).filter(|p| !p.is_empty() && *p != ".").collect();
        match parts.last() {
            Some(last) if parts.len() == 1 && last.ends_with(':') => "",
            Some(last) => last,
            None => "",
        }
    } else {
        w.split('/').rfind(|p| !p.is_empty() && *p != ".").unwrap_or("")
    };
    if name.is_empty() { "unknown".into() } else { name.to_string() }
}

const FAMILIES: [&str; 5] = ["opus", "sonnet", "haiku", "fable", "mythos"];

/// `('anthropic'|'openrouter', family)`. OpenRouter ids carry a "/" (native
/// Anthropic ids never do); anything else is anthropic, with the family from
/// a case-insensitive search (leftmost match wins, as the Python regex).
pub fn classify_anthropic_side(model: &str) -> (&'static str, String) {
    if model.contains('/') {
        return ("openrouter", model.to_string());
    }
    let lower = model.to_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for f in FAMILIES {
        if let Some(pos) = lower.find(f) {
            if best.is_none_or(|(p, _)| pos < p) {
                best = Some((pos, f));
            }
        }
    }
    let family = match best {
        Some((_, f)) => {
            let mut c = f.chars();
            c.next().map(|h| h.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
        None => "Other".to_string(),
    };
    ("anthropic", family)
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ApiRow {
    pub terminal_id: String,
    pub ts: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub workdir: Option<String>,
    pub cost_usd: Option<f64>,
    pub price_source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LocalRow {
    pub terminal_id: Option<String>,
    pub ts: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub workdir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ToolRow {
    pub terminal_id: String,
    pub ts: String,
    pub tool_name: String,
    pub workdir: Option<String>,
}

/// One usage_events row being inserted.
struct NewUsage {
    terminal_id: String,
    jsonl_path: String,
    uuid: String,
    ts: String,
    model: String,
    input: i64,
    output: i64,
    cw: i64,
    cr: i64,
    workdir: Option<String>,
    cost: f64,
    source: &'static str,
}

struct NewTool {
    uuid: String,
    block_index: i64,
    terminal_id: String,
    jsonl_path: String,
    ts: String,
    model: String,
    tool_name: String,
    workdir: Option<String>,
}

fn int_of(v: Option<&Value>) -> i64 {
    // Python `int(v or 0)`, 0 on failure.
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|f| f as i64).unwrap_or(0)),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

const USAGE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage_events (
  id INTEGER PRIMARY KEY,
  terminal_id TEXT NOT NULL,
  jsonl_path TEXT NOT NULL,
  message_uuid TEXT NOT NULL,
  ts TEXT NOT NULL,
  model TEXT NOT NULL,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  /* Cost is FROZEN here at ingest, priced with the rate that
     was in effect at `ts`. Reports SUM this column and never
     recompute from current prices, so a vendor price change
     cannot retroactively move a past report. NULL only ever
     means \"written by a build older than this column\" and is
     resolved once by _backfill_costs(). */
  cost_usd REAL,
  price_source TEXT,
  UNIQUE(jsonl_path, message_uuid)
);
CREATE INDEX IF NOT EXISTS idx_usage_terminal ON usage_events(terminal_id);
CREATE INDEX IF NOT EXISTS idx_usage_ts ON usage_events(ts);

CREATE TABLE IF NOT EXISTS local_runs (
  id INTEGER PRIMARY KEY,
  ts TEXT NOT NULL,
  terminal_id TEXT,
  workdir TEXT,
  provider_id TEXT NOT NULL,
  model TEXT,
  input_tokens INTEGER,
  output_tokens INTEGER,
  wall_ms REAL
);
CREATE INDEX IF NOT EXISTS idx_local_runs_terminal ON local_runs(terminal_id);
CREATE INDEX IF NOT EXISTS idx_local_runs_ts ON local_runs(ts);

/* One row per tool_use content block in an assistant message. The composite
   (uuid, block_index) key makes re-ingest idempotent. */
CREATE TABLE IF NOT EXISTS tool_events (
  uuid TEXT NOT NULL,
  block_index INTEGER NOT NULL,
  terminal_id TEXT NOT NULL,
  jsonl_path TEXT NOT NULL,
  ts TEXT NOT NULL,
  model TEXT NOT NULL DEFAULT '',
  tool_name TEXT NOT NULL DEFAULT 'unknown',
  workdir TEXT,
  PRIMARY KEY (uuid, block_index)
);
CREATE INDEX IF NOT EXISTS idx_tool_events_terminal ON tool_events(terminal_id);
CREATE INDEX IF NOT EXISTS idx_tool_events_ts ON tool_events(ts);
CREATE INDEX IF NOT EXISTS idx_tool_events_name ON tool_events(tool_name);
";

// ---------------------------------------------------------------------------
// The tracker
// ---------------------------------------------------------------------------

pub struct UsageTracker {
    db_path: PathBuf,
    conn: Mutex<Connection>,
    /// Per-file byte offsets for incremental ingest (in memory only, as in Python).
    offsets: Mutex<HashMap<String, u64>>,
    /// Powers the "session" window: usage since this tracker came up.
    started_at: String,
    pricing: Arc<PricingStore>,
}

impl UsageTracker {
    /// Open (or create) the usage DB and bind a price store to it. With
    /// `pricing == None` a SIBLING `pricing.sqlite3` is opened (so a test
    /// pointing at a temp dir never reads the real price history).
    pub fn open(db_path: &Path, pricing: Option<Arc<PricingStore>>) -> Result<Self, StoreError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pricing = match pricing {
            Some(p) => p,
            None => {
                let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
                Arc::new(PricingStore::open(&dir.join("pricing.sqlite3"))?)
            }
        };
        let conn = Connection::open(db_path)?;
        if let Err(e) = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            tracing::warn!("Failed to set WAL mode on {}: {e}", db_path.display());
        }
        let t = UsageTracker {
            db_path: db_path.to_path_buf(),
            conn: Mutex::new(conn),
            offsets: Mutex::new(HashMap::new()),
            started_at: now_iso(),
            pricing,
        };
        t.init_schema()?;
        t.seed_pricing();
        t.backfill_costs();
        Ok(t)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn pricing(&self) -> &Arc<PricingStore> {
        &self.pricing
    }

    pub fn started_at(&self) -> &str {
        &self.started_at
    }

    fn init_schema(&self) -> Result<(), StoreError> {
        let g = lock(&self.conn);
        g.execute_batch(USAGE_SCHEMA)?;
        // ALTER ... ADD COLUMN only, never a table rewrite: no row is lost.
        for (col, ty) in [("workdir", "TEXT"), ("cost_usd", "REAL"), ("price_source", "TEXT")] {
            migrate_add_column(&g, "usage_events", col, ty);
        }
        Ok(())
    }

    /// Ensure baseline price snapshots exist (EPOCH-effective, change-only).
    fn seed_pricing(&self) {
        let mut written = self.pricing.seed(&pricing::load_json_seed_rows(), SOURCE_JSON);
        written += self.pricing.seed(&pricing_table_seed_rows(), SOURCE_DEFAULT);
        if written > 0 {
            tracing::info!("Seeded {written} baseline model price snapshot(s)");
        }
    }

    /// `(cost_usd, price_source)` priced AS OF the event's own timestamp.
    fn cost_for_event(&self, model: &str, ts: &str, i: i64, o: i64, cw: i64, cr: i64) -> (f64, &'static str) {
        let at = if ts.is_empty() { now_iso() } else { ts.to_string() };
        match self.pricing.price_for(model, &at) {
            None => (0.0, PRICE_SOURCE_UNPRICED),
            Some(p) => (cost_from_price(Some(&p), i, o, cw, cr), PRICE_SOURCE_EXACT),
        }
    }

    /// One-time pass: price rows that predate cost-at-ingest, labelled
    /// `backfill` (never `exact`); no price on file -> `unpriced`, cost 0.
    pub fn backfill_costs(&self) -> usize {
        let rows: Vec<(i64, String, String, i64, i64, i64, i64)> = {
            let g = lock(&self.conn);
            let res = g
                .prepare(
                    "SELECT id, ts, model, input_tokens, output_tokens, cache_creation_tokens, \
                     cache_read_tokens FROM usage_events WHERE cost_usd IS NULL",
                )
                .and_then(|mut st| {
                    st.query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()
                });
            match res {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("Cost backfill: failed selecting unpriced rows: {e}");
                    return 0;
                }
            }
        };
        if rows.is_empty() {
            return 0;
        }
        let mut updates: Vec<(f64, &'static str, i64)> = Vec::with_capacity(rows.len());
        for (id, ts, model, i, o, cw, cr) in &rows {
            let mut price = None;
            if !ts.is_empty() {
                price = self.pricing.price_for(model, ts);
            }
            if price.is_none() {
                price = self.pricing.latest_price(model);
            }
            match price {
                None => updates.push((0.0, PRICE_SOURCE_UNPRICED, *id)),
                Some(p) => updates.push((cost_from_price(Some(&p), *i, *o, *cw, *cr), PRICE_SOURCE_BACKFILL, *id)),
            }
        }
        let mut g = lock(&self.conn);
        let res = (|| -> rusqlite::Result<()> {
            let tx = g.transaction()?;
            {
                let mut st = tx.prepare("UPDATE usage_events SET cost_usd = ?1, price_source = ?2 WHERE id = ?3")?;
                for (c, s, id) in &updates {
                    st.execute(params![c, s, id])?;
                }
            }
            tx.commit()
        })();
        match res {
            Ok(()) => {
                tracing::info!("Backfilled frozen cost onto {} pre-existing usage row(s)", updates.len());
                updates.len()
            }
            Err(e) => {
                tracing::warn!("Cost backfill: failed writing {} row(s): {e}", updates.len());
                0
            }
        }
    }

    // -- ingestion ----------------------------------------------------------

    /// Persist normalized Codex deltas, deduped by native session/event id.
    /// Reference API estimates are labelled `backfill`, never actual billing.
    /// SQL errors propagate so the caller can restore its pending queue.
    pub fn ingest_codex_events(
        &self,
        terminal_id: &str,
        _jsonl_path: &str,
        events: &[Value],
        workdir: Option<&str>,
    ) -> Result<usize, StoreError> {
        struct CodexRow {
            sid: String,
            uuid: String,
            ts: String,
            model: String,
            counts: [i64; 4],
            cost: f64,
            source: &'static str,
        }
        let mut rows = Vec::new();
        for ev in events {
            let Some(o) = ev.as_object() else { continue };
            let s = |k: &str| o.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
            let (Some(sid), Some(uuid), Some(ts), Some(model)) =
                (s("session_id"), s("uuid"), s("timestamp"), s("model"))
            else {
                continue;
            };
            if !uuid.starts_with(&format!("codex:{sid}:")) {
                continue;
            }
            let mut counts = [0i64; 4];
            let mut ok = true;
            for (i, k) in ["input_tokens", "output_tokens", "cache_creation_tokens", "cache_read_tokens"].iter().enumerate() {
                match o.get(*k) {
                    Some(Value::Number(n)) if n.is_i64() || n.is_u64() => match n.as_i64() {
                        Some(v) if v >= 0 => counts[i] = v,
                        _ => ok = false,
                    },
                    _ => ok = false,
                }
            }
            if !ok {
                continue;
            }
            let est = o.get("estimated_cost_usd").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0);
            rows.push(CodexRow {
                sid,
                uuid,
                ts,
                model,
                counts,
                cost: est.unwrap_or(0.0),
                source: if est.is_some() { PRICE_SOURCE_BACKFILL } else { PRICE_SOURCE_UNPRICED },
            });
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let mut g = lock(&self.conn);
        let tx = g.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare(
                "INSERT OR IGNORE INTO usage_events \
                 (terminal_id,jsonl_path,message_uuid,ts,model,input_tokens,output_tokens,\
                  cache_creation_tokens,cache_read_tokens,workdir,cost_usd,price_source) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?;
            for r in &rows {
                n += st.execute(params![
                    terminal_id,
                    format!("codex://{}", r.sid),
                    r.uuid,
                    r.ts,
                    r.model,
                    r.counts[0],
                    r.counts[1],
                    r.counts[2],
                    r.counts[3],
                    workdir,
                    r.cost,
                    r.source
                ])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Persist Antigravity (`agy`) per-turn usage events with `agy://{conv_id}`
    /// provenance and idempotent `agy:{conv_id}:{step_index}` deduplication.
    pub fn ingest_antigravity_events(
        &self,
        terminal_id: &str,
        _jsonl_path: &str,
        events: &[Value],
        workdir: Option<&str>,
    ) -> Result<usize, StoreError> {
        struct AgyRow {
            sid: String,
            uuid: String,
            ts: String,
            model: String,
            counts: [i64; 4],
            cost: f64,
            source: &'static str,
        }
        let mut rows = Vec::new();
        for ev in events {
            let Some(o) = ev.as_object() else { continue };
            let s = |k: &str| o.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
            let (Some(sid), Some(uuid), Some(ts), Some(model)) =
                (s("session_id"), s("uuid"), s("timestamp"), s("model"))
            else {
                continue;
            };
            if !uuid.starts_with(&format!("agy:{sid}:")) {
                continue;
            }
            let mut counts = [0i64; 4];
            let mut ok = true;
            for (i, k) in ["input_tokens", "output_tokens", "cache_creation_tokens", "cache_read_tokens"].iter().enumerate() {
                match o.get(*k) {
                    Some(Value::Number(n)) if n.is_i64() || n.is_u64() => match n.as_i64() {
                        Some(v) if v >= 0 => counts[i] = v,
                        _ => ok = false,
                    },
                    _ => ok = false,
                }
            }
            if !ok {
                continue;
            }
            let est = o.get("estimated_cost_usd").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0);
            rows.push(AgyRow {
                sid,
                uuid,
                ts,
                model,
                counts,
                cost: est.unwrap_or(0.0),
                source: if est.is_some() { PRICE_SOURCE_BACKFILL } else { PRICE_SOURCE_UNPRICED },
            });
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let mut g = lock(&self.conn);
        let tx = g.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare(
                "INSERT OR IGNORE INTO usage_events \
                 (terminal_id,jsonl_path,message_uuid,ts,model,input_tokens,output_tokens,\
                  cache_creation_tokens,cache_read_tokens,workdir,cost_usd,price_source) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?;
            for r in &rows {
                n += st.execute(params![
                    terminal_id,
                    format!("agy://{}", r.sid),
                    r.uuid,
                    r.ts,
                    r.model,
                    r.counts[0],
                    r.counts[1],
                    r.counts[2],
                    r.counts[3],
                    workdir,
                    r.cost,
                    r.source
                ])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// One row recording a completed local-provider run. Best-effort: NEVER
    /// fails into the request path. Token counts are stored as observed
    /// (None when upstream reported none, never fabricated 0).
    #[allow(clippy::too_many_arguments)]
    pub fn record_local_run(
        &self,
        terminal_id: Option<&str>,
        provider_id: &str,
        model: Option<&str>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        wall_ms: Option<f64>,
        workdir: Option<&str>,
    ) {
        let ts = now_iso();
        let g = lock(&self.conn);
        if let Err(e) = g.execute(
            "INSERT INTO local_runs (ts, terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![ts, terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms],
        ) {
            tracing::error!("Failed recording local run for provider={provider_id} terminal={terminal_id:?}: {e}");
        }
    }

    /// Parse Claude Code JSONL: one usage_events row per assistant message with
    /// a usage block AND one tool_events row per `tool_use` block, independently.
    /// Offsets are tracked in memory (a shrunk file is re-read; INSERT OR
    /// IGNORE dedupes). Returns the number of new USAGE rows. Never fails on
    /// malformed lines.
    ///
    /// Deliberate difference from Python: a trailing partial line (no final
    /// newline) that does not yet parse is NOT consumed, so a half-written
    /// record is read on the next call instead of being silently lost.
    pub fn ingest_jsonl(&self, terminal_id: &str, jsonl_path: &str, workdir: Option<&str>) -> usize {
        let key = jsonl_path.to_string();
        let Ok(meta) = std::fs::metadata(jsonl_path) else { return 0 };
        let current = meta.len();
        let mut prev = lock(&self.offsets).get(&key).copied().unwrap_or(0);
        if current < prev {
            prev = 0; // shrank/rotated: full re-read
        }
        if current == prev {
            return 0;
        }
        let buf = match (|| -> std::io::Result<Vec<u8>> {
            let mut f = std::fs::File::open(jsonl_path)?;
            f.seek(SeekFrom::Start(prev))?;
            let mut b = Vec::new();
            f.read_to_end(&mut b)?;
            Ok(b)
        })() {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("Failed reading JSONL {jsonl_path}: {e}");
                return 0;
            }
        };

        // Split off an unterminated tail that does not parse yet.
        let mut consumed = buf.len();
        if buf.last() != Some(&b'\n') {
            let tail_start = buf.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
            let tail = String::from_utf8_lossy(&buf[tail_start..]);
            if serde_json::from_str::<Value>(tail.trim()).is_err() && !tail.trim().is_empty() {
                consumed = tail_start;
            }
        }
        let data = String::from_utf8_lossy(&buf[..consumed]).into_owned();

        let mut usage_rows: Vec<NewUsage> = Vec::new();
        let mut tool_rows: Vec<NewTool> = Vec::new();
        for line in data.split('\n') {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (u, t) = self.parse_line(terminal_id, &key, line, workdir);
            usage_rows.extend(u);
            tool_rows.extend(t);
        }

        let mut inserted = 0;
        let mut g = lock(&self.conn);
        if !usage_rows.is_empty() {
            let res = (|| -> rusqlite::Result<usize> {
                let tx = g.transaction()?;
                let mut n = 0;
                {
                    let mut st = tx.prepare(
                        "INSERT OR IGNORE INTO usage_events \
                         (terminal_id, jsonl_path, message_uuid, ts, model, input_tokens, output_tokens, \
                          cache_creation_tokens, cache_read_tokens, workdir, cost_usd, price_source) \
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    )?;
                    for r in &usage_rows {
                        n += st.execute(params![
                            r.terminal_id, r.jsonl_path, r.uuid, r.ts, r.model, r.input, r.output, r.cw, r.cr,
                            r.workdir, r.cost, r.source
                        ])?;
                    }
                }
                tx.commit()?;
                Ok(n)
            })();
            match res {
                Ok(n) => inserted = n,
                Err(e) => tracing::warn!("Failed inserting usage rows for {terminal_id}: {e}"),
            }
        }
        if !tool_rows.is_empty() {
            let res = (|| -> rusqlite::Result<()> {
                let tx = g.transaction()?;
                {
                    let mut st = tx.prepare(
                        "INSERT OR IGNORE INTO tool_events \
                         (uuid, block_index, terminal_id, jsonl_path, ts, model, tool_name, workdir) \
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    )?;
                    for r in &tool_rows {
                        st.execute(params![
                            r.uuid, r.block_index, r.terminal_id, r.jsonl_path, r.ts, r.model, r.tool_name, r.workdir
                        ])?;
                    }
                }
                tx.commit()
            })();
            if let Err(e) = res {
                tracing::warn!("Failed inserting tool rows for {terminal_id}: {e}");
            }
        }
        drop(g);

        lock(&self.offsets).insert(key, prev + consumed as u64);
        inserted
    }

    /// Parse one JSONL line into `(usage_row, tool_rows)`. The two outputs are
    /// produced INDEPENDENTLY: neither may short-circuit the other.
    fn parse_line(
        &self,
        terminal_id: &str,
        jsonl_path: &str,
        line: &str,
        workdir: Option<&str>,
    ) -> (Option<NewUsage>, Vec<NewTool>) {
        let Ok(obj) = serde_json::from_str::<Value>(line) else { return (None, vec![]) };
        let Some(obj) = obj.as_object() else { return (None, vec![]) };
        if obj.get("type").and_then(Value::as_str) != Some("assistant") {
            return (None, vec![]);
        }
        let uuid = match obj.get("uuid") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => return (None, vec![]),
        };
        let Some(msg) = obj.get("message").and_then(Value::as_object) else { return (None, vec![]) };
        let model = msg.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        let ts = obj.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string();

        let usage_row = msg.get("usage").and_then(Value::as_object).map(|u| {
            let (i, o, cw, cr) = (
                int_of(u.get("input_tokens")),
                int_of(u.get("output_tokens")),
                int_of(u.get("cache_creation_input_tokens")),
                int_of(u.get("cache_read_input_tokens")),
            );
            let (cost, source) = self.cost_for_event(&model, &ts, i, o, cw, cr);
            NewUsage {
                terminal_id: terminal_id.to_string(),
                jsonl_path: jsonl_path.to_string(),
                uuid: uuid.clone(),
                ts: ts.clone(),
                model: model.clone(),
                input: i,
                output: o,
                cw,
                cr,
                workdir: workdir.map(str::to_string),
                cost,
                source,
            }
        });

        let mut tools = Vec::new();
        if let Some(content) = msg.get("content").and_then(Value::as_array) {
            for (idx, block) in content.iter().enumerate() {
                let Some(b) = block.as_object() else { continue };
                if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let name = match b.get("name") {
                    Some(Value::String(s)) => s.trim().to_string(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string().trim().to_string(),
                };
                tools.push(NewTool {
                    uuid: uuid.clone(),
                    block_index: idx as i64,
                    terminal_id: terminal_id.to_string(),
                    jsonl_path: jsonl_path.to_string(),
                    ts: ts.clone(),
                    model: model.clone(),
                    tool_name: if name.is_empty() { "unknown".into() } else { name },
                    workdir: workdir.map(str::to_string),
                });
            }
        }
        (usage_row, tools)
    }

    // -- summaries ----------------------------------------------------------

    /// The MOST RECENT assistant turn for one terminal (context ring input):
    /// `{"ts","model","input_tokens","cache_read_tokens"}` or None.
    pub fn latest_turn(&self, terminal_id: &str) -> Option<Value> {
        let g = lock(&self.conn);
        g.query_row(
            "SELECT ts, model, input_tokens, cache_read_tokens FROM usage_events \
             WHERE terminal_id = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
            [terminal_id],
            |r| {
                Ok(json!({
                    "ts": r.get::<_, String>(0)?,
                    "model": r.get::<_, String>(1)?,
                    "input_tokens": r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    "cache_read_tokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                }))
            },
        )
        .ok()
    }

    pub fn session_summary(&self, terminal_id: &str) -> Value {
        let rows: Vec<(String, i64, i64, i64, i64, String, Option<f64>)> = {
            let g = lock(&self.conn);
            g.prepare(
                "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, ts, cost_usd \
                 FROM usage_events WHERE terminal_id = ?1",
            )
            .and_then(|mut st| {
                st.query_map([terminal_id], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        r.get::<_, Option<f64>>(6)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()
            })
            .unwrap_or_default()
        };
        let (mut inp, mut out, mut cc, mut cr) = (0i64, 0i64, 0i64, 0i64);
        let mut cost = 0.0;
        let mut models: Vec<String> = Vec::new();
        let mut last_ts: Option<String> = None;
        for (m, i, o, c1, c2, ts, c) in rows {
            inp += i;
            out += o;
            cc += c1;
            cr += c2;
            cost += c.unwrap_or(0.0);
            if !m.is_empty() && !models.contains(&m) {
                models.push(m);
            }
            if !ts.is_empty() && last_ts.as_ref().is_none_or(|l| ts > *l) {
                last_ts = Some(ts);
            }
        }
        json!({
            "terminal_id": terminal_id,
            "input_tokens": inp,
            "output_tokens": out,
            "cache_creation_tokens": cc,
            "cache_read_tokens": cr,
            "total_tokens": inp + out + cc + cr,
            "est_cost_usd": round4(cost),
            "models": models,
            "last_event_ts": last_ts,
        })
    }

    /// Daily rollup for `day` (YYYY-MM-DD; default = today, local date as in
    /// Python's `date.today()`). A RANGE on `ts`, so `idx_usage_ts` is used.
    pub fn daily_summary(&self, day: Option<&str>) -> Value {
        let day = day.map(str::to_string).unwrap_or_else(|| chrono::Local::now().date_naive().to_string());
        let upper = format!("{day}{PREFIX_END}");
        let rows: Vec<(String, String, i64, i64, i64, i64, Option<f64>)> = {
            let g = lock(&self.conn);
            g.prepare(
                "SELECT terminal_id, model, input_tokens, output_tokens, cache_creation_tokens, \
                 cache_read_tokens, cost_usd FROM usage_events WHERE ts >= ?1 AND ts < ?2",
            )
            .and_then(|mut st| {
                st.query_map(params![day, upper], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        r.get::<_, Option<f64>>(6)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()
            })
            .unwrap_or_default()
        };
        let (mut inp, mut out, mut cc, mut cr) = (0i64, 0i64, 0i64, 0i64);
        let mut cost = 0.0;
        let mut by_model: IndexMap<String, (f64, i64, i64)> = IndexMap::new();
        let mut by_terminal: IndexMap<String, f64> = IndexMap::new();
        for (tid, m, i, o, c1, c2, c) in rows {
            let rc = c.unwrap_or(0.0);
            inp += i;
            out += o;
            cc += c1;
            cr += c2;
            cost += rc;
            let e = by_model.entry(m).or_insert((0.0, 0, 0));
            e.0 += rc;
            e.1 += i;
            e.2 += o;
            *by_terminal.entry(tid).or_insert(0.0) += rc;
        }
        let mut bm = Map::new();
        for (m, (c, i, o)) in by_model {
            bm.insert(m, json!({"est_cost_usd": round4(c), "input_tokens": i, "output_tokens": o}));
        }
        let mut bt = Map::new();
        for (t, c) in by_terminal {
            bt.insert(t, json!(round4(c)));
        }
        json!({
            "day": day,
            "est_cost_usd": round4(cost),
            "input_tokens": inp,
            "output_tokens": out,
            "cache_creation_tokens": cc,
            "cache_read_tokens": cr,
            "by_model": bm,
            "by_terminal": bt,
        })
    }

    fn window_cutoff(&self, window: &str, now: DateTime<Utc>) -> Option<String> {
        match window {
            "session" => Some(self.started_at.clone()),
            "24h" => Some(iso(now - Duration::hours(24))),
            "7d" => Some(iso(now - Duration::days(7))),
            _ => None,
        }
    }

    /// Dashboard summary. An unknown window falls back to lifetime.
    pub fn summary(&self, window: &str) -> Value {
        self.summary_at(window, Utc::now())
    }

    pub fn summary_at(&self, window: &str, now: DateTime<Utc>) -> Value {
        let window = if SUMMARY_WINDOWS.contains(&window) { window } else { "lifetime" };
        let cutoff = self.window_cutoff(window, now);
        let rows: Vec<(String, i64, i64, i64, i64, Option<f64>)> = {
            let g = lock(&self.conn);
            let (sql, p): (&str, Vec<String>) = match &cutoff {
                None => (
                    "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd FROM usage_events",
                    vec![],
                ),
                Some(c) => (
                    "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd \
                     FROM usage_events WHERE ts >= ?1",
                    vec![c.clone()],
                ),
            };
            g.prepare(sql)
                .and_then(|mut st| {
                    st.query_map(params_from_iter(p.iter()), |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                            r.get::<_, Option<f64>>(5)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()
                })
                .unwrap_or_default()
        };
        let (mut prompt, mut completion) = (0i64, 0i64);
        let mut cost = 0.0;
        // model -> (runs, tokens, cost)
        let mut by_model: IndexMap<String, (i64, i64, f64)> = IndexMap::new();
        for (m, i, o, cw, cr, c) in &rows {
            let rc = c.unwrap_or(0.0);
            prompt += i;
            completion += o;
            cost += rc;
            let e = by_model.entry(m.clone()).or_insert((0, 0, 0.0));
            e.0 += 1;
            e.1 += i + o + cw + cr;
            e.2 += rc;
        }
        let mut list: Vec<(String, (i64, i64, f64))> = by_model.into_iter().collect();
        list.sort_by(|a, b| b.1 .1.cmp(&a.1 .1)); // tokens desc, stable
        let by_model_out: Vec<Value> = list
            .into_iter()
            .map(|(m, (runs, tokens, c))| json!({"model": m, "runs": runs, "tokens": tokens, "cost_usd": round4(c)}))
            .collect();
        json!({
            "window": window,
            "runs": rows.len(),
            "tokens": {"prompt": prompt, "completion": completion},
            "ttft_ms": {"p50": null, "p95": null},
            "wall_ms": {"p50": null, "p95": null},
            "errors_total": 0,
            "cost_usd": round4(cost),
            "by_model": by_model_out,
        })
    }

    /// Merged, provider-tagged per-model report (usage_events + local_runs).
    /// Errors on an unrecognised window so the route can 400.
    pub fn model_report(&self, window: &str) -> Result<Value, String> {
        self.model_report_at(window, Utc::now())
    }

    pub fn model_report_at(&self, window: &str, now: DateTime<Utc>) -> Result<Value, String> {
        if !SUMMARY_WINDOWS.contains(&window) {
            return Err(format!("window must be one of {}", py_list_repr(&SUMMARY_WINDOWS)));
        }
        let cutoff = self.window_cutoff(window, now);
        let (anthro, local) = {
            let g = lock(&self.conn);
            let where_ = if cutoff.is_some() { " WHERE ts >= ?1" } else { "" };
            let p: Vec<String> = cutoff.iter().cloned().collect();
            let anthro: Vec<(String, i64, i64, i64, i64, Option<String>, Option<f64>)> = g
                .prepare(&format!(
                    "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, workdir, cost_usd \
                     FROM usage_events{where_}"
                ))
                .and_then(|mut st| {
                    st.query_map(params_from_iter(p.iter()), |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<f64>>(6)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|e| e.to_string())?;
            let local: Vec<(String, Option<String>, Option<i64>, Option<i64>, Option<String>)> = g
                .prepare(&format!(
                    "SELECT provider_id, model, input_tokens, output_tokens, workdir FROM local_runs{where_}"
                ))
                .and_then(|mut st| {
                    st.query_map(params_from_iter(p.iter()), |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|e| e.to_string())?;
            (anthro, local)
        };

        struct Acc {
            model: String,
            provider: String,
            provider_id: Option<String>,
            family: String,
            runs: i64,
            input: i64,
            output: i64,
            tokens: i64,
            cost: Option<f64>,
            repo_runs: IndexMap<String, i64>,
            repo_tokens: IndexMap<String, i64>,
            has_real: bool,
        }
        let mut acc: IndexMap<(String, Option<String>, String), Acc> = IndexMap::new();

        for (model, i, o, cw, cr, workdir, cost) in &anthro {
            let (provider, family) = classify_anthropic_side(model);
            let e = acc.entry((provider.to_string(), None, model.clone())).or_insert_with(|| Acc {
                model: model.clone(),
                provider: provider.to_string(),
                provider_id: None,
                family,
                runs: 0,
                input: 0,
                output: 0,
                tokens: 0,
                cost: Some(0.0),
                repo_runs: IndexMap::new(),
                repo_tokens: IndexMap::new(),
                has_real: false,
            });
            e.runs += 1;
            e.input += i;
            e.output += o;
            let row_tokens = i + o + cw + cr;
            e.tokens += row_tokens;
            if row_tokens != 0 {
                e.has_real = true;
            }
            e.cost = Some(e.cost.unwrap_or(0.0) + cost.unwrap_or(0.0));
            let repo = repo_from_workdir(workdir.as_deref());
            *e.repo_runs.entry(repo.clone()).or_insert(0) += 1;
            *e.repo_tokens.entry(repo).or_insert(0) += row_tokens;
        }
        for (provider_id, model, i, o, workdir) in &local {
            let model_s = model.clone().unwrap_or_default();
            let e = acc
                .entry(("local".into(), Some(provider_id.clone()), model_s.clone()))
                .or_insert_with(|| Acc {
                    model: model_s.clone(),
                    provider: "local".into(),
                    provider_id: Some(provider_id.clone()),
                    family: if model_s.is_empty() { "Other".into() } else { model_s.clone() },
                    runs: 0,
                    input: 0,
                    output: 0,
                    tokens: 0,
                    cost: None,
                    repo_runs: IndexMap::new(),
                    repo_tokens: IndexMap::new(),
                    has_real: false,
                });
            e.runs += 1;
            let it = i.unwrap_or(0);
            let ot = o.unwrap_or(0);
            e.input += it;
            e.output += ot;
            let row_tokens = it + ot;
            e.tokens += row_tokens;
            if it != 0 || ot != 0 {
                e.has_real = true;
            }
            let repo = repo_from_workdir(workdir.as_deref());
            *e.repo_runs.entry(repo.clone()).or_insert(0) += 1;
            *e.repo_tokens.entry(repo).or_insert(0) += row_tokens;
        }

        let mut models: Vec<(Option<i64>, i64, Value)> = Vec::new();
        let (mut total_runs, mut total_tokens) = (0i64, 0i64);
        let mut any_real = false;
        let mut total_cost = 0.0;
        let mut any_cost = false;
        for e in acc.into_values() {
            let mut repos: Vec<(String, i64, i64)> = e
                .repo_runs
                .iter()
                .map(|(r, runs)| (r.clone(), *runs, e.repo_tokens[r]))
                .collect();
            repos.sort_by(|a, b| (b.2, b.1).cmp(&(a.2, a.1)));
            let repos_json: Vec<Value> = repos
                .into_iter()
                .map(|(r, runs, t)| json!({"repo": r, "runs": runs, "tokens": t}))
                .collect();
            let cost_usd = e.cost.map(|c| {
                let c = round4(c);
                total_cost += c;
                any_cost = true;
                c
            });
            let tokens_out = e.has_real.then_some(e.tokens);
            models.push((
                tokens_out,
                e.runs,
                json!({
                    "model": e.model,
                    "provider": e.provider,
                    "provider_id": e.provider_id,
                    "family": e.family,
                    "runs": e.runs,
                    "input_tokens": e.has_real.then_some(e.input),
                    "output_tokens": e.has_real.then_some(e.output),
                    "tokens": tokens_out,
                    "cost_usd": cost_usd,
                    "by_repo": repos_json,
                }),
            ));
            total_runs += e.runs;
            if e.has_real {
                total_tokens += e.tokens;
                any_real = true;
            }
        }
        // Biggest consumer first; null-token rows sort after real-token rows.
        models.sort_by(|a, b| (b.0.unwrap_or(-1), b.1).cmp(&(a.0.unwrap_or(-1), a.1)));
        Ok(json!({
            "window": window,
            "models": models.into_iter().map(|m| m.2).collect::<Vec<_>>(),
            "totals": {
                "runs": total_runs,
                "tokens": any_real.then_some(total_tokens),
                "cost_usd": any_cost.then(|| round4(total_cost)),
            },
        }))
    }

    // -- Reports page: one-shot range report --------------------------------

    fn range_span(range_key: &str) -> Option<Duration> {
        match range_key {
            "24h" => Some(Duration::hours(24)),
            "7d" => Some(Duration::days(7)),
            "30d" => Some(Duration::days(30)),
            _ => None,
        }
    }

    /// Usage/local/tool rows whose ts falls in `[start, end)`. The ONLY
    /// row-fetch path for range_report (current and prior period) and the
    /// spend guard, so they can never diverge in what they count.
    pub fn window_rows(
        &self,
        start: Option<&str>,
        end: Option<&str>,
    ) -> Result<(Vec<ApiRow>, Vec<LocalRow>, Vec<ToolRow>), StoreError> {
        let mut clauses = Vec::new();
        let mut p: Vec<String> = Vec::new();
        if let Some(s) = start {
            p.push(s.to_string());
            clauses.push(format!("ts >= ?{}", p.len()));
        }
        if let Some(e) = end {
            p.push(e.to_string());
            clauses.push(format!("ts < ?{}", p.len()));
        }
        let where_ = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
        let g = lock(&self.conn);
        let api = g
            .prepare(&format!(
                "SELECT terminal_id, ts, model, input_tokens, output_tokens, cache_creation_tokens, \
                 cache_read_tokens, workdir, cost_usd, price_source FROM usage_events{where_}"
            ))?
            .query_map(params_from_iter(p.iter()), |r| {
                Ok(ApiRow {
                    terminal_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    ts: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    model: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    cache_creation_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    cache_read_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                    workdir: r.get(7)?,
                    cost_usd: r.get(8)?,
                    price_source: r.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let local = g
            .prepare(&format!(
                "SELECT terminal_id, ts, provider_id, model, input_tokens, output_tokens, workdir FROM local_runs{where_}"
            ))?
            .query_map(params_from_iter(p.iter()), |r| {
                Ok(LocalRow {
                    terminal_id: r.get(0)?,
                    ts: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    provider_id: r.get(2)?,
                    model: r.get(3)?,
                    input_tokens: r.get(4)?,
                    output_tokens: r.get(5)?,
                    workdir: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let tools = g
            .prepare(&format!("SELECT terminal_id, ts, tool_name, workdir FROM tool_events{where_}"))?
            .query_map(params_from_iter(p.iter()), |r| {
                Ok(ToolRow {
                    terminal_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    ts: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    tool_name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    workdir: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((api, local, tools))
    }

    /// The six headline KPIs for a window. Single source of truth: the current
    /// and the prior period both go through here.
    pub fn compute_kpis(api: &[ApiRow], local: &[LocalRow], tools: &[ToolRow]) -> Value {
        let (mut tin, mut tout, mut tcw, mut tcr, mut tlocal) = (0i64, 0i64, 0i64, 0i64, 0i64);
        let mut cost = 0.0;
        for r in api {
            tin += r.input_tokens;
            tout += r.output_tokens;
            tcw += r.cache_creation_tokens;
            tcr += r.cache_read_tokens;
            cost += r.cost_usd.unwrap_or(0.0);
        }
        for r in local {
            tlocal += r.input_tokens.unwrap_or(0) + r.output_tokens.unwrap_or(0);
        }
        let total = tin + tout + tcw + tcr + tlocal;
        let cache_denom = tcr + tin;
        json!({
            "total_tokens": total,
            "cost": round4(cost),
            "cache_hit_rate": round_to(if cache_denom != 0 { tcr as f64 / cache_denom as f64 } else { 0.0 }, 6),
            "local_share": round_to(if total != 0 { tlocal as f64 / total as f64 } else { 0.0 }, 6),
            "turns": api.len() + local.len(),
            "tool_calls": tools.len(),
        })
    }

    fn previous_period(&self, range_key: &str, now: DateTime<Utc>) -> Value {
        let Some(span) = Self::range_span(range_key) else {
            return json!({"available": false, "kpis": null});
        };
        let end = iso(now - span);
        let start = iso(now - span - span);
        match self.window_rows(Some(&start), Some(&end)) {
            Ok((a, l, t)) if !(a.is_empty() && l.is_empty() && t.is_empty()) => {
                json!({"available": true, "kpis": Self::compute_kpis(&a, &l, &t)})
            }
            _ => json!({"available": false, "kpis": null}),
        }
    }

    /// Earliest tool event ts in the WHOLE store (not range-scoped), or None.
    pub fn tool_events_since(&self) -> Option<String> {
        let g = lock(&self.conn);
        g.query_row("SELECT MIN(ts) FROM tool_events WHERE ts != ''", [], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// Distinct non-empty working directories, most recently used first.
    pub fn recent_workdirs(&self, limit: i64) -> Vec<Value> {
        let limit = limit.clamp(1, 200);
        let g = lock(&self.conn);
        let sql = "SELECT workdir, MAX(ts) AS last_used FROM (\
                     SELECT workdir, ts FROM usage_events \
                     UNION ALL SELECT workdir, ts FROM local_runs \
                     UNION ALL SELECT workdir, ts FROM tool_events\
                   ) WHERE workdir IS NOT NULL AND workdir != '' \
                   GROUP BY workdir ORDER BY last_used DESC LIMIT ?1";
        g.prepare(sql)
            .and_then(|mut st| {
                st.query_map([limit], |r| {
                    let last: Option<String> = r.get(1)?;
                    Ok(json!({"path": r.get::<_, String>(0)?, "last_used": last.filter(|s| !s.is_empty())}))
                })?
                .collect::<Result<Vec<_>, _>>()
            })
            .unwrap_or_else(|e| {
                tracing::warn!("Failed reading recent workdirs: {e}");
                vec![]
            })
    }

    /// Everything the Reports page renders, in one pass. Errors on an unknown
    /// range so the route can 400. See `usage_tracker.range_report` for the
    /// formulas (ported 1:1).
    pub fn range_report(&self, range_key: &str) -> Result<Value, String> {
        self.range_report_at(range_key, Utc::now())
    }

    pub fn range_report_at(&self, range_key: &str, now: DateTime<Utc>) -> Result<Value, String> {
        if !RANGE_KEYS.contains(&range_key) {
            return Err(format!("range must be one of {}", py_list_repr(&RANGE_KEYS)));
        }
        let span = Self::range_span(range_key);
        let cutoff = span.map(|s| iso(now - s));
        let (api, local, tools) = self.window_rows(cutoff.as_deref(), None).map_err(|e| e.to_string())?;

        #[derive(Default, Clone)]
        struct Day {
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            local: i64,
            total: i64,
            cost: f64,
        }
        impl Day {
            fn to_json(&self, day: &str) -> Value {
                json!({
                    "day": day, "input": self.input, "output": self.output,
                    "cache_read": self.cache_read, "cache_write": self.cache_write,
                    "local": self.local, "total": self.total, "cost": round4(self.cost),
                })
            }
        }
        struct ModelB {
            model: String,
            provider: String,
            tokens: i64,
            cost: f64,
            is_local: bool,
        }
        struct Sess {
            terminal_id: String,
            project: String,
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            local: i64,
            total: i64,
            turns: i64,
            cost: f64,
            tool_calls: i64,
            models: IndexMap<String, i64>,
        }

        let today = now.date_naive().to_string();
        let mut by_day: IndexMap<String, Day> = IndexMap::new();
        let mut by_model: IndexMap<(String, String), ModelB> = IndexMap::new();
        let mut sessions: IndexMap<String, Sess> = IndexMap::new();
        let (mut basis_exact, mut basis_backfilled, mut basis_unpriced) = (0i64, 0i64, 0i64);

        fn session_bucket<'a>(
            sessions: &'a mut IndexMap<String, Sess>,
            tid: &str,
            workdir: Option<&str>,
        ) -> &'a mut Sess {
            let s = sessions.entry(tid.to_string()).or_insert_with(|| Sess {
                terminal_id: tid.to_string(),
                project: repo_from_workdir(workdir),
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                local: 0,
                total: 0,
                turns: 0,
                cost: 0.0,
                tool_calls: 0,
                models: IndexMap::new(),
            });
            if s.project == "unknown" && workdir.is_some_and(|w| !w.is_empty()) {
                s.project = repo_from_workdir(workdir);
            }
            s
        }

        for r in &api {
            let (inp, out, cw, cr) = (r.input_tokens, r.output_tokens, r.cache_creation_tokens, r.cache_read_tokens);
            let row_total = inp + out + cw + cr;
            let row_cost = r.cost_usd.unwrap_or(0.0);
            match r.price_source.as_deref().unwrap_or("") {
                PRICE_SOURCE_EXACT => basis_exact += 1,
                PRICE_SOURCE_BACKFILL => basis_backfilled += 1,
                // Includes NULL: counted unpriced rather than claimed exact.
                _ => basis_unpriced += 1,
            }
            let day = {
                let d = prefix_chars(&r.ts, 10);
                if d.is_empty() { today.clone() } else { d }
            };
            let d = by_day.entry(day).or_default();
            d.input += inp;
            d.output += out;
            d.cache_read += cr;
            d.cache_write += cw;
            d.total += row_total;
            d.cost += row_cost;

            let (provider, _fam) = classify_anthropic_side(&r.model);
            let m = by_model
                .entry((provider.to_string(), r.model.clone()))
                .or_insert_with(|| ModelB {
                    model: r.model.clone(),
                    provider: provider.to_string(),
                    tokens: 0,
                    cost: 0.0,
                    is_local: false,
                });
            m.tokens += row_total;
            m.cost += row_cost;

            let s = session_bucket(&mut sessions, &r.terminal_id, r.workdir.as_deref());
            s.input += inp;
            s.output += out;
            s.cache_read += cr;
            s.cache_write += cw;
            s.total += row_total;
            s.turns += 1;
            s.cost += row_cost;
            if !r.model.is_empty() {
                *s.models.entry(r.model.clone()).or_insert(0) += row_total;
            }
        }

        for r in &local {
            let (inp, out) = (r.input_tokens.unwrap_or(0), r.output_tokens.unwrap_or(0));
            let row_total = inp + out;
            let model = r.model.clone().unwrap_or_default();
            let day = {
                let d = prefix_chars(&r.ts, 10);
                if d.is_empty() { today.clone() } else { d }
            };
            let d = by_day.entry(day).or_default();
            d.local += row_total;
            d.total += row_total;

            let m = by_model.entry(("local".into(), model.clone())).or_insert_with(|| ModelB {
                model: model.clone(),
                provider: r.provider_id.clone().filter(|p| !p.is_empty()).unwrap_or_else(|| "local".into()),
                tokens: 0,
                cost: 0.0,
                is_local: true,
            });
            m.tokens += row_total;

            if let Some(tid) = r.terminal_id.as_deref().filter(|t| !t.is_empty()) {
                let s = session_bucket(&mut sessions, tid, r.workdir.as_deref());
                s.local += row_total;
                s.total += row_total;
                s.turns += 1;
                if !model.is_empty() {
                    *s.models.entry(model.clone()).or_insert(0) += row_total;
                }
            }
        }

        let mut by_tool: IndexMap<String, i64> = IndexMap::new();
        for r in &tools {
            let name = if r.tool_name.is_empty() { "unknown".to_string() } else { r.tool_name.clone() };
            *by_tool.entry(name).or_insert(0) += 1;
            if !r.terminal_id.is_empty() {
                // A tool call can belong to a terminal with no usage row in
                // this window: bucket it anyway rather than dropping it.
                session_bucket(&mut sessions, &r.terminal_id, r.workdir.as_deref()).tool_calls += 1;
            }
        }

        let kpis = Self::compute_kpis(&api, &local, &tools);
        let total_tokens = kpis["total_tokens"].as_i64().unwrap_or(0);
        let total_tool_calls = kpis["tool_calls"].as_i64().unwrap_or(0);

        let mut tools_out: Vec<(i64, String, Value)> = by_tool
            .into_iter()
            .map(|(name, calls)| {
                let share = if total_tool_calls != 0 { round_to(calls as f64 / total_tool_calls as f64, 6) } else { 0.0 };
                (calls, name.clone(), json!({"tool_name": name, "calls": calls, "share": share}))
            })
            .collect();
        tools_out.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));

        // -- gap-fill the day series -----------------------------------------
        let mut start_day = if range_key == "all" {
            by_day.keys().min().cloned().unwrap_or_else(|| today.clone())
        } else {
            let days_back = match range_key {
                "24h" => 1,
                "7d" => 7,
                _ => 30,
            };
            (now.date_naive() - Duration::days(days_back - 1)).to_string()
        };
        let mut end_day = today.clone();
        if !by_day.is_empty() {
            let mn = by_day.keys().min().cloned().unwrap();
            let mx = by_day.keys().max().cloned().unwrap();
            if mn < start_day {
                start_day = mn;
            }
            if mx > end_day {
                end_day = mx;
            }
        }
        let series: Vec<Value> = match (
            NaiveDate::parse_from_str(&start_day, "%Y-%m-%d"),
            NaiveDate::parse_from_str(&end_day, "%Y-%m-%d"),
        ) {
            (Ok(mut cur), Ok(last)) => {
                let mut out = Vec::new();
                while cur <= last {
                    let key = cur.to_string();
                    let b = by_day.get(&key).cloned().unwrap_or_default();
                    out.push(b.to_json(&key));
                    cur += Duration::days(1);
                }
                out
            }
            _ => {
                let mut days: Vec<(&String, &Day)> = by_day.iter().collect();
                days.sort_by(|a, b| a.0.cmp(b.0));
                days.into_iter().map(|(k, d)| d.to_json(k)).collect()
            }
        };

        let mut models_out: Vec<(i64, String, Value)> = by_model
            .into_values()
            .map(|m| {
                let share = if total_tokens != 0 { round_to(m.tokens as f64 / total_tokens as f64, 6) } else { 0.0 };
                (
                    m.tokens,
                    m.model.clone(),
                    json!({
                        "model": m.model, "provider": m.provider, "tokens": m.tokens,
                        "cost": round4(m.cost), "share": share, "is_local": m.is_local,
                    }),
                )
            })
            .collect();
        models_out.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));

        let mut sessions_out: Vec<(i64, i64, Value)> = sessions
            .into_values()
            .map(|s| {
                // max(items, key=value): the FIRST maximal entry wins.
                let mut picked: Option<(&String, i64)> = None;
                for (m, t) in &s.models {
                    if picked.is_none_or(|(_, best)| *t > best) {
                        picked = Some((m, *t));
                    }
                }
                (
                    s.total,
                    s.turns,
                    json!({
                        "terminal_id": s.terminal_id,
                        "name": null,
                        "project": s.project,
                        "model": picked.map(|(m, _)| m.clone()),
                        "input": s.input, "output": s.output,
                        "cache_read": s.cache_read, "cache_write": s.cache_write,
                        "local": s.local, "total": s.total, "turns": s.turns,
                        "cost": round4(s.cost), "tool_calls": s.tool_calls,
                    }),
                )
            })
            .collect();
        sessions_out.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));

        Ok(json!({
            "range": range_key,
            "generated_at": iso(now),
            "kpis": kpis,
            "cost_basis": {"exact": basis_exact, "backfilled": basis_backfilled, "unpriced": basis_unpriced},
            "tool_events_since": self.tool_events_since(),
            "previous": self.previous_period(range_key, now),
            "by_day": series,
            "by_model": models_out.into_iter().map(|m| m.2).collect::<Vec<_>>(),
            "by_tool": tools_out.into_iter().map(|m| m.2).collect::<Vec<_>>(),
            "sessions": sessions_out.into_iter().map(|m| m.2).collect::<Vec<_>>(),
        }))
    }
}

fn migrate_add_column(conn: &Connection, table: &str, column: &str, coltype: &str) {
    let res = (|| -> rusqlite::Result<()> {
        let existing: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<_, _>>()?;
        if !existing.iter().any(|c| c == column) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {coltype}"), [])?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        tracing::warn!("Failed migrating column {table}.{column}: {e}");
    }
}

// ---------------------------------------------------------------------------
// Importer
// ---------------------------------------------------------------------------

/// What `import_from_python_data_dir` did with each database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportReport {
    pub usage: ImportOutcome,
    pub pricing: ImportOutcome,
}

/// One-time, READ-ONLY import of Python Studio's `usage.sqlite3` and
/// `pricing.sqlite3` from `src` (its data dir) into `dst` (this app's data
/// dir). The sources are opened read-only and never modified; a destination
/// file that already exists is never overwritten. A source missing any of the
/// optional columns (`workdir`, `cost_usd`, `price_source`) is accepted:
/// opening the tracker afterwards migrates the copy in place.
pub fn import_from_python_data_dir(src: &Path, dst: &Path) -> Result<ImportReport, StoreError> {
    let usage = pricing::copy_sqlite_readonly(&src.join("usage.sqlite3"), &dst.join("usage.sqlite3"))?;
    let pricing = pricing::import_pricing_from_python_data_dir(src, dst)?;
    Ok(ImportReport { usage, pricing })
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// Live-session display-name lookup for `/api/usage/report` (Python reads
/// `pty_manager.sessions`).
pub type NameLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct UsageApi {
    pub tracker: Arc<UsageTracker>,
    pub names: NameLookup,
}

impl UsageApi {
    pub fn new(tracker: Arc<UsageTracker>) -> Self {
        UsageApi { tracker, names: Arc::new(|_| None) }
    }

    pub fn with_names(mut self, names: NameLookup) -> Self {
        self.names = names;
        self
    }
}

fn bad_request(msg: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
}

fn unreachable_503() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"reachable": false}))).into_response()
}

async fn get_daily(State(api): State<Arc<UsageApi>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let day = q.get("day").cloned();
    match tokio::task::spawn_blocking(move || api.tracker.daily_summary(day.as_deref())).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => unreachable_503(),
    }
}

async fn get_summary(State(api): State<Arc<UsageApi>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let window = q.get("window").cloned().unwrap_or_else(|| "lifetime".into());
    if !SUMMARY_WINDOWS.contains(&window.as_str()) {
        return bad_request(format!("window must be one of {}", py_list_repr(&SUMMARY_WINDOWS)));
    }
    match tokio::task::spawn_blocking(move || api.tracker.summary(&window)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => unreachable_503(),
    }
}

async fn get_report(State(api): State<Arc<UsageApi>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let range = q.get("range").cloned().unwrap_or_else(|| "7d".into());
    if !RANGE_KEYS.contains(&range.as_str()) {
        return bad_request(format!("range must be one of {}", py_list_repr(&RANGE_KEYS)));
    }
    let api2 = api.clone();
    let res = tokio::task::spawn_blocking(move || api2.tracker.range_report(&range)).await;
    let mut data = match res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::error!("usage_tracker.range_report failed: {e}");
            return unreachable_503();
        }
        Err(e) => {
            tracing::error!("usage_tracker.range_report failed: {e}");
            return unreachable_503();
        }
    };
    // Best-effort name enrichment from the live session registry.
    if let Some(rows) = data.get_mut("sessions").and_then(Value::as_array_mut) {
        for row in rows {
            let tid = row.get("terminal_id").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(name) = (api.names)(&tid).filter(|n| !n.is_empty()) {
                row["name"] = Value::String(name);
            }
        }
    }
    Json(data).into_response()
}

async fn get_reporting_models(State(api): State<Arc<UsageApi>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let window = q.get("window").cloned().unwrap_or_else(|| "lifetime".into());
    if !SUMMARY_WINDOWS.contains(&window.as_str()) {
        return bad_request(format!("window must be one of {}", py_list_repr(&SUMMARY_WINDOWS)));
    }
    match tokio::task::spawn_blocking(move || api.tracker.model_report(&window)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => {
            tracing::error!("usage_tracker.model_report failed: {e}");
            unreachable_503()
        }
        Err(_) => unreachable_503(),
    }
}

/// `GET /api/usage/daily`, `/api/usage/summary`, `/api/usage/report`,
/// `/api/reporting/models`.
pub fn router<S>(api: Arc<UsageApi>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/usage/daily", get(get_daily))
        .route("/api/usage/summary", get(get_summary))
        .route("/api/usage/report", get(get_report))
        .route("/api/reporting/models", get(get_reporting_models))
        .with_state(api)
}

#[cfg(test)]
mod tests;
