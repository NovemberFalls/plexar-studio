import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import RunLogView from "./RunLogView";

const run = { id: "claude:a1", kind: "claude_agent", parent_title: "main", description: "fix parser", status: "done", model: "opus", ended: "2026-12-01T10:00:00Z", result_preview: "all fixed", transcript_path: "C:/t/a1.jsonl" };

function mockFetch() {
  const f = vi.fn(async (url: string) => ({ ok: true, json: async () => (url.startsWith("/api/runlog/settings") ? { retention_days: 30 } : { runs: [run] }) }));
  vi.stubGlobal("fetch", f);
  return f;
}

afterEach(() => vi.unstubAllGlobals());

describe("RunLogView", () => {
  it("lists runs and opens details with result and transcript path", async () => {
    mockFetch();
    render(<RunLogView />);
    fireEvent.click(await screen.findByTestId("runlog-row"));
    expect(screen.getByTestId("runlog-result").textContent).toBe("all fixed");
    expect(screen.getByTestId("runlog-transcript").textContent).toContain("C:/t/a1.jsonl");
  });

  it("searches by query and saves retention days", async () => {
    const f = mockFetch();
    render(<RunLogView />);
    fireEvent.change(screen.getByTestId("runlog-search"), { target: { value: "pars" } });
    await waitFor(() => expect(f).toHaveBeenCalledWith("/api/runlog?q=pars"));
    await waitFor(() => expect((screen.getByTestId("runlog-retention") as HTMLInputElement).value).toBe("30"));
    fireEvent.change(screen.getByTestId("runlog-retention"), { target: { value: "0" } });
    fireEvent.blur(screen.getByTestId("runlog-retention"));
    await waitFor(() => expect(f).toHaveBeenCalledWith("/api/runlog/settings", { method: "PUT", body: JSON.stringify({ retention_days: 0 }) }));
  });
});
