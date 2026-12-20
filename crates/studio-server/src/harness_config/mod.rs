//! One editor for harness setup across Claude Code and Codex (user scope only).
//!
//! Claude: MCP servers in `~/.claude.json` (`mcpServers`), `~/.claude/settings.json`
//! (`permissions`, `hooks`, `env`), skills `~/.claude/skills/*/SKILL.md`.
//! Codex: `~/.codex/config.toml` `[mcp_servers.<name>]` (edited with `toml_edit`, so
//! comments and order survive), skills `~/.codex/skills/*/SKILL.md`.
//!
//! WIRING: `harness_config::router(Arc::new(harness_config::HarnessConfigApi::new(home.clone())))`
//! with `home` = `Services.home`.
//!
//! Rules: env / header values are MASKED (`•••`) on read; a masked value in a PUT means
//! "keep the existing value". Every write backs the file up to `<file>.plexar-bak-<ts>`
//! (last 5 kept), preserves unknown keys, and goes temp file + rename. A file that exists
//! but does not parse is never overwritten.

#[cfg(test)]
mod tests;

use axum::{
    body::Bytes,
    extract::State,
    middleware,
    response::Response,
    routing::{get, post, put},
    Router,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use toml_edit::{Array, DocumentMut, Item, Table};

use crate::agents::{err, json_body, json_resp};

pub const MASK: &str = "•••";
const MASKED_MAPS: [&str; 3] = ["env", "headers", "http_headers"];
const KNOWN_KEYS: [&str; 6] = ["type", "command", "args", "env", "url", "headers"];
const CODEX_KNOWN: [&str; 5] = ["command", "args", "env", "url", "http_headers"];
const KEEP_BACKUPS: usize = 5;

type Res<T> = Result<T, String>;

pub struct HarnessConfigApi {
    home: PathBuf,
}

// ------------------------------------------------------------------ files

fn write_atomic(path: &Path, text: &str) -> Res<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if path.exists() {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
        std::fs::copy(path, path.with_file_name(format!("{name}.plexar-bak-{ts:020}"))).map_err(|e| e.to_string())?;
        let prefix = format!("{name}.plexar-bak-");
        let mut baks: Vec<_> = std::fs::read_dir(path.parent().unwrap_or(Path::new(".")))
            .map_err(|e| e.to_string())?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect();
        baks.sort();
        while baks.len() > KEEP_BACKUPS {
            let _ = std::fs::remove_file(baks.remove(0));
        }
    }
    let tmp = path.with_file_name(format!("{name}.plexar-tmp"));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    // Keep the original mode: these files hold secrets (a fresh tmp would be 0644 on unix).
    if let Ok(m) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, m.permissions());
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

fn read_text(path: &Path) -> Res<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn read_json(path: &Path) -> Res<Map<String, Value>> {
    let t = read_text(path)?;
    if t.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&t) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(format!("{} is not a JSON object; refusing to touch it", path.display())),
    }
}

fn write_json(path: &Path, m: &Map<String, Value>) -> Res<()> {
    write_atomic(path, &(serde_json::to_string_pretty(m).map_err(|e| e.to_string())? + "\n"))
}

fn read_toml(path: &Path) -> Res<(DocumentMut, Value)> {
    let t = read_text(path)?;
    let doc = t.parse::<DocumentMut>().map_err(|e| format!("{} does not parse: {e}", path.display()))?;
    let v = toml_edit::de::from_str::<Value>(&t).map_err(|e| e.to_string())?;
    Ok((doc, v))
}

// ------------------------------------------------------------------ masking

fn mask_server(s: &Value) -> Value {
    let mut o = s.as_object().cloned().unwrap_or_default();
    for k in MASKED_MAPS {
        if let Some(Value::Object(m)) = o.get_mut(k) {
            m.values_mut().for_each(|v| *v = json!(MASK));
        }
    }
    Value::Object(o)
}

fn mask_all(servers: Option<&Value>) -> Value {
    let m: Map<String, Value> = servers.and_then(|v| v.as_object()).map(|m| m.iter().map(|(k, v)| (k.clone(), mask_server(v))).collect()).unwrap_or_default();
    Value::Object(m)
}

