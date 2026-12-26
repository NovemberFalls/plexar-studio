//! The slash-command catalogue a phone offers for one session
//! (`GET /remote/v1/sessions/{id}/commands`). Port of `web/slash_catalog.py`.
//!
//! Built-ins first, then commands found on disk (user, skills, project, plugin),
//! de-duplicated by command name (built-ins win, first seen wins). Cached per
//! `(working_dir, harness)` and invalidated by an `(path, mtime_ns)` stamp of
//! every scanned file. BLOCKING: file walks; call from `spawn_blocking`.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

type Builtin = (&'static str, &'static str, Option<&'static str>);

const CLAUDE_BUILTINS: [Builtin; 41] = [
    ("/add-dir", "Add a working directory", Some("<path>")),
    ("/agents", "Manage subagents", None),
    ("/bashes", "List background tasks", None),
    ("/btw", "Ask a side question", Some("<question>")),
    ("/clear", "Clear the conversation", None),
    ("/compact", "Compact the context", Some("[instructions]")),
    ("/config", "Open settings", None),
    ("/context", "Show context usage", None),
    ("/cost", "Show token usage and cost", None),
    ("/doctor", "Check the installation", None),
    ("/effort", "Set the effort level", Some("[level]")),
    ("/exit", "Exit the session", None),
    ("/export", "Export the conversation", Some("[filename]")),
    ("/fast", "Toggle fast mode", None),
    ("/help", "List the commands", None),
    ("/hooks", "Manage hooks", None),
    ("/ide", "Manage IDE integration", None),
    ("/init", "Create a CLAUDE.md", None),
    ("/install-github-app", "Set up the GitHub app", None),
    ("/login", "Sign in", None),
    ("/logout", "Sign out", None),
    ("/mcp", "Manage MCP servers", None),
    ("/memory", "Edit memory files", None),
    ("/model", "Switch the model", Some("[model]")),
    ("/output-style", "Set the output style", Some("[style]")),
    ("/permissions", "Manage tool permissions", None),
    ("/plugin", "Manage plugins", None),
    ("/pr-comments", "Show pull request comments", None),
    ("/privacy-settings", "Open privacy settings", None),
    ("/release-notes", "Show release notes", None),
    ("/resume", "Resume a conversation", Some("[session]")),
    ("/review", "Review a pull request", Some("[pr]")),
    ("/rewind", "Rewind the conversation", None),
    ("/security-review", "Review pending changes for security", None),
    ("/status", "Show session status", None),
    ("/statusline", "Set up the status line", None),
    ("/terminal-setup", "Install terminal key bindings", None),
    ("/todos", "List the todo items", None),
    ("/upgrade", "Upgrade the plan", None),
    ("/usage", "Show plan usage", None),
    ("/vim", "Toggle vim mode", None),
];

const CODEX_BUILTINS: [Builtin; 8] = [
    ("/clear", "Clear the conversation", None),
    ("/compact", "Compact the context", None),
    ("/diff", "Show the git diff", None),
    ("/init", "Create an AGENTS.md", None),
    ("/model", "Switch the model", None),
    ("/new", "Start a new conversation", None),
    ("/review", "Review the working tree", None),
    ("/status", "Show session status", None),
];

const ANTIGRAVITY_BUILTINS: [Builtin; 9] = [
    ("/clear", "Clear the conversation", None),
    ("/compact", "Compact the context", None),
    ("/diff", "Show the git diff", None),
    ("/effort", "Set the reasoning effort", None),
    ("/model", "Switch the model", None),
    ("/new", "Start a new conversation", None),
    ("/resume", "Resume a conversation", None),
    ("/rewind", "Rewind the conversation", None),
    ("/usage", "Show usage", None),
];

const HARNESS_BUILTINS: [Builtin; 2] = [("/clear", "Clear the conversation", None), ("/help", "List the commands", None)];

type Stamp = Vec<(String, u128)>;
type CacheTable = HashMap<(String, String), (Stamp, Vec<Value>)>;
static CACHE: LazyLock<Mutex<CacheTable>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn entry(command: &str, description: &str, source: &str, hint: Option<&str>) -> Value {
    let mut v = json!({"command": command, "description": description, "source": source});
    if let Some(h) = hint.filter(|h| !h.is_empty()) {
        v["argument_hint"] = json!(h);
    }
    v
}

static FRONTMATTER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?s)\A---\r?\n(.*?)\r?\n---\r?\n?").unwrap());

