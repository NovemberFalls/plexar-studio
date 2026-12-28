import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import LiveStatusDeck from "../components/LiveStatusDeck";
import {
  DEFAULT_CARD_ORDER,
  LINGER_MS,
  LONG_TOOL_MS,
  LIVE_CARD_ORDER_KEY,
  classifyAgentRole,
  computeHistoricalMedians,
  deriveAgentMood,
  estimateAgentEta,
  formatElapsed,
  loadCardOrder,
  moveCardOrder,
  resetCardOrder,
  saveCardOrder,
  setChimeEnabled,
  isChimeEnabled,
} from "../utils/liveStatus";
import type { OrchRunRow, Session, SubagentRow, TerminalWorkflowSummary } from "../features/workspace/types";

describe("liveStatus helpers", () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it("classifies known agent types and keyword roles with readable defaults", () => {
    expect(classifyAgentRole({ agentType: "Explore" }).role).toBe("research");
    expect(classifyAgentRole({ agentType: "web-fetch" }).role).toBe("research");
    expect(classifyAgentRole({ agentType: "claude-code-guide" }).role).toBe("research");
    expect(classifyAgentRole({ agentType: "Plan" }).role).toBe("plan");
    expect(classifyAgentRole({ agentType: "statusline-setup" }).role).toBe("ops");
    expect(classifyAgentRole({ agentType: "lead" }).role).toBe("lead");

    expect(classifyAgentRole({ agentType: "worker", description: "Write unit tests for parser" }).role).toBe("test");
    expect(classifyAgentRole({ agentType: "worker", description: "Update README docs" }).role).toBe("docs");
    expect(classifyAgentRole({ agentType: "worker", description: "Sculpt blender armour mesh" }).role).toBe("art");
    expect(classifyAgentRole({ agentType: "worker", description: "Tune SFX audio mix" }).role).toBe("audio");
    expect(classifyAgentRole({ agentType: "worker", description: "Fix Unreal gameplay shader" }).role).toBe("game");
    expect(classifyAgentRole({ agentType: "worker", description: "Design CSS layout" }).role).toBe("design");
    expect(classifyAgentRole({ agentType: "worker", description: "SQL migration schema" }).role).toBe("data");
    expect(classifyAgentRole({ agentType: "worker", description: "Deploy CI pipeline" }).role).toBe("ops");
    expect(classifyAgentRole({ agentType: "worker", description: "Refactor auth handler" }).role).toBe("code");
    expect(classifyAgentRole({ agentType: "general-purpose", description: "misc task" }).role).toBe("code");
    expect(classifyAgentRole({ description: "main session" }).role).toBe("lead");
  });

  it("derives agent moods including 20s long_tool and 8s celebrating linger", () => {
    const now = 100_000;
    expect(deriveAgentMood({ activityState: "waiting", status: "running", nowMs: now })).toBe("waiting");
    expect(deriveAgentMood({ status: "needs_approval", nowMs: now })).toBe("waiting");
    expect(deriveAgentMood({ status: "failed", nowMs: now })).toBe("error");
    expect(deriveAgentMood({ activityState: "thinking", nowMs: now })).toBe("thinking");
    expect(deriveAgentMood({ status: "running", startedAtMs: now - 5_000, nowMs: now })).toBe("working");
    expect(deriveAgentMood({ status: "running", startedAtMs: now - LONG_TOOL_MS, nowMs: now })).toBe("long_tool");
    expect(deriveAgentMood({ status: "completed", endedAtMs: now - (LINGER_MS - 1), nowMs: now })).toBe("celebrating");
    expect(deriveAgentMood({ status: "completed", endedAtMs: now - LINGER_MS, nowMs: now })).toBe("idle");
    expect(deriveAgentMood({ status: "idle", nowMs: now })).toBe("idle");
  });

  it("formats elapsed durations", () => {
    expect(formatElapsed(12_000)).toBe("12s");
    expect(formatElapsed(125_000)).toBe("2m 05s");
    expect(formatElapsed(3_840_000)).toBe("1h 04m");
  });

  it("computes historical medians filtering invalid outliers and estimates ETA honestly", () => {
    const t0 = Date.parse("2026-01-01T00:00:00Z");
    const iso = (sec: number) => new Date(t0 + sec * 1000).toISOString();
    const medians = computeHistoricalMedians([
      { id: "1", kind: "subagent", description: "Fix bug", started: iso(0), ended: iso(60) },
      { id: "2", kind: "subagent", description: "Refactor code", started: iso(0), ended: iso(120) },
      { id: "3", kind: "subagent", description: "Implement feature", started: iso(0), ended: iso(90) },
      { id: "too-short", kind: "subagent", description: "Fix bug", started: iso(0), ended: new Date(t0 + 500).toISOString() },
      { id: "too-long", kind: "subagent", description: "Fix bug", started: iso(0), ended: iso(5 * 3600) },
    ]);
    expect(medians["subagent:code"]).toBe(90_000);
    expect(medians["subagent"]).toBe(90_000);

    // Honest unknown
    expect(estimateAgentEta({ kind: "subagent", role: "code", elapsedMs: 15_000 })).toEqual({
      remainingMs: null,
      progressPct: null,
      label: "estimating…",
    });

    // Historical median only
    expect(estimateAgentEta({ kind: "subagent", role: "code", elapsedMs: 30_000, medians })).toEqual({
      remainingMs: 60_000,
      progressPct: 33,
      label: "≈ 60 s left",
    });

    // Combined checklist pace + median (share = 0.5, paceTotal = 40s, median = 90s -> total = 65s, rem = 45s)
    expect(
      estimateAgentEta({ kind: "subagent", role: "code", elapsedMs: 20_000, doneSteps: 2, totalSteps: 4, medians }),
    ).toEqual({
      remainingMs: 45_000,
      progressPct: 50,
      label: "≈ 50 s left",
    });

    // Almost done
    expect(estimateAgentEta({ kind: "subagent", role: "code", elapsedMs: 85_000, medians })).toMatchObject({
      label: "almost done",
      progressPct: 94,
    });

    // Longer than usual
    expect(estimateAgentEta({ kind: "subagent", role: "code", elapsedMs: 120_000, medians })).toMatchObject({
      label: "longer than usual",
      progressPct: 95,
    });
  });

  it("persists, validates, moves, and resets card order and chime preference", () => {
    expect(loadCardOrder()).toEqual(DEFAULT_CARD_ORDER);
    saveCardOrder(["pictures", "agents", "pictures" as never, "bogus" as never]);
    expect(loadCardOrder()).toEqual(["pictures", "agents", "steps", "roadmap"]);

    expect(moveCardOrder(["agents", "steps", "pictures", "roadmap"], "steps", -1)).toEqual([
      "steps",
      "agents",
      "pictures",
      "roadmap",
    ]);
    expect(moveCardOrder(DEFAULT_CARD_ORDER, "agents", -1)).toEqual(DEFAULT_CARD_ORDER);
    expect(resetCardOrder()).toEqual(DEFAULT_CARD_ORDER);
    expect(JSON.parse(window.localStorage.getItem(LIVE_CARD_ORDER_KEY) || "[]")).toEqual(DEFAULT_CARD_ORDER);

    expect(isChimeEnabled()).toBe(true);
    setChimeEnabled(false);
    expect(isChimeEnabled()).toBe(false);
  });
});

