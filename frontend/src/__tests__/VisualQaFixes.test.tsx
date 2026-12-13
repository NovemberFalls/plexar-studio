import { describe, it, expect, afterEach, vi } from "vitest";
import { render, screen, cleanup, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom/vitest";
import RunDock from "../components/RunDock";
import KeysSettings from "../components/settings/KeysSettings";
import PricingSettings from "../components/settings/PricingSettings";

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("RunDock theming", () => {
  it("hides the unthemed frame behind a themed placeholder until it loads", () => {
    render(<RunDock base="http://127.0.0.1:8430" runId="r1" run={{ run_id: "r1", stage: "workers", task: "t" }} onClose={() => {}} />);
    const frame = screen.getByTitle("Orchestration run") as HTMLIFrameElement;
    expect(frame.style.opacity).toBe("0");
    expect(frame.style.colorScheme).toBe("dark");
    expect(screen.getByTestId("run-dock-loading").style.background).toBe("var(--cc-bg)");
    fireEvent.load(frame);
    expect(frame.style.opacity).toBe("1");
    expect(screen.queryByTestId("run-dock-loading")).toBeNull();
  });
});

describe("Pricing table scroll", () => {
  it("is a focusable, labelled horizontal scroller", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => ({
      ok: true, status: 200,
      json: async () => ({ models: [{ model: "m1", provider: "openrouter", source: "openrouter", input: 1, output: 2 }], last_read: null }),
    })));
    render(<PricingSettings {...({} as any)} />);
    const sc = await screen.findByTestId("pricing-scroller");
    expect(sc).toHaveAttribute("tabindex", "0");
    expect(sc.style.overflowX).toBe("auto");
  });
});

describe("Keys import", () => {
  it("posts import-keys and shows names, never values", async () => {
    const fetchMock = vi.fn(async (url: string, _opts?: RequestInit) => {
      if (String(url) === "/api/settings/import-keys") {
        return { ok: true, status: 200, json: async () => ({ ok: true, source_found: true, imported: ["openrouter", "cloudflare_tunnel"], skipped_existing: ["anthropic"] }) };
      }
      return { ok: true, status: 200, json: async () => ({ configured: false, source: null, masked: null }) };
    });
    vi.stubGlobal("fetch", fetchMock);
    render(<KeysSettings />);
    fireEvent.click(screen.getByTestId("import-keys-button"));
    await waitFor(() => expect(screen.getByTestId("import-keys-imported")).toHaveTextContent("OpenRouter, Cloudflare tunnel"));
    expect(screen.getByTestId("import-keys-skipped")).toHaveTextContent("Anthropic");
    const call = fetchMock.mock.calls.find((c) => String(c[0]) === "/api/settings/import-keys")!;
    expect((call[1] as RequestInit).method).toBe("POST");
  });

  it("reports when no source was found", async () => {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => String(url) === "/api/settings/import-keys"
      ? { ok: true, status: 200, json: async () => ({ ok: true, source_found: false, imported: [], skipped_existing: [], reason: "no data dir" }) }
      : { ok: true, status: 200, json: async () => ({ configured: false, source: null, masked: null }) }));
    render(<KeysSettings />);
    fireEvent.click(screen.getByTestId("import-keys-button"));
    await waitFor(() => expect(screen.getByTestId("import-keys-none")).toHaveTextContent("no data dir"));
  });
});
