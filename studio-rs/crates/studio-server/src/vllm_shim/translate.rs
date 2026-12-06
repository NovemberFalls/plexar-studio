//! Pure Anthropic <-> OpenAI translation for the vLLM shim (port of the
//! non-HTTP half of `web/vllm_shim.py`).
//!
//! FIDELITY is the whole point: a prior middlebox (LiteLLM) silently dropped
//! tool-call arguments in translation, which is a disqualifying failure mode.
//! Every path here carries tool arguments through as exact JSON, never lossily:
//! a request-side `input` object is re-serialised, and a response-side
//! `arguments` string that does not parse is passed through under `_raw` rather
//! than discarded.

use serde_json::{json, Map, Value};

/// Python `json.dumps` defaults: `", "` and `": "` separators, `ensure_ascii`.
/// The separators matter in one place beyond cosmetics: `count_tokens` measures
/// `len(json.dumps(tools))`, so the compact form would shift the estimate.
pub fn py_json_dumps(v: &Value) -> String {
    use serde::Serialize;
    use serde_json::ser::{Formatter, Serializer};
    use std::io;

    struct PyFormatter;
    impl Formatter for PyFormatter {
        fn begin_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
            if first {
                Ok(())
            } else {
                w.write_all(b", ")
            }
        }
        fn begin_object_key<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
            if first {
                Ok(())
            } else {
                w.write_all(b", ")
            }
        }
        fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
            w.write_all(b": ")
        }
        /// `ensure_ascii`: everything outside space..~ is \uXXXX (surrogate pairs
        /// above the BMP). serde already escapes control characters.
        fn write_string_fragment<W: ?Sized + io::Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
            let mut buf = [0u16; 2];
            for c in fragment.chars() {
                if (' '..='~').contains(&c) {
                    w.write_all(&[c as u8])?;
                } else {
                    for u in c.encode_utf16(&mut buf) {
                        write!(w, "\\u{:04x}", u)?;
                    }
                }
            }
            Ok(())
        }
    }
    let mut out = Vec::new();
    let mut ser = Serializer::with_formatter(&mut out, PyFormatter);
    if v.serialize(&mut ser).is_err() {
        return v.to_string();
    }
    String::from_utf8(out).unwrap_or_default()
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn hex24() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..24].to_string()
}

pub fn call_id() -> String {
    format!("call_{}", hex24())
}

pub fn msg_id() -> String {
    format!("msg_{}", hex24())
}

/// Flatten an Anthropic `content` (string or block array) into one string.
pub fn content_to_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .map(|b| b.get("text").and_then(|t| t.as_str()).unwrap_or(""))
            .collect::<Vec<_>>()
            .concat(),
        Some(other) => crate::providers::http::py_repr(other),
    }
}

fn translate_tool_choice(tc: Option<&Value>) -> Option<Value> {
    if !truthy(tc) {
        return None;
    }
    let tc = tc?;
    Some(match tc.get("type").and_then(|t| t.as_str()) {
        Some("auto") => json!("auto"),
        Some("any") => json!("required"),
        Some("tool") if truthy(tc.get("name")) => json!({"type": "function", "function": {"name": tc["name"]}}),
        _ => json!("auto"),
    })
}

fn translate_tools(tools: Option<&Value>) -> Option<Value> {
    let list = tools?.as_array().filter(|a| !a.is_empty())?;
    Some(Value::Array(
        list.iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or_else(|| json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    },
                })
            })
            .collect(),
    ))
}

fn block_text(b: &Value) -> &str {
    b.get("text").and_then(|t| t.as_str()).unwrap_or("")
}

