//! Bounded-context namespaces re-exporting flat crate-root modules.

pub mod terminal {
    pub use crate::{
        pty,
        pty_manager,
        injection,
        pending,
        state_tracker,
        terminal_history,
        terminal_routes,
        preview,
    };
}

pub mod sessions {
    pub use crate::{
        agents,
        attention,
        codex,
        codex_bind,
        fleet,
        hooks,
        jsonl_discovery,
        mailbox,
        session_routes,
        subagents,
        transcripts,
    };
}

pub mod billing {
    pub use crate::{
        anthropic_usage,
        m3_support,
        pricing,
        spend,
        usage,
        BillingCell,
        BillingStores,
    };
}

pub mod network {
    pub use crate::{
        account,
        api_guard,
        origin_guard,
        remote,
        routes,
        uploads,
    };
}

pub mod harnesses {
    pub use crate::{
        cli_health,
        framework,
        harness,
        harness_config,
        harness_registry,
        launch,
        profiles,
    };
}

pub mod engine {
    pub use crate::{
        dictation,
        lmstudio_proxy,
        providers,
        vllm_shim,
        window_watchdog,
    };
}

pub mod ops {
    pub use crate::{
        app_paths,
        background_image,
        events,
        importer,
        instance_guard,
        logging,
        logs,
        process,
        review,
        runlog,
        settings,
        settings_keys,
        system_routes,
        temp_sweep,
    };
}