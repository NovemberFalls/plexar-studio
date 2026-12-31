//! `plexar-studio-cli`: a faithful port of `web/studio_cli.py`, the agent-facing
//! front of `/api/agent/*`. Runs inside a Studio pane, where `PLEXAR_STUDIO_URL`
//! and `PLEXAR_STUDIO_TOKEN` are set.
//!
//! Every command prints the server's JSON (`indent=2`, ASCII-escaped, as Python
//! did). Exit code: 0 ok, 1 refused (4xx/5xx; the error is printed), 2 not inside
//! a Studio pane (or a usage error), 3 a wait timed out / stalled / did not match,
//! a clear was not confirmed, or an approval is denied / expired / failed / still
//! pending.

pub mod argparse;
pub mod help;
pub mod pyjson;

use serde_json::{json, Map, Value};
use std::io::Read;
use std::time::{Duration, Instant};

use argparse::Args;

/// One HTTP call to Studio: `(0, body)` on success, `(1, error payload)` on any
/// refusal or transport failure. `Err(())` = not inside a pane (exit 2).
pub trait Transport {
    fn call(&self, method: &str, path: &str, body: Option<&Value>, query: &[(&str, String)], timeout: Duration) -> Result<(i32, Value), NotInPane>;
}

#[derive(Debug)]
pub struct NotInPane;

/// Python `urllib.parse.quote(s, safe="")`.
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Python `urllib.parse.quote_plus` (space becomes `+`).
fn quote_plus(s: &str) -> String {
    quote(s).replace("%20", "+")
}

pub fn build_url(base: &str, path: &str, query: &[(&str, String)]) -> String {
    let mut url = format!("{}{}", base.trim_end_matches('/'), path);
    if !query.is_empty() {
        let q: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v))).collect();
        url.push('?');
        url.push_str(&q.join("&"));
    }
    url
}

/// The real transport: `reqwest::blocking`, token in `X-Plexar-Session-Token`.
pub struct HttpTransport {
    pub base: String,
    pub token: String,
}

impl HttpTransport {
    pub fn from_env() -> Result<HttpTransport, NotInPane> {
        let base = std::env::var("PLEXAR_STUDIO_URL").unwrap_or_default().trim_end_matches('/').to_string();
        let token = std::env::var("PLEXAR_STUDIO_TOKEN").unwrap_or_default();
        if base.is_empty() || token.is_empty() {
            return Err(NotInPane);
        }
        Ok(HttpTransport { base, token })
    }
}

impl Transport for HttpTransport {
    fn call(&self, method: &str, path: &str, body: Option<&Value>, query: &[(&str, String)], timeout: Duration) -> Result<(i32, Value), NotInPane> {
        let url = build_url(&self.base, path, query);
        let client = match reqwest::blocking::Client::builder().timeout(timeout).build() {
            Ok(c) => c,
            Err(e) => return Ok((1, json!({"error": format!("Studio unreachable: {e}")}))),
        };
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
        let mut req = client.request(m, &url).header("X-Plexar-Session-Token", &self.token).header("Content-Type", "application/json");
        if let Some(b) = body {
            req = req.body(serde_json::to_vec(b).unwrap_or_default());
        }
        match req.send() {
            Ok(resp) => {
                let status = resp.status();
                let bytes = resp.bytes().map(|b| b.to_vec()).unwrap_or_default();
                if status.is_success() {
                    let v = if bytes.is_empty() { Some(json!({})) } else { serde_json::from_slice::<Value>(&bytes).ok() };
                    Ok(match v {
                        Some(v) => (0, v),
                        None => (1, json!({"error": "Studio answered with a body that is not JSON"})),
                    })
                } else {
                    let payload = serde_json::from_slice::<Value>(if bytes.is_empty() { b"{}" } else { &bytes })
                        .unwrap_or_else(|_| json!({"error": format!("HTTP {}", status.as_u16())}));
                    Ok((1, payload))
                }
            }
            Err(e) => Ok((1, json!({"error": format!("Studio unreachable: {}", reason_of(&e))}))),
        }
    }
}

fn reason_of(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        msg = s.to_string();
        src = s.source();
    }
    msg
}

fn reference(name: &str) -> String {
    quote(name)
}

fn num(v: i64) -> String {
    v.to_string()
}

