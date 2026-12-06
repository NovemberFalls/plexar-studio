//! Plexar Studio Rust sidecar.

pub mod agents;
pub mod api_guard;
pub mod app_paths;
pub mod importer;
pub mod injection;
pub mod instance_guard;
pub mod jsonl_discovery;
pub mod launch;
pub mod logging;
pub mod mailbox;
pub mod origin_guard;
pub mod preview;
pub mod process;
pub mod pty;
pub mod pty_manager;
pub mod remote;
pub mod routes;
pub mod session_routes;
pub mod settings;
pub mod state_tracker;
pub mod subagents;
pub mod system_routes;
pub mod temp_sweep;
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

/// The usage stores, filled once: at startup, or after the first-start import
/// finishes in the background. Long-lived hooks read it at call time.
pub type M3Cell = Arc<std::sync::OnceLock<M3>>;

/// Long-lived services the sub-routers share. `app()` is a pure function of
/// these, so rebuilding the router (after the import) keeps every piece of
/// state: pairings, approvals, bridges.
pub struct Services {
    pub core: Arc<routes::AppState>,
    pub terminals: Arc<pty_manager::PtyManager>,
    pub uploads: Arc<uploads::Uploads>,
    /// Empty when the stores are not open (yet, or at all): the usage/money
    /// routes are then absent (404) and session create is not spend-gated.
    pub m3: M3Cell,
    /// Where `~/.claude` lives (tests point it at a temp dir).
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub system: Arc<system_routes::SystemApi>,
    pub agents: Arc<agents::AgentApi>,
    pub mailbox: Arc<mailbox::MailboxApi>,
    pub remote: Arc<remote::Remote>,
}

/// The spend guard, when the stores are open.
fn spend_of(m3: &M3Cell) -> terminal_routes::SpendGate {
    m3.get().map(|m| m.spend.clone())
}

impl Services {
    pub fn new(
        core: Arc<routes::AppState>,
        terminals: Arc<pty_manager::PtyManager>,
        uploads: Arc<uploads::Uploads>,
        m3: Option<M3>,
        home: PathBuf,
        data_dir: PathBuf,
    ) -> Services {
        let cell: M3Cell = Arc::new(std::sync::OnceLock::new());
        if let Some(m) = m3 {
            let _ = cell.set(m);
        }
        let system = Arc::new(system_routes::SystemApi::new(terminals.clone(), uploads.clone()));

        // Agents: the shared spawn path (spend gate + orchestration env).
        let mut deps = agents::Deps::production(terminals.clone());
        {
            let (mgr, cell) = (terminals.clone(), cell.clone());
            deps.spawn = Arc::new(move |body, parent_id, orch| {
                let (mgr, cell) = (mgr.clone(), cell.clone());
                Box::pin(async move {
                    let (req, cols, rows) = terminal_routes::launch_request_from_body(&body);
                    terminal_routes::spawn_session(&mgr, spend_of(&cell), req, cols, rows, Some(parent_id), orch).await.map_err(|f| {
                        use terminal_routes::SpawnFailure as F;
                        let (status, payload) = match &f {
                            F::Spend(_) => (409, f.payload()),
                            F::Refused(m) => (400, serde_json::json!({"error": m})),
                            F::Failed(_) => (500, f.payload()),
                        };
                        agents::SpawnRefusal { status, payload }
                    })
                })
            });
        }
        let agents = Arc::new(agents::AgentApi::with_deps(terminals.clone(), deps).with_home(home.clone()));

        let mailbox = {
            let cell = cell.clone();
            let hook: mailbox::SpendHook =
                Arc::new(move |scope| cell.get().and_then(|m| m.spend.check_start(scope)).map(|s| (spend::spend_error_text(&s), s)));
            Arc::new(mailbox::MailboxApi::new(terminals.clone()).with_spend_hook(hook))
        };

        let hooks = remote_hooks(&terminals, &uploads, &system, &cell);
        let remote = remote::Remote::new(core.clone(), terminals.clone(), &data_dir, hooks);
        {
            let r = remote.clone();
            let _ = core.on_settings_changed.set(Arc::new(move |patch| {
                let r = r.clone();
                Box::pin(async move { r.on_settings_changed(&patch).await })
            }));
        }
        Services { core, terminals, uploads, m3: cell, home, data_dir, system, agents, mailbox, remote }
    }

    /// Core + terminals only (no usage stores, uploads and data in fresh temp
    /// dirs, the real home). For tests that exercise the terminal surface.
    pub fn basic(core: Arc<routes::AppState>, terminals: Arc<pty_manager::PtyManager>) -> Services {
        let data = tempfile::Builder::new().prefix("studio-rs-basic-").tempdir().expect("temp data dir").keep();
        Services::new(
            core,
            terminals,
            Arc::new(uploads::Uploads::new_temp().expect("temp upload dir")),
            None,
            dirs::home_dir().unwrap_or_default(),
            data,
        )
    }
}

