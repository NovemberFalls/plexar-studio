//! Port of `web/tests/test_vllm_shim.py` plus the real-wire streaming the Python
//! tests could not exercise (their fakes appended `"\n"` to every line, which
//! `httpx.aiter_lines()` never does).

use super::translate::*;
use super::*;
use axum::http::Request;
use http_body_util::BodyExt;
use std::collections::HashMap;
use std::sync::Mutex;
use tower::ServiceExt;

// ---- shared utilities (also used by lmstudio_proxy's tests) ----------------------------

/// `(path, lower-cased headers, body)` of each request an upstream saw.
pub(crate) type Seen = (String, HashMap<String, String>, Vec<u8>);

/// One `local_runs` row.
pub(crate) type RunRow = (Option<String>, Option<String>, String, Option<String>, Option<i64>, Option<i64>, Option<f64>);

pub(crate) struct Upstream {
    pub base: String,
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Seen>>>,
}

/// What a fake upstream answers for one path.
#[derive(Clone)]
pub(crate) enum Answer {
    /// status, content-type, body
    Body(u16, &'static str, Vec<u8>),
    /// 200 SSE-like body delivered in these chunks, with a pause between them so
    /// the chunk boundaries are REAL (not coalesced by the socket).
    Chunks(Vec<Vec<u8>>),
    /// Send the first chunks then drop the connection mid-body.
    Abort(Vec<Vec<u8>>),
}

pub(crate) async fn upstream(routes: Vec<(&'static str, Answer)>) -> Upstream {
    let requests: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(vec![]));
    let r2 = requests.clone();
    let routes: Arc<Vec<(&'static str, Answer)>> = Arc::new(routes);
    let app = Router::new().fallback(move |req: axum::extract::Request| {
        let (r, routes) = (r2.clone(), routes.clone());
        async move {
            let path = req.uri().path().to_string();
            let mut headers = HashMap::new();
            for (k, v) in req.headers() {
                headers.insert(k.as_str().to_lowercase(), v.to_str().unwrap_or("").to_string());
            }
            let body = req.into_body().collect().await.map(|b| b.to_bytes().to_vec()).unwrap_or_default();
            r.lock().unwrap().push((path.clone(), headers, body));
            match routes.iter().find(|(p, _)| *p == path).map(|(_, a)| a.clone()) {
                Some(Answer::Body(status, ct, bytes)) => {
                    (StatusCode::from_u16(status).unwrap(), [("content-type", ct)], bytes).into_response()
                }
                Some(Answer::Chunks(chunks)) | Some(Answer::Abort(chunks)) => {
                    let abort = matches!(routes.iter().find(|(p, _)| *p == path).map(|(_, a)| a), Some(Answer::Abort(_)));
                    let stream = futures_util::stream::unfold((chunks, 0usize), move |(chunks, i)| async move {
                        if i < chunks.len() {
                            tokio::time::sleep(Duration::from_millis(15)).await;
                            let item: Result<Bytes, std::io::Error> = Ok(Bytes::from(chunks[i].clone()));
                            Some((item, (chunks, i + 1)))
                        } else if abort && i == chunks.len() {
                            // Let the previous chunk flush before the reset: hyper drops
                            // buffered bytes when the body errors immediately.
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            let item: Result<Bytes, std::io::Error> = Err(std::io::Error::other("connection reset"));
                            Some((item, (chunks, i + 1)))
                        } else {
                            None
                        }
                    });
                    Response::builder().status(200).header("content-type", "text/event-stream").body(Body::from_stream(stream)).unwrap()
                }
                None => (StatusCode::NOT_FOUND, "nf").into_response(),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.ok();
    });
    Upstream { base: format!("http://{addr}"), port: addr.port(), requests }
}

pub(crate) struct ShimRig {
    pub dir: tempfile::TempDir,
    pub api: Arc<ShimApi>,
    #[allow(dead_code)]
    pub tracker: Arc<UsageTracker>,
}

/// A shim over `vllm-local` and `lmstudio-local` both pointing at the given upstreams.
pub(crate) fn shim_rig(vllm_port: u16, lm_base: &str, sessions: Vec<(&str, &str)>) -> ShimRig {
    let dir = tempfile::tempdir().unwrap();
    let port = vllm_port.to_string();
    let env: HashMap<String, String> = [("COCKPIT_VLLM_DIRECT", "1"), ("COCKPIT_VLLM_PORT", port.as_str()), ("COCKPIT_LMSTUDIO_URL", lm_base)]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let envfn: crate::settings_keys::EnvFn = Arc::new(move |k: &str| env.get(k).cloned());
    let keys = crate::settings_keys::KeyResolver::new(Arc::new(crate::settings::SettingsStore::new(dir.path()))).with_env(envfn);
    let providers = Providers::with_options(keys, dir.path().to_path_buf(), crate::providers::Options { windows: Some(false), ..Default::default() });
    let tracker = Arc::new(UsageTracker::open(&dir.path().join("usage.sqlite3"), None).unwrap());
    let map: HashMap<String, String> = sessions.into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    let api = Arc::new(ShimApi::new(providers, Some(tracker.clone()), Arc::new(move |tid| map.get(tid).cloned())));
    ShimRig { dir, api, tracker }
}

impl ShimRig {
    /// `(terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms)` rows.
    pub fn runs(&self) -> Vec<RunRow> {
        let c = rusqlite::Connection::open(self.dir.path().join("usage.sqlite3")).unwrap();
        let mut st = c.prepare("SELECT terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms FROM local_runs ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))).unwrap().map(|x| x.unwrap()).collect()
    }
}

pub(crate) async fn post_raw(app: &Router, uri: &str, body: Vec<u8>, origin: Option<&str>) -> (StatusCode, Option<String>, Vec<u8>) {
    let mut b = Request::builder().method("POST").uri(uri).header("host", "127.0.0.1:8520").header("content-type", "application/json");
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let st = resp.status();
    let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_string);
    (st, ct, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
}

async fn post_json(app: &Router, uri: &str, body: &Value) -> (StatusCode, Value) {
    let (st, _, bytes) = post_raw(app, uri, body.to_string().into_bytes(), None).await;
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn sse_chunks(chunks: &[Value]) -> Vec<u8> {
    let mut s = String::new();
    for c in chunks {
        s.push_str(&format!("data: {c}\n\n"));
    }
    s.push_str("data: [DONE]\n\n");
    s.into_bytes()
}

/// Parse an Anthropic SSE body into `(event name, data)` pairs.
fn events_of(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .map(|block| {
            let name = block.lines().find_map(|l| l.strip_prefix("event: ")).unwrap().to_string();
            let data = block.lines().find_map(|l| l.strip_prefix("data:")).unwrap();
            (name, serde_json::from_str(data.trim()).unwrap())
        })
        .collect()
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

// ---- request translation ------------------------------------------------------------------

#[test]
fn request_translation_tools_and_tool_result_round_trip() {
    let body = obj(json!({
        "model": "qwen3-coder-30b-awq",
        "system": "You are a helpful assistant.",
        "max_tokens": 512, "temperature": 0.3, "stop_sequences": ["STOP"],
        "tools": [{"name": "get_weather", "description": "Get the weather for a city",
                   "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}],
        "tool_choice": {"type": "auto"},
        "messages": [
            {"role": "user", "content": "What's the weather in Paris?"},
            {"role": "assistant", "content": [{"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_01", "name": "get_weather", "input": {"city": "Paris"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_01", "content": [{"type": "text", "text": "22C, sunny"}]}]},
        ],
    }));
    let o = anthropic_to_openai(&body);
    assert_eq!(o["model"], "qwen3-coder-30b-awq");
    assert_eq!(o["max_tokens"], 512);
    assert_eq!(o["temperature"], 0.3);
    assert_eq!(o["stop"], json!(["STOP"]));
    assert_eq!(o["tool_choice"], "auto");
    assert_eq!(o["stream"], false);
    assert!(o.get("stream_options").is_none());
    assert!(o.get("top_p").is_none(), "absent params are not invented");
    assert_eq!(
        o["tools"],
        json!([{"type": "function", "function": {"name": "get_weather", "description": "Get the weather for a city",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}])
    );
    let m = o["messages"].as_array().unwrap();
    assert_eq!(m[0], json!({"role": "system", "content": "You are a helpful assistant."}));
    assert_eq!(m[1], json!({"role": "user", "content": "What's the weather in Paris?"}));
    assert_eq!(m[2]["role"], "assistant");
    assert_eq!(m[2]["content"], "Let me check.");
    assert_eq!(m[2]["tool_calls"], json!([{"id": "toolu_01", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\": \"Paris\"}"}}]));
    assert_eq!(m[3], json!({"role": "tool", "tool_call_id": "toolu_01", "content": "22C, sunny"}));
}

#[test]
fn tool_call_arguments_round_trip_as_exact_json_for_hard_inputs() {
    // Fidelity: nested objects, unicode, quotes, backslashes, numbers and nulls all survive.
    let input = json!({"path": "C:\\Code\\x", "text": "caf\u{e9} \u{1f600} \"quoted\"", "n": [1, 2.5, null, true], "nested": {"a": {"b": []}}});
    let body = obj(json!({"messages": [{"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "n", "input": input.clone()}]}]}));
    let o = anthropic_to_openai(&body);
    let args = o["messages"][0]["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
    assert!(args.is_ascii(), "Python's ensure_ascii: {args}");
    assert_eq!(serde_json::from_str::<Value>(args).unwrap(), input, "semantically exact");
    assert_eq!(o["messages"][0]["content"], Value::Null, "no text: content is null");
    // A tool_use without an id gets a call_ id; without input, {}.
    let body = obj(json!({"messages": [{"role": "assistant", "content": [{"type": "tool_use", "name": "n"}]}]}));
    let tc = &anthropic_to_openai(&body)["messages"][0]["tool_calls"][0];
    assert!(tc["id"].as_str().unwrap().starts_with("call_") && tc["id"].as_str().unwrap().len() == 29);
    assert_eq!(tc["function"]["arguments"], "{}");
}

#[test]
fn py_json_dumps_matches_cpython_defaults() {
    assert_eq!(py_json_dumps(&json!({"a": 1, "b": [1, 2], "c": {"d": null}})), r#"{"a": 1, "b": [1, 2], "c": {"d": null}}"#);
    assert_eq!(py_json_dumps(&json!([])), "[]");
    assert_eq!(py_json_dumps(&json!({})), "{}");
    assert_eq!(py_json_dumps(&json!("caf\u{e9}")), r#""caf\u00e9""#);
    assert_eq!(py_json_dumps(&json!("\u{1f600}")), r#""\ud83d\ude00""#, "astral characters are surrogate pairs");
    assert_eq!(py_json_dumps(&json!("a\"b\\c\n\u{7f}")), r#""a\"b\\c\n\u007f""#);
}

#[test]
fn tool_choice_specific_any_and_fallbacks() {
    let tc = |v: Value| anthropic_to_openai(&obj(json!({"tool_choice": v})))["tool_choice"].clone();
    assert_eq!(tc(json!({"type": "any"})), "required");
    assert_eq!(tc(json!({"type": "tool", "name": "get_weather"})), json!({"type": "function", "function": {"name": "get_weather"}}));
    assert_eq!(tc(json!({"type": "tool"})), "auto", "a named tool without a name falls to auto");
    assert_eq!(tc(json!({"type": "weird"})), "auto");
    assert!(anthropic_to_openai(&obj(json!({"tool_choice": null}))).get("tool_choice").is_none());
    assert!(anthropic_to_openai(&obj(json!({}))).get("tool_choice").is_none());
}

#[test]
fn system_blocks_stream_flag_and_user_blocks() {
    let o = anthropic_to_openai(&obj(json!({
        "system": [{"type": "text", "text": "A"}, {"type": "text", "text": "B"}, {"type": "image"}],
        "stream": true,
        "top_p": 0.9,
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "one "}, {"type": "text", "text": "two"},
            {"type": "image", "source": {}},
            {"type": "tool_result", "tool_use_id": "t1", "content": "plain"},
            {"type": "tool_result", "tool_use_id": "t2", "content": {"k": 1}},
            {"type": "tool_result", "tool_use_id": "t3"},
        ]}, {"role": "weird", "content": [{"type": "text", "text": "x"}]}, {"role": "user", "content": 5}],
    })));
    assert_eq!(o["stream"], true);
    assert_eq!(o["stream_options"], json!({"include_usage": true}));
    assert_eq!(o["top_p"], 0.9);
    let m = o["messages"].as_array().unwrap();
    assert_eq!(m[0], json!({"role": "system", "content": "AB"}));
    assert_eq!(m[1], json!({"role": "user", "content": "one two"}), "text parts are joined into ONE user message");
    assert_eq!(m[2], json!({"role": "tool", "tool_call_id": "t1", "content": "plain"}), "tool results come AFTER the user text");
    assert_eq!(m[3], json!({"role": "tool", "tool_call_id": "t2", "content": "{\"k\": 1}"}));
    assert_eq!(m[4], json!({"role": "tool", "tool_call_id": "t3", "content": ""}));
    assert_eq!(m[5], json!({"role": "weird", "content": "x"}));
    assert_eq!(m[6], json!({"role": "user", "content": "5"}), "a non-list non-string content is str()'d");
}

// ---- response translation -----------------------------------------------------------------------

#[test]
fn tool_call_round_trip_non_streaming() {
    let resp = json!({"id": "chatcmpl-abc123", "choices": [{"message": {"role": "assistant", "content": "Sure, let me look that up.",
        "tool_calls": [{"id": "call_xyz", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\": \"Paris\", \"units\": \"celsius\"}"}}]},
        "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 120, "completion_tokens": 18}});
    let a = openai_to_anthropic(&resp, &json!("qwen3-coder-30b-awq"));
    assert_eq!((a["role"].clone(), a["type"].clone(), a["model"].clone(), a["stop_reason"].clone()), (json!("assistant"), json!("message"), json!("qwen3-coder-30b-awq"), json!("tool_use")));
    assert_eq!(a["id"], "chatcmpl-abc123");
    assert_eq!(a["stop_sequence"], Value::Null);
    assert_eq!(a["usage"], json!({"input_tokens": 120, "output_tokens": 18}));
    assert_eq!(a["content"][0], json!({"type": "text", "text": "Sure, let me look that up."}));
    assert_eq!(a["content"][1], json!({"type": "tool_use", "id": "call_xyz", "name": "get_weather", "input": {"city": "Paris", "units": "celsius"}}));
}

#[test]
fn malformed_tool_arguments_do_not_crash_and_are_preserved() {
    let resp = json!({"id": "x", "choices": [{"message": {"content": null, "tool_calls": [
        {"id": "call_bad", "function": {"name": "get_weather", "arguments": "{not valid json"}},
        {"id": "call_empty", "function": {"name": "n", "arguments": ""}},
        {"function": {"name": "no_id", "arguments": "[1,2]"}},
    ]}, "finish_reason": "tool_calls"}]});
    let a = openai_to_anthropic(&resp, &json!("m"));
    let tools: Vec<&Value> = a["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").collect();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["input"], json!({"_raw": "{not valid json"}), "the raw text must survive somewhere rather than vanishing silently");
    assert_eq!(tools[1]["input"], json!({}));
    assert_eq!(tools[2]["input"], json!([1, 2]), "valid JSON of any shape passes through");
    assert!(tools[2]["id"].as_str().unwrap().starts_with("call_"));
}

#[test]
fn finish_reason_and_usage_mapping_and_empty_content() {
    for (fr, want) in [(Some("stop"), "end_turn"), (Some("length"), "max_tokens"), (Some("tool_calls"), "tool_use"), (Some("content_filter"), "end_turn"), (None, "end_turn"), (Some("other"), "end_turn")] {
        let resp = json!({"id": "x", "choices": [{"message": {"content": "hi"}, "finish_reason": fr}], "usage": {"prompt_tokens": 42, "completion_tokens": 7}});
        let a = openai_to_anthropic(&resp, &json!("m"));
        assert_eq!(a["stop_reason"], want);
        assert_eq!(a["usage"], json!({"input_tokens": 42, "output_tokens": 7}));
    }
    let a = openai_to_anthropic(&json!({"choices": []}), &json!("m"));
    assert_eq!(a["content"], json!([{"type": "text", "text": ""}]), "never an empty content array");
    assert!(a["id"].as_str().unwrap().starts_with("msg_"));
    assert_eq!(a["usage"], json!({"input_tokens": 0, "output_tokens": 0}));
    let a = openai_to_anthropic(&json!({"choices": [{"message": {"content": "x"}}], "usage": {"prompt_tokens": null}}), &json!("m"));
    assert_eq!(a["usage"]["input_tokens"], 0, "`or 0`");
}

// ---- streaming translation ------------------------------------------------------------------------

fn translate_all(lines: &[String]) -> Vec<(String, Value)> {
    let mut tr = StreamTranslator::new(json!("qwen3-coder-30b-awq"));
    let mut raw = String::new();
    for l in lines {
        for e in tr.feed_line(l) {
            raw.push_str(&e);
        }
    }
    for e in tr.finish() {
        raw.push_str(&e);
    }
    events_of(&raw)
}

fn data(c: Value) -> String {
    format!("data: {c}")
}

#[test]
fn streaming_tool_call_fragments_reassemble() {
    let chunks = [
        json!({"choices": [{"delta": {"role": "assistant"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"content": "Checking weather"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": ""}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\": \""}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "Paris\"}"}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 12}}),
    ];
    let mut lines: Vec<String> = chunks.iter().flat_map(|c| [data(c.clone()), String::new()]).collect();
    lines.push("data: [DONE]".into());
    let ev = translate_all(&lines);
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"));
    assert_eq!(&names[names.len() - 2..], ["message_delta", "message_stop"]);
    let assembled: String = ev.iter().filter(|(_, d)| d["delta"]["type"] == "input_json_delta").map(|(_, d)| d["delta"]["partial_json"].as_str().unwrap()).collect();
    assert_eq!(serde_json::from_str::<Value>(&assembled).unwrap(), json!({"city": "Paris"}));
    let start = ev.iter().find(|(n, d)| n == "content_block_start" && d["content_block"]["type"] == "tool_use").unwrap();
    assert_eq!((start.1["content_block"]["id"].clone(), start.1["content_block"]["name"].clone(), start.1["index"].clone()), (json!("call_1"), json!("get_weather"), json!(1)));
    let text: String = ev.iter().filter(|(_, d)| d["delta"]["type"] == "text_delta").map(|(_, d)| d["delta"]["text"].as_str().unwrap()).collect();
    assert_eq!(text, "Checking weather");
    let md = &ev[ev.len() - 2].1;
    assert_eq!(md["delta"]["stop_reason"], "tool_use");
    assert_eq!(md["usage"], json!({"input_tokens": 30, "output_tokens": 12}));
    // Blocks are closed in the order they were opened: text (0) then tool (1).
    let stops: Vec<i64> = ev.iter().filter(|(n, _)| n == "content_block_stop").map(|(_, d)| d["index"].as_i64().unwrap()).collect();
    assert_eq!(stops, vec![0, 1]);
}

#[test]
fn streaming_interleaved_tool_calls_keep_their_own_block_indexes() {
    let lines = vec![
        data(json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "fa", "arguments": "{\"x\":"}}]}}]})),
        data(json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "b", "function": {"name": "fb", "arguments": "{\"y\":"}}]}}]})),
        data(json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}, {"index": 1, "function": {"arguments": "2}"}}]}}]})),
        data(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
    ];
    let ev = translate_all(&lines);
    let deltas: Vec<(i64, String)> = ev.iter().filter(|(_, d)| d["delta"]["type"] == "input_json_delta").map(|(_, d)| (d["index"].as_i64().unwrap(), d["delta"]["partial_json"].as_str().unwrap().to_string())).collect();
    let for_idx = |i: i64| deltas.iter().filter(|(x, _)| *x == i).map(|(_, s)| s.as_str()).collect::<String>();
    assert_eq!(serde_json::from_str::<Value>(&for_idx(0)).unwrap(), json!({"x": 1}));
    assert_eq!(serde_json::from_str::<Value>(&for_idx(1)).unwrap(), json!({"y": 2}));
}

