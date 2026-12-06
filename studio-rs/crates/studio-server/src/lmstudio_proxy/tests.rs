//! Port of `web/tests/test_local_attribution.py` and the LM Studio half of
//! `test_local_provider.py`: the proxy is a byte-verbatim passthrough, and the
//! session-scoped URL is the attribution.

use super::*;
use crate::vllm_shim::tests::{post_raw, shim_rig, upstream, Answer};
use serde_json::json;
use std::time::Duration;

fn req_body() -> Vec<u8> {
    // Deliberately ODD bytes: key order, extra whitespace, unicode, an unknown field. A
    // re-encode would change them.
    "{ \"model\":\"qwen-7b\" ,\"max_tokens\": 5,\n \"messages\":[{\"role\":\"user\",\"content\":\"h\u{e9}llo \u{1f600}\"}], \"unknown_field\": {\"z\":1,\"a\":2} }".as_bytes().to_vec()
}

#[tokio::test]
async fn non_streaming_is_byte_verbatim_both_ways_and_records_the_session() {
    // Response bytes with odd formatting too, and a content-type with a charset.
    let resp = "{\"id\":\"msg_1\",  \"type\":\"message\",\"model\":\"qwen-7b-instruct\",\"content\":[{\"type\":\"text\",\"text\":\"ok \u{e9}\"}],\"usage\":{\"input_tokens\":11,\"output_tokens\":3}}".as_bytes().to_vec();
    let up = upstream(vec![("/v1/messages", Answer::Body(200, "application/json; charset=utf-8", resp.clone()))]).await;
    let rig = shim_rig(1, &up.base, vec![("t1", "C:/Code/proj")]);
    let app = router(rig.api.clone());
    let (st, ct, body) = post_raw(&app, "/shim/lmstudio/s/t1/v1/messages", req_body(), None).await;
    assert_eq!(st, 200);
    assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"), "the upstream content-type is relayed");
    assert_eq!(body, resp, "response body relayed byte-for-byte");
    let (path, headers, sent) = up.requests.lock().unwrap()[0].clone();
    assert_eq!(path, "/v1/messages");
    assert_eq!(sent, req_body(), "request body forwarded as the exact received bytes");
    assert_eq!(headers["content-type"], "application/json");
    // Only Content-Type is forwarded: the lane-broker headers went with the broker.
    for h in ["x-lane-class", "x-client-id", "x-agent-id", "authorization", "origin"] {
        assert!(!headers.contains_key(h), "{h} must not be forwarded");
    }
    let runs = rig.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].0.as_deref(), runs[0].1.as_deref(), runs[0].2.as_str()), (Some("t1"), Some("C:/Code/proj"), "lmstudio-local"));
    assert_eq!(runs[0].3.as_deref(), Some("qwen-7b-instruct"), "the RESPONSE's model wins over the request's");
    assert_eq!((runs[0].4, runs[0].5), (Some(11), Some(3)));
}

#[tokio::test]
async fn upstream_errors_are_relayed_verbatim_and_not_recorded() {
    let err_body = b"{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad\"}}".to_vec();
    let up = upstream(vec![("/v1/messages", Answer::Body(400, "application/json", err_body.clone()))]).await;
    let rig = shim_rig(1, &up.base, vec![]);
    let (st, ct, body) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", req_body(), None).await;
    assert_eq!((st.as_u16(), body), (400, err_body), "status and body of a refusal are relayed, never rewritten");
    assert_eq!(ct.as_deref(), Some("application/json"));
    assert!(rig.runs().is_empty(), "recorded only when upstream status < 400");
    // 4xx/5xx boundary: 399 would record, 400 does not (covered above); a 500 does not either.
    let up = upstream(vec![("/v1/messages", Answer::Body(500, "text/plain", b"boom".to_vec()))]).await;
    let rig = shim_rig(1, &up.base, vec![]);
    let (st, ct, body) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", b"{}".to_vec(), None).await;
    assert_eq!((st.as_u16(), ct.as_deref(), body), (500, Some("text/plain"), b"boom".to_vec()));
    assert!(rig.runs().is_empty());
}

#[tokio::test]
async fn unreachable_lm_studio_is_a_clean_503() {
    let rig = shim_rig(1, "http://127.0.0.1:1", vec![]);
    let (st, _, body) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", req_body(), None).await;
    assert_eq!(st, 503);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"type": "error", "error": {"type": "api_error", "message": "Could not reach LM Studio at http://127.0.0.1:1/v1/messages"}})
    );
    assert!(rig.runs().is_empty());
}

#[tokio::test]
async fn a_non_json_body_is_still_forwarded_and_model_reads_leniently() {
    let up = upstream(vec![("/v1/messages", Answer::Body(200, "application/json", b"not json either".to_vec()))]).await;
    let rig = shim_rig(1, &up.base, vec![]);
    let app = router(rig.api.clone());
    let (st, _, body) = post_raw(&app, "/shim/lmstudio/v1/messages", b"this is not json".to_vec(), None).await;
    assert_eq!((st.as_u16(), body), (200, b"not json either".to_vec()));
    assert_eq!(up.requests.lock().unwrap()[0].2, b"this is not json", "a truthy non-JSON body is forwarded");
    let runs = rig.runs();
    assert_eq!(runs.len(), 1, "2xx is recorded even when nothing in it parses");
    assert_eq!((runs[0].3.clone(), runs[0].4, runs[0].5), (None, None, None), "tokens are None when unreported, never a fabricated 0");
}