/// Every Studio Remote hook, from the producers this app has.
fn remote_hooks(
    terminals: &Arc<pty_manager::PtyManager>,
    uploads: &Arc<uploads::Uploads>,
    system: &Arc<system_routes::SystemApi>,
    cell: &M3Cell,
) -> remote::Hooks {
    use serde_json::json;
    let mgr = terminals.clone();
    let messages_claude: remote::gateway::MessagesClaudeFn =
        Arc::new(move |s| mgr.get_jsonl_path(s).map(|p| transcripts::read_all_messages(&p)).unwrap_or_default());
    // The desktop route's answer until the Codex rollout reader is ported.
    let transcript_codex: remote::gateway::TranscriptCodexFn =
        Arc::new(|_, _, _| json!({"messages": [], "before": null, "has_more": false, "available": false}));
    let up = uploads.clone();
    let upload_dir = Arc::new(move || up.dir().to_path_buf());
    let up = uploads.clone();
    let save_upload: remote::gateway::SaveUploadFn = Arc::new(move |name, bytes| up.save(name, bytes));
    let sys = system.clone();
    let anthropic_models = Arc::new(move || match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(sys.models_body()),
        Err(_) => json!({"models": system_routes::fallback_models(), "source": "fallback"}),
    });
    let c = cell.clone();
    let recent_workdirs = Arc::new(move |limit: usize| c.get().map(|m| m.tracker.recent_workdirs(limit as i64)).unwrap_or_default());
    let mgr = terminals.clone();
    let subagents_fn = Arc::new(move || subagents::snapshot(&mgr));
    let mgr = terminals.clone();
    let subagent_report: remote::gateway::SubagentReportFn = Arc::new(move |t, a| subagents::subagent_report(&mgr, t, a, true));
    let latest_preview: remote::gateway::LatestPreviewFn = Arc::new(preview::latest_preview);
    let c = cell.clone();
    let new_session_guard = Arc::new(move || {
        c.get()
            .and_then(|m| m.spend.check_start("new_sessions"))
            .map(|p| json!({"error": spend::spend_error_text(&p), "spend": p}))
    });
    let (mgr, c) = (terminals.clone(), cell.clone());
    let spawn_session: remote::gateway::SpawnSessionFn = Arc::new(move |req| {
        let (mgr, c) = (mgr.clone(), c.clone());
        Box::pin(async move {
            terminal_routes::spawn_session(&mgr, spend_of(&c), req, 120, 30, None, Default::default()).await.map_err(|f| {
                use terminal_routes::SpawnFailure as F;
                match &f {
                    F::Spend(_) => (409u16, f.payload()),
                    F::Refused(m) => (400, json!({"error": m})),
                    F::Failed(_) => (500, f.payload()),
                }
            })
        })
    });
    remote::Hooks {
        messages_claude: Some(messages_claude),
        transcript_codex: Some(transcript_codex),
        upload_dir: Some(upload_dir),
        save_upload: Some(save_upload),
        anthropic_models: Some(anthropic_models),
        recent_workdirs: Some(recent_workdirs),
        subagents: Some(subagents_fn),
        subagent_report: Some(subagent_report),
        // framework_client is not ported: the orchestration board answers as absent.
        orch_runs: None,
        orch_events: None,
        latest_preview: Some(latest_preview),
        new_session_guard: Some(new_session_guard),
        spawn_session: Some(spawn_session),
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
    let m3 = svc.m3.get();
    let tracker = m3.map(|m| m.tracker.clone());

    let decor = {
        let (agents, gw) = (svc.agents.clone(), svc.remote.gateway.clone());
        terminal_routes::ListDecor {
            approvals: Some(Arc::new(move || agents.pending_approvals())),
            remote_origin: Some(Arc::new(move |id: &str| gw.is_remote_origin(id))),
        }
    };

    // ROUTERS: add new sub-routers here, one line each.
    let mut sub_routers: Vec<Router> = vec![
        terminal_routes::router_with(svc.terminals.clone(), spend_of(&svc.m3), decor),
        session_routes::router(Arc::new(session_routes::SessionApi {
            mgr: svc.terminals.clone(),
            tracker: tracker.clone(),
            home: svc.home.clone(),
        })),
        system_routes::router(svc.system.clone()),
        agents::router(svc.agents.clone()),
        mailbox::router(svc.mailbox.clone()),
        subagents::router(svc.terminals.clone()),
        svc.remote.router(),
        svc.remote.handshake_router(),
    ];
    if let Some(m3) = m3 {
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

/// A router whose routes can be replaced while it is being served (the app is
/// rebuilt once the first-start import has opened the usage stores).
#[derive(Clone)]
pub struct SwapRouter(Arc<std::sync::RwLock<Router>>);

impl SwapRouter {
    pub fn new(r: Router) -> Self {
        SwapRouter(Arc::new(std::sync::RwLock::new(r)))
    }

    pub fn replace(&self, r: Router) {
        *self.0.write().unwrap_or_else(|p| p.into_inner()) = r;
    }

    /// The servable router: every request goes to the CURRENT inner router.
    pub fn router(&self) -> Router {
        let inner = self.0.clone();
        Router::new().fallback_service(tower::service_fn(move |req: axum::extract::Request| {
            let r = inner.read().unwrap_or_else(|p| p.into_inner()).clone();
            async move { tower::ServiceExt::oneshot(r, req).await }
        }))
    }
}

/// Run the first-start import job on the blocking pool, publishing progress
/// in `/api/version` (`import: {state, done, total}`). The server is already
/// bound: nothing waits on this.
pub fn spawn_import<R: Send + 'static>(
    core: Arc<routes::AppState>,
    total: usize,
    job: impl FnOnce(&dyn Fn(usize)) -> R + Send + 'static,
) -> tokio::task::JoinHandle<Option<R>> {
    core.set_import(routes::ImportProgress { state: "running", done: 0, total });
    tokio::spawn(async move {
        let c2 = core.clone();
        let res = tokio::task::spawn_blocking(move || {
            let progress = move |done: usize| c2.set_import(routes::ImportProgress { state: "running", done, total });
            job(&progress)
        })
        .await;
        let done = core.import_progress().done;
        core.set_import(routes::ImportProgress { state: "done", done, total });
        match res {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::error!("first-start import task failed: {e}");
                None
            }
        }
    })
}

#[cfg(test)]
mod wiring_tests;