#[test]
fn streaming_a_tool_call_without_id_or_name_still_opens_a_block() {
    let ev = translate_all(&[data(json!({"choices": [{"delta": {"tool_calls": [{"function": {"arguments": "{}"}}]}}]}))]);
    let start = ev.iter().find(|(n, _)| n == "content_block_start").unwrap();
    assert!(start.1["content_block"]["id"].as_str().unwrap().starts_with("call_"));
    assert_eq!(start.1["content_block"]["name"], "");
}

#[test]
fn streaming_empty_upstream_still_well_formed() {
    for lines in [vec![], vec!["data: [DONE]".to_string()], vec![String::new(), ": keepalive".into(), "event: ping".into()]] {
        let ev = translate_all(&lines);
        let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["message_start", "message_delta", "message_stop"], "message_start must precede the tail even when no chunk triggered it");
        assert_eq!(ev[1].1["usage"], json!({"input_tokens": 0, "output_tokens": 0}));
        assert_eq!(ev[1].1["delta"]["stop_reason"], "end_turn");
    }
}

#[test]
fn streaming_skips_malformed_chunks_and_stops_at_done() {
    let lines = vec![
        data(json!({"choices": [{"delta": {"content": "A"}}]})),
        "data: {not json".into(),
        "data: [1,2]".into(),
        "data: [DONE]".into(),
        data(json!({"choices": [{"delta": {"content": "AFTER DONE"}}]})),
    ];
    let ev = translate_all(&lines);
    let text: String = ev.iter().filter(|(_, d)| d["delta"]["type"] == "text_delta").map(|(_, d)| d["delta"]["text"].as_str().unwrap()).collect();
    assert_eq!(text, "A", "[DONE] ends the read; later lines are ignored");
}

