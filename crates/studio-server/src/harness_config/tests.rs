use super::*;

fn api() -> (tempfile::TempDir, HarnessConfigApi) {
    let d = tempfile::tempdir().unwrap();
    let a = HarnessConfigApi::new(d.path().to_path_buf());
    (d, a)
}

fn baks(dir: &Path, prefix: &str) -> usize {
    std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(prefix)).count()
}

#[test]
fn claude_roundtrip_preserves_unknown_keys_masks_and_backs_up() {
    let (d, a) = api();
    std::fs::write(d.path().join(".claude.json"), r#"{"theme":"dark","mcpServers":{"s":{"command":"x","env":{"K":"secret"},"custom":1}}}"#).unwrap();
    let got = a.get().unwrap();
    assert_eq!(got["claude"]["mcp_servers"]["s"]["env"]["K"], MASK);
    // edit with masked env = keep; unknown key `custom` survives
    a.put_mcp("claude", "s", &json!({"command": "y", "env": {"K": MASK, "N": "new"}})).unwrap();
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(d.path().join(".claude.json")).unwrap()).unwrap();
    assert_eq!(raw["theme"], "dark");
    assert_eq!(raw["mcpServers"]["s"]["custom"], 1);
    assert_eq!(raw["mcpServers"]["s"]["command"], "y");
    assert_eq!(raw["mcpServers"]["s"]["env"]["K"], "secret");
    assert_eq!(raw["mcpServers"]["s"]["env"]["N"], "new");
    assert_eq!(baks(d.path(), ".claude.json.plexar-bak-"), 1);
    assert!(a.delete_mcp("claude", "s").unwrap());
    assert!(!a.delete_mcp("claude", "s").unwrap());
}

#[test]
fn codex_roundtrip_keeps_comments_and_order() {
    let (d, a) = api();
    let p = d.path().join(".codex");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("config.toml"), "# top comment\nmodel = \"gpt\"\n\n[mcp_servers.a]\n# keep me\ncommand = \"npx\"\nargs = [\"-y\", \"a\"]\nstartup_timeout_sec = 20\n\n[mcp_servers.a.env]\nTOKEN = \"t0\"\n\n[other]\nz = 1\n").unwrap();
    assert_eq!(a.get().unwrap()["codex"]["mcp_servers"]["a"]["env"]["TOKEN"], MASK);
    a.put_mcp("codex", "a", &json!({"command": "npx", "args": ["-y", "a2"], "env": {"TOKEN": MASK}})).unwrap();
    a.put_mcp("codex", "b", &json!({"command": "b"})).unwrap();
    let t = std::fs::read_to_string(p.join("config.toml")).unwrap();
    assert!(t.contains("# top comment") && t.contains("# keep me"));
    assert!(t.contains("startup_timeout_sec = 20") && t.contains("[other]"));
    assert!(t.contains("\"a2\"") && t.contains("TOKEN = \"t0\""));
    assert!(t.find("[mcp_servers.a]").unwrap() < t.find("[mcp_servers.b]").unwrap());
    assert_eq!(baks(&p, "config.toml.plexar-bak-"), 2);
}

#[test]
fn sync_both_directions_skips_http() {
    let (d, a) = api();
    std::fs::write(d.path().join(".claude.json"), r#"{"mcpServers":{"s":{"command":"c","args":["1"],"env":{"K":"v"}},"h":{"type":"http","url":"http://x"}}}"#).unwrap();
    let r = a.sync("claude", "codex", &["s".into(), "h".into(), "nope".into()]).unwrap();
    assert_eq!(r["copied"], json!(["s"]));
    assert_eq!(r["skipped"].as_array().unwrap().len(), 2);
    let (_, c) = read_toml(&d.path().join(".codex/config.toml")).unwrap();
    assert_eq!(c["mcp_servers"]["s"], json!({"command": "c", "args": ["1"], "env": {"K": "v"}}));
    a.put_mcp("codex", "u", &json!({"command": "u", "url": "http://y"})).unwrap();
    a.put_mcp("codex", "t", &json!({"command": "t", "args": ["q"]})).unwrap();
    let r = a.sync("codex", "claude", &["t".into(), "u".into()]).unwrap();
    assert_eq!(r["copied"], json!(["t"]));
    assert_eq!(r["skipped"].as_array().unwrap().len(), 1);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(d.path().join(".claude.json")).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["t"]["args"], json!(["q"]));
}

#[test]
fn permissions_preserve_other_keys_and_unparseable_is_untouched() {
    let (d, a) = api();
    std::fs::create_dir_all(d.path().join(".claude")).unwrap();
    let sp = d.path().join(".claude/settings.json");
    std::fs::write(&sp, r#"{"model":"opus","permissions":{"defaultMode":"plan","allow":["a"]},"env":{"S":"1"}}"#).unwrap();
    a.put_permissions(json!({"deny": ["Bash(rm:*)"], "allow": ["b", " "]}).as_object().unwrap()).unwrap();
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
    assert_eq!(raw["model"], "opus");
    assert_eq!(raw["permissions"]["defaultMode"], "plan");
    assert_eq!(raw["permissions"]["allow"], json!(["b"]));
    assert_eq!(a.get().unwrap()["claude"]["env"]["S"], MASK);
    std::fs::write(&sp, "{ broken").unwrap();
    assert!(a.put_permissions(&Map::new()).is_err());
    assert_eq!(std::fs::read_to_string(&sp).unwrap(), "{ broken");
}

#[test]
fn backups_are_pruned_to_five_and_skills_listed() {
    let (d, a) = api();
    for i in 0..8 {
        a.put_mcp("claude", "s", &json!({"command": format!("c{i}")})).unwrap();
    }
    assert_eq!(baks(d.path(), ".claude.json.plexar-bak-"), 5);
    let sk = d.path().join(".claude/skills/foo");
    std::fs::create_dir_all(&sk).unwrap();
    std::fs::write(sk.join("SKILL.md"), "---\nname: foo\ndescription: \"Does foo\"\n---\nbody").unwrap();
    assert_eq!(a.get().unwrap()["claude"]["skills"], json!([{"name": "foo", "description": "Does foo"}]));
}
