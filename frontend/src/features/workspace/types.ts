import type { SessionRecord } from "../../types/api";

export type { SessionRecord };

export type Dyn = Record<string, any>;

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
  bypassPermissions?: boolean;
  backendName?: string;
  parentTerminalId?: string | null;
  fromPhone?: boolean;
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