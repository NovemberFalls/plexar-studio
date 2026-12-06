//! Mirrors web/tests/test_origin_guard.py. Every negative arm has a positive twin.

use studio_server::origin_guard::*;

fn env() -> GuardEnv {
    GuardEnv::defaults()
}

#[test]
fn loopback_hosts_accepted() {
    for h in ["127.0.0.1", "127.0.0.1:8520", "localhost", "localhost:8520", "LOCALHOST:8520", "[::1]:8520", "::1"] {
        assert!(is_loopback_host(h), "{h}");
    }
}

#[test]
fn non_loopback_hosts_refused() {
    for h in ["", "evil.example", "evil.example:8520", "127.0.0.1.evil.example", "localhost.evil.example", "192.168.1.5:8520", "0.0.0.0:8520"] {
        assert!(!is_loopback_host(h), "{h}");
    }
}

#[test]
fn rebinding_sends_no_origin_at_all_which_is_why_the_host_clause_exists() {
    let e = env();
    assert!(check_http(&e, "evil.example", None).is_some());
    assert!(check_websocket(&e, "evil.example", None).is_some());
    assert!(check_http(&e, "evil.example", Some("http://evil.example")).is_some());
    // positive twin: the same absent-Origin request on a loopback Host passes
    assert!(check_http(&e, "127.0.0.1:8520", None).is_none());
}

#[test]
fn origin_127_and_localhost_are_one_origin() {
    let allowed = allowed_origins(&env());
    assert!(allowed.contains("http://localhost:8520"));
    assert!(!allowed.contains("http://127.0.0.1:8520"));
    assert!(check_http(&env(), "127.0.0.1:8520", Some("http://127.0.0.1:8520")).is_none());
    // the Python app's port is NOT ours
    assert!(check_http(&env(), "127.0.0.1:8520", Some("http://localhost:8420")).is_some());
}

#[test]
fn dev_popout_origin_is_allowed_by_default() {
    assert!(check_websocket(&env(), "localhost:8520", Some("http://localhost:5175")).is_none());
    // twin: the Python app's dev port is not
    assert!(check_websocket(&env(), "localhost:8520", Some("http://localhost:5174")).is_some());
}

#[test]
fn tauri_embedded_origin_is_allowed() {
    assert!(check_http(&env(), "127.0.0.1:8520", Some("https://tauri.localhost")).is_none());
    assert!(check_websocket(&env(), "127.0.0.1:8520", Some("https://tauri.localhost")).is_none());
    // twin: a lookalike is not
    assert!(check_http(&env(), "127.0.0.1:8520", Some("https://tauri.localhost.evil.example")).is_some());
}

#[test]
fn websocket_refuses_absent_origin_but_http_allows_it() {
    assert!(check_websocket(&env(), "127.0.0.1:8520", None).is_some());
    assert!(check_websocket(&env(), "127.0.0.1:8520", Some("")).is_some());
    assert!(check_http(&env(), "127.0.0.1:8520", None).is_none());
    // twin
    assert!(check_websocket(&env(), "127.0.0.1:8520", Some("http://localhost:8520")).is_none());
}

#[test]
fn origin_null_is_refused_not_treated_as_absent() {
    assert!(check_websocket(&env(), "127.0.0.1:8520", Some("null")).is_some());
    assert!(check_http(&env(), "127.0.0.1:8520", Some("null")).is_some());
}

#[test]
fn allowlist_is_actually_read() {
    let mut e = env();
    assert!(check_http(&e, "127.0.0.1:8520", Some("https://evil.example")).is_some());
    e.dev_origins = "https://evil.example".into();
    assert!(check_http(&e, "127.0.0.1:8520", Some("https://evil.example")).is_none());
}

#[test]
fn host_clause_stands_down_when_operator_binds_lan() {
    let mut e = env();
    assert!(check_http(&e, "192.168.1.5:8520", None).is_some());
    e.bind_host = "0.0.0.0".into();
    assert!(check_http(&e, "192.168.1.5:8520", None).is_none());
    assert!(check_http(&e, "192.168.1.5:8520", Some("https://evil.example")).is_some());
}

#[test]
fn port_is_read_not_hardcoded_twice() {
    let mut e = env();
    e.port = "8521".into();
    assert!(allowed_origins(&e).contains("http://localhost:8521"));
    assert!(!allowed_origins(&e).contains("http://localhost:8520"));
}

#[test]
fn remote_v1_paths_are_exempt() {
    for p in ["/remote/v1", "/remote/v1/", "/remote/v1/hello", "/remote/v1/sessions/abc/stream"] {
        assert!(is_remote_path(p), "{p}");
    }
}

#[test]
fn everything_else_keeps_both_clauses() {
    for p in ["/remote/v10/x", "/remote/v1x", "/remote", "/api/remote/pairings", "/api/terminals", "/", "/ws/terminal/x"] {
        assert!(!is_remote_path(p), "{p}");
        assert!(!is_origin_exempt(p), "{p}");
    }
}

#[test]
fn the_handshake_is_exempt_through_the_one_arbiter() {
    assert!(is_origin_exempt("/.well-known/plexar"));
    assert!(is_origin_exempt("/remote/v1/hello"));
}

#[test]
fn the_handshake_exemption_is_exactly_one_path() {
    for p in ["/.well-known/plexar/", "/.well-known/plexar/x", "/.well-known/plexarx", "/.well-known/other"] {
        assert!(!is_origin_exempt(p), "{p}");
    }
}
