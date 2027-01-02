//! Plexar Studio Rust sidecar.

pub mod account;
pub mod agents;
pub mod api_guard;
pub mod app_paths;
pub mod importer;
pub mod pending;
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

// M6 modules.
pub mod background_image;
pub mod codex;
pub mod codex_bind;
pub mod dictation;
pub mod framework;
pub mod harness;
pub mod lmstudio_proxy;
pub mod logs;
pub mod providers;
pub mod settings_keys;
pub mod vllm_shim;
pub mod window_watchdog;

// Billing stores (formerly M3). They must sit at the crate root: they refer
// to each other as `crate::pricing`, `crate::usage`, `crate::m3_support`.
// The two lint allowances are pre-existing style findings in those modules
// (owned by their own card), surfaced only now that the modules are declared.
#[allow(clippy::unnecessary_map_or)]
pub mod anthropic_usage;
pub mod antigravity;
pub mod m3_support;
pub mod pricing;
pub mod spend;
#[allow(clippy::type_complexity)]
pub mod usage;
pub mod attention;
pub mod events;
pub mod runlog;
pub mod review;
pub mod fleet;
pub mod harness_config;
pub mod profiles;
pub mod cli_health;
pub mod harness_registry;
pub mod hooks;
pub mod domains;

use axum::{middleware, Router};
use std::path::PathBuf;
use std::sync::Arc;

/// The billing usage/money stores, opened against `<data>/usage.sqlite3` and
/// `<data>/pricing.sqlite3`.
pub struct BillingStores {
    pub tracker: Arc<usage::UsageTracker>,
    pub pricing: Arc<pricing::PricingApi>,
    pub spend: Arc<spend::SpendGuard>,
    pub anthropic: Arc<anthropic_usage::AnthropicUsage>,
    pub antigravity_usage: Arc<antigravity::AntigravityUsage>,
}

impl BillingStores {
    /// Open both stores and build the services. BLOCKING (SQLite open,
    /// schema migration, cost backfill): call before the runtime or from
    /// `spawn_blocking`.
    pub fn open(data_dir: &std::path::Path, settings: settings::SettingsStore) -> Result<BillingStores, m3_support::StoreError> {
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
        Ok(BillingStores {
            tracker,
            pricing: pricing_api,
            spend,
            anthropic: Arc::new(anthropic_usage::AnthropicUsage::new()),
            antigravity_usage: Arc::new(antigravity::AntigravityUsage::default()),
        })
    }
}

/// The usage stores, filled once: at startup, or after the first-start import
/// finishes in the background. Long-lived hooks read it at call time.
pub type BillingCell = Arc<std::sync::OnceLock<BillingStores>>;
pub type M3 = BillingStores;
pub type M3Cell = BillingCell;

/// Long-lived services the sub-routers share. `app()` is a pure function of
/// these, so rebuilding the router (after the import) keeps every piece of
/// state: pairings, approvals, bridges.
pub struct Services {
    pub core: Arc<routes::AppState>,
    pub terminals: Arc<pty_manager::PtyManager>,
    pub uploads: Arc<uploads::Uploads>,
    /// Empty when the stores are not open (yet, or at all): the usage/money
    /// routes are then absent (404) and session create is not spend-gated.
    pub m3: BillingCell,
    /// Where `~/.claude` lives (tests point it at a temp dir).
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub system: Arc<system_routes::SystemApi>,
    pub agents: Arc<agents::AgentApi>,
    pub mailbox: Arc<mailbox::MailboxApi>,
    pub remote: Arc<remote::Remote>,
    /// ONE settings/config store shared by keys, harness, providers, framework
    /// (so the config-file lock is shared).
    pub store: Arc<settings::SettingsStore>,
    pub providers: Arc<providers::Providers>,
    pub codex: Arc<codex_bind::CodexBinder>,
    pub antigravity: Arc<antigravity::AntigravityBinder>,
    pub framework: Arc<framework::FrameworkApi>,
    pub harness: Arc<harness::HarnessApi>,
    pub dictation: Arc<dictation::DictationApi>,
    pub logs: Arc<dyn logs::LogControl>,
    pub attention: Arc<attention::AttentionApi>,
    pub events: Arc<events::EventBus>,
}

/// The context windows local providers published (`context_window.set_local_model_windows`).
/// model id -> (max_context_length, loaded_context_length).
type ModelWindows = std::collections::HashMap<String, (Option<i64>, Option<i64>)>;