struct Ctx<'a> {
    t: &'a dyn Transport,
    stdin: &'a mut dyn FnMut() -> String,
}

impl Ctx<'_> {
    fn stdin_or(&mut self, v: &str) -> String {
        if v == "-" {
            (self.stdin)()
        } else {
            v.to_string()
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>, query: &[(&str, String)], timeout: f64) -> Result<(i32, Value), NotInPane> {
        self.t.call(method, path, body.as_ref(), query, Duration::from_secs_f64(timeout.max(0.001)))
    }
}

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Block until the user answers a pending approval (or `wait_s` passes).
fn wait_approval(c: &Ctx, out: Value, wait_s: f64) -> Result<(i32, Value), NotInPane> {
    let a = out.get("approval").cloned();
    let Some(mut a) = a.filter(|a| a["status"] == "pending") else { return Ok((0, out)) };
    if wait_s <= 0.0 {
        return Ok((0, out));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait_s);
    while a["status"] == "pending" && Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
        let step = left.clamp(0.1, 120.0);
        let id = a["id"].as_str().unwrap_or("").to_string();
        let (code, got) = c.call("GET", &format!("/api/agent/approvals/{}", reference(&id)), None, &[("wait_ms", num((step * 1000.0) as i64))], step + 30.0)?;
        if code != 0 {
            return Ok((code, got));
        }
        a = got["approval"].clone();
    }
    Ok((0, json!({"approval": a})))
}

struct RosterRow {
    id: String,
    name: String,
    also: Vec<String>,
    kind: String,
    wanted: bool,
    body: Value,
}

/// agents.json rows. Accepts a plain `{"agents": [{"name", ...}]}` and the Fellwake
/// shape (`session_name`, `boot_file`, `legacy_names`, `spawn: up | on_demand | external`).
fn roster_rows(path: &str, only: Option<&str>) -> Result<Vec<RosterRow>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("{path} is not valid JSON: {e}"))?;
    let picked: Option<Vec<String>> = only.map(|o| o.split(',').map(|x| x.trim().to_string()).collect());
    let mut rows = Vec::new();
    let agents = doc.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
    for r in agents {
        let pick = |k: &str| r.get(k).filter(|v| truthy(Some(v))).and_then(Value::as_str).map(str::to_string);
        let Some(name) = pick("session_name").or_else(|| pick("name")) else { continue };
        let rid = pick("id").unwrap_or_else(|| name.clone());
        let kind = r.get("spawn").and_then(Value::as_str).unwrap_or("up").to_string();
        let wanted = match &picked {
            None => kind == "up",
            Some(p) => (p.contains(&rid) || p.contains(&name)) && kind != "external",
        };
        let prompt = pick("prompt").or_else(|| pick("boot_file").map(|b| format!("Read {b} and follow it as your standing instructions.")));
        let mut body = Map::new();
        for (k, v) in [("name", Some(name.clone())), ("harness", pick("harness")), ("model", pick("model")), ("effort", pick("effort")), ("cwd", pick("cwd")), ("prompt", prompt)] {
            if let Some(v) = v {
                body.insert(k.into(), json!(v));
            }
        }
        let also = r.get("legacy_names").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
        rows.push(RosterRow { id: rid, name, also, kind, wanted, body: Value::Object(body) });
    }
    Ok(rows)
}

