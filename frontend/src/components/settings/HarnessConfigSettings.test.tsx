import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import HarnessConfigSettings from "./HarnessConfigSettings";

const cfg = {
  claude: { mcp_servers: { s: { command: "npx", args: ["a"], env: { K: "•••" } } }, permissions: { allow: ["Read"] }, hooks: {}, skills: [{ name: "foo", description: "Does foo" }] },
  codex: { mcp_servers: {}, skills: [] },
};

let calls: { method: string; url: string; body: unknown }[];
beforeEach(() => {
  calls = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
    calls.push({ method: init?.method ?? "GET", url, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    return { ok: true, json: async () => (url === "/api/harness-config" ? cfg : { ok: true, skipped: [] }) } as Response;
  }));
});
afterEach(() => vi.unstubAllGlobals());

describe("HarnessConfigSettings", () => {
  it("lists servers, permissions and skills, masked env stays masked on save", async () => {
    render(<HarnessConfigSettings />);
    await screen.findByTestId("mcp-row-s");
    expect(screen.getByText("Does foo")).toBeTruthy();
    expect((screen.getByTestId("perm-allow") as HTMLTextAreaElement).value).toBe("Read");
    fireEvent.click(screen.getByTestId("mcp-edit-s"));
    expect((screen.getByTestId("mcp-env") as HTMLTextAreaElement).value).toBe("K=•••");
    fireEvent.click(screen.getByTestId("mcp-save"));
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true));
    expect(calls.find((c) => c.method === "PUT")!.body).toEqual({ harness: "claude", name: "s", server: { command: "npx", args: ["a"], env: { K: "•••" } } });
  });

  it("copies to Codex and switches tabs", async () => {
    render(<HarnessConfigSettings />);
    fireEvent.click(await screen.findByTestId("mcp-copy-s"));
    await waitFor(() => expect(calls.some((c) => c.url.endsWith("/sync"))).toBe(true));
    expect(calls.find((c) => c.url.endsWith("/sync"))!.body).toEqual({ from: "claude", to: "codex", names: ["s"] });
    fireEvent.click(screen.getByTestId("tab-codex"));
    expect(screen.queryByTestId("perm-allow")).toBeNull();
  });
});

describe("maskSecrets", () => {
  it("hides tokens by flag, by --k=v, in URL queries and long opaque args", async () => {
    const { maskSecrets } = await import("./HarnessConfigSettings");
    expect(maskSecrets(["npx", "srv", "--token", "abc", "--api-key=xyz", "--port", "3000"])).toBe("npx srv --token ••• --api-key=••• --port 3000");
    expect(maskSecrets(["https://u:p@h.io/mcp?key=s3cret&x=1"])).toBe("https://•••@h.io/mcp?key=•••&x=•••");
    expect(maskSecrets(["ghp_abcdefghijklmnopqrstuvwx12"])).toBe("•••");
    expect(maskSecrets(["C:/tools/server.js"])).toBe("C:/tools/server.js");
  });
});
