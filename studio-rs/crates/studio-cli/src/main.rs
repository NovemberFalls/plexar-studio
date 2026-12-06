//! `plexar-studio-cli`: exit 0 ok, 1 refused, 2 not inside a Studio pane (or a
//! usage error), 3 a wait timed out / stalled / did not match, a clear was not
//! confirmed, or an approval is denied / expired / failed / still pending.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(studio_cli::run_process(&args));
}