describe("LiveStatusDeck component", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    window.localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    globalThis.fetch = originalFetch;
    vi.restoreAllMocks();
  });

  it("renders agents, workflow steps, orch stage rail, pictures carousel, roadmap phases, and chime toggle", async () => {
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.startsWith("/api/runlog/pictures")) {
        return new Response(
          JSON.stringify({
            pictures: [
              { path: "C:/proj/a.png", name: "a.png", workdir: "C:/proj" },
              { path: "C:/proj/b.png", name: "b.png", workdir: "C:/proj" },
            ],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.startsWith("/api/runlog/roadmap")) {
        return new Response(
          JSON.stringify({
            present: true,
            workdir: "C:/proj",
            roadmap: {
              goal: "Ship v4 live deck",
              phases: [
                { id: "p1", title: "Backend", status: "done", hours: [1, 2] },
                { id: "p2", title: "Frontend", status: "running", hours: [2, 3], steps: [{ title: "Deck UI", done: true }, { title: "Tests", done: false }] },
                { id: "p3", title: "Final check", status: "review", hours: [1, 1] },
              ],
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response("{}", { status: 404 });
    });
    globalThis.fetch = fetchMock as typeof fetch;

    const nowIso = new Date().toISOString();
    const sessions: Session[] = [
      { id: 1, name: "Studio Dev", terminalId: "t1", harness: "claude-code", workdir: "C:/proj", activityState: "working", started_at: nowIso },
    ];
    const subagentsByTerminal: Record<string, SubagentRow[]> = {
      t1: [{ id: "sub1", agent_type: "Explore", description: "Read codebase", status: "running", started_at: nowIso }],
    };
    const workflowsByTerminal: Record<string, TerminalWorkflowSummary> = {
      t1: {
        count: 2,
        inProgressCount: 1,
        items: [
          { tool_id: "w1", name: "Build", description: "Compile server", status: "completed", started_at: nowIso },
          { tool_id: "w2", name: "Test", description: "Run vitest", status: "in_progress", started_at: nowIso },
        ],
      },
    };
    const orchRuns: OrchRunRow[] = [
      {
        run_id: "orch-1",
        orchestrator_session_id: "t1",
        stage: "workers",
        workers: [{ id: "W2", description: "Build LiveStatusDeck", status: "DISPATCHED", started_at: nowIso }],
      },
    ];

    render(
      <LiveStatusDeck
        sessions={sessions}
        focusedSession={sessions[0]}
        subagentsByTerminal={subagentsByTerminal}
        workflowsByTerminal={workflowsByTerminal}
        orchRuns={orchRuns}
      />,
    );

    // Agents card rows
    expect(screen.getAllByTestId("live-agent-row").length).toBe(3);
    expect(screen.getByText("Read codebase")).toBeInTheDocument();
    expect(screen.getByText("Build LiveStatusDeck")).toBeInTheDocument();

    // Steps & orch stage rail
    expect(within(screen.getByTestId("live-card-steps")).getByText("1 / 2")).toBeInTheDocument();
    expect(screen.getByTestId("live-orch-rail")).toBeInTheDocument();

    // Chime toggle
    const chimeBtn = screen.getByTestId("live-chime-toggle");
    expect(chimeBtn).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(chimeBtn);
    expect(chimeBtn).toHaveAttribute("aria-pressed", "false");
    expect(isChimeEnabled()).toBe(false);

    // Pictures carousel leafing
    await waitFor(() => expect(screen.getByAltText("a.png")).toBeInTheDocument());
    expect(within(screen.getByTestId("live-card-pictures")).getByText("1 / 2")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("live-picture-next"));
    expect(screen.getByAltText("b.png")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("live-picture-prev"));
    expect(screen.getByAltText("a.png")).toBeInTheDocument();

    // Roadmap card
    await waitFor(() => expect(screen.getByTestId("live-card-roadmap")).toBeInTheDocument());
    expect(screen.getByText("Ship v4 live deck")).toBeInTheDocument();
    expect(screen.getByText("3–4 h ahead")).toBeInTheDocument();
    expect(screen.getByText("Deck UI")).toBeInTheDocument();
    expect(screen.getByText("Review")).toBeInTheDocument();
  });

  it("hides roadmap card gracefully when present is false or fetch fails", async () => {
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.startsWith("/api/runlog/pictures")) {
        return Promise.reject(new Error("offline"));
      }
      return new Response(JSON.stringify({ present: false }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    globalThis.fetch = fetchMock as typeof fetch;

    const sessions: Session[] = [
      { id: 1, name: "Idle Proj", terminalId: "t1", workdir: "C:/proj", status: "idle" },
    ];

    render(<LiveStatusDeck sessions={sessions} />);

    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.queryByTestId("live-card-roadmap")).not.toBeInTheDocument();
    expect(screen.getByText("No agents working right now.")).toBeInTheDocument();
  });
});