/// `(description, argument_hint)` from frontmatter, else the first body line.
fn parse(path: &Path) -> (String, Option<String>) {
    let Ok(bytes) = std::fs::read(path) else { return (String::new(), None) };
    let text = String::from_utf8_lossy(&bytes).to_string();
    let mut meta: HashMap<String, String> = HashMap::new();
    let mut body: &str = &text;
    if let Some(m) = FRONTMATTER.captures(&text) {
        for line in m[1].lines() {
            if let Some((k, v)) = line.split_once(':') {
                if !line.starts_with([' ', '\t']) {
                    meta.insert(k.trim().to_lowercase(), v.trim().trim_matches(['\'', '"']).to_string());
                }
            }
        }
        body = &text[m.get(0).map(|x| x.end()).unwrap_or(0)..];
    }
    let mut desc = meta.get("description").cloned().unwrap_or_default();
    if desc.is_empty() {
        desc = body.lines().find(|l| !l.trim().is_empty()).map(|l| l.trim().trim_start_matches('#').trim().to_string()).unwrap_or_default();
    }
    let hint = meta.get("argument-hint").filter(|s| !s.is_empty()).or_else(|| meta.get("argument_hint").filter(|s| !s.is_empty())).cloned();
    (desc.chars().take(200).collect(), hint)
}

fn sources(home: &Path, working_dir: &str) -> Vec<(PathBuf, &'static str, String)> {
    let claude = home.join(".claude");
    let mut out = vec![(claude.join("commands"), "user", String::new()), (claude.join("skills"), "skill", String::new())];
    if !working_dir.is_empty() {
        let proj = Path::new(working_dir).join(".claude");
        out.push((proj.join("commands"), "project", String::new()));
        out.push((proj.join("skills"), "skill", String::new()));
    }
    let installed = std::fs::read_to_string(claude.join("plugins").join("installed_plugins.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    if let Some(plugins) = installed.as_ref().and_then(|v| v.get("plugins")).and_then(Value::as_object) {
        for (key, installs) in plugins {
            let plugin = key.split('@').next().unwrap_or("").to_string();
            for inst in installs.as_array().into_iter().flatten() {
                let root = PathBuf::from(inst.get("installPath").and_then(Value::as_str).unwrap_or(""));
                out.push((root.join("commands"), "plugin", plugin.clone()));
                out.push((root.join("skills"), "plugin", plugin.clone()));
            }
        }
    }
    out
}

fn walk_md(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            walk_md(&p, out);
        } else if p.extension().is_some_and(|e| e == "md") {
            out.push(p);
        }
    }
}

/// `(file, command-name)` under `dir`; a skills dir holds `*/SKILL.md`.
fn files(dir: &Path) -> Vec<(PathBuf, String)> {
    if !dir.is_dir() {
        return Vec::new();
    }
    if dir.file_name().is_some_and(|n| n == "skills") {
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut subs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        return subs
            .into_iter()
            .filter_map(|s| {
                let skill = s.join("SKILL.md");
                skill.is_file().then(|| (skill, s.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()))
            })
            .collect();
    }
    let mut all = Vec::new();
    walk_md(dir, &mut all);
    all.sort();
    all.into_iter()
        .map(|p| {
            let rel = p.strip_prefix(dir).unwrap_or(&p).with_extension("");
            let name = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join(":");
            (p, name)
        })
        .collect()
}

