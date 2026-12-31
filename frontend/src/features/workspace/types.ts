import type { GitStatusResponse, MeResponse, SessionRecord, StudioEvent, SystemStats, TerminalRecord } from "../../types/api";
import type { WorkflowSummaryRow } from "../../components/WorkflowsPanel";
export type { GitStatusResponse, MeResponse, SessionRecord, StudioEvent, SystemStats, TerminalRecord };
export type { LocalProviderInfo as SelectedProviderInfo } from "../../components/ProviderPicker";
export type { LocalMetrics as LocalProviderMetrics } from "../../utils/laneMath";
export type { OrchRun as OrchRunRow } from "../../utils/orchRuns";
export type { SubagentRow } from "../../components/Sidebar";

export interface WorkspacePresetSession { name: string; model?: string; workdir?: string }
export interface WorkspacePreset { name: string; layout: number; sessions: WorkspacePresetSession[]; activeIds: (number | null)[]; active?: boolean; [extra: string]: unknown }
export interface AgentApprovalRow { id: string; kind?: string; caller_name?: string; target_name?: string; prompt?: string; detail?: string }
export interface TerminalWorkflowItem extends WorkflowSummaryRow { [extra: string]: unknown }
export interface TerminalWorkflowSummary { count: number; inProgressCount: number; items: TerminalWorkflowItem[] }
export interface TerminalUsageSummary { output_tokens: number; input_tokens?: number | null; cache_read_tokens?: number | null; cache_creation_tokens?: number | null; total_tokens?: number; est_cost_usd?: number; effort?: string | null; context_percent?: number | null; contextPercent?: number | null; last_event_ts?: string | number | null; tokensPerSec?: number; [extra: string]: unknown }
export interface DailyUsageSummary { day?: string; est_cost_usd?: number | null; input_tokens?: number | null; output_tokens?: number | null; cache_read_tokens?: number | null; cache_creation_tokens?: number | null; by_model?: Record<string, { est_cost_usd?: number | null; input_tokens?: number | null; output_tokens?: number | null }> }
export interface FrameworkSummary { up?: boolean; pending_approvals?: number; [extra: string]: unknown }
export interface LocalProviderHealth { ok?: boolean; reachable?: boolean; compatible?: boolean; detail?: string; service?: string; url?: string; provider?: { reachable?: boolean } | null; [extra: string]: unknown }

export interface Session {
  id: number | string;
  name: string;
  terminalId: string | null;
  model?: string;
  status?: string;
  workdir?: string;
  harness?: string;
  permissionMode?: string;
  effort?: string;
  fast?: boolean;
  codex_session_id?: string | null;
  claude_session_id?: string | null;
  antigravity_session_id?: string | null;
  bypassPermissions?: boolean;
  backendName?: string;
  parentTerminalId?: string | null;
  fromPhone?: boolean;
  gridSlot?: number | null;
  machine?: string | null;
  machineLabel?: string;
  remoteId?: string | null;
  activityState?: string;
  [extra: string]: any;
}

export interface TauriWindow extends Window { __TAURI_INTERNALS__?: unknown; __TAURI__?: unknown }

export interface CreateOptions {
  model?: string;
  machine?: string;
  harness?: string;
  permissionMode?: string;
  effort?: string;
  fast?: boolean;
  bypassPermissions?: boolean;
  continueSession?: boolean;
  resumeSessionId?: string | null;
  forkOf?: string;
}

export interface SavedLocation { path: string; name?: string; bypassPermissions?: boolean; [extra: string]: unknown }

export const toRecords = (x: Session[]): SessionRecord[] => x as unknown as SessionRecord[];

export const errMessage = (e: unknown): string => (e instanceof Error ? e.message : String(e));

export const LOCATIONS_KEY = "cockpit-locations";
export const RECENTS_KEY = "cockpit-recent-locations";
export const SESSIONS_KEY = "cockpit-sessions";
export const ONBOARDING_KEY = "cockpit-onboarding-suppressed";
export const WORKSPACES_KEY = "cockpit-workspaces";
export const MODEL_KEY = "cockpit-model";
export const HARNESS_KEY = "cockpit-harness";
export const PERMISSION_MODE_KEY = "cockpit-permission-mode";
export const EFFORT_KEY = "cockpit-effort";
export const FAST_KEY = "cockpit-fast";
export const LAYOUT_KEY = "cockpit-layout";
export const FLIP_KEY = "cockpit-flip";
export const FEATURED_KEY = "cockpit-featured-slot";
export const INSPECTOR_KEY = "cockpit-inspector-open";
export const LAYOUT_MODE_KEY = "cockpit-layout-mode";
export const FILL_WIDTH_KEY = "cockpit-scroll-fill";
export const SHOW_AGENTS_KEY = "cockpit-show-agents";
export const GROUP_ORDER_KEY = "cockpit-group-order";

export const LAYOUT_MODES = new Set(["grid", "scroll"]);

export const CHAT_URL_FALLBACK = "https://chat.plexar.tech";

export const DRAWER_HIDDEN_SECTIONS: string[] = ["chat", "settings"];

export const SECTION_TITLES = {
  work: "Workspace",
  chat: "Plexar Chat",
  tasks: "Tasks",
  attention: "Needs you",
  runlog: "Run log",
  fleet: "Fleet",
  engine: "Engine",
  reports: "Reports",
  settings: "Settings",
};

export const APP_VERSION: string | null = import.meta.env?.VITE_APP_VERSION || null;