// Shared wire types. Shapes follow docs/rust-port/contract/server-routes.md.
// Fields the server may omit are optional; dynamic JSON uses JsonValue.

export type JsonValue =
  | string
  | number
  | boolean
  | null
  | JsonValue[]
  | { [key: string]: JsonValue };
export type JsonObject = { [key: string]: JsonValue };

export type Harness = "claude-code" | "codex" | "antigravity" | "plexar-harness" | "shell";
export type ActivityState = "idle" | "busy" | "waiting" | "starting" | (string & {});

/** One record from GET /api/terminals (`pty_manager._session_to_dict`). */
export interface TerminalListItem {
  id: string;
  name: string;
  name_source?: string | null;
  cli_title?: string | null;
  model?: string;
  live_model?: string | null;
  provider?: string;
  harness?: Harness | string;
  created_at?: number | string;
  working_dir?: string;
  parent_id?: string | null;
  codex_session_id?: string | null;
  jsonl_path?: string | null;
  claude_session_id?: string | null;
  bypass_permissions?: boolean;
  cols?: number;
  rows?: number;
  alive?: boolean;
  activity_state?: ActivityState;
  tokens?: number;
  cost?: number;
  context_percent?: number | null;
  origin?: "remote" | "desktop" | string;
  [extra: string]: unknown;
}

/** Client-side session record held by App (`{ id, name, terminalId, model, status, workdir }` and friends). */
export interface SessionRecord {
  id: string;
  name: string;
  terminalId: string | null;
  model?: string;
  status?: string;
  workdir?: string;
  harness?: string;
  provider?: string;
  parentId?: string | null;
  machine?: string | null;
  remoteId?: string | null;
  claudeSessionId?: string | null;
  backendName?: string;
  parentTerminalId?: string | null;
  fromPhone?: boolean;
  inGrid?: boolean;
  bypassPermissions?: boolean;
  tokens?: number;
  cost?: number;
  context_percent?: number | null;
  claude_session_id?: string | null;
  machineLabel?: string;
  activityState?: ActivityState;
  effort?: string;
  adoptedAt?: number;
  [extra: string]: unknown;
}

/** A paired Studio machine (GET /api/peers). */
export interface PeerEntry {
  id: string;
  label?: string;
  [extra: string]: unknown;
}

/** Status answer for one peer. */
export interface PeerStatus {
  reachable?: boolean;
  authorized?: boolean | null;
  reason?: string | null;
  relabelled?: boolean;
  [extra: string]: unknown;
}

/** A session as listed by a peer's remote v1 API. */
export interface RemoteSessionRow {
  id: string;
  name?: string;
  model?: string;
  harness?: string;
  effort?: string | null;
  activity_state?: ActivityState;
  working_dir?: string;
  alive?: boolean;
  [extra: string]: unknown;
}

/** Model entry as shown in the picker. */
export interface ModelEntry {
  id: string;
  label: string;
  provider?: string;
  harness?: string;
  localProviderId?: string;
  localModelId?: string;
  loaded?: boolean;
  canLoad?: boolean;
  selectable?: boolean;
  unavailableReason?: string | null;
  [extra: string]: unknown;
}

export interface ModelGroup {
  label: string;
  provider?: string;
  harness?: string;
  note?: string;
  localProviderId?: string;
  needsKey?: boolean;
  canLoad?: boolean;
  configured?: boolean;
  responsesApi?: boolean | null;
  models: ModelEntry[];
  [extra: string]: unknown;
}

/** GET /api/models */
export interface ModelsResponse {
  models: { id: string; display_name?: string }[];
  source: "live" | "stale" | "fallback";
}

/** One entry of GET /api/local/providers. */
export interface ProviderEntry {
  id: string;
  label: string;
  kind: string;
  scope: "local" | "remote" | string;
  capabilities: string[];
  needs_key?: boolean;
  configured?: boolean;
  responses_api?: boolean | null;
}

/** Body of GET /api/local/{id}/models (200, 502 or 503 shapes). */
export interface LocalModelsResponse {
  reachable?: boolean;
  authorized?: boolean;
  compatible?: boolean;
  reason?: string;
  action?: string;
  error?: string;
  models?: LocalModelRow[];
  [extra: string]: unknown;
}

/** One model row of GET /api/local/{id}/models. */
export interface LocalModelRow {
  id: string;
  type?: string | null;
  arch?: string | null;
  quantization?: string | null;
  state?: string | null;
  max_context_length?: number | null;
  loaded_context_length?: number | null;
  [extra: string]: unknown;
}

/** Nested settings blob from GET /api/settings. Known groups are typed loosely; unknown keys survive. */
export interface SettingsTree {
  [group: string]: JsonValue | undefined;
}
export interface SettingsResponse {
  path: string;
  settings: SettingsTree;
}

/** GET /api/usage/report */
export interface UsageKpis {
  tool_calls?: number;
  local_share?: number | null;
  [extra: string]: unknown;
}
export interface UsageReport {
  kpis: UsageKpis;
  by_day?: JsonObject[];
  by_tool?: { tool_name: string; calls: number; share: number }[];
  sessions?: ({ terminal_id?: string | null; tool_calls?: number; name?: string } & JsonObject)[];
  cost_basis?: { exact: number; backfilled: number; unpriced: number };
  tool_events_since?: string | number | null;
  previous?: { available: boolean; kpis?: UsageKpis };
  [extra: string]: unknown;
}