/// Anthropic `messages[]` (+ optional `system`) -> OpenAI `messages[]`.
/// `tool_use` blocks of an assistant turn become `tool_calls`; each `tool_result`
/// of a user turn becomes its own `role: tool` message AFTER the user text.
pub fn translate_messages(system: Option<&Value>, messages: Option<&Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let system_text = if truthy(system) { content_to_text(system) } else { String::new() };
    if !system_text.is_empty() {
        out.push(json!({"role": "system", "content": system_text}));
    }
    let empty = vec![];
    let msgs = messages.and_then(|m| m.as_array()).unwrap_or(&empty);
    for msg in msgs {
        let role = msg.get("role").cloned().unwrap_or(Value::Null);
        let content = msg.get("content");
        match content {
            Some(Value::String(_)) => {
                out.push(json!({"role": role, "content": content.cloned().unwrap_or(Value::Null)}));
                continue;
            }
            Some(Value::Array(_)) => {}
            _ => {
                out.push(json!({"role": role, "content": content_to_text(content)}));
                continue;
            }
        }
        let blocks = content.and_then(|c| c.as_array()).cloned().unwrap_or_default();

        if role == "assistant" {
            let mut text_parts: Vec<&str> = Vec::new();
            let mut tool_calls: Vec<Value> = Vec::new();
            for block in &blocks {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => text_parts.push(block_text(block)),
                    Some("tool_use") => {
                        let id = if truthy(block.get("id")) { block["id"].clone() } else { json!(call_id()) };
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": block.get("name").cloned().unwrap_or(Value::Null),
                                // Fidelity-critical: exact JSON, not a lossy str() of the dict.
                                "arguments": py_json_dumps(&input),
                            },
                        }));
                    }
                    _ => {}
                }
            }
            let mut entry = Map::new();
            entry.insert("role".into(), json!("assistant"));
            entry.insert("content".into(), if text_parts.is_empty() { Value::Null } else { json!(text_parts.concat()) });
            if !tool_calls.is_empty() {
                entry.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            out.push(Value::Object(entry));
            continue;
        }

        if role == "user" {
            let mut text_parts: Vec<&str> = Vec::new();
            let mut tool_results: Vec<&Value> = Vec::new();
            for block in &blocks {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => text_parts.push(block_text(block)),
                    Some("tool_result") => tool_results.push(block),
                    // Not translated: the vLLM text-tool path does not need image
                    // support; skipped rather than crashing the whole request.
                    Some("image") => tracing::warn!(target: "studio.vllm_shim", "vllm_shim: dropping unsupported image content block"),
                    _ => {}
                }
            }
            if !text_parts.is_empty() {
                out.push(json!({"role": "user", "content": text_parts.concat()}));
            }
            for tr in tool_results {
                let tr_text = match tr.get("content") {
                    Some(c @ Value::Array(_)) => content_to_text(Some(c)),
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => py_json_dumps(other),
                };
                out.push(json!({"role": "tool", "tool_call_id": tr.get("tool_use_id").cloned().unwrap_or(Value::Null), "content": tr_text}));
            }
            continue;
        }

        // Unknown role: pass through best-effort.
        out.push(json!({"role": role, "content": content_to_text(content)}));
    }
    out
}

/// A full Anthropic `/v1/messages` body -> an OpenAI `/v1/chat/completions` body.
pub fn anthropic_to_openai(body: &Map<String, Value>) -> Value {
    let mut o = Map::new();
    o.insert("model".into(), body.get("model").cloned().unwrap_or(Value::Null));
    o.insert("messages".into(), Value::Array(translate_messages(body.get("system"), body.get("messages"))));
    for k in ["max_tokens", "temperature", "top_p"] {
        if let Some(v) = body.get(k).filter(|v| !v.is_null()) {
            o.insert(k.into(), v.clone());
        }
    }
    if truthy(body.get("stop_sequences")) {
        o.insert("stop".into(), body["stop_sequences"].clone());
    }
    if let Some(t) = translate_tools(body.get("tools")) {
        o.insert("tools".into(), t);
    }
    if let Some(tc) = translate_tool_choice(body.get("tool_choice")) {
        o.insert("tool_choice".into(), tc);
    }
    let stream = truthy(body.get("stream"));
    o.insert("stream".into(), json!(stream));
    if stream {
        o.insert("stream_options".into(), json!({"include_usage": true}));
    }
    Value::Object(o)
}

pub fn stop_reason(finish: Option<&str>) -> &'static str {
    match finish {
        Some("stop") => "end_turn",
        Some("length") => "max_tokens",
        Some("tool_calls") => "tool_use",
        Some("content_filter") => "end_turn",
        _ => "end_turn",
    }
}

/// Parse an OpenAI tool_call `arguments` string. Malformed JSON must not crash the
/// translation: it is wrapped under `_raw` (the model's output is not silently
/// discarded) and logged loudly, since this is exactly the failure mode that must
/// never be reproduced silently.
pub fn parse_tool_arguments(raw: Option<&Value>, id: Option<&str>, name: Option<&str>) -> Value {
    let s = match raw {
        Some(Value::String(s)) if !s.is_empty() => s,
        Some(Value::String(_)) | None | Some(Value::Null) => return json!({}),
        Some(other) if !truthy(Some(other)) => return json!({}),
        // `json.loads` of a non-string raised TypeError, which Python caught and
        // wrapped under `_raw`: so does this.
        Some(other) => return json!({"_raw": other}),
    };
    match serde_json::from_str::<Value>(s) {
        Ok(v) => v,
        Err(_) => {
            tracing::error!(
                target: "studio.vllm_shim",
                "vllm_shim: tool_call arguments for {name:?} (id={id:?}) failed to parse as JSON; passing raw string through under '_raw' rather than dropping it: {s:?}"
            );
            json!({"_raw": s})
        }
    }
}

