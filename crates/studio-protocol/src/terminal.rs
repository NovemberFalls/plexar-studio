use serde::{Deserialize, Serialize};

pub const HARNESS_IDS: [&str; 5] = ["claude-code", "codex", "antigravity", "plexar-harness", "shell"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalRecord {
    pub id: String,
    pub name: String,
    pub name_source: String,
    pub cli_title: Option<String>,
    pub model: String,
    pub live_model: Option<String>,
    pub provider: String,
    pub harness: String,
    pub created_at: String,
    pub working_dir: String,
    pub parent_id: Option<String>,
    pub codex_session_id: Option<String>,
    pub jsonl_path: Option<String>,
    pub claude_session_id: Option<String>,
    pub bypass_permissions: bool,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    pub activity_state: String,
    pub tokens: u64,
    pub cost: f64,
    pub context_percent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTerminalResponse { pub id: String, pub name: String, pub model: String, pub provider: String, pub created_at: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteTerminalResponse { pub status: String, pub id: String }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalsListResponse { pub terminals: Vec<TerminalRecord>, pub agent_approvals: Vec<serde_json::Value> }

#[cfg(test)]
mod tests {
    use super::*;

    fn make_record(origin: Option<String>) -> TerminalRecord {
        TerminalRecord {
            id: "test-id".to_string(),
            name: "test-name".to_string(),
            name_source: "auto".to_string(),
            cli_title: None,
            model: "gpt-4".to_string(),
            live_model: None,
            provider: "openai".to_string(),
            harness: "codex".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            working_dir: "/tmp".to_string(),
            parent_id: None,
            codex_session_id: None,
            jsonl_path: None,
            claude_session_id: None,
            bypass_permissions: false,
            cols: 80,
            rows: 24,
            alive: true,
            activity_state: "idle".to_string(),
            tokens: 1000,
            cost: 0.05,
            context_percent: None,
            origin,
            antigravity_session_id: None,
        }
    }

    #[test]
    fn harness_ids_exact() {
        assert_eq!(
            HARNESS_IDS,
            ["claude-code", "codex", "antigravity", "plexar-harness", "shell"]
        );
    }

    #[test]
    fn serialize_without_origin_omits_origin_and_keeps_nulls() {
        let record = make_record(None);
        let val = serde_json::to_value(&record).unwrap();

        // 22 keys (origin omitted)
        assert_eq!(val.as_object().unwrap().len(), 22);

        // Exact keys in order
        let expected_keys = [
            "id", "name", "name_source", "cli_title", "model", "live_model",
            "provider", "harness", "created_at", "working_dir", "parent_id",
            "codex_session_id", "jsonl_path", "claude_session_id",
            "bypass_permissions", "cols", "rows", "alive", "activity_state",
            "tokens", "cost", "context_percent",
        ];
        let actual_keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(actual_keys, expected_keys);

        // Option::None fields present as null
        assert!(val.get("cli_title").unwrap().is_null());
        assert!(val.get("live_model").unwrap().is_null());
        assert!(val.get("parent_id").unwrap().is_null());
        assert!(val.get("codex_session_id").unwrap().is_null());
        assert!(val.get("jsonl_path").unwrap().is_null());
        assert!(val.get("claude_session_id").unwrap().is_null());
        assert!(val.get("context_percent").unwrap().is_null());

        // origin omitted
        assert!(val.get("origin").is_none());

        // Round-trip
        let round = serde_json::from_value::<TerminalRecord>(val).unwrap();
        assert_eq!(round, record);
    }

    #[test]
    fn serialize_with_origin_includes_origin() {
        let record = make_record(Some("remote".to_string()));
        let val = serde_json::to_value(&record).unwrap();

        // 23 keys (origin included)
        assert_eq!(val.as_object().unwrap().len(), 23);
        assert_eq!(val.get("origin").unwrap(), "remote");

        // Round-trip
        let round = serde_json::from_value::<TerminalRecord>(val).unwrap();
        assert_eq!(round, record);
    }

    #[test]
    fn terminal_response_structs_roundtrip() {
        // CreateTerminalResponse
        let create = CreateTerminalResponse {
            id: "id-1".to_string(),
            name: "term".to_string(),
            model: "gpt-4".to_string(),
            provider: "openai".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        };
        let val = serde_json::to_value(&create).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["id", "name", "model", "provider", "created_at"]);
        let round: CreateTerminalResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, create);

        // DeleteTerminalResponse
        let delete = DeleteTerminalResponse { status: "ok".to_string(), id: "id-1".to_string() };
        let val = serde_json::to_value(&delete).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["status", "id"]);
        let round: DeleteTerminalResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, delete);

        // TerminalsListResponse
        let list = TerminalsListResponse {
            terminals: vec![make_record(None)],
            agent_approvals: vec![serde_json::json!({"id": "a1"})],
        };
        let val = serde_json::to_value(&list).unwrap();
        let keys: Vec<&str> = val.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, ["terminals", "agent_approvals"]);
        let round: TerminalsListResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round, list);
    }
}