use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StudioEvent {
    Snapshot { seq: u64, terminals: Vec<crate::terminal::TerminalRecord>, #[serde(default)] agent_approvals: Vec<serde_json::Value> },
    TerminalUpdated { seq: u64, terminal: Box<crate::terminal::TerminalRecord> },
    TerminalRemoved { seq: u64, id: String },
    AttentionChanged { seq: u64, count: usize },
    Heartbeat { seq: u64 },
    SystemStatsUpdated { seq: u64, stats: crate::system::SystemStats },
    SubagentsUpdated { seq: u64, subagents: serde_json::Value },
    ApprovalsUpdated { seq: u64, agent_approvals: Vec<serde_json::Value> },
    FocusTerminal { seq: u64, id: String, focus_input: bool },
}

impl StudioEvent {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Snapshot { seq, .. } | Self::TerminalUpdated { seq, .. }
            | Self::TerminalRemoved { seq, .. } | Self::AttentionChanged { seq, .. }
            | Self::Heartbeat { seq } | Self::SystemStatsUpdated { seq, .. }
            | Self::SubagentsUpdated { seq, .. } | Self::ApprovalsUpdated { seq, .. }
            | Self::FocusTerminal { seq, .. } => *seq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::TerminalRecord;

    fn make_record() -> TerminalRecord {
        TerminalRecord {
            id: "id-1".to_string(),
            name: "term".to_string(),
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
            tokens: 100,
            cost: 0.01,
            context_percent: None,
            origin: None,
            antigravity_session_id: None,
        }
    }

    #[test]
    fn snapshot_roundtrip_and_kind() {
        let ev = StudioEvent::Snapshot { seq: 1, terminals: vec![make_record()], agent_approvals: vec![serde_json::json!({"id": "a1"})] };
        let mut val = serde_json::to_value(&ev).unwrap();
        assert_eq!((ev.seq(), val["kind"].as_str(), val["seq"].as_u64()), (1, Some("snapshot"), Some(1)));
        assert!(val["terminals"].is_array() && val["terminals"][0].get("origin").is_none());
        assert_eq!(val["agent_approvals"][0]["id"], "a1");
        assert_eq!(serde_json::from_value::<StudioEvent>(val.clone()).unwrap(), ev);
        val.as_object_mut().unwrap().remove("agent_approvals");
        assert!(matches!(serde_json::from_value::<StudioEvent>(val).unwrap(), StudioEvent::Snapshot { agent_approvals, .. } if agent_approvals.is_empty()));
    }

    #[test]
    fn terminal_updated_roundtrip_and_kind() {
        let ev = StudioEvent::TerminalUpdated { seq: 2, terminal: Box::new(make_record()) };
        assert_eq!(ev.seq(), 2);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "terminal_updated");
        assert_eq!(val["seq"], 2);
        assert!(val["terminal"].is_object());
        // origin omitted inside terminal
        assert!(val["terminal"].get("origin").is_none());
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn terminal_removed_roundtrip_and_kind() {
        let ev = StudioEvent::TerminalRemoved { seq: 3, id: "x".to_string() };
        assert_eq!(ev.seq(), 3);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "terminal_removed");
        assert_eq!(val["seq"], 3);
        assert_eq!(val["id"], "x");
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn attention_changed_roundtrip_and_kind() {
        let ev = StudioEvent::AttentionChanged { seq: 4, count: 2 };
        assert_eq!(ev.seq(), 4);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "attention_changed");
        assert_eq!(val["seq"], 4);
        assert_eq!(val["count"], 2);
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn heartbeat_roundtrip_and_kind() {
        let ev = StudioEvent::Heartbeat { seq: 5 };
        assert_eq!(ev.seq(), 5);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "heartbeat");
        assert_eq!(val["seq"], 5);
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn system_stats_updated_roundtrip_and_kind() {
        let stats = crate::system::SystemStats {
            cpu_percent: 10.0,
            ram_percent: 20.0,
            ram_used_gb: 4.0,
            ram_total_gb: 16.0,
            gpu_percent: None,
        };
        let ev = StudioEvent::SystemStatsUpdated { seq: 6, stats };
        assert_eq!(ev.seq(), 6);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "system_stats_updated");
        assert_eq!(val["seq"], 6);
        assert!(val["stats"].is_object());
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn subagents_updated_roundtrip_and_kind() {
        let subagents = serde_json::json!([{"id": "s1", "status": "running"}]);
        let ev = StudioEvent::SubagentsUpdated { seq: 7, subagents };
        assert_eq!(ev.seq(), 7);
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["kind"], "subagents_updated");
        assert_eq!(val["seq"], 7);
        assert!(val["subagents"].is_array());
        let round: StudioEvent = serde_json::from_value(val).unwrap();
        assert_eq!(round, ev);
    }

    #[test]
    fn approvals_updated_roundtrip_and_kind() {
        let ev = StudioEvent::ApprovalsUpdated { seq: 8, agent_approvals: vec![serde_json::json!({"id": "a1"})] };
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!((ev.seq(), val["kind"].as_str(), val["seq"].as_u64()), (8, Some("approvals_updated"), Some(8)));
        assert_eq!(val["agent_approvals"][0]["id"], "a1");
        assert_eq!(serde_json::from_value::<StudioEvent>(val).unwrap(), ev);
    }

    #[test]
    fn focus_terminal_roundtrip_and_kind() {
        let ev = StudioEvent::FocusTerminal { seq: 9, id: "t-9".to_string(), focus_input: true };
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            (ev.seq(), val["kind"].as_str(), val["seq"].as_u64(), val["id"].as_str(), val["focus_input"].as_bool()),
            (9, Some("focus_terminal"), Some(9), Some("t-9"), Some(true))
        );
        assert_eq!(serde_json::from_value::<StudioEvent>(val).unwrap(), ev);
    }
}