fn int_or0(v: Option<&Value>) -> i64 {
    v.and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))).unwrap_or(0)
}

/// A non-streaming OpenAI response -> an Anthropic Messages response.
pub fn openai_to_anthropic(resp: &Value, model: &Value) -> Value {
    let choice = resp.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()).cloned().unwrap_or_else(|| json!({}));
    let message = choice.get("message").filter(|m| truthy(Some(m))).cloned().unwrap_or_else(|| json!({}));
    let mut blocks: Vec<Value> = Vec::new();
    if let Some(text) = message.get("content").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for tc in message.get("tool_calls").and_then(|t| t.as_array()).into_iter().flatten() {
        let func = tc.get("function").filter(|f| truthy(Some(f))).cloned().unwrap_or_else(|| json!({}));
        let name = func.get("name").and_then(|n| n.as_str());
        let id_s = tc.get("id").and_then(|i| i.as_str());
        let args = parse_tool_arguments(func.get("arguments"), id_s, name);
        blocks.push(json!({
            "type": "tool_use",
            "id": if truthy(tc.get("id")) { tc["id"].clone() } else { json!(call_id()) },
            "name": func.get("name").cloned().unwrap_or(Value::Null),
            "input": args,
        }));
    }
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": ""}));
    }
    let usage = resp.get("usage");
    json!({
        "id": if truthy(resp.get("id")) { resp["id"].clone() } else { json!(msg_id()) },
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": blocks,
        "stop_reason": stop_reason(choice.get("finish_reason").and_then(|f| f.as_str())),
        "stop_sequence": null,
        "usage": {
            "input_tokens": int_or0(usage.and_then(|u| u.get("prompt_tokens"))),
            "output_tokens": int_or0(usage.and_then(|u| u.get("completion_tokens"))),
        },
    })
}

/// `event: <e>\ndata: <json>\n\n`.
pub fn sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {}\n\n", py_json_dumps(data))
}

pub fn anthropic_error(message: &str, err_type: &str) -> Value {
    json!({"type": "error", "error": {"type": err_type, "message": message}})
}

/// `{"input_tokens": max(1, chars // 4)}`: a best-effort, non-proxying estimate
/// (vLLM has no equivalent endpoint; tokenization is model-specific anyway).
pub fn estimate_tokens(body: &Map<String, Value>) -> i64 {
    let system_text = content_to_text(body.get("system"));
    let messages_text: String = body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|ms| ms.iter().map(|m| content_to_text(m.get("content"))).collect::<Vec<_>>().concat())
        .unwrap_or_default();
    let tools_text = py_json_dumps(body.get("tools").unwrap_or(&json!([])));
    let total = system_text.chars().count() + messages_text.chars().count() + tools_text.chars().count();
    ((total / 4) as i64).max(1)
}

/// Re-emits an OpenAI SSE stream as the Anthropic event protocol. Anthropic content
/// blocks are strictly ordered and each must be start/delta*/stop before the next,
/// while OpenAI deltas arrive keyed by index, so this tracks which block index each
/// OpenAI tool_call index maps to and whether the text block has been opened.
pub struct StreamTranslator {
    message_id: String,
    model: Value,
    text_block_index: Option<usize>,
    /// (openai tool_call index, anthropic block index), in open order.
    tool_blocks: Vec<(i64, usize)>,
    next_block_index: usize,
    finish_reason: Option<String>,
    usage: Map<String, Value>,
    message_start_sent: bool,
    done: bool,
    /// Last seen `usage.prompt_tokens` / `completion_tokens` (for recording).
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
}

