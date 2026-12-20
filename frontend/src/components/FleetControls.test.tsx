import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import FleetControls from "./FleetControls";

const fleet = {
  live: 2, busy: 1, idle: 1, waiting: 0,
  sessions: [{ id: "a", name: "alpha", harness: "claude-code", state: "busy" }, { id: "b", name: "beta", harness: "codex", state: "idle" }],
};

function mockFetch() {
  const f = vi.fn(async (_u: string, _i?: RequestInit) => ({ ok: true, status: 200, json: async () => fleet }) as Response);
  vi.stubGlobal("fetch", f);
  return f;
}
afterEach(() => vi.unstubAllGlobals());

describe("FleetControls", () => {
  it("shows counts and interrupts busy", async () => {
    const f = mockFetch();
    render(<FleetControls pollMs={60000} />);
    await waitFor(() => expect(screen.getByTestId("fleet-counts").textContent).toContain("2 live · 1 busy"));
    fireEvent.click(screen.getByTestId("fleet-interrupt"));
    await waitFor(() => expect(f).toHaveBeenCalledWith("/api/fleet/interrupt", expect.objectContaining({ body: JSON.stringify({ scope: "busy" }) })));
  });

  it("End all needs a second step that lists sessions", async () => {
    const f = mockFetch();
    render(<FleetControls pollMs={60000} />);
    await waitFor(() => screen.getByTestId("fleet-end"));
    fireEvent.click(screen.getByTestId("fleet-end"));
    expect(screen.getByTestId("fleet-confirm").textContent).toContain("alpha");
    expect(f.mock.calls.some((c) => c[0] === "/api/fleet/end")).toBe(false);
    fireEvent.click(screen.getByTestId("fleet-end-confirm"));
    await waitFor(() => expect(f).toHaveBeenCalledWith("/api/fleet/end", expect.objectContaining({ body: JSON.stringify({ scope: "all", confirm: true }) })));
  });
});
