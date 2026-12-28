import React from "react";
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";

import {
  ANTIGRAVITY_MODEL_GROUPS,
  FALLBACK_MODEL_GROUPS,
  HARNESSES,
  OPENROUTER_GROUP,
  antigravitySupportsEffort,
  defaultModelForHarness,
  findModelEntry,
  getModelHarness,
  groupsForHarness,
  modelOptionsForHarness,
  reconcileModelForHarness,
} from "../modelCatalog.ts";
import { ThemeProvider } from "../hooks/useTheme.tsx";
import TopBar, { type TopBarProps } from "../components/TopBar.tsx";
import { VendorIcon, vendorOf } from "../components/VendorIcon.tsx";
import UsageLimitsPill from "../components/UsageLimitsPill.tsx";
import NewSessionDialog from "../components/NewSessionDialog";

const PartialTopBar = TopBar as unknown as React.ComponentType<Partial<TopBarProps>>;

afterEach(() => vi.restoreAllMocks());

describe("Antigravity catalog", () => {
  it("is a harness and filters to its own group only", () => {
    expect(HARNESSES.map((h) => h.id)).toContain("antigravity");
    expect(groupsForHarness([OPENROUTER_GROUP], "antigravity")).toBe(ANTIGRAVITY_MODEL_GROUPS);
    expect(ANTIGRAVITY_MODEL_GROUPS[0].models.map((m) => m.id)).toEqual([
      "antigravity-default", "gemini-pro-orchestrator-neon", "gemini-pro-orchestrator",
      "gemini-4-neon", "gemini-4-carbon", "gemini-helium", "gemini-4-hydrogen",
    ]);
    expect(defaultModelForHarness("antigravity")).toBe("antigravity-default");
    expect(getModelHarness("gemini-4-neon")).toBe("antigravity");
    expect(getModelHarness("gemini-pro-orchestrator-neon")).toBe("antigravity");
  });

  it("resets a model that cannot run there, and back", () => {
    expect(reconcileModelForHarness("claude-sonnet-5", "antigravity")).toEqual({ model: "antigravity-default", changed: true });
    expect(reconcileModelForHarness("deepseek/deepseek-v4-pro", "antigravity")).toEqual({ model: "antigravity-default", changed: true });
    expect(reconcileModelForHarness("gemini-4-neon", "claude-code")).toEqual({ model: "claude-sonnet-5", changed: true });
    expect(reconcileModelForHarness("gemini-4-neon", "antigravity").changed).toBe(false);
  });

  it("resolves labels", () => {
    expect(findModelEntry("gemini-helium")?.label).toBe("Gemini Helium");
    expect(findModelEntry("antigravity-default")?.label).toBe("Account default");
    expect(findModelEntry("gemini-pro-orchestrator")?.label).toBe("Orchestrator (Carbon)");
  });

  it("derives Inspector model options from the harness catalog instead of OpenRouter", () => {
    const opts = modelOptionsForHarness(FALLBACK_MODEL_GROUPS, "antigravity");
    expect(opts.map((o) => o.value)).toEqual(ANTIGRAVITY_MODEL_GROUPS[0].models.map((m) => m.id));
    expect(opts.find((o) => o.value === "gemini-pro-orchestrator")?.label).toBe("Orchestrator (Carbon)");
    expect(opts.some((o) => o.value === "deepseek/deepseek-v4-pro")).toBe(false);
    const codexOpts = modelOptionsForHarness(FALLBACK_MODEL_GROUPS, "codex");
    expect(codexOpts.some((o) => o.value === "gpt-6-astra")).toBe(true);
  });

  it("gates unsupported Antigravity model + effort combinations", () => {
    expect(antigravitySupportsEffort("gemini-pro-orchestrator", "")).toBe(true);
    expect(antigravitySupportsEffort("gemini-pro-orchestrator", "low")).toBe(true);
    expect(antigravitySupportsEffort("gemini-pro-orchestrator", "high")).toBe(true);
    expect(antigravitySupportsEffort("gemini-pro-orchestrator", "xhigh")).toBe(false);
    expect(antigravitySupportsEffort("gemini-pro-orchestrator-neon", "xhigh")).toBe(true);
    expect(antigravitySupportsEffort("gemini-pro-orchestrator-neon", "max")).toBe(false);
    expect(antigravitySupportsEffort("gemini-4-carbon", "high")).toBe(true);
    expect(antigravitySupportsEffort("gemini-4-carbon", "xhigh")).toBe(false);
    expect(antigravitySupportsEffort("gemini-4-neon", "xhigh")).toBe(true);
    expect(antigravitySupportsEffort("gemini-4-neon", "max")).toBe(false);
  });
});

