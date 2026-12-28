import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SystemStats, TerminalRecord } from "../../../types/protocol.gen";
import { isPushSupported, resetStudioEventStreamForTests, subscribeStudioEvents } from "../studioEventStream";

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  readonly url: string;
  onopen: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: (() => void) | null = null;
  close = vi.fn();
  constructor(url: string) { this.url = url; FakeEventSource.instances.push(this); }
  emit(payload: unknown): void { this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent); }
  emitRaw(data: string): void { this.onmessage?.({ data } as MessageEvent); }
  open(): void { this.onopen?.(); }
  fail(): void { this.onerror?.(); }
}

function makeTerminal(id: string, overrides?: Partial<TerminalRecord>): TerminalRecord {
  return {
    id, name: `term-${id}`, name_source: "auto", cli_title: null, model: "gpt-4",
    live_model: null, provider: "openai", harness: "codex", created_at: "2024-01-01T00:00:00Z",
    working_dir: "/tmp", parent_id: null, codex_session_id: null, jsonl_path: null,
    claude_session_id: null, bypass_permissions: false, cols: 80, rows: 24, alive: true,
    activity_state: "idle", tokens: 0, cost: 0, context_percent: null, ...overrides,
  };
}

const stats: SystemStats = { cpu_percent: 50, ram_percent: 60, ram_used_gb: 8, ram_total_gb: 16, gpu_percent: null };
let savedEventSource: typeof EventSource | undefined;

beforeEach(() => {
  savedEventSource = globalThis.EventSource;
  globalThis.EventSource = FakeEventSource as unknown as typeof EventSource;
  FakeEventSource.instances = [];
  resetStudioEventStreamForTests();
});

afterEach(() => {
  if (savedEventSource !== undefined) globalThis.EventSource = savedEventSource;
  else delete (globalThis as { EventSource?: typeof EventSource }).EventSource;
  FakeEventSource.instances = [];
  resetStudioEventStreamForTests();
});

describe("isPushSupported", () => {
  it("returns true with FakeEventSource installed", () => { expect(isPushSupported()).toBe(true); });
  it("returns false when EventSource is undefined", () => {
    globalThis.EventSource = undefined as unknown as typeof EventSource;
    expect(isPushSupported()).toBe(false);
  });
  it("returns safe no-op unsubscribe when unsupported", () => {
    globalThis.EventSource = undefined as unknown as typeof EventSource;
    const unsub = subscribeStudioEvents({});
    expect(typeof unsub).toBe("function");
    expect(() => unsub()).not.toThrow();
  });
});

describe("multiplexing & teardown", () => {
  it("3 subscribers create exactly 1 EventSource with correct url", () => {
    subscribeStudioEvents({}); subscribeStudioEvents({}); subscribeStudioEvents({});
    expect(FakeEventSource.instances).toHaveLength(1);
    expect(FakeEventSource.instances[0].url).toBe("/api/events");
  });
  it("unsub 1+2 keeps close uncalled; unsub 3 calls close once", () => {
    const u1 = subscribeStudioEvents({}); const u2 = subscribeStudioEvents({}); const u3 = subscribeStudioEvents({});
    u1(); u2();
    expect(FakeEventSource.instances[0].close).not.toHaveBeenCalled();
    u3();
    expect(FakeEventSource.instances[0].close).toHaveBeenCalledTimes(1);
  });
  it("subscribing again after all unsubscribed creates 2nd instance", () => {
    subscribeStudioEvents({})();
    subscribeStudioEvents({});
    expect(FakeEventSource.instances).toHaveLength(2);
  });
});

describe("late-subscriber replay", () => {
  it("replays cached state to late subscriber", async () => {
    const t1 = makeTerminal("t1"), t2 = makeTerminal("t2"), t1U = makeTerminal("t1", { name: "updated" }), t3 = makeTerminal("t3");
    const unsub1 = subscribeStudioEvents({});
    const es = FakeEventSource.instances[0];
    es.emit({ kind: "snapshot", seq: 1, terminals: [t1, t2], agent_approvals: [{ id: "a1" }] });
    es.emit({ kind: "terminal_updated", seq: 2, terminal: t1U });
    es.emit({ kind: "terminal_updated", seq: 3, terminal: t3 });
    es.emit({ kind: "terminal_removed", seq: 4, id: "t2" });
    es.emit({ kind: "approvals_updated", seq: 5, agent_approvals: [{ id: "a2" }] });
    es.emit({ kind: "attention_changed", seq: 6, count: 4 });
    es.emit({ kind: "system_stats_updated", seq: 7, stats });
    es.emit({ kind: "subagents_updated", seq: 8, subagents: { t1: [] } });

    const onSnapshot = vi.fn(), onAttentionChanged = vi.fn(), onSystemStats = vi.fn(), onSubagents = vi.fn();
    const unsub2 = subscribeStudioEvents({ onSnapshot, onAttentionChanged, onSystemStats, onSubagents });
    expect(onSnapshot).not.toHaveBeenCalled();
    expect(onAttentionChanged).not.toHaveBeenCalled();
    expect(onSystemStats).not.toHaveBeenCalled();
    expect(onSubagents).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(onSnapshot).toHaveBeenCalledWith([t1U, t3], [{ id: "a2" }]);
    expect(onAttentionChanged).toHaveBeenCalledWith(4);
    expect(onSystemStats).toHaveBeenCalledWith(stats);
    expect(onSubagents).toHaveBeenCalledWith({ t1: [] });
    expect(FakeEventSource.instances).toHaveLength(1);
    unsub1(); unsub2();
  });

  it("late subscriber that unsubscribes before microtask receives zero callbacks", async () => {
    const unsub1 = subscribeStudioEvents({});
    FakeEventSource.instances[0].emit({ kind: "snapshot", seq: 1, terminals: [makeTerminal("t1")], agent_approvals: [] });
    const onSnapshot = vi.fn();
    const unsub2 = subscribeStudioEvents({ onSnapshot });
    unsub2();
    await Promise.resolve();
    expect(onSnapshot).not.toHaveBeenCalled();
    unsub1();
  });
});