#[derive(Default)]
pub struct LocalWindows(std::sync::Mutex<std::collections::HashMap<String, ModelWindows>>);

impl LocalWindows {
    pub fn set(&self, provider_id: &str, models: &[serde_json::Value]) {
        if provider_id.is_empty() {
            return;
        }
        let pos = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_i64).filter(|n| *n > 0);
        let snap = models
            .iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_str().filter(|s| !s.is_empty())?;
                Some((id.to_string(), (pos(m.get("max_context_length")), pos(m.get("loaded_context_length")))))
            })
            .collect();
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(provider_id.to_string(), snap);
    }

    /// Loaded wins over max.
    pub fn get(&self, model: &str) -> Option<i64> {
        let g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.values().find_map(|m| m.get(model)).and_then(|(max, loaded)| loaded.or(*max))
    }
}

/// `launch::LocalProviders` over the provider registry.
struct LocalAdapter {
    providers: Arc<providers::Providers>,
    windows: Arc<LocalWindows>,
}

impl launch::LocalProviders for LocalAdapter {
    fn base_url(&self, provider_id: &str, terminal_id: &str) -> Option<String> {
        self.providers.resolve_local_base_url(provider_id, Some(terminal_id))
    }
    fn openai_base_url(&self, provider_id: &str) -> Option<String> {
        self.providers.resolve_local_openai_base_url(provider_id)
    }
    fn auth_token(&self, provider_id: &str) -> Option<String> {
        self.providers.resolve_local_auth_token(provider_id)
    }
    fn context_window(&self, model_id: &str) -> Option<i64> {
        self.windows.get(model_id)
    }
}

/// The spend guard, when the stores are open.
fn spend_of(m3: &BillingCell) -> terminal_routes::SpendGate {
    m3.get().map(|m| m.spend.clone())
}

