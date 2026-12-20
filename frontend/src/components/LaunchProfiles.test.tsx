import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import LaunchProfiles from "./LaunchProfiles";

let calls: { method: string; url: string; body: any }[];
let profiles: any[];
beforeEach(() => {
  calls = [];
  profiles = [{ id: "fast", name: "Fast", harness: "codex", model: "m1", mcp_servers: ["fs"] }];
  vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    calls.push({ method, url, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    const data = url === "/api/profiles" ? { profiles }
      : url === "/api/harnesses" ? { harnesses: [{ id: "claude-code", label: "Claude Code" }, { id: "codex", label: "Codex" }] }
      : url === "/api/harness-config" ? { claude: { mcp_servers: { fs: {} } }, codex: { mcp_servers: {} } }
      : { ok: true };
    return { ok: true, json: async () => data } as Response;
  }));
});
afterEach(() => vi.unstubAllGlobals());

describe("LaunchProfiles", () => {
  it("lists profiles with their summary", async () => {
    render(<LaunchProfiles />);
    const row = await screen.findByTestId("profile-row-fast");
    expect(row.textContent).toContain("codex");
    expect(row.textContent).toContain("mcp: fs");
  });

  it("creates with a slug id, renames and deletes", async () => {
    render(<LaunchProfiles />);
    await screen.findByTestId("profile-row-fast");
    await screen.findByTestId("profile-mcp-fs");
    fireEvent.change(screen.getByTestId("profile-name"), { target: { value: "My Deep Work!" } });
    fireEvent.click(screen.getByTestId("profile-mcp-fs"));
    fireEvent.click(screen.getByTestId("profile-create"));
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true));
    const put = calls.find((c) => c.method === "PUT")!;
    expect(put.url).toBe("/api/profiles/my-deep-work");
    expect(put.body).toMatchObject({ name: "My Deep Work!", harness: "claude-code", mcp_servers: ["fs"] });

    fireEvent.click(screen.getByTestId("profile-rename-fast"));
    fireEvent.change(screen.getByTestId("profile-rename-input"), { target: { value: "Quick" } });
    fireEvent.click(screen.getByTestId("profile-rename-save"));
    await waitFor(() => expect(calls.filter((c) => c.method === "PUT").length).toBe(2));
    expect(calls.filter((c) => c.method === "PUT")[1].body).toMatchObject({ id: "fast", name: "Quick", harness: "codex" });

    fireEvent.click(screen.getByTestId("profile-delete-fast"));
    await waitFor(() => expect(calls.some((c) => c.method === "DELETE" && c.url === "/api/profiles/fast")).toBe(true));
  });
});
