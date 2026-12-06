//! Decide, BEFORE binding, what to do about whoever already holds the port.
//! A port of `web/instance_guard.py`:
//!
//! * `Free`    - nobody listens; bind.
//! * `Healthy` - one of OUR sidecars serves the port and answers
//!   `GET /api/version`; exit `ATTACH_EXIT_CODE` (3) so the window attaches.
//! * `Hung`    - one of OUR sidecars holds the port and has been silent for
//!   `HUNG_AFTER`; terminate it, then re-inspect.
//! * `Foreign` - anyone else, or an unidentifiable holder. Never touched.
//!
//! THE ONE INVARIANT: a process is terminated only when its executable
//! basename is in `SIDECAR_NAMES`, enforced twice (here in `inspect_port`, and
//! again as a real `if` in `resolve_port`). `SIDECAR_NAMES` holds ONLY this
//! app's binaries, never the Python Studio's: each app kills only its own.
//!
//! This module is blocking (sleeps, probes, process table); call it before the
//! async runtime serves anything, or from `spawn_blocking`.

use std::time::{Duration, Instant};

pub const ATTACH_EXIT_CODE: i32 = 3;
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
pub const HUNG_AFTER: Duration = Duration::from_secs(10);
pub const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Every executable name Plexar Studio Rust ships its server under. Lowercase.
pub const SIDECAR_NAMES: [&str; 4] = [
    "plexar-studio-rust-server.exe",
    "plexar-studio-rust-server-x86_64-pc-windows-msvc.exe",
    "plexar-studio-rust-server",
    "plexar-studio-rust-server-x86_64-unknown-linux-gnu",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    Free,
    Healthy,
    Hung,
    Foreign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortVerdict {
    pub state: PortState,
    pub pid: Option<u32>,
    pub name: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Listener {
    pub ip: String,
    pub port: u16,
    pub pid: Option<u32>,
}

pub enum TerminateOutcome {
    Terminated,
    AlreadyGone,
    Failed(String),
}

/// Everything the guard reads or does to the machine. Tests replace it.
pub trait PortEnv {
    fn listeners(&self) -> Result<Vec<Listener>, String>;
    fn process_name(&self, pid: u32) -> Option<String>;
    fn probe(&self, port: u16) -> bool;
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
    fn terminate(&self, pid: u32) -> TerminateOutcome;
}

pub fn is_sidecar_name(name: &str) -> bool {
    SIDECAR_NAMES.contains(&name)
}

fn basename(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).to_lowercase();
    if base.is_empty() { None } else { Some(base) }
}

fn address_matches(host: &str, listen_ip: &str) -> bool {
    let ip = listen_ip.trim().to_lowercase();
    let wanted = host.trim().to_lowercase();
    const WILDCARD: [&str; 3] = ["0.0.0.0", "::", ""];
    const LOOPBACK: [&str; 3] = ["127.0.0.1", "::1", "localhost"];
    if WILDCARD.contains(&ip.as_str()) {
        return true;
    }
    if LOOPBACK.contains(&wanted.as_str()) && LOOPBACK.contains(&ip.as_str()) {
        return true;
    }
    ip == wanted
}

/// Classify the port WITHOUT changing anything. Never kills, never binds.
pub fn inspect_port(env: &dyn PortEnv, host: &str, port: u16) -> PortVerdict {
    let entries = match env.listeners() {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!("Could not enumerate TCP listeners: {e}");
            return PortVerdict {
                state: PortState::Foreign,
                pid: None,
                name: None,
                detail: format!(
                    "Port {port} could not be inspected (the connection table is unreadable), \
                     so its holder could not be identified; refusing to touch it."
                ),
            };
        }
    };

    let Some(holder) = entries.iter().find(|l| l.port == port && address_matches(host, &l.ip)) else {
        return PortVerdict { state: PortState::Free, pid: None, name: None, detail: format!("Nothing is listening on port {port}.") };
    };

    let pid = holder.pid;
    let name = pid.and_then(|p| env.process_name(p)).and_then(|n| basename(&n));

    let (Some(pid), Some(name)) = (pid, name) else {
        return PortVerdict {
            state: PortState::Foreign,
            pid,
            name: None,
            detail: format!("Port {port} is held by a process that could not be identified (PID {pid:?}); refusing to touch it."),
        };
    };

    if !is_sidecar_name(&name) {
        return PortVerdict {
            state: PortState::Foreign,
            pid: Some(pid),
            detail: format!("Port {port} is held by {name} (PID {pid}), which is not a Plexar Studio Rust sidecar."),
            name: Some(name),
        };
    }

    let started = env.now();
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        if env.probe(port) {
            return PortVerdict {
                state: PortState::Healthy,
                pid: Some(pid),
                detail: format!("{name} (PID {pid}) is serving port {port} and answered GET /api/version."),
                name: Some(name),
            };
        }
        if env.now().duration_since(started) >= HUNG_AFTER {
            return PortVerdict {
                state: PortState::Hung,
                pid: Some(pid),
                detail: format!(
                    "{name} (PID {pid}) holds port {port} but did not answer GET /api/version in {}s ({attempts} probes).",
                    HUNG_AFTER.as_secs()
                ),
                name: Some(name),
            };
        }
        env.sleep(PROBE_INTERVAL);
    }
}