describe("delta fan-out & malformed input", () => {
  it("all 7 data event kinds fan out to multiple subscribers", () => {
    const t1 = makeTerminal("t1");
    const c1: string[] = [], c2: string[] = [];
    const mk = (arr: string[]) => ({
      onSnapshot: () => arr.push("snapshot"), onTerminalUpdated: () => arr.push("terminal_updated"),
      onTerminalRemoved: () => arr.push("terminal_removed"), onApprovalsUpdated: () => arr.push("approvals_updated"),
      onAttentionChanged: () => arr.push("attention_changed"), onSystemStats: () => arr.push("system_stats_updated"),
      onSubagents: () => arr.push("subagents_updated"),
    });
    subscribeStudioEvents(mk(c1)); subscribeStudioEvents(mk(c2));
    const es = FakeEventSource.instances[0];
    es.emit({ kind: "snapshot", seq: 1, terminals: [t1], agent_approvals: [] });
    es.emit({ kind: "terminal_updated", seq: 2, terminal: t1 });
    es.emit({ kind: "terminal_removed", seq: 3, id: "t1" });
    es.emit({ kind: "approvals_updated", seq: 4, agent_approvals: [] });
    es.emit({ kind: "attention_changed", seq: 5, count: 1 });
    es.emit({ kind: "system_stats_updated", seq: 6, stats });
    es.emit({ kind: "subagents_updated", seq: 7, subagents: {} });
    expect(c1).toEqual(["snapshot", "terminal_updated", "terminal_removed", "approvals_updated", "attention_changed", "system_stats_updated", "subagents_updated"]);
    expect(c2).toEqual(c1);
  });

  it("heartbeat, invalid JSON, and JSON without string kind emit no callbacks", () => {
    const onSnapshot = vi.fn(), onTerminalUpdated = vi.fn();
    subscribeStudioEvents({ onSnapshot, onTerminalUpdated });
    const es = FakeEventSource.instances[0];
    es.emit({ kind: "heartbeat", seq: 1 });
    es.emitRaw("{bad");
    es.emit({ not_kind: "snapshot" });
    expect(onSnapshot).not.toHaveBeenCalled();
    expect(onTerminalUpdated).not.toHaveBeenCalled();
  });
});

describe("error tripwire", () => {
  it("2 fail + open + 2 fail does NOT close", () => {
    const onDisconnect = vi.fn();
    subscribeStudioEvents({ onDisconnect });
    const es = FakeEventSource.instances[0];
    es.fail(); es.fail(); es.open(); es.fail(); es.fail();
    expect(es.close).not.toHaveBeenCalled();
    expect(onDisconnect).not.toHaveBeenCalled();
  });
  it("3 consecutive fail closes and fires onDisconnect", () => {
    const onDisconnect = vi.fn();
    subscribeStudioEvents({ onDisconnect });
    FakeEventSource.instances[0].fail(); FakeEventSource.instances[0].fail(); FakeEventSource.instances[0].fail();
    expect(FakeEventSource.instances[0].close).toHaveBeenCalledTimes(1);
    expect(onDisconnect).toHaveBeenCalledTimes(1);
  });
  it("onDisconnect fires on all subscribers even if one unsubscribes inside", () => {
    const d1 = vi.fn(), d2 = vi.fn();
    const u1 = subscribeStudioEvents({ onDisconnect: () => { d1(); u1(); } });
    subscribeStudioEvents({ onDisconnect: d2 });
    FakeEventSource.instances[0].fail(); FakeEventSource.instances[0].fail(); FakeEventSource.instances[0].fail();
    expect(d1).toHaveBeenCalledTimes(1);
    expect(d2).toHaveBeenCalledTimes(1);
  });
  it("malformed JSON does NOT reset errorCount", () => {
    const onDisconnect = vi.fn();
    subscribeStudioEvents({ onDisconnect });
    const es = FakeEventSource.instances[0];
    es.fail(); es.fail(); es.emitRaw("{bad"); es.fail();
    expect(es.close).toHaveBeenCalledTimes(1);
    expect(onDisconnect).toHaveBeenCalledTimes(1);
  });
});