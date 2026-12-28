use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse { pub status: String, pub sessions: usize, pub uptime_seconds: u64 }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeResponse { pub authenticated: bool, pub mode: String, pub email: String, pub name: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformInfo { pub platform: String, pub pty_backend: String, pub build_number: Option<i64> }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemStats { pub cpu_percent: f64, pub ram_percent: f64, pub ram_used_gb: f64, pub ram_total_gb: f64, pub gpu_percent: Option<f64> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusResponse {
    pub git: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_response_roundtrip() {
        let h = HealthResponse { status: "ok".to_string(), sessions: 3, uptime_seconds: 120 };
        let val = serde_json::to_value(&h).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["status", "sessions", "uptime_seconds"]);
        let round: HealthResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, h);
    }

    #[test]
    fn me_response_roundtrip() {
        let m = MeResponse { authenticated: true, mode: "local".to_string(), email: "a@b.c".to_string(), name: "Test".to_string() };
        let val = serde_json::to_value(&m).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["authenticated", "mode", "email", "name"]);
        let round: MeResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, m);
    }

    #[test]
    fn platform_info_roundtrip_and_null_build_number() {
        let p = PlatformInfo { platform: "linux".to_string(), pty_backend: "wezterm".to_string(), build_number: None };
        let val = serde_json::to_value(&p).unwrap();
        assert!(val["build_number"].is_null());
        let round: PlatformInfo = serde_json::from_value(val).unwrap();
        assert_eq!(round, p);
    }

    #[test]
    fn system_stats_roundtrip_and_null_gpu_percent() {
        let s = SystemStats { cpu_percent: 10.0, ram_percent: 20.0, ram_used_gb: 4.0, ram_total_gb: 16.0, gpu_percent: None };
        let val = serde_json::to_value(&s).unwrap();
        assert!(val["gpu_percent"].is_null());
        let round: SystemStats = serde_json::from_value(val).unwrap();
        assert_eq!(round, s);
    }

    #[test]
    fn git_status_response_omits_none_fields() {
        let g = GitStatusResponse { git: false, branch: None, dirty: None, files_changed: None };
        let val = serde_json::to_value(&g).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["git"]);
        let round: GitStatusResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, g);
    }

    #[test]
    fn git_status_response_includes_all_fields_when_some() {
        let g = GitStatusResponse {
            git: true,
            branch: Some("main".to_string()),
            dirty: Some(true),
            files_changed: Some(5),
        };
        let val = serde_json::to_value(&g).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["git", "branch", "dirty", "files_changed"]);
        let round: GitStatusResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, g);
    }
}