/// Inspect, and clear the port if a HUNG sidecar of ours holds it. After a
/// termination the SECOND inspection is returned, never the stale `Hung`.
pub fn resolve_port(env: &dyn PortEnv, host: &str, port: u16) -> PortVerdict {
    let verdict = inspect_port(env, host, port);
    match verdict.state {
        PortState::Free => return verdict,
        PortState::Healthy => {
            tracing::info!("Plexar Studio Rust already running on port {port} (PID {:?}, {:?}); attaching to it", verdict.pid, verdict.name);
            return verdict;
        }
        PortState::Foreign => {
            tracing::error!("Port {port} is held by {:?} (PID {:?}), which is not a Plexar Studio Rust sidecar; refusing to touch it", verdict.name, verdict.pid);
            return verdict;
        }
        PortState::Hung => {}
    }

    tracing::error!("Port {port} is held by a hung Plexar Studio Rust sidecar: {}", verdict.detail);

    // THE KILL GATE, as a real branch (not a debug_assert, which release strips).
    let name_ok = verdict.name.as_deref().is_some_and(is_sidecar_name);
    let Some(pid) = verdict.pid.filter(|_| name_ok) else {
        tracing::error!("Refusing to terminate PID {:?}: {:?} is not a Plexar Studio Rust sidecar", verdict.pid, verdict.name);
        return verdict;
    };

    match env.terminate(pid) {
        TerminateOutcome::Terminated => tracing::info!("Terminated hung sidecar {:?} (PID {pid})", verdict.name),
        TerminateOutcome::AlreadyGone => tracing::info!("Hung sidecar (PID {pid}) had already exited"),
        TerminateOutcome::Failed(e) => tracing::error!("Could not terminate hung sidecar PID {pid}: {e}"),
    }

    let fin = inspect_port(env, host, port);
    tracing::info!("Port {port} after clearing the hung sidecar: {}", fin.detail);
    fin
}

// ---------------------------------------------------------------------------
// The real machine
// ---------------------------------------------------------------------------

pub struct SystemPortEnv;

impl PortEnv for SystemPortEnv {
    fn listeners(&self) -> Result<Vec<Listener>, String> {
        use netstat2::{get_sockets_info, AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState};
        let socks = get_sockets_info(AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6, ProtocolFlags::TCP)
            .map_err(|e| e.to_string())?;
        Ok(socks
            .into_iter()
            .filter_map(|s| match s.protocol_socket_info {
                ProtocolSocketInfo::Tcp(t) if t.state == TcpState::Listen => Some(Listener {
                    ip: t.local_addr.to_string(),
                    port: t.local_port,
                    pid: s.associated_pids.first().copied(),
                }),
                _ => None,
            })
            .collect())
    }

    fn process_name(&self, pid: u32) -> Option<String> {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        let p = Pid::from_u32(pid);
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[p]), true, ProcessRefreshKind::nothing());
        sys.process(p).map(|pr| pr.name().to_string_lossy().into_owned())
    }

    fn probe(&self, port: u16) -> bool {
        probe_version(port)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
    }

    fn terminate(&self, pid: u32) -> TerminateOutcome {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        let p = Pid::from_u32(pid);
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[p]), true, ProcessRefreshKind::nothing());
        let Some(proc_) = sys.process(p) else { return TerminateOutcome::AlreadyGone };
        if !proc_.kill() {
            return TerminateOutcome::Failed("kill() refused".into());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[p]), true, ProcessRefreshKind::nothing());
            if sys.process(p).is_none() {
                return TerminateOutcome::Terminated;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        TerminateOutcome::Failed("still running 5s after kill()".into())
    }
}

/// True when `GET http://127.0.0.1:{port}/api/version` answers 200 with a JSON
/// object carrying an "app" key. No Origin is sent (same-origin shape).
pub fn probe_version(port: u16) -> bool {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) else { return false };
    let _ = s.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = s.set_write_timeout(Some(PROBE_TIMEOUT));
    let req = format!("GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = s.take(65536).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    if !text.starts_with("HTTP/1.1 200") {
        return false;
    }
    let Some(body) = text.split_once("\r\n\r\n").map(|(_, b)| b) else { return false };
    matches!(serde_json::from_str::<serde_json::Value>(body.trim()), Ok(serde_json::Value::Object(m)) if m.contains_key("app"))
}
