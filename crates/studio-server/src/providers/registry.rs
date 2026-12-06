//! The provider registry: types, the default entries, `COCKPIT_PROVIDERS_FILE`
//! loading and the SSRF allowlists (port of `web/server.py` 3881-4350, 4644-4720).

use std::net::IpAddr;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::ProviderEnv;

pub const REQUIRED_KEYS: [&str; 6] = ["id", "label", "kind", "scope", "broker_url", "capabilities"];

/// Credentials for one provider. NEVER serialised to a route.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Auth {
    pub bearer: String,
    pub cf_client_id: String,
    pub cf_client_secret: String,
}

impl Auth {
    pub fn from_value(v: &Value) -> Auth {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        Auth { bearer: s("bearer"), cf_client_id: s("cf_client_id"), cf_client_secret: s("cf_client_secret") }
    }
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub id: String,
    pub label: String,
    pub kind: String,
    /// `"local"` or `"remote"`.
    pub scope: String,
    /// KEEPS ITS NAME: the registry's inference-base-url field for every
    /// provider (it never meant "the lane broker" for two of the three).
    pub broker_url: String,
    pub management_url: String,
    pub auth: Auth,
    pub capabilities: Vec<String>,
}

impl Provider {
    pub fn has_cap(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[derive(Clone, Debug)]
pub struct Registry {
    pub providers: IndexMap<String, Provider>,
    pub default_provider: String,
}

fn caps(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// The direct-to-vLLM provider, kept as a named definition because it can be
/// DEREGISTERED at startup and re-registered later: popping it from the
/// registry must not destroy it.
pub fn vllm_local_definition(env: &ProviderEnv) -> Provider {
    let url = format!("http://127.0.0.1:{}", env.vllm_port);
    Provider {
        id: "vllm-local".into(),
        label: "vLLM (local)".into(),
        kind: "vllm".into(),
        scope: "local".into(),
        // vLLM does its own continuous batching and is served DIRECT, never
        // behind a queue. Measured 2026-08-04: three concurrent requests came
        // back 1.27/2.50/3.73 s with ZERO refusals; it silently makes you wait.
        broker_url: url.clone(),
        management_url: url,
        auth: Auth::default(),
        capabilities: caps(&["models", "health", "metrics", "model-discovery"]),
    }
}

/// The three default entries: LM Studio, vLLM (direct) and Plexar-vLLM.
pub fn default_registry(env: &ProviderEnv, lms_cli: bool) -> Registry {
    let lm_url = env.lmstudio_url.trim_end_matches('/').to_string();
    let mut lmstudio_caps = caps(&["models", "health"]);
    // A capability is a PROMISE the route will answer: load/unload runs through
    // the `lms` CLI, so no CLI means no "model-control".
    if lms_cli {
        lmstudio_caps.push("model-control".into());
    }
    let plexar_url = env.plexar_url.clone().unwrap_or_else(|| "http://127.0.0.1:8760".into()).trim_end_matches('/').to_string();
    let mut m = IndexMap::new();
    m.insert(
        "lmstudio-local".to_string(),
        Provider {
            id: "lmstudio-local".into(),
            label: "LM Studio (local)".into(),
            kind: "lmstudio".into(),
            scope: "local".into(),
            broker_url: lm_url.clone(),
            management_url: lm_url,
            auth: Auth::default(),
            capabilities: lmstudio_caps,
        },
    );
    m.insert("vllm-local".to_string(), vllm_local_definition(env));
    m.insert(
        "plexar-vllm".to_string(),
        Provider {
            id: "plexar-vllm".into(),
            label: "Plexar-vLLM".into(),
            kind: "plexar".into(),
            scope: "local".into(),
            broker_url: plexar_url.clone(),
            management_url: plexar_url,
            // Two independent layers; refreshed from config at every call.
            auth: Auth::default(),
            capabilities: caps(&["models", "health", "instances", "reports", "gpus", "timeseries", "model-control", "identity"]),
        },
    );
    Registry { providers: m, default_provider: "lmstudio-local".into() }
}

/// `http(s)` scheme with a non-empty host.
pub fn is_safe_provider_url(url: &Value) -> bool {
    let Some(s) = url.as_str() else { return false };
    match reqwest::Url::parse(s) {
        Ok(u) => matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()),
        Err(_) => false,
    }
}

/// Parse `COCKPIT_PROVIDERS_FILE` into a registry, or `None` on ANY failure
/// (all-or-nothing, same as Python): every entry needs the required keys and
/// http(s) URLs.
pub fn load_providers_from_file(path: &str) -> Option<Registry> {
    let raw = std::fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let entries = data.get("providers")?.as_array()?;
    let mut providers = IndexMap::new();
    for entry in entries {
        let obj = entry.as_object()?;
        if !REQUIRED_KEYS.iter().all(|k| obj.contains_key(*k)) {
            return None;
        }
        if !is_safe_provider_url(&obj["broker_url"]) {
            return None;
        }
        if obj.contains_key("management_url") && !is_safe_provider_url(&obj["management_url"]) {
            return None;
        }
        let s = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let broker_url = s("broker_url")?;
        let p = Provider {
            id: s("id")?,
            label: s("label")?,
            kind: s("kind")?,
            scope: s("scope")?,
            management_url: s("management_url").unwrap_or_else(|| broker_url.clone()),
            broker_url,
            auth: obj.get("auth").map(Auth::from_value).unwrap_or_default(),
            capabilities: obj.get("capabilities")?.as_array()?.iter().filter_map(|c| c.as_str().map(str::to_string)).collect(),
        };
        providers.insert(p.id.clone(), p);
    }
    if providers.is_empty() {
        return None;
    }
    let default_provider = providers.keys().next()?.clone();
    Some(Registry { providers, default_provider })
}

// ---- SSRF host allowlist --------------------------------------------------

fn v4_private(ip: &std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || o[0] == 0
        || o[0] >= 240
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
}

/// `ipaddress.IPv6Address.is_reserved`: the IETF-reserved blocks. NOTE this
/// includes `::/8`, so `::1` and `::ffff:127.0.0.1` are RESERVED and therefore
/// refused by the reject-first rule (measured against CPython; faithful).
fn v6_reserved(ip: &std::net::Ipv6Addr) -> bool {
    let b = ip.octets();
    match b[0] {
        0x00..=0x1f => true,
        0x40..=0xff => {
            // 4000::/3..E000::/4 reserved; F000::/5, F800::/6, FE00::/9 too.
            match b[0] {
                0x40..=0xef => true,
                0xf0..=0xfb => true,
                0xfe => b[1] < 0x80,
                _ => false,
            }
        }
        _ => false,
    }
}

fn v6_private(ip: &std::net::Ipv6Addr) -> bool {
    let b = ip.octets();
    ip.is_loopback() || ip.is_unspecified() || (b[0] & 0xfe) == 0xfc || (b[0] == 0xfe && (b[1] & 0xc0) == 0x80) || (b[0] == 0x20 && b[1] == 0x01 && b[2] == 0x0d && b[3] == 0xb8)
}

/// SSRF host allowlist shared by the endpoint setter and the persistence loader:
/// the literal `localhost`, or an IP literal that, after rejecting
/// unspecified / link-local / multicast / reserved FIRST, is loopback or private.
/// Hostnames are rejected to prevent DNS rebinding.
pub fn is_allowed_local_host(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let Ok(ip) = host.parse::<IpAddr>() else { return false };
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let reserved = o[0] >= 240;
            if v4.is_unspecified() || v4.is_link_local() || v4.is_multicast() || reserved {
                return false;
            }
            v4.is_loopback() || v4_private(&v4)
        }
        IpAddr::V6(v6) => {
            let link_local = (v6.octets()[0] == 0xfe) && (v6.octets()[1] & 0xc0) == 0x80;
            if v6.is_unspecified() || link_local || v6.is_multicast() || v6_reserved(&v6) {
                return false;
            }
            v6.is_loopback() || v6_private(&v6)
        }
    }
}

/// Display-only `host:port` of a LOCAL provider (never scheme, path or userinfo).
pub fn endpoint_hint(p: &Provider) -> Option<String> {
    if p.scope != "local" {
        return None;
    }
    let url = if p.management_url.is_empty() { &p.broker_url } else { &p.management_url };
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.trim_start_matches('[').trim_end_matches(']').to_string();
    if host.is_empty() {
        return None;
    }
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// A `{"id", ...}` JSON snapshot used by tests and logs (no secrets).
pub fn public_value(p: &Provider) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), p.id.clone().into());
    m.insert("label".into(), p.label.clone().into());
    m.insert("kind".into(), p.kind.clone().into());
    m.insert("scope".into(), p.scope.clone().into());
    m.insert("capabilities".into(), Value::Array(p.capabilities.iter().cloned().map(Value::String).collect()));
    Value::Object(m)
}
