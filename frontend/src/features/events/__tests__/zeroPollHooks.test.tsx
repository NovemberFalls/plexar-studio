import { useCallback, useRef, useState } from "react";
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelGroup, SystemStats, TerminalRecord } from "../../../types/api";
import { useSessionLifecycle } from "../../sessions/useSessionLifecycle";
import { useSubagentsPoller, useSystemStatsPoller } from "../../workspace/useWorkspacePollers";
import type { Session } from "../../workspace/types";
import { resetStudioEventStreamForTests } from "../studioEventStream";

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  readonly url: string;
  onopen: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: (() => void) | null = null;
  close = vi.fn();
  constructor(url: string) { this.url = url; FakeEventSource.instances.push(this); }
  emit(payload: unknown): void { this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent); }
}

function makeTerminal(id: string, overrides?: Partial<TerminalRecord>): TerminalRecord {
  return {
    id, name: `term-${id}`, name_source: "auto", cli_title: null, model: "claude-sonnet-5",
    live_model: null, provider: "anthropic", harness: "claude-code", created_at: "2026-01-01T00:00:00Z",
    working_dir: "C:/repo", parent_id: null, codex_session_id: null, jsonl_path: null,
    claude_session_id: null, bypass_permissions: false, cols: 80, rows: 24, alive: true,
    activity_state: "idle", tokens: 0, cost: 0, context_percent: null, ...overrides,
  };
}

let localSeq = 0;
let fetchMock: ReturnType<typeof vi.fn>;

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  FakeEventSource.instances = [];
  localSeq = 0;
  resetStudioEventStreamForTests();
  fetchMock = vi.fn(async (url: RequestInfo | URL) => {
    if (String(url) === "/api/me") {
      return { ok: true, json: async () => ({ authenticated: true, mode: "local", email: "a@b", name: "Local" }) };
    }
    throw new Error(`Unexpected fetch: ${String(url)}`);
  });
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("EventSource", FakeEventSource);
});

afterEach(() => {
  resetStudioEventStreamForTests();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("zero-poll SSE push mode", () => {
  it("uses EventSource and never polls /api/terminals, /api/system, /api/subagents", async () => {
    const { result } = renderHook(() => {
      const [sessions, setSessions] = useState<Session[]>([]);
      const [activeIds, setActiveIds] = useState<(string | number | null)[]>([]);
      const modelGroupsRef = useRef<ModelGroup[]>([]);
      const addLocations = useCallback((_dirs: string[]) => {}, []);
      const createSession = useCallback(async () => null, []);
      const allocLocalId = useCallback(() => ++localSeq, []);
      const toast = useCallback(() => null, []);
      const lifecycle = useSessionLifecycle({ sessions, setSessions, activeIds, setActiveIds, addLocations, createSession, allocLocalId, modelGroupsRef, toast });
      const systemStats = useSystemStatsPoller(true);
      const subagents = useSubagentsPoller(true);
      return { sessions, lifecycle, systemStats, subagents };
    });

    // Flush mount microtasks so /api/me resolves
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });

    expect(result.current.lifecycle.backendReady).toBe(true);
    expect(FakeEventSource.instances).toHaveLength(1);
    expect(FakeEventSource.instances[0].url).toBe("/api/events");

    // Advance 30s — no polling should happen
    await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });

    const urls = fetchMock.mock.calls.map(([u]) => String(u));
    expect(urls).toContain("/api/me");
    expect(urls.filter((u) => u.startsWith("/api/terminals"))).toHaveLength(0);
    expect(urls.filter((u) => u.startsWith("/api/system"))).toHaveLength(0);
    expect(urls.filter((u) => u.startsWith("/api/subagents"))).toHaveLength(0);

    const es = FakeEventSource.instances[0];

    // snapshot
    await act(async () => {
      es.emit({ kind: "snapshot", seq: 1, terminals: [makeTerminal("t1", { name: "Phone One", origin: "remote", alive: true })], agent_approvals: [{ id: "a1", prompt: "Allow?" }] });
    });
    expect(result.current.sessions).toHaveLength(1);
    expect(result.current.sessions[0].terminalId).toBe("t1");
    expect(result.current.sessions[0].name).toBe("Phone One");
    expect(result.current.sessions[0].fromPhone).toBe(true);
    expect(result.current.lifecycle.pendingApproval?.id).toBe("a1");

    // terminal_updated
    await act(async () => {
      es.emit({ kind: "terminal_updated", seq: 2, terminal: makeTerminal("t1", { name: "Phone Renamed", origin: "remote", alive: true, activity_state: "busy", tokens: 42 }) });
    });
    expect(result.current.sessions[0].name).toBe("Phone Renamed");
    expect(result.current.sessions[0].activityState).toBe("busy");
    expect(result.current.sessions[0].tokens).toBe(42);

    // approvals_updated
    await act(async () => {
      es.emit({ kind: "approvals_updated", seq: 3, agent_approvals: [{ id: "a2", prompt: "Approve?" }] });
    });
    expect(result.current.lifecycle.pendingApproval?.id).toBe("a2");

    // system_stats_updated
    const stats: SystemStats = { cpu_percent: 27.5, ram_percent: 61.2, ram_used_gb: 19.6, ram_total_gb: 32, gpu_percent: 14 };
    await act(async () => {
      es.emit({ kind: "system_stats_updated", seq: 4, stats });
    });
    expect(result.current.systemStats).toEqual(stats);

    // subagents_updated
    await act(async () => {
      es.emit({ kind: "subagents_updated", seq: 5, subagents: { t1: [{ id: "sub1", status: "running" }] } });
    });
    expect(result.current.subagents).toEqual({ t1: [{ id: "sub1", status: "running" }] });

    // terminal_removed
    await act(async () => {
      es.emit({ kind: "terminal_removed", seq: 6, id: "t1" });
    });
    expect(result.current.sessions).toEqual([]);

    // Final check: still no polling
    const finalUrls = fetchMock.mock.calls.map(([u]) => String(u));
    expect(finalUrls.filter((u) => u.startsWith("/api/terminals"))).toHaveLength(0);
    expect(finalUrls.filter((u) => u.startsWith("/api/system"))).toHaveLength(0);
    expect(finalUrls.filter((u) => u.startsWith("/api/subagents"))).toHaveLength(0);
  });
});