describe("TopBar Effort pill under Antigravity", () => {
  it("keeps Effort enabled for Orchestrator (Carbon) and disables XHigh and Max", () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({ configured: false }) })) as unknown as typeof fetch;
    render(
      <ThemeProvider>
        <PartialTopBar
          harness="antigravity"
          model="gemini-pro-orchestrator"
          setModel={vi.fn()}
          permissionMode="bypassPermissions"
          setPermissionMode={vi.fn()}
          effort="low"
          setEffort={vi.fn()}
          fast={false}
          setFast={vi.fn()}
          sidebarOpen={false}
          setSidebarOpen={vi.fn()}
        />
      </ThemeProvider>,
    );
    const effortBtn = screen.getByRole("button", { name: /effort:/i });
    expect(effortBtn).not.toBeDisabled();
    fireEvent.click(effortBtn);
    expect(screen.getByRole("option", { name: "Low" })).not.toBeDisabled();
    expect(screen.getByRole("option", { name: "Medium" })).not.toBeDisabled();
    expect(screen.getByRole("option", { name: "High" })).not.toBeDisabled();
    expect(screen.getByRole("option", { name: "XHigh" })).toBeDisabled();
    expect(screen.getByRole("option", { name: "Max" })).toBeDisabled();
  });

  it("keeps Effort enabled for Orchestrator (Neon), allowing XHigh and disabling Max", () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({ configured: false }) })) as unknown as typeof fetch;
    render(
      <ThemeProvider>
        <PartialTopBar
          harness="antigravity"
          model="gemini-pro-orchestrator-neon"
          setModel={vi.fn()}
          permissionMode="bypassPermissions"
          setPermissionMode={vi.fn()}
          effort="low"
          setEffort={vi.fn()}
          fast={false}
          setFast={vi.fn()}
          sidebarOpen={false}
          setSidebarOpen={vi.fn()}
        />
      </ThemeProvider>,
    );
    const effortBtn = screen.getByRole("button", { name: /effort:/i });
    expect(effortBtn).not.toBeDisabled();
    fireEvent.click(effortBtn);
    expect(screen.getByRole("option", { name: "XHigh" })).not.toBeDisabled();
    expect(screen.getByRole("option", { name: "Max" })).toBeDisabled();
  });

  it("disables XHigh and Max inside the Effort listbox for Gemini Carbon", () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({ configured: false }) })) as unknown as typeof fetch;
    render(
      <ThemeProvider>
        <PartialTopBar
          harness="antigravity"
          model="gemini-4-carbon"
          setModel={vi.fn()}
          permissionMode="default"
          setPermissionMode={vi.fn()}
          effort="low"
          setEffort={vi.fn()}
          fast={false}
          setFast={vi.fn()}
          sidebarOpen={false}
          setSidebarOpen={vi.fn()}
        />
      </ThemeProvider>,
    );
    const effortBtn = screen.getByRole("button", { name: /effort:/i });
    expect(effortBtn).not.toBeDisabled();
    fireEvent.click(effortBtn);
    expect(screen.getByRole("option", { name: "High" })).not.toBeDisabled();
    expect(screen.getByRole("option", { name: "XHigh" })).toBeDisabled();
    expect(screen.getByRole("option", { name: "Max" })).toBeDisabled();
  });
});

describe("Antigravity vendor icon", () => {
  it("maps to the google mark", () => {
    expect(vendorOf("antigravity")).toBe("google");
    render(<VendorIcon vendor="google" />);
    expect(screen.getByTestId("vendor-google")).toBeInTheDocument();
  });
});

describe("UsageLimitsPill under Antigravity", () => {
  it("fetches /api/antigravity/usage and renders Gemini 5-hour and weekly quota bars", async () => {
    const fetchMock = vi.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        available: true,
        limits: [
          { kind: "gemini-5h", label: "Gemini (5-hour)", percent: 14.2, severity: "normal", resets_at: "2026-12-28T18:01:59Z" },
          { kind: "gemini-weekly", label: "Gemini (weekly)", percent: 81.7, severity: "warning", resets_at: "2027-01-02T03:59:28Z" },
        ],
      }),
    }));
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    render(<UsageLimitsPill open session={{ harness: "antigravity", terminalId: "t1" }} />);
    expect(await screen.findAllByText("82%")).toHaveLength(2);
    expect(screen.getByText("Gemini (5-hour)")).toBeInTheDocument();
    expect(screen.getByText("Gemini (weekly)")).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Antigravity subscription limits" })).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledWith(expect.stringMatching(/^\/api\/antigravity\/usage/));
  });
});

describe("NewSessionDialog", () => {
  it("offers Antigravity and confirms with its default model", async () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({}) })) as unknown as typeof fetch;
    const onConfirm = vi.fn();
    render(<NewSessionDialog recentLocations={["C:\\Code\\web"]} savedLocations={[]} onConfirm={onConfirm} onCancel={vi.fn()} />);
    await waitFor(() => expect(screen.getByRole("listbox")).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Harness" }));
    fireEvent.click(screen.getByRole("button", { name: "Antigravity" }));
    fireEvent.click(screen.getByRole("button", { name: "Create session" }));
    expect(onConfirm.mock.calls[0][3]).toMatchObject({ harness: "antigravity", model: "antigravity-default" });
  });

  it("keeps Effort enabled when an Antigravity Orchestrator preset is chosen", async () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({}) })) as unknown as typeof fetch;
    render(<NewSessionDialog recentLocations={["C:\\Code\\web"]} savedLocations={[]} onConfirm={vi.fn()} onCancel={vi.fn()} />);
    await waitFor(() => expect(screen.getByRole("listbox")).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Harness" }));
    fireEvent.click(screen.getByRole("button", { name: "Antigravity" }));
    fireEvent.click(screen.getByRole("button", { name: "Model" }));
    fireEvent.click(screen.getByRole("button", { name: "Orchestrator (Carbon)" }));
    const effortSelect = screen.getByRole("button", { name: "Effort" });
    expect(effortSelect).not.toHaveAttribute("aria-disabled", "true");
  });
});