fn scan(home: &Path, working_dir: &str, harness: &str) -> (Stamp, Vec<Value>) {
    if harness != "claude-code" {
        let built: &[Builtin] = match harness {
            "codex" => &CODEX_BUILTINS,
            "antigravity" => &ANTIGRAVITY_BUILTINS,
            "plexar-harness" => &HARNESS_BUILTINS,
            _ => &[],
        };
        return (Vec::new(), built.iter().map(|(c, d, h)| entry(c, d, "builtin", *h)).collect());
    }
    let mut entries: Vec<Value> = CLAUDE_BUILTINS.iter().map(|(c, d, h)| entry(c, d, "builtin", *h)).collect();
    let mut seen: HashSet<String> = entries.iter().filter_map(|e| e["command"].as_str().map(str::to_string)).collect();
    let mut stamp: Stamp = Vec::new();
    for (dir, source, plugin) in sources(home, working_dir) {
        for (path, name) in files(&dir) {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let mtime = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            stamp.push((path.to_string_lossy().to_string(), mtime));
            let command = format!("/{}", if plugin.is_empty() { name.clone() } else { format!("{plugin}:{name}") });
            if !seen.insert(command.clone()) {
                continue;
            }
            let (desc, hint) = parse(&path);
            entries.push(entry(&command, &desc, source, hint.as_deref()));
        }
    }
    (stamp, entries)
}

/// The catalogue for `(working_dir, harness)`, cached against a file stamp.
pub fn catalog(home: &Path, working_dir: &str, harness: &str) -> Vec<Value> {
    let key = (working_dir.to_string(), harness.to_string());
    let (stamp, entries) = scan(home, working_dir, harness);
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((s, e)) = cache.get(&key) {
        if *s == stamp {
            return e.clone();
        }
    }
    cache.insert(key, (stamp, entries.clone()));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_only_for_other_harnesses() {
        let d = tempfile::tempdir().unwrap();
        let c = catalog(d.path(), "", "codex");
        assert_eq!(c.len(), 8);
        assert_eq!(c[0]["command"], "/clear");
        assert_eq!(catalog(d.path(), "", "plexar-harness").len(), 2);
        assert_eq!(catalog(d.path(), "", "antigravity").len(), 9);
        assert!(catalog(d.path(), "", "shell").is_empty());
    }

    #[test]
    fn claude_builtins_then_disk_commands_deduped() {
        let d = tempfile::tempdir().unwrap();
        let cmds = d.path().join(".claude").join("commands");
        std::fs::create_dir_all(cmds.join("sub")).unwrap();
        std::fs::write(cmds.join("deploy.md"), "---\ndescription: \"Ship it\"\nargument-hint: <env>\n---\nbody\n").unwrap();
        std::fs::write(cmds.join("sub").join("nested.md"), "# Nested thing\nmore\n").unwrap();
        std::fs::write(cmds.join("clear.md"), "shadowed by builtin\n").unwrap();
        let skill = d.path().join(".claude").join("skills").join("lint");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: Lint\n---\n").unwrap();
        let c = catalog(d.path(), "", "claude-code");
        assert_eq!(c.len(), 41 + 3);
        assert_eq!(c[0]["command"], "/add-dir");
        assert_eq!(c[0]["source"], "builtin");
        let find = |n: &str| c.iter().find(|e| e["command"] == n).cloned().unwrap();
        assert_eq!(find("/deploy"), json!({"command":"/deploy","description":"Ship it","source":"user","argument_hint":"<env>"}));
        assert_eq!(find("/sub:nested")["description"], "Nested thing");
        assert_eq!(find("/lint")["source"], "skill");
        assert_eq!(c.iter().filter(|e| e["command"] == "/clear").count(), 1);
        assert_eq!(find("/clear")["source"], "builtin");
    }

    #[test]
    fn plugin_commands_are_namespaced() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("plug");
        std::fs::create_dir_all(root.join("commands")).unwrap();
        std::fs::write(root.join("commands").join("go.md"), "Go now\n").unwrap();
        let plugins = d.path().join(".claude").join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("installed_plugins.json"),
            json!({"plugins": {"tool@market": [{"installPath": root.to_string_lossy()}]}}).to_string(),
        )
        .unwrap();
        let c = catalog(d.path(), "", "claude-code");
        let e = c.iter().find(|e| e["command"] == "/tool:go").unwrap();
        assert_eq!(e["source"], "plugin");
        assert_eq!(e["description"], "Go now");
    }
}
