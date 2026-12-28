import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";

import {
  ANTIGRAVITY_MODEL_GROUPS,
  HARNESSES,
  OPENROUTER_GROUP,
  defaultModelForHarness,
  findModelEntry,
  getModelHarness,
  groupsForHarness,
  reconcileModelForHarness,
} from "../modelCatalog.ts";
import { VendorIcon, vendorOf } from "../components/VendorIcon.tsx";
import UsageLimitsPill from "../components/UsageLimitsPill.tsx";
import NewSessionDialog from "../components/NewSessionDialog";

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
});

describe("Antigravity vendor icon", () => {
  it("maps to the google mark", () => {
    expect(vendorOf("antigravity")).toBe("google");
    render(<VendorIcon vendor="google" />);
    expect(screen.getByTestId("vendor-google")).toBeInTheDocument();
  });
});

describe("UsageLimitsPill under Antigravity", () => {
  it("makes no fetch and says it cannot read the limits", async () => {
    const fetchMock = vi.fn();
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    render(<UsageLimitsPill open session={{ harness: "antigravity", terminalId: "t1" }} />);
    expect(await screen.findByText("Studio cannot read Antigravity limits. Run /usage in the session.")).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Antigravity subscription limits" })).toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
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
});
