import type { JsonValue, StudioEvent, SystemStats, TerminalRecord } from "../../types/protocol.gen";

export interface StudioEventHandlers {
  onSnapshot?: (terminals: TerminalRecord[], approvals: JsonValue[]) => void;
  onTerminalUpdated?: (terminal: TerminalRecord) => void;
  onTerminalRemoved?: (id: string) => void;
  onApprovalsUpdated?: (approvals: JsonValue[]) => void;
  onAttentionChanged?: (count: number) => void;
  onSystemStats?: (stats: SystemStats) => void;
  onSubagents?: (subagents: JsonValue) => void;
  onFocusTerminal?: (id: string, focusInput: boolean) => void;
  onDisconnect?: () => void;
}

const EVENTS_URL = "/api/events";
const MAX_CONSECUTIVE_ERRORS = 3;

let source: EventSource | null = null;
let errorCount = 0;
const subscribers = new Set<StudioEventHandlers>();

let hasSnapshot = false;
let cachedTerminals = new Map<string, TerminalRecord>();
let cachedApprovals: JsonValue[] = [];
let cachedAttention: number | null = null;
let cachedSystemStats: SystemStats | null = null;
let hasSubagents = false;
let cachedSubagents: JsonValue = null;

function clearCache(): void {
  cachedTerminals.clear();
  hasSnapshot = false;
  cachedApprovals = [];
  cachedAttention = null;
  cachedSystemStats = null;
  hasSubagents = false;
  cachedSubagents = null;
}

function closeSource(): void {
  const current = source;
  source = null;
  errorCount = 0;
  clearCache();
  if (current !== null) {
    current.onopen = null;
    current.onmessage = null;
    current.onerror = null;
    current.close();
  }
}

function dispatchEvent(ev: StudioEvent): void {
  const listeners = [...subscribers];
  switch (ev.kind) {
    case "snapshot": {
      cachedTerminals.clear();
      for (const t of ev.terminals) cachedTerminals.set(t.id, t);
      const approvals = Array.isArray(ev.agent_approvals) ? ev.agent_approvals : [];
      cachedApprovals = approvals.slice();
      hasSnapshot = true;
      for (const h of listeners) h.onSnapshot?.([...cachedTerminals.values()], cachedApprovals.slice());
      break;
    }
    case "terminal_updated": {
      cachedTerminals.set(ev.terminal.id, ev.terminal);
      for (const h of listeners) h.onTerminalUpdated?.(ev.terminal);
      break;
    }
    case "terminal_removed": {
      cachedTerminals.delete(ev.id);
      for (const h of listeners) h.onTerminalRemoved?.(ev.id);
      break;
    }
    case "approvals_updated": {
      const approvals = Array.isArray(ev.agent_approvals) ? ev.agent_approvals : [];
      cachedApprovals = approvals.slice();
      for (const h of listeners) h.onApprovalsUpdated?.(cachedApprovals.slice());
      break;
    }
    case "attention_changed": {
      cachedAttention = ev.count;
      for (const h of listeners) h.onAttentionChanged?.(ev.count);
      break;
    }
    case "system_stats_updated": {
      cachedSystemStats = ev.stats;
      for (const h of listeners) h.onSystemStats?.(ev.stats);
      break;
    }
    case "subagents_updated": {
      hasSubagents = true;
      cachedSubagents = ev.subagents;
      for (const h of listeners) h.onSubagents?.(ev.subagents);
      break;
    }
    case "focus_terminal": {
      for (const h of listeners) h.onFocusTerminal?.(ev.id, ev.focus_input);
      break;
    }
    case "heartbeat":
    default:
      break;
  }
}

function ensureConnection(): void {
  if (source !== null) return;
  const es = new globalThis.EventSource(EVENTS_URL);
  source = es;

  es.onopen = () => {
    errorCount = 0;
  };

  es.onmessage = (event: MessageEvent) => {
    if (typeof event.data !== "string") return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(event.data);
    } catch {
      return;
    }
    if (!parsed || typeof parsed !== "object" || typeof (parsed as { kind?: unknown }).kind !== "string") return;
    errorCount = 0;
    dispatchEvent(parsed as StudioEvent);
  };

  es.onerror = () => {
    errorCount += 1;
    if (errorCount < MAX_CONSECUTIVE_ERRORS) return;
    const listeners = [...subscribers];
    closeSource();
    for (const h of listeners) h.onDisconnect?.();
  };
}

export function isPushSupported(): boolean {
  return typeof globalThis.EventSource === "function";
}

export function subscribeStudioEvents(handlers: StudioEventHandlers): () => void {
  if (!isPushSupported()) return () => {};

  ensureConnection();
  subscribers.add(handlers);

  if (hasSnapshot || cachedAttention !== null || cachedSystemStats !== null || hasSubagents) {
    const activeSource = source;
    queueMicrotask(() => {
      if (!subscribers.has(handlers) || source !== activeSource) return;
      if (hasSnapshot) handlers.onSnapshot?.([...cachedTerminals.values()], cachedApprovals.slice());
      if (cachedAttention !== null) handlers.onAttentionChanged?.(cachedAttention);
      if (cachedSystemStats !== null) handlers.onSystemStats?.(cachedSystemStats);
      if (hasSubagents) handlers.onSubagents?.(cachedSubagents);
    });
  }

  return () => {
    subscribers.delete(handlers);
    if (subscribers.size === 0) closeSource();
  };
}

export function resetStudioEventStreamForTests(): void {
  closeSource();
  subscribers.clear();
}