#[test]
fn streaming_sse_frames_have_the_exact_wire_shape() {
    let mut tr = StreamTranslator::new(json!("m"));
    let ev = tr.feed_line(&data(json!({"choices": [{"delta": {"content": "h\u{e9}llo"}}]})));
    assert!(ev[0].starts_with("event: message_start\ndata: {"));
    assert!(ev.iter().all(|e| e.ends_with("\n\n")));
    assert!(ev[2].contains("\"text\": \"h\\u00e9llo\""), "Python json.dumps formatting: {}", ev[2]);
}

#[test]
fn line_splitter_handles_split_chunks_and_multibyte_characters() {
    let mut s = LineSplitter::default();
    assert!(s.push(b"data: {\"a\"").is_empty());
    assert_eq!(s.push(b":1}\ndata: [DO"), vec!["data: {\"a\":1}"]);
    assert_eq!(s.push(b"NE]\n\n"), vec!["data: [DONE]", ""]);
    assert_eq!(s.finish(), None);
    // A 3-byte character split across chunks is decoded ONCE, whole.
    let mut s = LineSplitter::default();
    let euro = "\u{20ac}".as_bytes();
    assert!(s.push(&euro[..1]).is_empty());
    assert!(s.push(&euro[1..2]).is_empty());
    let mut rest = euro[2..].to_vec();
    rest.push(b'\n');
    assert_eq!(s.push(&rest), vec!["\u{20ac}"]);
    // An unterminated tail is surfaced at the end.
    let mut s = LineSplitter::default();
    s.push(b"data: tail");
    assert_eq!(s.finish().as_deref(), Some("data: tail"));
}