/// `existing` overlaid by `incoming`: known keys follow `incoming` (absent = removed),
/// unknown keys survive, masked map values keep what `existing` had.
fn merge_server(existing: Option<&Value>, incoming: &Value, known: &[&str]) -> Res<Map<String, Value>> {
    let inc = incoming.as_object().ok_or("server must be an object")?;
    let mut out = existing.and_then(|v| v.as_object()).cloned().unwrap_or_default();
    for k in known {
        if !inc.contains_key(*k) {
            out.remove(*k);
        }
    }
    for (k, v) in inc {
        if MASKED_MAPS.contains(&k.as_str()) {
            let old = existing.and_then(|e| e.get(k)).and_then(|v| v.as_object());
            let mut m = Map::new();
            for (ek, ev) in v.as_object().ok_or(format!("{k} must be an object"))? {
                if ev.as_str() == Some(MASK) {
                    if let Some(o) = old.and_then(|o| o.get(ek)) {
                        m.insert(ek.clone(), o.clone());
                    }
                } else {
                    m.insert(ek.clone(), ev.clone());
                }
            }
            out.insert(k.clone(), Value::Object(m));
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

fn is_stdio(s: &Value) -> bool {
    s.get("command").and_then(|c| c.as_str()).is_some() && s.get("url").is_none()
}

// ------------------------------------------------------------------ toml conversion

fn str_table(m: &Map<String, Value>) -> Table {
    let mut t = Table::new();
    for (k, v) in m {
        t[k.as_str()] = toml_edit::value(v.as_str().unwrap_or_default());
    }
    t
}

fn to_item(v: &Value) -> Option<Item> {
    Some(match v {
        Value::String(s) => toml_edit::value(s.as_str()),
        Value::Array(a) => toml_edit::value(a.iter().filter_map(|x| x.as_str()).collect::<Array>()),
        Value::Object(m) => Item::Table(str_table(m)),
        _ => return None,
    })
}

// ------------------------------------------------------------------ skills

fn frontmatter(text: &str, key: &str) -> Option<String> {
    let body = text.strip_prefix("---")?;
    let head = &body[..body.find("\n---")?];
    head.lines().find_map(|l| l.strip_prefix(&format!("{key}:"))).map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
}

fn list_skills(dir: &Path) -> Value {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(text) = std::fs::read_to_string(e.path().join("SKILL.md")) else { continue };
        let folder = e.file_name().to_string_lossy().to_string();
        out.push(json!({"name": frontmatter(&text, "name").unwrap_or(folder), "description": frontmatter(&text, "description").unwrap_or_default()}));
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Value::Array(out)
}

// ------------------------------------------------------------------ api

impl HarnessConfigApi {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }
    fn claude_json(&self) -> PathBuf {
        self.home.join(".claude.json")
    }
    fn claude_settings(&self) -> PathBuf {
        self.home.join(".claude").join("settings.json")
    }
    fn codex_toml(&self) -> PathBuf {
        self.home.join(".codex").join("config.toml")
    }

    pub fn get(&self) -> Res<Value> {
        let cj = read_json(&self.claude_json())?;
        let st = read_json(&self.claude_settings())?;
        let (_, ct) = read_toml(&self.codex_toml())?;
        Ok(json!({
            "claude": {
                "mcp_servers": mask_all(cj.get("mcpServers")),
                "permissions": st.get("permissions").cloned().unwrap_or_else(|| json!({})),
                "hooks": st.get("hooks").cloned().unwrap_or_else(|| json!({})),
                "env": st.get("env").and_then(|e| e.as_object()).map(|m| Value::Object(m.keys().map(|k| (k.clone(), json!(MASK))).collect())).unwrap_or_else(|| json!({})),
                "skills": list_skills(&self.home.join(".claude").join("skills")),
            },
            "codex": {
                "mcp_servers": mask_all(ct.get("mcp_servers")),
                "skills": list_skills(&self.home.join(".codex").join("skills")),
            }
        }))
    }

    /// Unmasked server definition (for sync only; never returned over HTTP).
    fn raw_server(&self, harness: &str, name: &str) -> Res<Option<Value>> {
        Ok(match harness {
            "claude" => read_json(&self.claude_json())?.get("mcpServers").and_then(|m| m.get(name)).cloned(),
            "codex" => read_toml(&self.codex_toml())?.1.get("mcp_servers").and_then(|m| m.get(name)).cloned(),
            _ => return Err("harness must be claude or codex".into()),
        })
    }

    pub fn put_mcp(&self, harness: &str, name: &str, server: &Value) -> Res<()> {
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("name must be non-empty".into());
        }
        match harness {
            "claude" => {
                let path = self.claude_json();
                let mut root = read_json(&path)?;
                let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
                let servers = servers.as_object_mut().ok_or("mcpServers is not an object")?;
                let merged = merge_server(servers.get(name), server, &KNOWN_KEYS)?;
                servers.insert(name.to_string(), Value::Object(merged));
                write_json(&path, &root)
            }
            "codex" => {
                let path = self.codex_toml();
                let (mut doc, parsed) = read_toml(&path)?;
                let merged = merge_server(parsed.get("mcp_servers").and_then(|m| m.get(name)), server, &CODEX_KNOWN)?;
                if !doc.contains_key("mcp_servers") {
                    let mut t = Table::new();
                    t.set_implicit(true);
                    doc["mcp_servers"] = Item::Table(t);
                }
                let servers = doc["mcp_servers"].as_table_mut().ok_or("mcp_servers is not a table")?;
                if !servers.contains_key(name) {
                    servers.insert(name, Item::Table(Table::new()));
                }
                let entry = servers[name].as_table_mut().ok_or("server is not a table")?;
                for k in CODEX_KNOWN {
                    match merged.get(k).and_then(to_item) {
                        Some(item) => entry[k] = item,
                        None => {
                            entry.remove(k);
                        }
                    }
                }
                write_atomic(&path, &doc.to_string())
            }
            _ => Err("harness must be claude or codex".into()),
        }
    }

    pub fn delete_mcp(&self, harness: &str, name: &str) -> Res<bool> {
        match harness {
            "claude" => {
                let path = self.claude_json();
                let mut root = read_json(&path)?;
                let hit = root.get_mut("mcpServers").and_then(|m| m.as_object_mut()).and_then(|m| m.remove(name)).is_some();
                if hit {
                    write_json(&path, &root)?;
                }
                Ok(hit)
            }
            "codex" => {
                let path = self.codex_toml();
                let (mut doc, _) = read_toml(&path)?;
                let hit = doc.get_mut("mcp_servers").and_then(|m| m.as_table_mut()).and_then(|t| t.remove(name)).is_some();
                if hit {
                    write_atomic(&path, &doc.to_string())?;
                }
                Ok(hit)
            }
            _ => Err("harness must be claude or codex".into()),
        }
    }

    pub fn sync(&self, from: &str, to: &str, names: &[String]) -> Res<Value> {
        if from == to || !["claude", "codex"].contains(&from) || !["claude", "codex"].contains(&to) {
            return Err("from/to must be claude and codex, in either order".into());
        }
        let (mut copied, mut skipped) = (vec![], vec![]);
        for n in names {
            let Some(s) = self.raw_server(from, n)? else {
                skipped.push(json!({"name": n, "reason": "not found"}));
                continue;
            };
            if !is_stdio(&s) {
                skipped.push(json!({"name": n, "reason": format!("{to} cannot express this (non-stdio) server")}));
                continue;
            }
            let mut def = Map::new();
            for k in ["command", "args", "env"] {
                if let Some(v) = s.get(k) {
                    def.insert(k.into(), v.clone());
                }
            }
            self.put_mcp(to, n, &Value::Object(def))?;
            copied.push(n.clone());
        }
        Ok(json!({"copied": copied, "skipped": skipped}))
    }

    pub fn put_permissions(&self, body: &Map<String, Value>) -> Res<()> {
        let path = self.claude_settings();
        let mut root = read_json(&path)?;
        let perms = root.entry("permissions").or_insert_with(|| json!({}));
        let perms = perms.as_object_mut().ok_or("permissions is not an object")?;
        for k in ["allow", "deny", "ask"] {
            if let Some(v) = body.get(k) {
                let list: Vec<Value> = v.as_array().ok_or(format!("{k} must be a list"))?.iter().filter_map(|x| x.as_str()).map(|s| json!(s.trim())).filter(|s| s != "").collect();
                perms.insert(k.into(), Value::Array(list));
            }
        }
        write_json(&path, &root)
    }
}

// ------------------------------------------------------------------ routes

pub fn router(api: Arc<HarnessConfigApi>) -> Router {
    Router::new()
        .route("/api/harness-config", get(h_get))
        .route("/api/harness-config/mcp", put(h_put_mcp).delete(h_delete_mcp))
        .route("/api/harness-config/mcp/sync", post(h_sync))
        .route("/api/harness-config/permissions", put(h_put_perms))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

async fn run<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static, ok: impl FnOnce(T) -> Value) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => json_resp(200, ok(v)),
        Ok(Err(e)) => err(400, &e),
        Err(_) => err(500, "internal error"),
    }
}

