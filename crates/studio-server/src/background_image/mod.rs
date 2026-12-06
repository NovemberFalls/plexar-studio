//! Port of `web/background_image.py`: one user-chosen picture stored in the data
//! directory as `background.<ext>`.
//!
//! The stored filename is fixed by the server; nothing from the upload's name or
//! declared type is trusted. The format is decided by magic bytes and limited
//! to PNG, JPEG, WebP and GIF. SVG is refused because it can carry script.
//!
//! WIRING: `background_image::router(Arc::new(BackgroundApi::new(data_dir)))`,
//! already wrapped in `api_guard::origin_guard_mw`.

use axum::{
    extract::{DefaultBodyLimit, Multipart, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::api_guard;

pub const MAX_BYTES: usize = 15 * 1024 * 1024;

/// ext -> content type, in the order the Python probes them.
const TYPES: [(&str, &str); 4] = [("png", "image/png"), ("jpg", "image/jpeg"), ("webp", "image/webp"), ("gif", "image/gif")];

fn content_type(ext: &str) -> &'static str {
    TYPES.iter().find(|(e, _)| *e == ext).map(|(_, c)| *c).unwrap_or("application/octet-stream")
}

/// `png | jpg | webp | gif` from leading magic bytes, else None.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if head.starts_with(b"\xff\xd8\xff") {
        return Some("jpg");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("webp");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("gif");
    }
    None
}

pub struct BackgroundApi {
    dir: PathBuf,
}

impl BackgroundApi {
    pub fn new(data_dir: PathBuf) -> Self {
        BackgroundApi { dir: data_dir }
    }

    fn current(&self) -> Option<(PathBuf, &'static str)> {
        for (ext, _) in TYPES {
            let p = self.dir.join(format!("background.{ext}"));
            if p.is_file() {
                return Some((p, ext));
            }
        }
        None
    }

    /// `GET /api/background` body.
    pub fn meta(&self) -> Value {
        let unset = json!({"set": false, "version": null, "bytes": 0, "type": null});
        let Some((p, ext)) = self.current() else { return unset };
        let md = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(target: "studio.server", "background stat failed: {e}");
                return unset;
            }
        };
        let ns = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        json!({"set": true, "version": format!("{ns}-{}", md.len()), "bytes": md.len(), "type": content_type(ext)})
    }

    /// Atomic write (`.background-*.tmp` then replace), then drop the other
    /// extensions.
    pub fn store(&self, data: &[u8], ext: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut tmp = tempfile::Builder::new().prefix(".background-").suffix(".tmp").tempfile_in(&self.dir)?;
        tmp.write_all(data)?;
        tmp.flush()?;
        tmp.persist(self.dir.join(format!("background.{ext}"))).map_err(|e| e.error)?;
        for (other, _) in TYPES {
            if other != ext {
                if let Err(e) = remove_if_exists(&self.dir.join(format!("background.{other}"))) {
                    tracing::warn!(target: "studio.server", "could not remove old background.{other}: {e}");
                }
            }
        }
        Ok(())
    }

    pub fn remove(&self) {
        for (ext, _) in TYPES {
            if let Err(e) = remove_if_exists(&self.dir.join(format!("background.{ext}"))) {
                tracing::warn!(target: "studio.server", "could not remove background.{ext}: {e}");
            }
        }
    }
}

fn remove_if_exists(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

type St = Arc<BackgroundApi>;

pub fn router(api: Arc<BackgroundApi>) -> Router {
    Router::new()
        .route("/api/background", get(get_meta).put(put_background).delete(delete_background))
        .route("/api/background/image", get(get_image))
        // The 2 MB axum default would refuse a valid 15 MB image before the
        // handler ran; the handler enforces MAX_BYTES while streaming.
        .layer(DefaultBodyLimit::disable())
        .with_state(api)
        .layer(middleware::from_fn(api_guard::origin_guard_mw))
}

async fn get_meta(State(api): State<St>) -> Response {
    match tokio::task::spawn_blocking(move || api.meta()).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => Json(json!({"set": false, "version": null, "bytes": 0, "type": null})).into_response(),
    }
}

async fn get_image(State(api): State<St>) -> Response {
    let read = tokio::task::spawn_blocking(move || api.current().map(|(p, ext)| (std::fs::read(p), ext))).await.ok().flatten();
    match read {
        Some((Ok(bytes), ext)) => {
            let mut r = bytes.into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(ext)));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=0, must-revalidate"));
            r
        }
        _ => (StatusCode::NOT_FOUND, Json(json!({"detail": "no background set"}))).into_response(),
    }
}

fn missing_file() -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [{"type": "missing", "loc": ["body", "file"], "msg": "Field required", "input": null}]})),
    )
        .into_response()
}

async fn put_background(State(api): State<St>, mut mp: Multipart) -> Response {
    // Find the `file` field; a body with no such field is FastAPI's 422.
    let mut data: Option<Vec<u8>> = None;
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => return missing_file(),
        };
        if field.name() != Some("file") {
            continue;
        }
        let mut field = field;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if buf.len() + chunk.len() > MAX_BYTES {
                        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "image exceeds 15 MB limit"}))).into_response();
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return missing_file(),
            }
        }
        data = Some(buf);
        break;
    }
    let Some(data) = data else { return missing_file() };
    let Some(ext) = sniff(&data[..data.len().min(16)]) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "only PNG, JPEG, WebP or GIF images are accepted"}))).into_response();
    };
    let a = api.clone();
    match tokio::task::spawn_blocking(move || a.store(&data, ext)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::error!(target: "studio.server", "background store failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "Internal Server Error"}))).into_response();
        }
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "Internal Server Error"}))).into_response(),
    }
    get_meta(State(api)).await
}

async fn delete_background(State(api): State<St>) -> Response {
    let _ = tokio::task::spawn_blocking(move || api.remove()).await;
    Json(json!({"set": false})).into_response()
}

#[cfg(test)]
mod tests;