// ---- count_tokens -----------------------------------------------------------------------------------

#[test]
fn estimate_is_chars_over_four_with_a_floor_of_one() {
    assert_eq!(estimate_tokens(&obj(json!({}))), 1, "max(1, 2 // 4): the `[]` of the empty tools dump is 2 chars");
    let body = obj(json!({"system": "x".repeat(40), "messages": [{"role": "user", "content": "y".repeat(40)}], "tools": [{"name": "t"}]}));
    // 40 + 40 + len('[{"name": "t"}]') = 15 -> 95 // 4 = 23
    assert_eq!(estimate_tokens(&body), 23, "json.dumps' separators count: the compact form would give 22");
    // Characters, not bytes.
    assert_eq!(estimate_tokens(&obj(json!({"system": "\u{e9}".repeat(40)}))), (40 + 2) / 4);
}

// ---- the routes -----------------------------------------------------------------------------------------

#[tokio::test]
async fn route_count_tokens_and_invalid_bodies() {
    let up = upstream(vec![]).await;
    let rig = shim_rig(up.port, &up.base, vec![]);
    let app = router(rig.api.clone());
    let (st, b) = post_json(&app, "/shim/vllm/v1/messages/count_tokens", &json!({"messages": [{"role": "user", "content": "hello world, this is a test"}]})).await;
    assert_eq!((st.as_u16(), b), (200, json!({"input_tokens": 7})));
    let (st, b) = post_json(&app, "/shim/vllm/s/abc/v1/messages/count_tokens", &json!({})).await;
    assert_eq!((st.as_u16(), b), (200, json!({"input_tokens": 1})));
    for uri in ["/shim/vllm/v1/messages/count_tokens", "/shim/vllm/v1/messages", "/shim/vllm/s/abc/v1/messages", "/shim/vllm/s/abc/v1/messages/count_tokens"] {
        for bad in [b"not json".to_vec(), b"[1]".to_vec(), b"".to_vec()] {
            let (st, _, body) = post_raw(&app, uri, bad, None).await;
            assert_eq!(st, 400, "{uri}");
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"type": "error", "error": {"type": "invalid_request_error", "message": "Request body is not valid JSON"}})
            );
        }
    }
    assert!(up.requests.lock().unwrap().is_empty(), "count_tokens never calls upstream; a bad body never reaches it");
}

