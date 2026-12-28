import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import RunLogView from "./RunLogView";

const run = {
  id: "claude:a1",
  kind: "claude_agent",
  parent_title: "main",
  description: "fix parser",
  status: "done",
  model: "opus",
  ended: "2026-12-01T10:00:00Z",
  result_preview: "all fixed",
  transcript_path: "C:/t/a1.jsonl",
};

function mockFetch() {
  const f = vi.fn(async (url: string) => ({
    ok: true,
    json: async () => (url.startsWith("/api/runlog/settings") ? { retention_days: 30 } : { runs: [run] }),
  }));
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
    await waitFor(() =>
      expect(f).toHaveBeenCalledWith("/api/runlog/settings", { method: "PUT", body: JSON.stringify({ retention_days: 0 }) }),
    );
  });

  it("mounts the live status deck inside RunLogView", async () => {
    mockFetch();
    render(<RunLogView />);
    expect(await screen.findByTestId("live-chime-toggle")).toBeTruthy();
  });

  it("appends &kind=... when a kind filter chip is selected", async () => {
    const f = mockFetch();
    render(<RunLogView />);
    fireEvent.click(screen.getByTestId("runlog-kind-codex_exec"));
    await waitFor(() => expect(f).toHaveBeenCalledWith("/api/runlog?q=&kind=codex_exec"));
  });

  it("does not show an error alert when pictures or roadmap requests fail or return empty", async () => {
    const f = vi.fn(async (url: string) => {
      if (url.startsWith("/api/runlog/pictures") || url.startsWith("/api/runlog/roadmap")) {
        throw new Error("unavailable");
      }
      return {
        ok: true,
        json: async () => (url.startsWith("/api/runlog/settings") ? { retention_days: 30 } : { runs: [run] }),
      };
    });
    vi.stubGlobal("fetch", f);
    render(
      <RunLogView
        sessions={[{ id: 1, name: "main", terminalId: "t1", workdir: "C:/repo", status: "running" }]}
      />,
    );
    await screen.findByTestId("runlog-row");
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