#[tokio::test]
async fn streaming_is_a_raw_byte_relay_with_usage_sniffed_for_recording_only() {
    // SSE frames with odd spacing; the relay must not touch a byte of them, even though
    // the frames are split across chunks.
    let frames = "event: message_start\ndata:   {\"type\":\"message_start\",\"message\":{\"model\":\"qwen-stream\",\"usage\":{\"input_tokens\":9,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"h\u{e9}llo\"}}\n\n\
event: ping\ndata: {\"usage\":{\"input_tokens\":9}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n\
data: [DONE]\n\n"
        .as_bytes()
        .to_vec();
    let mid = frames.windows(2).position(|w| w == "\u{e9}".as_bytes()).unwrap() + 1; // splits the 2-byte char
    let chunks = vec![frames[..20].to_vec(), frames[20..mid].to_vec(), frames[mid..frames.len() - 5].to_vec(), frames[frames.len() - 5..].to_vec()];
    let up = upstream(vec![("/v1/messages", Answer::Chunks(chunks))]).await;
    let rig = shim_rig(1, &up.base, vec![("ts", "C:/s")]);
    let app = router(rig.api.clone());
    let body = json!({"model": "from-request", "stream": true, "messages": []}).to_string().into_bytes();
    let (st, ct, got) = post_raw(&app, "/shim/lmstudio/s/ts/v1/messages", body.clone(), None).await;
    assert_eq!(st, 200);
    assert_eq!(ct.as_deref(), Some("text/event-stream; charset=utf-8"));
    assert_eq!(got, frames, "byte-identical relay");
    assert_eq!(up.requests.lock().unwrap()[0].2, body);
    for _ in 0..100 {
        if !rig.runs().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let runs = rig.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].3.as_deref(), Some("qwen-stream"), "the stream's own model is recorded");
    // Faithful to Python: ONLY a top-level `usage` is sniffed, and successive ones are
    // MERGED (`dict.update`). `message_start` nests its usage under `message`, so ITS
    // numbers are never seen; the ping's input and the delta's output are.
    assert_eq!((runs[0].4, runs[0].5), (Some(9), Some(7)), "top-level usage merged across events");
    assert_eq!((runs[0].0.as_deref(), runs[0].1.as_deref(), runs[0].2.as_str()), (Some("ts"), Some("C:/s"), "lmstudio-local"));
}

#[tokio::test]
async fn a_mid_stream_transport_error_just_ends_the_stream_and_still_records() {
    let part = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\n".as_bytes().to_vec();
    let up = upstream(vec![("/v1/messages", Answer::Abort(vec![part.clone()]))]).await;
    let rig = shim_rig(1, &up.base, vec![]);
    let (st, _, got) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", json!({"stream": true}).to_string().into_bytes(), None).await;
    assert_eq!((st.as_u16(), got), (200, part), "no error frame is invented for LM Studio");
    for _ in 0..100 {
        if !rig.runs().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rig.runs().len(), 1, "the `finally` records however the stream ended");
    // Unreachable at connect: also just an empty stream, recorded.
    let rig = shim_rig(1, "http://127.0.0.1:1", vec![]);
    let (st, _, got) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", json!({"stream": true}).to_string().into_bytes(), None).await;
    assert_eq!((st.as_u16(), got.len()), (200, 0));
}

#[tokio::test]
async fn the_proxy_is_origin_guarded() {
    let up = upstream(vec![("/v1/messages", Answer::Body(200, "application/json", b"{}".to_vec()))]).await;
    let rig = shim_rig(1, &up.base, vec![]);
    let app = router(rig.api.clone());
    for uri in ["/shim/lmstudio/v1/messages", "/shim/lmstudio/s/t/v1/messages"] {
        let (st, _, body) = post_raw(&app, uri, b"{}".to_vec(), Some("http://evil.example")).await;
        assert_eq!(st, 403, "{uri}");
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["error"], "forbidden");
    }
    assert!(up.requests.lock().unwrap().is_empty());
    assert_eq!(post_raw(&app, "/shim/lmstudio/v1/messages", b"{}".to_vec(), None).await.0, 200, "no Origin (the CLI) is allowed");
}

#[tokio::test]
async fn lm_studio_resolves_from_the_registry_so_a_reconfigured_endpoint_is_followed() {
    let up = upstream(vec![("/v1/messages", Answer::Body(200, "application/json", b"{}".to_vec()))]).await;
    let rig = shim_rig(1, "http://127.0.0.1:1", vec![]);
    // The endpoint setter updates the registry; the proxy reads it per request.
    {
        let mut reg = rig.api.providers.reg.lock().unwrap();
        let p = reg.providers.get_mut("lmstudio-local").unwrap();
        p.management_url = up.base.clone();
        p.broker_url = up.base.clone();
    }
    let (st, _, _) = post_raw(&router(rig.api.clone()), "/shim/lmstudio/v1/messages", b"{}".to_vec(), None).await;
    assert_eq!(st, 200);
    assert_eq!(up.requests.lock().unwrap().len(), 1);
}
