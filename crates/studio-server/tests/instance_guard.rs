//! Instance-guard verdicts with a fake machine (mirrors test_instance_guard.py).

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use studio_server::instance_guard::*;

struct Fake {
    listeners: RefCell<Vec<Listener>>,
    names: Vec<(u32, &'static str)>,
    probe_ok: bool,
    /// The app version the holder reports. None = "the same as ours".
    version: RefCell<Option<&'static str>>,
    clock: Cell<Instant>,
    killed: RefCell<Vec<u32>>,
    table_error: bool,
}

impl Fake {
    fn new(holder: Option<(u32, &'static str)>, probe_ok: bool) -> Self {
        let listeners = holder.map(|(pid, _)| vec![Listener { ip: "127.0.0.1".into(), port: 8520, pid: Some(pid) }]).unwrap_or_default();
        Fake {
            listeners: RefCell::new(listeners),
            names: holder.into_iter().collect(),
            probe_ok,
            version: RefCell::new(None),
            clock: Cell::new(Instant::now()),
            killed: RefCell::new(vec![]),
            table_error: false,
        }
    }
}

impl PortEnv for Fake {
    fn listeners(&self) -> Result<Vec<Listener>, String> {
        if self.table_error { Err("denied".into()) } else { Ok(self.listeners.borrow().clone()) }
    }
    fn process_name(&self, pid: u32) -> Option<String> {
        self.names.iter().find(|(p, _)| *p == pid).map(|(_, n)| n.to_string())
    }
    fn probe(&self, _port: u16) -> bool { self.probe_ok }
    fn probe_app_version(&self, port: u16) -> Option<String> {
        match (*self.version.borrow(), self.probe(port)) {
            (Some(v), _) => Some(v.to_string()),
            (None, true) => Some(studio_server::routes::APP_VERSION.to_string()),
            (None, false) => None,
        }
    }
    fn now(&self) -> Instant { self.clock.get() }
    fn sleep(&self, d: Duration) { self.clock.set(self.clock.get() + d) }
    fn terminate(&self, pid: u32) -> TerminateOutcome {
        self.killed.borrow_mut().push(pid);
        self.listeners.borrow_mut().clear();
        TerminateOutcome::Terminated
    }
}

#[test]
fn free_when_nothing_listens() {
    let f = Fake::new(None, false);
    assert_eq!(inspect_port(&f, "127.0.0.1", 8520).state, PortState::Free);
}

#[test]
fn a_listener_on_another_port_is_free() {
    let f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), true);
    f.listeners.borrow_mut()[0].port = 9999;
    assert_eq!(inspect_port(&f, "127.0.0.1", 8520).state, PortState::Free);
}

#[test]
fn wildcard_listener_counts_as_holding_the_port() {
    let f = Fake::new(Some((10, "nginx.exe")), false);
    f.listeners.borrow_mut()[0].ip = "0.0.0.0".into();
    assert_eq!(inspect_port(&f, "127.0.0.1", 8520).state, PortState::Foreign);
}

#[test]
fn healthy_sidecar_of_ours_means_attach() {
    let f = Fake::new(Some((10, "C:\\x\\Plexar-Studio-Rust-Server.exe")), true);
    let v = resolve_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Healthy);
    assert!(f.killed.borrow().is_empty());
    assert_eq!(ATTACH_EXIT_CODE, 3);
}

#[test]
fn hung_sidecar_of_ours_is_terminated_then_reinspected() {
    let f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), false);
    let v = inspect_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Hung);
    let f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), false);
    let v = resolve_port(&f, "127.0.0.1", 8520);
    assert_eq!(*f.killed.borrow(), vec![10]);
    assert_eq!(v.state, PortState::Free, "the SECOND inspection is returned");
}

#[test]
fn hung_is_only_declared_after_hung_after() {
    let f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), false);
    let start = f.clock.get();
    inspect_port(&f, "127.0.0.1", 8520);
    assert!(f.clock.get().duration_since(start) >= HUNG_AFTER);
}

