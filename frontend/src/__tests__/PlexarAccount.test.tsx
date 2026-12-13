/** Tests for the "Plexar account" card (Settings > Remote). fetch is mocked. */
import React from "react";
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";

import AccountCard from "../components/settings/AccountCard.tsx";

const ok = (body: unknown) => Promise.resolve({ ok: true, json: () => Promise.resolve(body) });

function setup(opts: { enabled?: boolean; account?: Record<string, unknown>; requests?: Record<string, unknown> } = {}) {
  const { enabled = true, account = { status: "signed_out", device_name: "Desk" }, requests = { incoming: [], outgoing: [] } } = opts;
  const calls: { url: string; method: string; body?: string }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((url: string, init: RequestInit = {}) => {
      calls.push({ url, method: init.method || "GET", body: init.body as string | undefined });
      if (url === "/api/account") return ok({ enabled, error: null, ...account });
      if (url === "/api/account/devices")
        return ok({
          devices: [
            { device_id: "me", name: "Desk", kind: "computer", online: true, this_device: true, paired: false },
            { device_id: "lap", name: "Laptop", kind: "computer", online: true, this_device: false, paired: false },
          ],
        });
      if (url === "/api/account/requests") return ok(requests);
      if (url === "/api/account/signin") return ok({ login_url: "https://example.test/login" });
      return ok({ ok: true, request_id: "r1" });
    }),
  );
  const get = (p: string, f: unknown) => (p === "remote.account.enabled" ? enabled : f);
  render(<AccountCard get={get as never} setField={vi.fn()} />);
  return calls;
}

afterEach(() => vi.unstubAllGlobals());

describe("Plexar account card", () => {
  it("shows no sign-in and makes no call when the switch is off", async () => {
    const calls = setup({ enabled: false });
    expect(screen.getByText("Plexar account")).toBeInTheDocument();
    expect(screen.queryByTestId("account-signin")).toBeNull();
    expect(calls).toHaveLength(0);
  });

  it("signed out shows the button and calls signin", async () => {
    const calls = setup();
    fireEvent.click(await screen.findByTestId("account-signin"));
    await waitFor(() => expect(calls.some((c) => c.url === "/api/account/signin" && c.method === "POST")).toBe(true));
    await waitFor(() => expect(calls.some((c) => c.url === "/api/open-url" && c.body?.includes("example.test/login"))).toBe(true));
  });

  it("Sign in with GitHub posts provider github", async () => {
    const calls = setup();
    fireEvent.click(await screen.findByTestId("account-signin-github"));
    await waitFor(() => {
      const c = calls.find((x) => x.url === "/api/account/signin");
      expect(c?.method).toBe("POST");
      expect(JSON.parse(c!.body!)).toEqual({ provider: "github" });
    });
  });

  it("online lists devices and Connect posts the device id", async () => {
    const calls = setup({ account: { status: "online", device_name: "Desk" } });
    fireEvent.click(await screen.findByTestId("account-connect-lap"));
    await waitFor(() => {
      const c = calls.find((x) => x.url === "/api/account/connect");
      expect(c?.method).toBe("POST");
      expect(JSON.parse(c!.body!)).toEqual({ device_id: "lap" });
    });
  });

  it.each([
    ["accept", true],
    ["reject", false],
  ])("incoming request: %s posts accept=%s", async (kind, accept) => {
    const calls = setup({
      account: { status: "online", device_name: "Desk" },
      requests: { incoming: [{ request_id: "q1", from_device_id: "lap", from_name: "Laptop", state: "pending", code: "" }], outgoing: [] },
    });
    expect(await screen.findByText(/Laptop wants to connect\./)).not.toHaveTextContent(/\d{6}/);
    fireEvent.click(screen.getByTestId(`account-${kind}-q1`));
    await waitFor(() => {
      const c = calls.find((x) => x.url === "/api/account/requests/q1");
      expect(JSON.parse(c!.body!)).toEqual({ accept });
    });
  });

  // Finding 2: after Accept, each side compares the code and confirms (or cancels).
  it.each([
    ["incoming", "match", true],
    ["incoming", "cancel", false],
    ["outgoing", "match", true],
    ["outgoing", "cancel", false],
  ])("%s accepted request: %s posts confirm=%s", async (side, kind, yes) => {
    const req = { request_id: "q2", state: "accepted", code: "654321" };
    const calls = setup({
      account: { status: "online", device_name: "Desk" },
      requests:
        side === "incoming"
          ? { incoming: [{ ...req, from_device_id: "lap", from_name: "Laptop" }], outgoing: [] }
          : { incoming: [], outgoing: [{ ...req, to_device_id: "lap", to_name: "Laptop" }] },
    });
    expect(await screen.findByTestId("account-code-q2")).toHaveTextContent("Code 654321");
    fireEvent.click(screen.getByTestId(`account-${kind}-q2`));
    await waitFor(() => {
      const c = calls.find((x) => x.url === "/api/account/requests/q2");
      expect(JSON.parse(c!.body!)).toEqual({ confirm: yes });
    });
  });

  it("no Codes match button until the code is known", async () => {
    setup({
      account: { status: "online", device_name: "Desk" },
      requests: { incoming: [], outgoing: [{ request_id: "q3", to_device_id: "lap", to_name: "Laptop", state: "accepted", code: "" }] },
    });
    expect(await screen.findByTestId("account-code-q3")).toHaveTextContent("Working out a code");
    expect(screen.queryByTestId("account-match-q3")).toBeNull();
  });
});
