//! Ports of `web/tests/test_background_image.py`.

use super::*;
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn png() -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 32]].concat()
}
fn jpg() -> Vec<u8> {
    [b"\xff\xd8\xff\xe0".as_slice(), &[0u8; 32]].concat()
}
fn webp() -> Vec<u8> {
    [b"RIFF\0\0\0\0WEBP".as_slice(), &[0u8; 32]].concat()
}

fn multipart(field: &str, name: &str, ctype: &str, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = "----studiobound7MA4YWxk";
    let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\nContent-Type: {ctype}\r\n\r\n").into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

struct Rig {
    app: Router,
    dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    Rig { app: router(Arc::new(BackgroundApi::new(dir.path().to_path_buf()))), dir }
}

impl Rig {
    async fn call(&self, method: &str, uri: &str, body: Option<(String, Vec<u8>)>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut b = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8420");
        let body = match body {
            Some((ct, bytes)) => {
                b = b.header("content-type", ct);
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        let resp = self.app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
        let (parts, body) = resp.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
    }
    async fn put(&self, data: &[u8], name: &str, ctype: &str) -> (StatusCode, Value) {
        let (s, _, b) = self.call("PUT", "/api/background", Some(multipart("file", name, ctype, data))).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
    fn stored(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("background."))
            .collect();
        v.sort();
        v
    }
}

#[tokio::test]
async fn each_type_accepted() {
    let cases: Vec<(Vec<u8>, &str, &str)> = vec![
        (png(), "png", "image/png"),
        (jpg(), "jpg", "image/jpeg"),
        (webp(), "webp", "image/webp"),
        ([b"GIF89a".as_slice(), &[0u8; 32]].concat(), "gif", "image/gif"),
        ([b"GIF87a".as_slice(), &[0u8; 32]].concat(), "gif", "image/gif"),
    ];
    for (data, ext, ctype) in cases {
        let r = rig();
        let (s, body) = r.put(&data, "whatever.bin", "application/octet-stream").await;
        assert_eq!(s, 200);
        assert_eq!(body["type"], ctype);
        assert_eq!(r.stored(), vec![format!("background.{ext}")]);
        let (s, h, bytes) = r.call("GET", "/api/background/image", None).await;
        assert_eq!(s, 200);
        assert_eq!(h["content-type"], ctype);
        assert!(h["cache-control"].to_str().unwrap().contains("private"));
        assert_eq!(bytes, data);
    }
}

#[tokio::test]
async fn renamed_text_file_refused() {
    let r = rig();
    let (s, body) = r.put(b"just some text, not an image", "evil.png", "image/png").await;
    assert_eq!(s, 400);
    assert_eq!(body["error"], "only PNG, JPEG, WebP or GIF images are accepted");
    assert!(r.stored().is_empty());
}

#[tokio::test]
async fn svg_refused() {
    let r = rig();
    let (s, _) = r.put(b"<svg xmlns='http://www.w3.org/2000/svg'/>", "a.svg", "image/svg+xml").await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn oversize_413() {
    let r = rig();
    let big = [png(), vec![0u8; MAX_BYTES + 1]].concat();
    let (s, body) = r.put(&big, "x.png", "image/png").await;
    assert_eq!(s, 413);
    assert_eq!(body["error"], "image exceeds 15 MB limit");
    assert!(r.stored().is_empty());
}

#[tokio::test]
async fn exactly_the_limit_is_accepted() {
    let r = rig();
    let data = [png(), vec![0u8; MAX_BYTES - 40]].concat();
    assert_eq!(data.len(), MAX_BYTES);
    assert_eq!(r.put(&data, "x.png", "image/png").await.0, 200);
}

#[tokio::test]
async fn replace_png_with_jpg_leaves_one_file() {
    let r = rig();
    r.put(&png(), "a.png", "image/png").await;
    r.put(&jpg(), "b.jpg", "image/jpeg").await;
    assert_eq!(r.stored(), vec!["background.jpg"]);
}

#[tokio::test]
async fn version_changes_on_replace() {
    let r = rig();
    r.put(&png(), "a.png", "image/png").await;
    let (_, _, b1) = r.call("GET", "/api/background", None).await;
    r.put(&[png(), vec![1u8; 10]].concat(), "a.png", "image/png").await;
    let (_, _, b2) = r.call("GET", "/api/background", None).await;
    let v1: Value = serde_json::from_slice(&b1).unwrap();
    let v2: Value = serde_json::from_slice(&b2).unwrap();
    assert!(v1["version"].is_string() && v2["version"].is_string() && v1["version"] != v2["version"]);
}

#[tokio::test]
async fn delete_then_image_404() {
    let r = rig();
    r.put(&png(), "a.png", "image/png").await;
    assert_eq!(r.call("DELETE", "/api/background", None).await.0, 200);
    let (s, _, b) = r.call("GET", "/api/background/image", None).await;
    assert_eq!(s, 404);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap(), json!({"detail": "no background set"}));
    assert!(r.stored().is_empty());
    let (s, _, b) = r.call("DELETE", "/api/background", None).await;
    assert_eq!(s, 200);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap(), json!({"set": false}));
}

#[tokio::test]
async fn meta_never_4xx() {
    let r = rig();
    let (s, _, b) = r.call("GET", "/api/background", None).await;
    assert_eq!(s, 200);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap(), json!({"set": false, "version": null, "bytes": 0, "type": null}));
    r.put(&png(), "a.png", "image/png").await;
    assert_eq!(r.call("GET", "/api/background", None).await.0, 200);
}

#[tokio::test]
async fn missing_file_field_is_422_and_foreign_origin_is_403() {
    let r = rig();
    let (s, _, _) = r.call("PUT", "/api/background", Some(multipart("other", "a.png", "image/png", &png()))).await;
    assert_eq!(s, 422);
    let req = Request::builder().method("GET").uri("/api/background").header("host", "127.0.0.1:8420").header("origin", "http://evil.example").body(Body::empty()).unwrap();
    assert_eq!(r.app.clone().oneshot(req).await.unwrap().status(), 403);
}
