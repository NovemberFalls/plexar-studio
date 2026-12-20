import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";
import NewSessionDialog from "./NewSessionDialog";

let puts: { url: string; body: any }[];
beforeEach(() => {
  puts = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
    if (init?.method === "PUT") puts.push({ url, body: JSON.parse(String(init.body)) });
    const data = url === "/api/profiles"
      ? { profiles: [{ id: "codex-fast", name: "Codex fast", harness: "codex", model: "gpt-x", effort: "low", permission: "plan", bypass: true }] }
      : {};
    return { ok: true, status: 200, json: async () => data } as Response;
  }));
});
afterEach(() => vi.unstubAllGlobals());

describe("NewSessionDialog profiles", () => {
  it("picking a profile fills the fields and they reach onConfirm", async () => {
    const onConfirm = vi.fn();
    render(<NewSessionDialog onConfirm={onConfirm} onCancel={vi.fn()} defaultModel="claude-opus-5" />);
    fireEvent.click(await screen.findByLabelText("Profile"));
    fireEvent.click(screen.getByRole("button", { name: "Codex fast" }));
    fireEvent.click(screen.getByRole("button", { name: "Create session" }));
    expect(onConfirm.mock.calls[0][2]).toBe(true);
    expect(onConfirm.mock.calls[0][3]).toEqual(expect.objectContaining({ harness: "codex", model: "gpt-x", effort: "low", permissionMode: "plan" }));
  });

  it("Save as profile PUTs the current selection under a slug id", async () => {
    render(<NewSessionDialog onConfirm={vi.fn()} onCancel={vi.fn()} defaultModel="claude-opus-5" defaultHarness="claude-code" />);
    fireEvent.click(screen.getByTestId("save-profile"));
    fireEvent.change(screen.getByTestId("save-profile-name"), { target: { value: "My Opus" } });
    fireEvent.click(screen.getByTestId("save-profile-confirm"));
    await waitFor(() => expect(puts.length).toBe(1));
    expect(puts[0].url).toBe("/api/profiles/my-opus");
    expect(puts[0].body).toMatchObject({ name: "My Opus", harness: "claude-code", model: "claude-opus-5", provider: "anthropic" });
  });
});