#[tokio::test]
async fn route_non_streaming_end_to_end_records_the_session_run() {
    let resp = json!({"id": "chatcmpl-1", "choices": [{"message": {"content": "Hi there"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 4, "completion_tokens": 2}});
    let up = upstream(vec![("/v1/chat/completions", Answer::Body(200, "application/json", resp.to_string().into_bytes()))]).await;
    let rig = shim_rig(up.port, &up.base, vec![("term-1", "C:/Code/proj")]);
    let app = router(rig.api.clone());
    let (st, b) = post_json(&app, "/shim/vllm/s/term-1/v1/messages", &json!({"model": "qwen3-coder-30b-awq", "max_tokens": 100, "messages": [{"role": "user", "content": "hi"}]})).await;
    assert_eq!(st, 200);
    assert_eq!(b["content"], json!([{"type": "text", "text": "Hi there"}]));
    assert_eq!(b["stop_reason"], "end_turn");
    assert_eq!(b["model"], "qwen3-coder-30b-awq");
    // The upstream received the OpenAI-shaped body.
    let (path, headers, body) = up.requests.lock().unwrap()[0].clone();
    assert_eq!(path, "/v1/chat/completions");
    assert_eq!(headers["content-type"], "application/json");
    let sent: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(sent["messages"], json!([{"role": "user", "content": "hi"}]));
    assert_eq!(sent["stream"], false);
    // Attribution rides the URL: terminal id, its workdir (denormalised), provider, tokens.
    let runs = rig.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0.as_deref(), Some("term-1"));
    assert_eq!(runs[0].1.as_deref(), Some("C:/Code/proj"));
    assert_eq!(runs[0].2, "vllm-local");
    assert_eq!(runs[0].3.as_deref(), Some("qwen3-coder-30b-awq"));
    assert_eq!((runs[0].4, runs[0].5), (Some(4), Some(2)));
    assert!(runs[0].6.unwrap() >= 0.0);
    // The un-scoped route records with no terminal and no workdir; an unknown session has no workdir.
    post_json(&app, "/shim/vllm/v1/messages", &json!({"model": "m", "messages": []})).await;
    post_json(&app, "/shim/vllm/s/ghost/v1/messages", &json!({"model": "m", "messages": []})).await;
    let runs = rig.runs();
    assert_eq!((runs[1].0.clone(), runs[1].1.clone()), (None, None));
    assert_eq!((runs[2].0.as_deref(), runs[2].1.clone()), (Some("ghost"), None), "never guesses a workdir");
}

#[tokio::test]
async fn route_upstream_failures_are_clean_anthropic_errors_and_record_nothing() {
    let rig = shim_rig(1, "http://127.0.0.1:1", vec![]);
    let app = router(rig.api.clone());
    let req = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
    let (st, b) = post_json(&app, "/shim/vllm/v1/messages", &req).await;
    assert_eq!(st, 503);
    assert_eq!(b, json!({"type": "error", "error": {"type": "api_error", "message": "Could not reach vLLM upstream at http://127.0.0.1:1/v1/chat/completions"}}));

    let up = upstream(vec![("/v1/chat/completions", Answer::Body(500, "application/json", b"{}".to_vec()))]).await;
    let rig2 = shim_rig(up.port, &up.base, vec![]);
    let (st, b) = post_json(&router(rig2.api.clone()), "/shim/vllm/v1/messages", &req).await;
    assert_eq!((st.as_u16(), b["error"]["message"].as_str().unwrap().to_string()), (502, "Upstream vLLM error: 500".to_string()));
    let up = upstream(vec![("/v1/chat/completions", Answer::Body(200, "application/json", b"<html>".to_vec()))]).await;
    let rig3 = shim_rig(up.port, &up.base, vec![]);
    let (st, b) = post_json(&router(rig3.api.clone()), "/shim/vllm/v1/messages", &req).await;
    assert_eq!((st.as_u16(), b["error"]["message"].as_str().unwrap().to_string()), (502, "Upstream vLLM returned a malformed response".to_string()));
    for r in [&rig, &rig2, &rig3] {
        assert!(r.runs().is_empty(), "a failed call is not a run");
    }
}

#[tokio::test]
async fn route_streaming_end_to_end_with_realistic_chunk_boundaries() {
    // The real wire: lines arrive split mid-line and mid-character, none carrying "\n"
    // on their own after splitting. Python's real-httpx path lost ALL of this content.
    let body = sse_chunks(&[
        json!({"choices": [{"delta": {"content": "Hi th\u{e9}re"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_9", "function": {"name": "f", "arguments": "{\"a\": 1}"}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 4, "completion_tokens": 2}}),
    ]);
    // Cut at awkward places: inside a JSON string, inside the 2-byte "\u{e9}", between "\n\n".
    let e_acute = body.windows(2).position(|w| w == "\u{e9}".as_bytes()).unwrap();
    let cuts = [10, e_acute + 1, e_acute + 40, body.len() - 7];
    let mut chunks = vec![];
    let mut prev = 0;
    for c in cuts {
        chunks.push(body[prev..c].to_vec());
        prev = c;
    }
    chunks.push(body[prev..].to_vec());
    let up = upstream(vec![("/v1/chat/completions", Answer::Chunks(chunks))]).await;
    let rig = shim_rig(up.port, &up.base, vec![("t9", "C:/w")]);
    let app = router(rig.api.clone());
    let (st, ct, bytes) = post_raw(&app, "/shim/vllm/s/t9/v1/messages", json!({"model": "m", "stream": true, "messages": [{"role": "user", "content": "hi"}]}).to_string().into_bytes(), None).await;
    assert_eq!(st, 200);
    assert_eq!(ct.as_deref(), Some("text/event-stream; charset=utf-8"));
    let ev = events_of(std::str::from_utf8(&bytes).unwrap());
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"));
    assert_eq!(names.last(), Some(&"message_stop"));
    let text: String = ev.iter().filter(|(_, d)| d["delta"]["type"] == "text_delta").map(|(_, d)| d["delta"]["text"].as_str().unwrap()).collect();
    assert_eq!(text, "Hi th\u{e9}re", "content survives chunk boundaries and a split multibyte character");
    let args: String = ev.iter().filter(|(_, d)| d["delta"]["type"] == "input_json_delta").map(|(_, d)| d["delta"]["partial_json"].as_str().unwrap()).collect();
    assert_eq!(args, "{\"a\": 1}");
    let md = ev.iter().find(|(n, _)| n == "message_delta").unwrap();
    assert_eq!((md.1["delta"]["stop_reason"].clone(), md.1["usage"].clone()), (json!("tool_use"), json!({"input_tokens": 4, "output_tokens": 2})));
    // The request upstream was a streaming one asking for usage.
    let sent: Value = serde_json::from_slice(&up.requests.lock().unwrap()[0].2).unwrap();
    assert_eq!((sent["stream"].clone(), sent["stream_options"].clone()), (json!(true), json!({"include_usage": true})));
    // Recorded after the stream, with the usage the stream reported.
    for _ in 0..100 {
        if !rig.runs().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let runs = rig.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].0.as_deref(), runs[0].1.as_deref(), runs[0].2.as_str()), (Some("t9"), Some("C:/w"), "vllm-local"));
    assert_eq!((runs[0].4, runs[0].5), (Some(4), Some(2)));
}

#[tokio::test]
async fn route_streaming_upstream_errors_are_one_error_frame_after_a_200() {
    let req = json!({"model": "m", "stream": true, "messages": [{"role": "user", "content": "hi"}]}).to_string().into_bytes();
    // Not reachable.
    let rig = shim_rig(1, "http://127.0.0.1:1", vec![]);
    let (st, _, bytes) = post_raw(&router(rig.api.clone()), "/shim/vllm/v1/messages", req.clone(), None).await;
    assert_eq!(st, 200, "the response had already started when the upstream failed");
    let ev = events_of(std::str::from_utf8(&bytes).unwrap());
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].0, "error");
    assert_eq!(ev[0].1, json!({"type": "error", "error": {"type": "api_error", "message": "Could not reach vLLM upstream at http://127.0.0.1:1/v1/chat/completions"}}));
    // An HTTP error status.
    let up = upstream(vec![("/v1/chat/completions", Answer::Body(503, "application/json", b"{}".to_vec()))]).await;
    let rig = shim_rig(up.port, &up.base, vec![]);
    let (_, _, bytes) = post_raw(&router(rig.api.clone()), "/shim/vllm/v1/messages", req.clone(), None).await;
    let ev = events_of(std::str::from_utf8(&bytes).unwrap());
    assert_eq!((ev.len(), ev[0].1["error"]["message"].as_str().unwrap().to_string()), (1, "Upstream vLLM error: 503".to_string()));
    // The upstream dies mid-stream: what was translated stays, then ONE error frame, and no tail.
    let part = format!("data: {}\n\n", json!({"choices": [{"delta": {"content": "partial"}}]}));
    let up = upstream(vec![("/v1/chat/completions", Answer::Abort(vec![part.into_bytes()]))]).await;
    let rig = shim_rig(up.port, &up.base, vec![]);
    let (_, _, bytes) = post_raw(&router(rig.api.clone()), "/shim/vllm/v1/messages", req, None).await;
    let ev = events_of(std::str::from_utf8(&bytes).unwrap());
    assert_eq!(ev.last().unwrap().0, "error");
    assert!(!ev.iter().any(|(n, _)| n == "message_stop"), "the tail does not run when the upstream dies");
    assert!(ev.iter().any(|(_, d)| d["delta"]["text"] == "partial"));
}

