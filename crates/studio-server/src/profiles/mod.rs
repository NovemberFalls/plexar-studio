//! Launch profiles: a saved name for everything the New session dialog picks.
//! Stored in `<data_dir>/profiles.json` (atomic write).
//!
//! Routes: GET /api/profiles, PUT|DELETE /api/profiles/{id}.
//! `mcp_servers` is informational only: stored and shown, never used to launch.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    extract::{Path as UrlPath, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::harness_registry::HarnessRegistry;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub harness: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    /// Permission mode id (e.g. "default", "plan").
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub bypass: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
}

pub struct ProfileStore {
    path: PathBuf,
    registry: HarnessRegistry,
    lock: Mutex<()>,
}

impl ProfileStore {
    pub fn new(data_dir: &Path) -> Self {
        ProfileStore { path: data_dir.join("profiles.json"), registry: HarnessRegistry::new(data_dir), lock: Mutex::new(()) }
    }

    fn read(&self) -> Vec<Profile> {
        std::fs::read(&self.path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn write(&self, all: &[Profile]) -> Result<(), String> {
        let dir = self.path.parent().ok_or("no data dir")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let body = serde_json::to_vec_pretty(all).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut tmp, &body).map_err(|e| e.to_string())?;
        tmp.persist(&self.path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn validate(&self, p: &Profile) -> Result<(), String> {
        let id_ok = !p.id.is_empty() && p.id.len() <= 64 && p.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !id_ok {
            return Err(format!("Invalid profile id: {:?} (use a-z, 0-9 and -)", p.id));
        }
        if p.name.trim().is_empty() || p.name.chars().any(char::is_control) {
            return Err("name is required".into());
        }
        if self.registry.get(&p.harness).is_none() {
            return Err(format!("Unknown harness: {:?}", p.harness));
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<Profile> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read()
    }

    pub fn put(&self, p: Profile) -> Result<(), String> {
        self.validate(&p)?;
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read();
        match all.iter_mut().find(|x| x.id == p.id) {
            Some(x) => *x = p,
            None => all.push(p),
        }
        self.write(&all)
    }

    /// Ok(false) = no such profile.
    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read();
        let before = all.len();
        all.retain(|x| x.id != id);
        if all.len() == before {
            return Ok(false);
        }
        self.write(&all)?;
        Ok(true)
    }
}

pub struct ProfilesApi {
    pub store: ProfileStore,
}

impl ProfilesApi {
    pub fn new(data_dir: &Path) -> Self {
        ProfilesApi { store: ProfileStore::new(data_dir) }
    }
}

pub fn router(api: Arc<ProfilesApi>) -> Router {
    Router::new()
        .route("/api/profiles", get(list))
        .route("/api/profiles/{id}", put(put_one).delete(delete_one))
        .layer(middleware::from_fn(crate::api_guard::origin_guard_mw))
        .with_state(api)
}

fn jr(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

async fn list(State(api): State<Arc<ProfilesApi>>) -> Response {
    jr(StatusCode::OK, json!({"profiles": api.store.list()}))
}

async fn put_one(State(api): State<Arc<ProfilesApi>>, UrlPath(id): UrlPath<String>, Json(mut body): Json<Value>) -> Response {
    if let Some(o) = body.as_object_mut() {
        o.insert("id".into(), json!(id));
    }
    let p: Profile = match serde_json::from_value(body) {
        Ok(p) => p,
        Err(e) => return jr(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    match api.store.put(p.clone()) {
        Ok(()) => jr(StatusCode::OK, json!({"profile": p})),
        Err(e) => jr(StatusCode::BAD_REQUEST, json!({"error": e})),
    }
}

async fn delete_one(State(api): State<Arc<ProfilesApi>>, UrlPath(id): UrlPath<String>) -> Response {
    match api.store.delete(&id) {
        Ok(true) => jr(StatusCode::OK, json!({"ok": true})),
        Ok(false) => jr(StatusCode::NOT_FOUND, json!({"error": "no such profile"})),
        Err(e) => jr(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e})),
    }
}
