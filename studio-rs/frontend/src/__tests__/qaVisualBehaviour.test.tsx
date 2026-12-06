/**
 * Headless visual QA (docs/rust-port/qa-visual/report.md), behaviour group:
 *   D3 Ctrl K / the palette button opens a real command palette
 *   D4 status strip and Fleet share one "tokens today" definition, formatted
 *   D5 a provider whose health answers is never left on "checking"
 *   D9 the Inspector hides Claude overrides for a shell session
 */
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";
import { CommandPalette, filterCommands } from "../components/shell/CommandBar";
import type { PaletteCommand } from "../components/shell/CommandBar";
import StatusStrip from "../components/shell/StatusStrip";
import FleetView, { dailyTotalTokens } from "../components/FleetView";
import Inspector from "../components/shell/Inspector";
import ProvidersSettings, { modelCountText } from "../components/settings/ProvidersSettings";
import type { SettingsGet } from "../components/settings/SettingsNav";

describe("D3 command palette", () => {
  const mk = (run = vi.fn()): PaletteCommand[] => [
    { id: "a", label: "qa-shell-1", hint: "session", run },
    { id: "b", label: "Go to Fleet", hint: "view", run: vi.fn() },
  ];

  it("renders nothing when closed and a dialog when open", () => {
    const { rerender } = render(<CommandPalette open={false} commands={mk()} onClose={vi.fn()} />);
    expect(screen.queryByRole("dialog")).toBeNull();
    rerender(<CommandPalette open commands={mk()} onClose={vi.fn()} />);
    expect(screen.getByRole("dialog", { name: "Command palette" })).toBeInTheDocument();
  });

  it("filters by text and Enter runs the highlighted command then closes", () => {
    const run = vi.fn();
    const onClose = vi.fn();
    render(<CommandPalette open commands={mk(run)} onClose={onClose} />);
    const input = screen.getByLabelText("Search commands");
    fireEvent.change(input, { target: { value: "shell" } });
    expect(screen.getAllByRole("option")).toHaveLength(1);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(run).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalled();
  });

  it("Escape closes", () => {
    const onClose = vi.fn();
    render(<CommandPalette open commands={mk()} onClose={onClose} />);
    fireEvent.keyDown(screen.getByLabelText("Search commands"), { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("filterCommands matches label or hint, case-insensitive", () => {
    expect(filterCommands(mk(), "VIEW").map((c) => c.id)).toEqual(["b"]);
    expect(filterCommands(mk(), "")).toHaveLength(2);
  });
});

describe("D4 tokens today", () => {
  const daily = {
    est_cost_usd: 1389.8,
    input_tokens: 1_000,
    output_tokens: 2_000,
    cache_read_tokens: 2_228_000_000,
    cache_creation_tokens: 3_000,
    by_model: { m: { est_cost_usd: 1389.8, input_tokens: 1_000, output_tokens: 2_000 } },
  };

  it("dailyTotalTokens sums the four priced columns and is null without a rollup", () => {
    expect(dailyTotalTokens(daily)).toBe(2_228_006_000);
    expect(dailyTotalTokens(null)).toBeNull();
    expect(dailyTotalTokens({})).toBeNull();
  });

  it("status strip renders the total with separators", () => {
    render(<StatusStrip todayTokens={2_228_006_000} todayCost={1389.8} />);
    expect(screen.getByText(/2,228,006,000 tok today · \$1389\.80/)).toBeInTheDocument();
  });

  it("Fleet's Tokens card shows the same today total, not live-session lifetimes", () => {
    render(
      <FleetView
        sessions={[]}
        dailyUsage={daily}
        usageByTerminal={{ t1: { total_tokens: 7_597_648 } }}
        onClose={vi.fn()}
      />
    );
    expect(screen.getByText("Tokens today")).toBeInTheDocument();
    expect(screen.getByText("2,228,006,000")).toBeInTheDocument();
    expect(screen.queryByText("7,597,648")).toBeNull();
  });
});

describe("D5 provider health never sticks on checking", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    delete (globalThis as unknown as Record<string, unknown>).fetch;
  });

  it("modelCountText says not reachable for an unreachable backend", () => {
    expect(modelCountText({ provider: { reachable: false, models_loaded: 0 } })).toBe("not reachable");
    expect(modelCountText({ provider: { reachable: true, models_loaded: 2 } })).toBe("2 loaded");
    expect(modelCountText(undefined)).toBe("models n/a");
  });

  it("LM Studio settles to unreachable while another provider's probe is still pending", async () => {
    const ok = (body: unknown) => ({ ok: true, status: 200, json: async () => body });
    globalThis.fetch = vi.fn((url: string) => {
      const u = String(url);
      if (u === "/api/local/providers") {
        return Promise.resolve(ok({ providers: [
          { id: "lmstudio-local", kind: "lmstudio", capabilities: ["models", "health"] },
          { id: "plexar-vllm", kind: "plexar", capabilities: ["models", "health"] },
        ] }));
      }
      if (u === "/api/local/lmstudio-local/health") {
        return Promise.resolve(ok({ provider: { reachable: false, models_loaded: 0 }, ok: false }));
      }
      if (u === "/api/local/plexar-vllm/health") return new Promise(() => {}); // never answers
      return Promise.resolve({ ok: false, status: 404, json: async () => ({}) });
    }) as unknown as typeof fetch;
    const get = (<T,>(_p: string, fallback?: T) => fallback) as SettingsGet;
    render(<ProvidersSettings get={get} setField={vi.fn()} isDirty={() => false} />);
    await waitFor(() => expect(screen.getByTestId("lmstudio-health")).toHaveTextContent(/unreachable/i));
    expect(screen.getByTestId("card-lmstudio")).toHaveTextContent(/not reachable/i);
  });
});

describe("D9 Inspector for a shell session", () => {
  it("shows a note instead of model/permission/effort/fast selects, and no Fork", () => {
    render(<Inspector session={{ id: "s1", name: "sh", status: "idle", harness: "shell" }} bridge={null} />);
    expect(screen.getByTestId("inspector-shell-overrides-note")).toBeInTheDocument();
    expect(screen.queryAllByRole("combobox")).toHaveLength(0);
    expect(screen.queryByText("Fork")).toBeNull();
  });

  it("a claude-code session still gets the selects", () => {
    render(<Inspector session={{ id: "s1", name: "c", status: "idle", harness: "claude-code" }} bridge={null} />);
    expect(screen.queryByTestId("inspector-shell-overrides-note")).toBeNull();
    expect(screen.getAllByRole("combobox").length).toBeGreaterThan(0);
  });
});
