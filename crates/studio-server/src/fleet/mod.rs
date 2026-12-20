//! Fleet-wide controls: counts, interrupt, end. Same activity state the sidebar reads
//! (`activity_state`), same kill path as the x button (`kill_terminal`, DELETE /api/terminals/{id}).
//!
//! WIRING in `app()`'s sub_routers: `crate::fleet::router(Arc::new(crate::fleet::FleetApi::new(svc.terminals.clone())))`
//! Undo/resume is the client's 12 s offer after its own DELETE; this route only ends panes.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::pty_manager::{PtyManager, TerminalSession};

#[cfg(test)]
mod tests;

type WriteFut = Pin<Box<dyn Future<Output = bool> + Send>>;
type WriteFn = Arc<dyn Fn(String, &'static str) -> WriteFut + Send + Sync>;

pub struct FleetApi {
    mgr: Arc<PtyManager>,
    write: WriteFn,
}

impl FleetApi {
    pub fn new(mgr: Arc<PtyManager>) -> FleetApi {
        let m = mgr.clone();
        let write: WriteFn = Arc::new(move |id, data| {
            let m = m.clone();
            Box::pin(async move { m.write_pty_async(&id, data).await })
        });
        FleetApi { mgr, write }
    }

    /// Test seam: replace the PTY write.
    pub fn with_writer(mut self, write: WriteFn) -> FleetApi {
        self.write = write;
        self
    }

    fn live(&self) -> Vec<Arc<TerminalSession>> {
        self.mgr.all().into_iter().filter(|s| s.is_alive()).collect()
    }

    pub fn counts(&self) -> Value {
        let live = self.live();
        let n = |st: &str| live.iter().filter(|s| s.activity_state() == st).count();
        let sessions: Vec<Value> = live
            .iter()
            .map(|s| json!({"id": s.id, "name": s.name(), "harness": s.harness, "state": s.activity_state()}))
            .collect();
        json!({"live": live.len(), "busy": n("busy"), "idle": n("idle"), "waiting": n("waiting"), "sessions": sessions})
    }

    /// Live sessions a scope picks: "all", "busy", or a list of ids (unknown ids are skipped).
    pub fn select(&self, scope: &Value) -> Result<Vec<Arc<TerminalSession>>, String> {
        let live = self.live();
        match scope {
            Value::String(s) if s == "all" => Ok(live),
            Value::String(s) if s == "busy" => Ok(live.into_iter().filter(|x| x.activity_state() == "busy").collect()),
            Value::Array(ids) => {
                let ids: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
                Ok(live.into_iter().filter(|x| ids.contains(&x.id.as_str())).collect())
            }
            _ => Err("scope must be \"all\", \"busy\" or a list of session ids".into()),
        }
    }

    pub async fn interrupt(&self, scope: &Value) -> Result<Value, String> {
        let mut out = Vec::new();
        for s in self.select(scope)? {
            let key = if s.harness == "shell" { "\x03" } else { "\x1b" };
            let ok = (self.write)(s.id.clone(), key).await;
            out.push(json!({"id": s.id, "ok": ok}));
        }
        Ok(json!({"results": out}))
    }

    pub async fn end(&self, scope: &Value) -> Result<Value, String> {
        let mut out = Vec::new();
        for s in self.select(scope)? {
            let (m, id) = (self.mgr.clone(), s.id.clone());
            let ok = tokio::task::spawn_blocking(move || m.kill_terminal(&id)).await.unwrap_or(false);
            out.push(json!({"id": s.id, "ok": ok}));
        }
        Ok(json!({"results": out}))
    }
}

pub fn router(api: Arc<FleetApi>) -> Router {
    Router::new()
        .route("/api/fleet", get(get_fleet))
        .route("/api/fleet/interrupt", post(post_interrupt))
        .route("/api/fleet/end", post(post_end))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn bad(m: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": m}))).into_response()
}

fn body(b: &Bytes) -> Result<Value, Response> {
    match serde_json::from_slice::<Value>(b) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(bad("JSON object body required")),
    }
}

async fn get_fleet(State(api): State<Arc<FleetApi>>) -> Response {
    Json(api.counts()).into_response()
}

async fn post_interrupt(State(api): State<Arc<FleetApi>>, b: Bytes) -> Response {
    let v = match body(&b) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match api.interrupt(&v["scope"]).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => bad(&e),
    }
}

async fn post_end(State(api): State<Arc<FleetApi>>, b: Bytes) -> Response {
    let v = match body(&b) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if v["confirm"] != json!(true) {
        return bad("confirm:true is required to end sessions");
    }
    // session_ids wins over scope; either alone is enough.
    let scope = if v["session_ids"].is_array() { &v["session_ids"] } else { &v["scope"] };
    match api.end(scope).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => bad(&e),
    }
}
