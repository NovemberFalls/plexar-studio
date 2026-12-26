use super::*;
use crate::launch::{build_custom_plan, LaunchCtx, LaunchRequest};
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn desc(id: &str, command: &str, args: &[&str], model_flag: Option<&str>) -> HarnessDescriptor {
    HarnessDescriptor {
        id: id.into(), label: id.into(), command: command.into(), args: args.iter().map(|a| a.to_string()).collect(),
        model_flag: model_flag.map(String::from), resume_flag: None, permission_bypass_flag: None,
        interrupt: "ctrl_c".into(), transcript_glob: None, idle_regex: None, builtin: false,
    }
}

fn examples() -> Vec<HarnessDescriptor> {
    let mut g = desc("gemini", "gemini", &[], Some("-m"));
    g.permission_bypass_flag = Some("--yolo".into());
    g.resume_flag = Some("--resume".into());
    vec![g, desc("opencode", "opencode", &[], Some("--model")), desc("aider", "aider", &["--no-pretty"], Some("--model"))]
}

fn ctx() -> LaunchCtx {
    LaunchCtx {
        local: None, terminal_id: "t1".into(), spawn_token: "tok".into(), port: 1, studio_cli: "cli".into(),
        base_env: vec![("PATH".into(), "/bin".into())], is_windows: false, home: "/h".into(), no_color: false,
        openrouter_key: None, plexar_harness_key: None, plexar_rig_url: Ok(None), shell_cmd: vec!["sh".into()],
        assigned_session_id: "aaaaaaaa-0000".into(), session_count: 0, max_sessions: 0, cwd: "/w".into(),
        orch: Default::default(), write_fast_settings: false,
    }
}

#[test]
fn builtins_match_launch() {
    let ids: Vec<String> = builtins().iter().map(|d| d.id.clone()).collect();
    assert_eq!(ids, crate::launch::ALLOWED_HARNESSES.map(String::from).to_vec());
    assert!(builtins().iter().all(|d| d.builtin && validate(d).is_err()));
    assert_eq!(builtins()[1].command, "codex");
    assert_eq!(builtins()[1].model_flag.as_deref(), Some("-m"));
}

#[test]
fn antigravity_builtin_descriptor() {
    let a = &builtins()[2];
    assert_eq!((a.id.as_str(), a.label.as_str(), a.command.as_str()), ("antigravity", "Antigravity", "agy"));
    assert_eq!(a.resume_flag.as_deref(), Some("--resume"));
    assert!(a.transcript_glob.is_none() && a.builtin);
}

#[test]
fn validation() {
    for d in examples() {
        validate(&d).unwrap();
    }
    for bad in ["Gemini", "a b", "x;y", "", "../x"] {
        assert!(validate(&desc(bad, "gemini", &[], None)).is_err(), "{bad}");
    }
    for bad in ["gemini;rm -rf /", "gem ini", "$(x)", "a|b", "-x", "rel/path", "cmd.exe /c x"] {
        assert!(validate(&desc("g", bad, &[], None)).is_err(), "{bad}");
    }
    assert!(validate(&desc("g", "gemini", &["a && b"], None)).is_err());
    assert!(validate(&desc("codex", "codex", &[], None)).is_err());
    let mut d = desc("g", "gemini", &[], None);
    d.interrupt = "kill".into();
    assert!(validate(&d).is_err());
    let abs = if cfg!(windows) { r"C:\Tools\gemini.exe" } else { "/usr/bin/gemini" };
    validate(&desc("g", abs, &[], None)).unwrap();
}

#[test]
fn custom_argv() {
    // An absolute command: a bare name now resolves on PATH, which a test cannot rely on.
    let mut g = examples()[0].clone();
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    g.command = exe.clone();
    let g = &g;
    let mut r = LaunchRequest { harness: "gemini".into(), model: "gemini-2.5-pro".into(), ..Default::default() };
    let p = build_custom_plan(&r, g, &ctx()).unwrap();
    assert_eq!(p.argv, [exe.as_str(), "-m", "gemini-2.5-pro"]);
    assert_eq!(p.display_model, "gemini-2.5-pro");
    assert_eq!(p.env.get("PLEXAR_SESSION_ID").map(String::as_str), Some("t1"));
    r.bypass_permissions = true;
    r.resume_session_id = "abcdef12".into();
    assert_eq!(build_custom_plan(&r, g, &ctx()).unwrap().argv, [exe.as_str(), "-m", "gemini-2.5-pro", "--resume", "abcdef12", "--yolo"]);
    let mut a = examples()[2].clone();
    a.command = exe.clone();
    let a = &a;
    r = LaunchRequest { harness: "aider".into(), model: "x; rm".into(), ..Default::default() };
    assert!(build_custom_plan(&r, a, &ctx()).is_err());
    r.model = String::new();
    assert_eq!(build_custom_plan(&r, a, &ctx()).unwrap().argv, [exe.as_str(), "--no-pretty"]);
    assert!(build_custom_plan(&r, &builtins()[0], &ctx()).is_err());
    let mut missing = examples()[2].clone();
    missing.command = "plexar-no-such-program".into();
    assert!(build_custom_plan(&r, &missing, &ctx()).is_err(), "a bare name not on PATH is refused");
}

#[test]
fn store_and_routes() {
    let dir = tempfile::tempdir().unwrap();
    let reg = HarnessRegistry::new(dir.path());
    for d in examples() {
        reg.put(d).unwrap();
    }
    std::fs::write(dir.path().join("harnesses/evil.json"), r#"{"id":"evil","label":"e","command":"a;b","interrupt":"esc"}"#).unwrap();
    assert_eq!(reg.list().len(), 8);
    assert_eq!(reg.get("aider").unwrap().args, ["--no-pretty"]);
    assert!(reg.delete("shell").is_err());
    assert!(reg.delete("opencode").unwrap());
    assert!(!reg.delete("opencode").unwrap());

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let app = router(Arc::new(HarnessRegistryApi { registry: HarnessRegistry::new(dir.path()) }));
    let call = |m: &str, uri: &str, body: &str| {
        let req = Request::builder().method(m).uri(uri).header("host", "127.0.0.1:8520").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let app = app.clone();
        rt.block_on(async move {
            let res = app.oneshot(req).await.unwrap();
            let st = res.status().as_u16();
            let b = res.into_body().collect().await.unwrap().to_bytes();
            (st, serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null))
        })
    };
    let (st, v) = call("GET", "/api/harnesses", "");
    assert_eq!(st, 200);
    assert_eq!(v["harnesses"].as_array().unwrap().len(), 7);
    assert_eq!(v["harnesses"][0]["builtin"], true);
    let (st, v) = call("PUT", "/api/harnesses/codex", r#"{"label":"x","command":"x","interrupt":"esc"}"#);
    assert_eq!(st, 400, "{v}");
    assert_eq!(call("DELETE", "/api/harnesses/claude-code", "").0, 400);
    assert_eq!(call("PUT", "/api/harnesses/Bad", r#"{"label":"x","command":"x","interrupt":"esc"}"#).0, 400);
    assert_eq!(call("PUT", "/api/harnesses/qwen", r#"{"label":"Qwen","command":"qwen","interrupt":"esc","builtin":true}"#).0, 200);
    assert!(!reg.get("qwen").unwrap().builtin);
    assert_eq!(call("DELETE", "/api/harnesses/qwen", "").0, 200);
}