impl Services {
    pub fn new(
        core: Arc<routes::AppState>,
        terminals: Arc<pty_manager::PtyManager>,
        uploads: Arc<uploads::Uploads>,
        m3: Option<BillingStores>,
        home: PathBuf,
        data_dir: PathBuf,
    ) -> Services {
        // M6 services. BLOCKING construction (small file reads): `main` builds
        // `Services` on the blocking pool.
        let store = Arc::new(settings::SettingsStore::new(&data_dir));
        let providers = providers::Providers::new(
            settings_keys::KeyResolver::new(store.clone()),
            data_dir.clone(),
            which::which("lms").ok().map(|p| p.display().to_string()),
        );
        let windows = Arc::new(LocalWindows::default());
        {
            let w = windows.clone();
            providers.set_context_window_hook(Arc::new(move |pid, models| w.set(pid, models)));
        }
        terminals.set_local_providers(Arc::new(LocalAdapter { providers: providers.clone(), windows }));
        {
            let p = providers.clone();
            terminals.set_responses_check(Arc::new(move |pid: String| {
                let p = p.clone();
                Box::pin(async move { p.provider_speaks_responses(&pid).await })
            }));
        }
        let codex = Arc::new(codex_bind::CodexBinder::default());
        let antigravity = Arc::new(antigravity::AntigravityBinder::default());
        let framework = Arc::new(framework::FrameworkApi::new(store.clone()));
        let harness = Arc::new(harness::HarnessApi::new(settings_keys::KeyResolver::new(store.clone()), data_dir.clone()));
        let dictation = {
            let st = store.clone();
            Arc::new(dictation::DictationApi::standard(data_dir.clone(), Arc::new(move || st.read())))
        };
        let logs = logging::log_control(&app_paths::logs_dir());

        let cell: BillingCell = Arc::new(std::sync::OnceLock::new());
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
        let mailbox = {
            let cell = cell.clone();
            let hook: mailbox::SpendHook =
                Arc::new(move |scope| cell.get().and_then(|m| m.spend.check_start(scope)).map(|s| (spend::spend_error_text(&s), s)));
            Arc::new(mailbox::MailboxApi::new(terminals.clone()).with_spend_hook(hook))
        };

        let agents = Arc::new(
            agents::AgentApi::with_deps(terminals.clone(), deps)
                .with_home(home.clone())
                .with_binders(codex.clone(), antigravity.clone())
                .with_mailbox(mailbox.clone()),
        );

        let hooks = remote_hooks(&terminals, &uploads, &system, &cell, &codex, &antigravity, &framework, &harness, &agents);
        let remote = remote::Remote::new(core.clone(), terminals.clone(), &data_dir, hooks);
        {
            let r = remote.clone();
            let _ = core.on_settings_changed.set(Arc::new(move |patch| {
                let r = r.clone();
                Box::pin(async move { r.on_settings_changed(&patch).await })
            }));
        }
        let attention = Arc::new(attention::AttentionApi::new(terminals.clone(), agents.clone(), mailbox.clone()));
        let gw = remote.gateway.clone();
        let events = events::EventBus::new(terminals.clone(), agents.clone(), attention.clone(), Some(Arc::new(move |id: &str| gw.is_remote_origin(id))));
        Services {
            core,
            terminals,
            uploads,
            m3: cell,
            home,
            data_dir,
            system,
            agents,
            mailbox,
            remote,
            store,
            providers,
            codex,
            antigravity,
            framework,
            harness,
            dictation,
            logs,
            attention,
            events,
        }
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
#[allow(clippy::too_many_arguments)]
fn remote_hooks(
    terminals: &Arc<pty_manager::PtyManager>,
    uploads: &Arc<uploads::Uploads>,
    system: &Arc<system_routes::SystemApi>,
    cell: &BillingCell,
    codex: &Arc<codex_bind::CodexBinder>,
    antigravity: &Arc<antigravity::AntigravityBinder>,
    framework: &Arc<framework::FrameworkApi>,
    harness: &Arc<harness::HarnessApi>,
    agents: &Arc<agents::AgentApi>,
) -> remote::Hooks {
    use serde_json::json;
    let mgr = terminals.clone();
    let messages_claude: remote::gateway::MessagesClaudeFn =
        Arc::new(move |s| mgr.get_jsonl_path(s).map(|p| transcripts::read_all_messages(&p)).unwrap_or_default());
    let (mgr, agy) = (terminals.clone(), antigravity.clone());
    let messages_antigravity: remote::gateway::MessagesAntigravityFn =
        Arc::new(move |s, roots| agy.remote_messages(&mgr, s, roots));
    let c = cell.clone();
    let usage_limits: remote::gateway::UsageLimitsFn = Arc::new(move |force| {
        let Some(m) = c.get() else { return json!({"available": false}) };
        let antigravity_v = m.antigravity_usage.fetch_usage_blocking(force);
        let anthropic_v = match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(m.anthropic.fetch_usage(force)),
            Err(_) => json!({"available": false, "limits": []}),
        };
        json!({"available": true, "anthropic": anthropic_v, "antigravity": antigravity_v})
    });
    // Runs on the blocking pool (the gateway calls hooks through `blocking`).
    let (mgr, cx, c) = (terminals.clone(), codex.clone(), cell.clone());
    let transcript_codex: remote::gateway::TranscriptCodexFn = Arc::new(move |s, before, limit| {
        let tracker = c.get().map(|m| m.tracker.clone());
        cx.transcript(&mgr, s, tracker.as_deref(), before, limit as i64, "messages")
    });
    // Framework reads are async; the hooks run on a blocking thread, which may
    // block on the runtime handle.
    let fw = framework.clone();
    let orch_runs: Arc<dyn Fn() -> serde_json::Value + Send + Sync> = Arc::new(move || {
        let fw = fw.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(async move {
                let base = fw.base_url();
                fw.fetch_orch_runs(&base).await
            }),
            Err(_) => json!({"up": false, "reason": "unavailable", "runs": []}),
        }
    });
    let fw = framework.clone();
    let orch_events: Arc<dyn Fn(Option<i64>) -> serde_json::Value + Send + Sync> = Arc::new(move |since| {
        let fw = fw.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(async move {
                let base = fw.base_url();
                fw.fetch_orch_events(&base, since).await
            }),
            Err(_) => json!({"up": false, "reason": "unavailable", "events": []}),
        }
    });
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
    let h_api = harness.clone();
    let harness_models = Arc::new(move || h_api.list_models());
    let ag_list = agents.clone();
    let list_approvals = Arc::new(move || ag_list.pending_approvals());
    let ag_ans = agents.clone();
    let answer_approval: remote::gateway::AnswerApprovalFn = Arc::new(move |id, approve| {
        let ag = ag_ans.clone();
        Box::pin(async move { ag.decide_approval(&id, approve).await })
    });
    let (mgr_e, c_e, cx_e, agy_e) = (terminals.clone(), cell.clone(), codex.clone(), antigravity.clone());
    let session_enrich: remote::gateway::SessionEnrichFn = Arc::new(move |s| {
        use remote::gateway::SessionEnrichment;
        use serde_json::Value;
        let tracker = c_e.get().map(|m| m.tracker.clone());
        let mut out = SessionEnrichment { usage: Value::Null, live_model: Value::Null, preview: None, updated_at: None };
        let clip_preview = |role: &str, text: &str, ts: Value| -> Option<Value> {
            let collapsed = preview::strip_markdown(text).split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                return None;
            }
            let clipped = if collapsed.chars().count() > preview::MAX_PREVIEW_TEXT_LEN {
                let cut: String = collapsed.chars().take(preview::MAX_PREVIEW_TEXT_LEN).collect();
                format!("{}…", cut.trim_end())
            } else {
                collapsed
            };
            Some(json!({"role": role, "text": clipped, "timestamp": ts}))
        };
        let model_window = |model: &str| -> Option<i64> {
            let ml = model.to_lowercase();
            if ml.contains("[1m]") || ml.contains("1m") {
                Some(1_000_000)
            } else if ml.starts_with("claude-") || matches!(ml.as_str(), "opus" | "sonnet" | "haiku") {
                Some(200_000)
            } else {
                None
            }
        };
        match s.harness.as_str() {
            "claude-code" => {
                let (tr_ctx, tr_model) = {
                    let t = s.tracker.lock().unwrap_or_else(|p| p.into_inner());
                    (t.context_percent(), t.live_model.clone())
                };
                let meta_model = s.meta.lock().unwrap_or_else(|p| p.into_inner()).live_model.clone();
                if let Some(tr) = tracker.as_deref() {
                    let summary = tr.session_summary(&s.id);
                    let latest = tr.latest_turn(&s.id);
                    let total = summary.get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let input_tokens = (total > 0).then(|| {
                        summary.get("input_tokens").and_then(Value::as_i64).unwrap_or(0)
                            + summary.get("cache_creation_tokens").and_then(Value::as_i64).unwrap_or(0)
                            + summary.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0)
                    });
                    let output_tokens = (total > 0).then(|| summary.get("output_tokens").and_then(Value::as_i64).unwrap_or(0));
                    let cost_usd = (total > 0).then(|| summary.get("est_cost_usd").cloned()).flatten();
                    let latest_model = latest.as_ref().and_then(|l| l.get("model").and_then(Value::as_str)).filter(|m| !m.is_empty()).map(str::to_string);
                    let context_used = latest.as_ref().map(|l| {
                        l.get("input_tokens").and_then(Value::as_i64).unwrap_or(0)
                            + l.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0)
                    });
                    let launch_model = s.meta.lock().unwrap_or_else(|p| p.into_inner()).model.clone();
                    let eff_model = tr_model.as_deref().or(meta_model.as_deref()).or(latest_model.as_deref()).unwrap_or(&launch_model);
                    let context_window = context_used.and_then(|_| model_window(eff_model));
                    let context_pct = tr_ctx.or_else(|| match (context_used, context_window) {
                        (Some(u), Some(w)) if w > 0 => Some(((u as f64 / w as f64) * 100.0).round().clamp(0.0, 100.0) as i64),
                        _ => None,
                    });
                    if let Some(m) = tr_model.or(meta_model).or(latest_model).filter(|m| !m.is_empty()) {
                        out.live_model = json!(m);
                    }
                    if total > 0 || context_pct.is_some() || context_used.is_some() {
                        out.usage = json!({
                            "context_used": context_used,
                            "context_window": context_window,
                            "context_pct": context_pct,
                            "input_tokens": input_tokens,
                            "output_tokens": output_tokens,
                            "cost_usd": cost_usd,
                        });
                    }
                } else if tr_ctx.is_some() {
                    out.usage = json!({
                        "context_used": null,
                        "context_window": null,
                        "context_pct": tr_ctx,
                        "input_tokens": null,
                        "output_tokens": null,
                        "cost_usd": null,
                    });
                    if let Some(m) = tr_model.or(meta_model).filter(|m| !m.is_empty()) {
                        out.live_model = json!(m);
                    }
                }
            }
            "codex" => {
                let data = cx_e.refresh(&mgr_e, s, tracker.as_deref());
                if data.get("usage_available").and_then(Value::as_bool) == Some(true) {
                    let ctx_used = data.get("context_tokens").and_then(Value::as_i64);
                    let ctx_win = data.get("context_window").and_then(Value::as_i64);
                    let ctx_pct = match (ctx_used, ctx_win) {
                        (Some(u), Some(w)) if w > 0 => Some(((u as f64 / w as f64) * 100.0).round().clamp(0.0, 100.0) as i64),
                        _ => None,
                    };
                    let input_tokens = data.get("input_tokens").and_then(Value::as_i64).or_else(|| data.get("total_tokens").and_then(Value::as_i64));
                    let output_tokens = data.get("output_tokens").and_then(Value::as_i64);
                    let cost_usd = data.get("est_cost_usd").cloned().unwrap_or(Value::Null);
                    out.usage = json!({
                        "context_used": ctx_used,
                        "context_window": ctx_win,
                        "context_pct": ctx_pct,
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "cost_usd": cost_usd,
                    });
                }
                if let Some(m) = data.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                    out.live_model = json!(m);
                }
                let page = cx_e.transcript(&mgr_e, s, tracker.as_deref(), None, 5, "messages");
                if let Some(rows) = page.get("messages").and_then(Value::as_array) {
                    if let Some(last) = rows.iter().rev().find(|r| matches!(r.get("role").and_then(Value::as_str), Some("user" | "assistant")) && r.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty())) {
                        let role = last.get("role").and_then(Value::as_str).unwrap_or("assistant");
                        let text = last.get("text").and_then(Value::as_str).unwrap_or("");
                        let ts = last.get("timestamp").cloned().unwrap_or(Value::Null);
                        out.updated_at = ts.as_str().filter(|t| !t.is_empty()).map(str::to_string);
                        out.preview = clip_preview(role, text, ts);
                    }
                }
            }
            "antigravity" => {
                let info = agy_e.refresh(&mgr_e, s, tracker.as_deref());
                let (pv, up) = agy_e.preview_and_updated_at(&mgr_e, s);
                out.preview = pv;
                out.updated_at = up;
                if let Some(m) = info.get("live_model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                    out.live_model = json!(m);
                }
                let ctx_used = info.get("context_tokens").and_then(Value::as_i64);
                let ctx_win = info.get("context_window").and_then(Value::as_i64);
                let ctx_pct = info.get("context_percent").and_then(Value::as_i64);
                let (inp, out_t, cost) = if let Some(tr) = tracker.as_deref() {
                    let sum = tr.session_summary(&s.id);
                    let total = sum.get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
                    if total > 0 {
                        (
                            Some(sum.get("input_tokens").and_then(Value::as_i64).unwrap_or(0) + sum.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0)),
                            Some(sum.get("output_tokens").and_then(Value::as_i64).unwrap_or(0)),
                            sum.get("est_cost_usd").cloned().unwrap_or(Value::Null),
                        )
                    } else {
                        (None, None, Value::Null)
                    }
                } else {
                    let t = s.tracker.lock().unwrap_or_else(|p| p.into_inner());
                    if t.total_tokens > 0 {
                        (Some(t.total_tokens as i64), None, json!(t.total_cost))
                    } else {
                        (None, None, Value::Null)
                    }
                };
                if ctx_pct.is_some() || ctx_used.is_some() || inp.is_some() {
                    out.usage = json!({
                        "context_used": ctx_used,
                        "context_window": ctx_win,
                        "context_pct": ctx_pct,
                        "input_tokens": inp,
                        "output_tokens": out_t,
                        "cost_usd": cost,
                    });
                }
            }
            _ => {
                let pty_msgs = remote::messages::pty_messages(s, &[]);
                if let Some(last) = pty_msgs.iter().rev().find_map(|m| {
                    let role = m.get("role").and_then(Value::as_str)?;
                    let text = m.get("blocks").and_then(Value::as_array)?.iter().find_map(|b| b.get("text").and_then(Value::as_str))?;
                    let ts = m.get("timestamp").cloned().unwrap_or(Value::Null);
                    clip_preview(role, text, ts)
                }) {
                    out.preview = Some(last);
                }
            }
        }
        out
    });
    remote::Hooks {
        messages_claude: Some(messages_claude),
        messages_antigravity: Some(messages_antigravity),
        usage_limits: Some(usage_limits),
        transcript_codex: Some(transcript_codex),
        upload_dir: Some(upload_dir),
        save_upload: Some(save_upload),
        anthropic_models: Some(anthropic_models),
        harness_models: Some(harness_models),
        recent_workdirs: Some(recent_workdirs),
        subagents: Some(subagents_fn),
        subagent_report: Some(subagent_report),
        list_approvals: Some(list_approvals),
        answer_approval: Some(answer_approval),
        session_enrich: Some(session_enrich),
        orch_runs: Some(orch_runs),
        orch_events: Some(orch_events),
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
            codex: svc.codex.clone(),
            antigravity: svc.antigravity.clone(),
            mailbox: svc.mailbox.clone(),
            events: svc.events.clone(),
        })),
        system_routes::router(svc.system.clone()),
        agents::router(svc.agents.clone()),
        hooks::router(Arc::new(hooks::HooksApi { agents: svc.agents.clone(), events: svc.events.clone() })),
        mailbox::router(svc.mailbox.clone()),
        subagents::router(svc.terminals.clone()),
        svc.remote.router(),
        svc.remote.handshake_router(),
        providers::router(svc.providers.clone()),
        harness::router(svc.harness.clone()),
        framework::router(svc.framework.clone()),
        settings_keys::router(Arc::new(settings_keys::KeysApi::new(svc.store.clone()))),
        logs::router(svc.logs.clone()),
        background_image::router(Arc::new(background_image::BackgroundApi::new(svc.data_dir.clone()))),
        dictation::router(svc.dictation.clone()),
        attention::router(svc.attention.clone()),
        events::EventBus::router(svc.events.clone()),
        runlog::router(Arc::new(runlog::RunlogApi::global().with_roots({
            let (mgr_r, data_dir_r) = (svc.terminals.clone(), svc.data_dir.clone());
            Arc::new(move || {
                let mut out: Vec<PathBuf> = mgr_r
                    .all()
                    .into_iter()
                    .map(|s| s.working_dir.clone())
                    .filter(|w| !w.is_empty())
                    .map(PathBuf::from)
                    .collect();
                if let Ok(raw) = std::fs::read_to_string(data_dir_r.join("remote_locations.json")) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(arr) = v.get("locations").and_then(serde_json::Value::as_array) {
                            for item in arr {
                                if let Some(p) = item.get("path").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
                                    out.push(PathBuf::from(p));
                                }
                            }
                        }
                    }
                }
                out
            })
        }))),
        review::router(Arc::new(review::ReviewApi::new(svc.terminals.clone()))),
        fleet::router(Arc::new(fleet::FleetApi::new(svc.terminals.clone()))),
        harness_config::router(Arc::new(harness_config::HarnessConfigApi::new(svc.home.clone()))),
        profiles::router(Arc::new(profiles::ProfilesApi::new(&svc.data_dir))),
        cli_health::router(Arc::new(cli_health::CliHealthApi::new())),
        harness_registry::router(Arc::new(harness_registry::HarnessRegistryApi {
            registry: harness_registry::HarnessRegistry::new(&svc.data_dir),
        })),
    ];
    {
        let mgr = svc.terminals.clone();
        let shim = Arc::new(vllm_shim::ShimApi::new(
            svc.providers.clone(),
            tracker.clone(),
            Arc::new(move |tid: &str| mgr.get_terminal(tid).map(|s| s.working_dir.clone()).filter(|w| !w.is_empty())),
        ));
        sub_routers.push(vllm_shim::router(shim.clone()));
        sub_routers.push(lmstudio_proxy::router(shim));
    }
    if let Some(m3) = m3 {
        let names: usage::NameLookup = Arc::new(move |tid: &str| mgr.all().into_iter().find(|s| s.id == tid).map(|s| s.name()));
        let usage_api = Arc::new(usage::UsageApi::new(m3.tracker.clone()).with_names(names));
        sub_routers.push(usage::router::<()>(usage_api).layer(guard()));
        sub_routers.push(pricing::router::<()>(m3.pricing.clone()).layer(guard()));
        sub_routers.push(spend::router::<()>(m3.spend.clone()).layer(guard()));
        sub_routers.push(anthropic_usage::router::<()>(m3.anthropic.clone()).layer(guard()));
        sub_routers.push(antigravity::router::<()>(m3.antigravity_usage.clone()).layer(guard()));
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
