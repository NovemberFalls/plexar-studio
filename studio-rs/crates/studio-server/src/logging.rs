//! Logging to `<data>/logs/studio.log` and stderr.
//!
//! Unlike the Python app (where uvicorn's dictConfig once stripped handlers and
//! hid the bind error), there is one subscriber for the whole process, so a
//! startup failure is in the file. `RUST_LOG` overrides the default filter.

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Install the subscriber. Keep the guard alive for the process lifetime, or
/// buffered lines are lost at exit.
pub fn init(log_dir: &std::path::Path) -> Option<WorkerGuard> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let stderr = fmt::layer().with_writer(std::io::stderr).with_target(true);

    match std::fs::create_dir_all(log_dir) {
        Ok(()) => {
            let appender = tracing_appender::rolling::never(log_dir, "studio.log");
            let (nb, guard) = tracing_appender::non_blocking(appender);
            let file = fmt::layer().with_writer(nb).with_ansi(false).with_target(true);
            tracing_subscriber::registry().with(filter).with(stderr).with(file).init();
            Some(guard)
        }
        Err(e) => {
            tracing_subscriber::registry().with(filter).with(stderr).init();
            tracing::error!("could not create log dir {}: {e}; logging to stderr only", log_dir.display());
            None
        }
    }
}