#[tokio::test]
async fn the_shim_is_origin_guarded_and_never_queues() {
    let up = upstream(vec![("/v1/chat/completions", Answer::Body(200, "application/json", json!({"choices": [{"message": {"content": "x"}}]}).to_string().into_bytes()))]).await;
    let rig = shim_rig(up.port, &up.base, vec![]);
    let app = router(rig.api.clone());
    for uri in ["/shim/vllm/v1/messages", "/shim/vllm/s/a/v1/messages", "/shim/vllm/v1/messages/count_tokens", "/shim/vllm/s/a/v1/messages/count_tokens"] {
        let (st, _, body) = post_raw(&app, uri, b"{}".to_vec(), Some("http://evil.example")).await;
        assert_eq!(st, 403, "{uri}");
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["error"], "forbidden");
    }
    assert!(up.requests.lock().unwrap().is_empty(), "a refused request never reaches the upstream");
    // Positive twin: the `claude` CLI sends NO Origin, which the guard allows.
    let (st, _, _) = post_raw(&app, "/shim/vllm/v1/messages", json!({"model": "m", "messages": []}).to_string().into_bytes(), None).await;
    assert_eq!(st, 200);
    // Concurrent requests are all in flight at once (vLLM batches; a queue here defeats it).
    let payload = json!({"model": "m", "messages": []});
    let reqs = (0..6).map(|_| post_json(&app, "/shim/vllm/v1/messages", &payload));
    let res = futures_util::future::join_all(reqs).await;
    assert!(res.iter().all(|(st, _)| *st == 200));
}