fn s(b: &Map<String, Value>, k: &str) -> String {
    b.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string()
}

async fn h_get(State(api): State<Arc<HarnessConfigApi>>) -> Response {
    run(move || api.get(), |v| v).await
}

async fn h_put_mcp(State(api): State<Arc<HarnessConfigApi>>, body: Bytes) -> Response {
    let b = json_body(&body);
    let server = b.get("server").cloned().unwrap_or(Value::Null);
    run(move || api.put_mcp(&s(&b, "harness"), &s(&b, "name"), &server), |_| json!({"ok": true})).await
}

async fn h_delete_mcp(State(api): State<Arc<HarnessConfigApi>>, body: Bytes) -> Response {
    let b = json_body(&body);
    run(move || api.delete_mcp(&s(&b, "harness"), &s(&b, "name")), |hit| json!({"ok": true, "removed": hit})).await
}

async fn h_sync(State(api): State<Arc<HarnessConfigApi>>, body: Bytes) -> Response {
    let b = json_body(&body);
    let names: Vec<String> = b.get("names").and_then(|n| n.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    run(move || api.sync(&s(&b, "from"), &s(&b, "to"), &names), |v| v).await
}

async fn h_put_perms(State(api): State<Arc<HarnessConfigApi>>, body: Bytes) -> Response {
    let b = json_body(&body);
    run(move || api.put_permissions(&b), |_| json!({"ok": true})).await
}
