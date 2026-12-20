import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import CliHealthCard from "./CliHealthCard";

const rows = [
  { harness: "claude-code", installed: true, path: "/bin/claude", version: "1.0.0", latest: "1.1.0", signed_in: true, update_command: "npm i -g @anthropic-ai/claude-code" },
  { harness: "cursor-agent", installed: false, path: null, version: null, latest: null, signed_in: null, update_command: "cursor-agent update" },
];

afterEach(() => vi.unstubAllGlobals());

describe("CliHealthCard", () => {
  it("shows versions and only updates after confirm", async () => {
    const f = vi.fn(async (url: string, init?: RequestInit) =>
      init?.method === "POST"
        ? { ok: true, json: async () => ({ exit_code: 0, output: "done" }) }
        : { ok: true, json: async () => ({ harnesses: rows }) });
    vi.stubGlobal("fetch", f);
    render(<CliHealthCard />);
    await screen.findByTestId("cli-row-claude-code");
    expect(screen.getByText("1.1.0")).toBeTruthy();
    expect(screen.getByText("not installed")).toBeTruthy();
    expect(screen.queryByTestId("cli-update-cursor-agent")).toBeNull();
    fireEvent.click(screen.getByTestId("cli-update-claude-code"));
    expect(f.mock.calls.some((c) => c[1]?.method === "POST")).toBe(false);
    fireEvent.click(screen.getByTestId("cli-confirm-claude-code"));
    await waitFor(() => expect(screen.getByTestId("cli-result-claude-code").textContent).toContain("done"));
    expect(f).toHaveBeenCalledWith("/api/cli-health/claude-code/update", { method: "POST" });
  });

  it("renders an inline error when the read fails", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => ({ ok: false, status: 500, json: async () => ({}) })));
    render(<CliHealthCard />);
    expect((await screen.findByTestId("cli-health-error")).textContent).toContain("500");
  });
});