/// Per row: live (your worker), live_elsewhere (another session's: `--adopt` asks
/// for it), or down (`up` spawns it). Never spawns a twin of a live name.
fn roster(c: &Ctx, a: &Args) -> Result<(i32, Value), NotInPane> {
    let (code, mine) = c.call("GET", "/api/agent/children", None, &[], 60.0)?;
    if code != 0 {
        return Ok((code, mine));
    }
    let (code, others) = c.call("GET", "/api/agent/peers", None, &[], 60.0)?;
    if code != 0 {
        return Ok((code, others));
    }
    let rows = match roster_rows(a.s("file").unwrap_or(""), a.s("only")) {
        Ok(r) => r,
        Err(e) => return Ok((1, json!({"error": e}))),
    };
    let action = a.s("action").unwrap_or("status");
    let (mut report, mut failed) = (Vec::new(), false);
    let empty = Vec::new();
    for r in rows {
        let mut names = vec![r.name.clone()];
        names.extend(r.also.clone());
        let own = mine["children"].as_array().unwrap_or(&empty).iter().find(|w| names.iter().any(|n| w["name"] == n.as_str()));
        let peer = others["peers"].as_array().unwrap_or(&empty).iter().find(|p| names.iter().any(|n| p["name"] == n.as_str()));
        let mut entry = Map::new();
        entry.insert("id".into(), json!(r.id));
        entry.insert("name".into(), json!(r.name));
        entry.insert("spawn".into(), json!(r.kind));
        if let Some(w) = own {
            entry.insert("status".into(), json!("live"));
            entry.insert("worker".into(), w["id"].clone());
            entry.insert("live_as".into(), w["name"].clone());
        } else if let Some(p) = peer {
            entry.insert("status".into(), json!("live_elsewhere"));
            entry.insert("session".into(), p["id"].clone());
            entry.insert("live_as".into(), p["name"].clone());
            entry.insert("parent_name".into(), p.get("parent_name").cloned().unwrap_or(Value::Null));
            if action == "up" && a.b("adopt") && r.wanted && !a.b("dry_run") {
                let (cd, out) = c.call("POST", "/api/agent/adopt", Some(json!({"peer": p["id"]})), &[], 60.0)?;
                entry.insert("adopt".into(), out.get("approval").cloned().unwrap_or(out));
                failed |= cd != 0;
            }
        } else {
            entry.insert("status".into(), json!("down"));
            if action == "up" && r.wanted {
                if a.b("dry_run") {
                    entry.insert("would_spawn".into(), r.body.clone());
                } else {
                    let (cd, out) = c.call("POST", "/api/agent/spawn", Some(r.body.clone()), &[], 180.0)?;
                    entry.insert("status".into(), json!(if cd == 0 { "spawned" } else { "spawn_failed" }));
                    entry.insert("result".into(), out.get("worker").cloned().unwrap_or(out));
                    failed |= cd != 0;
                }
            }
        }
        report.push(Value::Object(entry));
    }
    Ok((if failed { 1 } else { 0 }, json!({"roster": report})))
}

/// O5: `--machine <peer>`, through this Studio's `/api/peers/{peer}` relay.
fn machine(c: &mut Ctx, a: &Args, base: &str) -> Result<(i32, Value), NotInPane> {
    let w = reference(a.s("worker").unwrap_or(""));
    match a.cmd.as_str() {
        "list" => c.call("GET", &format!("{base}/sessions"), None, &[], 60.0),
        "spawn" => {
            if let Some(k) = ["worktree", "orch_run", "orch_node", "brief_sha256", "prompt"].into_iter().find(|k| a.s(k).is_some()) {
                return Ok((1, json!({"error": format!("--{} is not supported with --machine", k.replace('_', "-"))})));
            }
            let mut body = Map::new();
            for (k, to) in [("name", "name"), ("harness", "harness"), ("model", "model"), ("effort", "effort"), ("cwd", "workdir")] {
                put(&mut body, to, a.s(k).map(str::to_string));
            }
            c.call("POST", &format!("{base}/sessions"), Some(Value::Object(body)), &[], 180.0)
        }
        "read" => c.call("GET", &format!("{base}/sessions/{w}/read"), None, &[("lines", num(a.i("lines").unwrap_or(80)))], 60.0),
        "send" => {
            let text = c.stdin_or(a.s("text").unwrap_or(""));
            c.call("POST", &format!("{base}/sessions/{w}/input"), Some(json!({"text": text, "submit": true})), &[], 60.0)
        }
        _ => c.call("DELETE", &format!("{base}/sessions/{w}"), None, &[], 60.0),
    }
}

fn put(m: &mut Map<String, Value>, k: &str, v: Option<String>) {
    if let Some(v) = v {
        m.insert(k.into(), json!(v));
    }
}