impl StreamTranslator {
    pub fn new(model: Value) -> Self {
        StreamTranslator {
            message_id: msg_id(),
            model,
            text_block_index: None,
            tool_blocks: vec![],
            next_block_index: 0,
            finish_reason: None,
            usage: Map::new(),
            message_start_sent: false,
            done: false,
            prompt_tokens: None,
            completion_tokens: None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    fn message_start(&mut self) -> String {
        self.message_start_sent = true;
        sse(
            "message_start",
            &json!({"type": "message_start", "message": {
                "id": self.message_id, "type": "message", "role": "assistant", "model": self.model, "content": [],
                "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0},
            }}),
        )
    }

    /// One upstream line (any line ending already removed or not). Returns the
    /// Anthropic events it produced.
    pub fn feed_line(&mut self, raw_line: &str) -> Vec<String> {
        let mut ev = Vec::new();
        if self.done {
            return ev;
        }
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("data:") else { return ev };
        let data = rest.trim();
        if data == "[DONE]" {
            self.done = true;
            return ev;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            tracing::warn!(target: "studio.vllm_shim", "vllm_shim: skipping malformed SSE chunk from upstream: {data:?}");
            return ev;
        };
        let Some(chunk) = chunk.as_object() else { return ev };
        if !self.message_start_sent {
            ev.push(self.message_start());
        }
        if let Some(choice) = chunk.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()) {
            let delta = choice.get("delta").filter(|d| truthy(Some(d))).cloned().unwrap_or_else(|| json!({}));
            if let Some(f) = choice.get("finish_reason").and_then(|f| f.as_str()).filter(|f| !f.is_empty()) {
                self.finish_reason = Some(f.to_string());
            }
            if let Some(text) = delta.get("content").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
                let idx = match self.text_block_index {
                    Some(i) => i,
                    None => {
                        let i = self.next_block_index;
                        self.text_block_index = Some(i);
                        self.next_block_index += 1;
                        ev.push(sse(
                            "content_block_start",
                            &json!({"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}),
                        ));
                        i
                    }
                };
                ev.push(sse("content_block_delta", &json!({"type": "content_block_delta", "index": idx, "delta": {"type": "text_delta", "text": text}})));
            }
            for tc in delta.get("tool_calls").and_then(|t| t.as_array()).into_iter().flatten() {
                let oa_idx = tc.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
                let func = tc.get("function").filter(|f| truthy(Some(f))).cloned().unwrap_or_else(|| json!({}));
                // First fragment for this tool call: open a new block. id/name
                // normally arrive only on this first fragment.
                if !self.tool_blocks.iter().any(|(k, _)| *k == oa_idx) {
                    let block_index = self.next_block_index;
                    self.next_block_index += 1;
                    self.tool_blocks.push((oa_idx, block_index));
                    let id = if truthy(tc.get("id")) { tc["id"].clone() } else { json!(call_id()) };
                    let name = if truthy(func.get("name")) { func["name"].clone() } else { json!("") };
                    ev.push(sse(
                        "content_block_start",
                        &json!({"type": "content_block_start", "index": block_index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
                    ));
                }
                let block_index = self.tool_blocks.iter().find(|(k, _)| *k == oa_idx).map(|(_, b)| *b).unwrap_or(0);
                if let Some(args) = func.get("arguments").and_then(|a| a.as_str()).filter(|a| !a.is_empty()) {
                    ev.push(sse(
                        "content_block_delta",
                        &json!({"type": "content_block_delta", "index": block_index, "delta": {"type": "input_json_delta", "partial_json": args}}),
                    ));
                }
            }
        }
        if let Some(usage) = chunk.get("usage").and_then(|u| u.as_object()).filter(|u| !u.is_empty()) {
            self.usage = usage.clone();
            self.prompt_tokens = usage.get("prompt_tokens").and_then(|v| v.as_i64());
            self.completion_tokens = usage.get("completion_tokens").and_then(|v| v.as_i64());
        }
        ev
    }

    /// The tail: guarantee `message_start`, close every open block in open order,
    /// then `message_delta` and `message_stop`. An upstream that never carried a data
    /// chunk still yields a well-formed Anthropic sequence.
    pub fn finish(&mut self) -> Vec<String> {
        let mut ev = Vec::new();
        if !self.message_start_sent {
            ev.push(self.message_start());
        }
        if let Some(i) = self.text_block_index {
            ev.push(sse("content_block_stop", &json!({"type": "content_block_stop", "index": i})));
        }
        for (_, bi) in &self.tool_blocks {
            if Some(*bi) == self.text_block_index {
                continue;
            }
            ev.push(sse("content_block_stop", &json!({"type": "content_block_stop", "index": bi})));
        }
        ev.push(sse(
            "message_delta",
            &json!({"type": "message_delta", "delta": {"stop_reason": stop_reason(self.finish_reason.as_deref()), "stop_sequence": null},
                    "usage": {"input_tokens": int_or0(self.usage.get("prompt_tokens")), "output_tokens": int_or0(self.usage.get("completion_tokens"))}}),
        ));
        ev.push(sse("message_stop", &json!({"type": "message_stop"})));
        ev
    }
}

/// Splits a byte stream into complete lines (on `\n`), keeping the partial tail.
/// Upstream chunks are not line-aligned and may split a multi-byte character, so
/// bytes are buffered and each COMPLETE line is decoded once.
#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
}

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            lines.push(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
        }
        lines
    }

    /// The unterminated tail, if any.
    pub fn finish(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned())
        }
    }
}