#[test]
fn foreign_holder_is_never_touched_even_if_silent() {
    let f = Fake::new(Some((10, "nginx.exe")), false);
    let v = resolve_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Foreign);
    assert!(f.killed.borrow().is_empty());
}

#[test]
fn the_python_studio_sidecar_is_foreign_to_us() {
    for name in ["plexar-studio-server.exe", "cockpit-server.exe", "claude-cockpit.exe", "plexar-studio-rust.exe", "plexar-studio.exe"] {
        let f = Fake::new(Some((10, name)), false);
        let v = resolve_port(&f, "127.0.0.1", 8520);
        assert_eq!(v.state, PortState::Foreign, "{name}");
        assert!(f.killed.borrow().is_empty(), "{name}");
    }
}

#[test]
fn unidentifiable_holder_is_foreign() {
    let f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), true);
    f.listeners.borrow_mut()[0].pid = None;
    assert_eq!(resolve_port(&f, "127.0.0.1", 8520).state, PortState::Foreign);
    let mut f = Fake::new(Some((10, "plexar-studio-rust-server.exe")), true);
    f.names.clear();
    assert_eq!(resolve_port(&f, "127.0.0.1", 8520).state, PortState::Foreign);
    assert!(f.killed.borrow().is_empty());
}

#[test]
fn unreadable_connection_table_is_foreign() {
    let mut f = Fake::new(None, false);
    f.table_error = true;
    assert_eq!(resolve_port(&f, "127.0.0.1", 8520).state, PortState::Foreign);
}

#[test]
fn sidecar_names_are_ours_only() {
    assert!(is_sidecar_name("plexar-studio-rust-server.exe"));
    assert!(!is_sidecar_name("plexar-studio-server.exe"));
}

/// After the 3.0.0 update an orphaned PYTHON sidecar (it outlives its window by
/// design) may still be running as plexar-studio-server.exe. It must never be
/// mistaken for ours, so it may never appear in SIDECAR_NAMES in any spelling.
#[test]
fn sidecar_names_never_include_the_python_sidecar() {
    for n in studio_server::instance_guard::SIDECAR_NAMES {
        let l = n.to_ascii_lowercase();
        assert!(!l.starts_with("plexar-studio-server"), "{n}");
    }
    assert!(!studio_server::instance_guard::SIDECAR_NAMES.contains(&"plexar-studio-server.exe"));
}

/// A sidecar of OURS answering with another version is a leftover install, not
/// something to attach to: it is terminated and the port comes back free.
#[test]
fn a_different_version_on_the_port_is_stale_and_is_replaced() {
    let f = Fake::new(Some((4242, "plexar-studio-rust-server.exe")), true);
    *f.version.borrow_mut() = Some("0.1.0");
    let v = inspect_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Stale, "{}", v.detail);
    assert!(v.detail.contains("0.1.0"), "{}", v.detail);

    let v = resolve_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Free, "the SECOND inspection is returned");
    assert_eq!(*f.killed.borrow(), vec![4242]);
}

/// Our OWN version attaches, exactly as before.
#[test]
fn our_own_version_still_attaches() {
    let f = Fake::new(Some((99, "plexar-studio-rust-server.exe")), true);
    *f.version.borrow_mut() = Some(studio_server::routes::APP_VERSION);
    assert_eq!(resolve_port(&f, "127.0.0.1", 8520).state, PortState::Healthy);
    assert!(f.killed.borrow().is_empty(), "a sidecar on our version is never killed");
}

/// THE INVARIANT: a foreign process is never terminated, whatever version it claims.
#[test]
fn a_foreign_holder_claiming_another_version_is_never_killed() {
    let f = Fake::new(Some((77, "python.exe")), true);
    *f.version.borrow_mut() = Some("0.1.0");
    let v = resolve_port(&f, "127.0.0.1", 8520);
    assert_eq!(v.state, PortState::Foreign);
    assert!(f.killed.borrow().is_empty(), "foreign holders are never terminated");
}