/// Run one parsed command; returns the process exit code. Output goes through `out`/`err`.
pub fn dispatch(a: &Args, t: &dyn Transport, stdin: &mut dyn FnMut() -> String, out: &mut dyn FnMut(&str), err: &mut dyn FnMut(&str)) -> i32 {
    let mut c = Ctx { t, stdin };
    let mut wait_timeout: Option<i64> = None;
    let result: Result<(i32, Value), NotInPane> = (|| {
        let w = |name: &str| reference(a.s(name).unwrap_or(""));
        if let Some(peer) = a.s("machine") {
            return machine(&mut c, a, &format!("/api/peers/{}", reference(peer)));
        }
        match a.cmd.as_str() {
            "whoami" => c.call("GET", "/api/agent/whoami", None, &[], 60.0),
            "list" => c.call("GET", "/api/agent/children", None, &[], 60.0),
            "peers" => c.call("GET", "/api/agent/peers", None, &[], 60.0),
            "relay" => {
                let text = c.stdin_or(a.s("text").unwrap_or(""));
                let ms = a.i("timeout_ms").unwrap_or(60_000);
                let mut body = Map::new();
                body.insert("peer".into(), json!(a.s("peer")));
                body.insert("text".into(), json!(text));
                body.insert("timeout_ms".into(), json!(ms));
                if let Some(p) = a.s("prefix") {
                    body.insert("prefix".into(), json!(p));
                }
                c.call("POST", "/api/agent/relay", Some(Value::Object(body)), &[], ms.max(0) as f64 / 1000.0 + 30.0)
            }
            "spawn" => {
                let mut body = Map::new();
                for k in ["name", "harness", "model", "effort", "cwd", "worktree"] {
                    put(&mut body, k, a.s(k).map(str::to_string));
                }
                put(&mut body, "orch_run", a.s("orch_run").map(str::to_string));
                put(&mut body, "orch_node", a.s("orch_node").map(str::to_string));
                put(&mut body, "brief_sha256", a.s("brief_sha256").map(str::to_string));
                if let Some(p) = a.s("prompt").filter(|p| !p.is_empty()) {
                    let p = c.stdin_or(p);
                    put(&mut body, "prompt", Some(p));
                }
                c.call("POST", "/api/agent/spawn", Some(Value::Object(body)), &[], 180.0)
            }
            "prompt" | "send" => {
                let text = c.stdin_or(a.s("text").unwrap_or(""));
                c.call("POST", &format!("/api/agent/{}/prompt", w("worker")), Some(json!({"text": text})), &[], 60.0)
            }
            "run" => c.call("POST", &format!("/api/agent/{}/run", w("worker")), Some(json!({"command": a.s("command")})), &[], 60.0),
            "wait" => {
                let ms = a.i("timeout_ms").unwrap_or(600_000);
                wait_timeout = Some(ms);
                c.call("GET", &format!("/api/agent/{}/wait", w("worker")), None, &[("until", a.s("until").unwrap_or("settled").to_string()), ("timeout_ms", num(ms))], ms as f64 / 1000.0 + 30.0)
            }
            "wait-output" => {
                let ms = a.i("timeout_ms").unwrap_or(600_000);
                wait_timeout = Some(ms);
                let mut q: Vec<(&str, String)> = Vec::new();
                if let Some(m) = a.s("match") {
                    q.push(("match", m.to_string()));
                }
                if let Some(r) = a.s("regex") {
                    q.push(("regex", r.to_string()));
                }
                if let Some(af) = a.i("after") {
                    q.push(("after", num(af)));
                }
                q.push(("timeout_ms", num(ms)));
                c.call("GET", &format!("/api/agent/{}/wait-output", w("worker")), None, &q, ms as f64 / 1000.0 + 30.0)
            }
            "read" => c.call(
                "GET",
                &format!("/api/agent/{}/read", w("worker")),
                None,
                &[("lines", num(a.i("lines").unwrap_or(80))), ("format", if a.b("ansi") { "ansi" } else { "text" }.to_string())],
                60.0,
            ),
            "keys" => c.call("POST", &format!("/api/agent/{}/keys", w("worker")), Some(json!({"keys": a.l("keys")})), &[], 60.0),
            "close" => c.call("DELETE", &format!("/api/agent/{}", w("worker")), None, &[], 60.0),
            "clear" => {
                let body = match a.s("then_prompt").filter(|p| !p.is_empty()) {
                    Some(p) => json!({"then_prompt": c.stdin_or(p)}),
                    None => json!({}),
                };
                c.call("POST", &format!("/api/agent/{}/clear", w("worker")), Some(body), &[], 120.0)
            }
            "adopt" => {
                let (code, out) = c.call("POST", "/api/agent/adopt", Some(json!({"peer": a.s("peer")})), &[], 60.0)?;
                if code == 0 {
                    wait_approval(&c, out, a.f("wait_s").unwrap_or(600.0))
                } else {
                    Ok((code, out))
                }
            }
            // Never waits: the refresh runs once THIS turn ends, so the agent must end it.
            "self-refresh" => {
                let p = c.stdin_or(a.s("prompt").unwrap_or(""));
                c.call("POST", "/api/agent/self/refresh", Some(json!({"prompt": p})), &[], 60.0)
            }
            "approval" => {
                let (code, out) = c.call("GET", &format!("/api/agent/approvals/{}", w("id")), None, &[], 60.0)?;
                if code == 0 {
                    wait_approval(&c, out, a.f("wait_s").unwrap_or(0.0))
                } else {
                    Ok((code, out))
                }
            }
            "events" if a.b("follow") => {
                let mut after = a.i("after");
                loop {
                    let mut q: Vec<(&str, String)> = Vec::new();
                    if let Some(af) = after {
                        q.push(("after", num(af)));
                    }
                    q.push(("timeout_ms", num(60_000)));
                    let (code, got) = c.call("GET", "/api/agent/events", None, &q, 120.0)?;
                    if code != 0 {
                        out(&format!("{}\n", pyjson::dumps(&got)));
                        std::thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                    for e in got["events"].as_array().cloned().unwrap_or_default() {
                        out(&format!("{}\n", pyjson::dumps(&e)));
                    }
                    after = got["next"].as_i64();
                }
            }
            "events" => {
                let ms = a.i("timeout_ms").unwrap_or(60_000);
                let mut q: Vec<(&str, String)> = Vec::new();
                if let Some(af) = a.i("after") {
                    q.push(("after", num(af)));
                }
                q.push(("timeout_ms", num(ms)));
                c.call("GET", "/api/agent/events", None, &q, ms as f64 / 1000.0 + 30.0)
            }
            _ => roster(&c, a),
        }
    })();
    let (code, payload) = match result {
        Ok(x) => x,
        Err(NotInPane) => {
            err("not inside a Plexar Studio pane (PLEXAR_STUDIO_URL / PLEXAR_STUDIO_TOKEN unset)\n");
            return 2;
        }
    };
    out(&format!("{}\n", pyjson::dumps_indent(&payload)));
    if code != 0 {
        return 1;
    }
    if wait_timeout.is_some() && (payload.get("timed_out") == Some(&json!(true)) || payload.get("stalled") == Some(&json!(true)) || payload.get("matched") == Some(&json!(false))) {
        return 3;
    }
    if a.cmd == "clear" && payload.get("confirmed") == Some(&json!(false)) {
        return 3;
    }
    if matches!(a.cmd.as_str(), "adopt" | "approval") {
        let status = obj(&payload).get("approval").and_then(|x| x.get("status")).and_then(Value::as_str).map(str::to_string);
        if matches!(status.as_deref(), Some("pending" | "denied" | "expired" | "failed")) {
            return 3;
        }
    }
    0
}

/// Parse, then dispatch over `HttpTransport`. The process entry point.
pub fn run_process(args: &[String]) -> i32 {
    let parsed = match argparse::parse(args) {
        Ok(a) => a,
        Err(e) => {
            if !e.stdout.is_empty() {
                print!("{}", e.stdout);
            }
            if !e.stderr.is_empty() {
                eprint!("{}", e.stderr);
            }
            return e.code;
        }
    };
    let transport = match HttpTransport::from_env() {
        Ok(t) => t,
        Err(NotInPane) => {
            eprintln!("not inside a Plexar Studio pane (PLEXAR_STUDIO_URL / PLEXAR_STUDIO_TOKEN unset)");
            return 2;
        }
    };
    let mut stdin = || {
        let mut s = String::new();
        let _ = std::io::stdin().read_to_string(&mut s);
        s
    };
    dispatch(
        &parsed,
        &transport,
        &mut stdin,
        &mut |s| {
            use std::io::Write;
            let mut o = std::io::stdout();
            let _ = o.write_all(s.as_bytes());
            let _ = o.flush();
        },
        &mut |s| eprint!("{s}"),
    )
}

#[cfg(test)]
mod tests;
