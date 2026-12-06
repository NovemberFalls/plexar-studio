//! Plexar Studio Rust sidecar.

pub mod api_guard;
pub mod app_paths;
pub mod importer;
pub mod injection;
pub mod instance_guard;
pub mod jsonl_discovery;
pub mod launch;
pub mod logging;
pub mod origin_guard;
pub mod process;
pub mod pty;
pub mod pty_manager;
pub mod routes;
pub mod session_routes;
pub mod settings;
pub mod state_tracker;
pub mod system_routes;
pub mod terminal_history;
pub mod terminal_routes;
pub mod transcripts;
pub mod uploads;

// M3 stores. They must sit at the crate root: they refer to each other as
// `crate::pricing`, `crate::usage`, `crate::m3_support` (see m3_modules.rs).
// The two lint allowances are pre-existing style findings in those modules
// (owned by their own card), surfaced only now that the modules are declared.
#[allow(clippy::unnecessary_map_or)]
pub mod anthropic_usage;
pub mod m3_support;
pub mod pricing;
pub mod spend;
#[allow(clippy::type_complexity)]
pub mod usage;

use axum::{middleware, Router};
use std::path::PathBuf;
use std::sync::Arc;

/// The M3 usage/money stores, opened against `<data>/usage.sqlite3` and
/// `<data>/pricing.sqlite3`.
pub struct M3 {
    pub tracker: Arc<usage::UsageTracker>,
    pub pricing: Arc<pricing::PricingApi>,
    pub spend: Arc<spend::SpendGuard>,
    pub anthropic: Arc<anthropic_usage::AnthropicUsage>,
}

impl M3 {
    /// Open both stores and build the services. BLOCKING (SQLite open,
    /// schema migration, cost backfill): call before the runtime or from
    /// `spawn_blocking`.
    pub fn open(data_dir: &std::path::Path, settings: settings::SettingsStore) -> Result<M3, m3_support::StoreError> {
        let store = Arc::new(pricing::PricingStore::open(&data_dir.join("pricing.sqlite3"))?);
        let tracker = Arc::new(usage::UsageTracker::open(&data_dir.join("usage.sqlite3"), Some(store.clone()))?);
        let cfg = settings::SettingsStore::new(data_dir);
        let key: Arc<dyn Fn() -> Option<String> + Send + Sync> = Arc::new(move || {
            cfg.read_config()
                .get("openrouter_api_key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| std::env::var("OPENROUTER_API_KEY").ok().filter(|s| !s.is_empty()))
        });
        let pricing_api = Arc::new(pricing::PricingApi::new(store.clone()).with_key(key));
        let spend = Arc::new(spend::SpendGuard::new(tracker.clone(), store, Arc::new(move || settings.read())));
        Ok(M3 { tracker, pricing: pricing_api, spend, anthropic: Arc::new(anthropic_usage::AnthropicUsage::new()) })
    }
}

/// Long-lived services the sub-routers share. Add a field per milestone module
/// (agent API, remote gateway, ...) and construct it in `main.rs`.
pub struct Services {
    pub core: Arc<routes::AppState>,
    pub terminals: Arc<pty_manager::PtyManager>,
    pub uploads: Arc<uploads::Uploads>,
    /// None when the stores could not be opened: the usage/money routes are
    /// then absent (404) and session create is not spend-gated.
    pub m3: Option<M3>,
    /// Where `~/.claude` lives (tests point it at a temp dir).
    pub home: PathBuf,
}

impl Services {
    /// Core + terminals only (no usage stores, uploads in a fresh temp dir,
    /// the real home). For tests that exercise the terminal surface.
    pub fn basic(core: Arc<routes::AppState>, terminals: Arc<pty_manager::PtyManager>) -> Services {
        Services {
            core,
            terminals,
            uploads: Arc::new(uploads::Uploads::new_temp().expect("temp upload dir")),
            m3: None,
            home: dirs::home_dir().unwrap_or_default(),
        }
    }
}

/// The whole HTTP/WS surface.
///
/// EXTENSION POINT: every module's routes are one entry in `sub_routers`. Each
/// sub-router carries its own state (`.with_state(...)` already applied) and
/// its own origin-guard layer (`api_guard::origin_guard_mw`) on HTTP routes;
/// WebSocket routes check `origin_guard::check_websocket` before the upgrade.
/// The M1 core router (`routes::router`) goes LAST because it owns the
/// fallback (embedded frontend), and axum allows only one fallback.
pub fn app(svc: &Services) -> Router {
    let guard = || middleware::from_fn(api_guard::origin_guard_mw);
    let mgr = svc.terminals.clone();
    let tracker = svc.m3.as_ref().map(|m| m.tracker.clone());

    // ROUTERS: add new sub-routers here, one line each.
    let mut sub_routers: Vec<Router> = vec![
        terminal_routes::router(svc.terminals.clone(), svc.m3.as_ref().map(|m| m.spend.clone())),
        session_routes::router(Arc::new(session_routes::SessionApi {
            mgr: svc.terminals.clone(),
            tracker: tracker.clone(),
            home: svc.home.clone(),
        })),
        system_routes::router(Arc::new(system_routes::SystemApi::new(svc.terminals.clone(), svc.uploads.clone()))),
    ];
    if let Some(m3) = &svc.m3 {
        let names: usage::NameLookup = Arc::new(move |tid: &str| mgr.all().into_iter().find(|s| s.id == tid).map(|s| s.name()));
        let usage_api = Arc::new(usage::UsageApi::new(m3.tracker.clone()).with_names(names));
        sub_routers.push(usage::router::<()>(usage_api).layer(guard()));
        sub_routers.push(pricing::router::<()>(m3.pricing.clone()).layer(guard()));
        sub_routers.push(spend::router::<()>(m3.spend.clone()).layer(guard()));
        sub_routers.push(anthropic_usage::router::<()>(m3.anthropic.clone()).layer(guard()));
    }
    let mut app = Router::new();
    for r in sub_routers {
        app = app.merge(r);
    }
    app.merge(routes::router(svc.core.clone()))
}

#[cfg(test)]
mod wiring_tests;
