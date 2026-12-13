/** Tests for the "Plexar account" card (Settings > Remote). fetch is mocked. */
import React from "react";
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";

import AccountCard from "../components/settings/AccountCard.tsx";
import AccountRequestPrompt from "../components/AccountRequestPrompt.tsx";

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
  const setField = vi.fn();
  render(<AccountCard get={get as never} setField={setField} />);
  return Object.assign(calls, { setField });
}

afterEach(() => vi.unstubAllGlobals());

describe("Plexar account card", () => {
  it("off: two sign-in buttons, no checkbox, no call", async () => {
    const calls = setup({ enabled: false });
    expect(screen.getByText("Plexar account")).toBeInTheDocument();
    expect(screen.getByTestId("account-signin")).toBeInTheDocument();
    expect(screen.getByTestId("account-signin-github")).toBeInTheDocument();
    expect(screen.queryByRole("switch")).toBeNull();
    expect(calls).toHaveLength(0);
  });

  it("one click turns the account on (saved at once) and starts sign-in", async () => {
    const calls = setup({ enabled: false });
    fireEvent.click(screen.getByTestId("account-signin-github"));
    await waitFor(() => expect(calls.some((c) => c.url === "/api/account/signin")).toBe(true));
    const put = calls.find((c) => c.url === "/api/settings");
    expect(put?.method).toBe("PUT");
    expect(JSON.parse(put!.body!)).toEqual({ remote: { account: { enabled: true } } });
    expect(calls.setField).toHaveBeenCalledWith("remote.account.enabled", true);
    expect(calls.findIndex((c) => c.url === "/api/settings")).toBeLessThan(calls.findIndex((c) => c.url === "/api/account/signin"));
  });

  it("shows progress while signing in", async () => {
    setup({ account: { status: "signing_in" } });
    expect(await screen.findByTestId("account-waiting-browser")).toHaveTextContent("Finish signing in in your browser");
  });

  it("sign out turns the account off", async () => {
    const calls = setup({ account: { status: "online", device_name: "Desk" } });
    fireEvent.click(await screen.findByTestId("account-signout"));
    await waitFor(() => {
      const put = calls.find((c) => c.url === "/api/settings");
      expect(JSON.parse(put!.body!)).toEqual({ remote: { account: { enabled: false } } });
    });
  });

  it("polls on its own", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const calls = setup({ account: { status: "online", device_name: "Desk" } });
      await screen.findByTestId("account-online");
      const n = calls.filter((c) => c.url === "/api/account/devices").length;
      await vi.advanceTimersByTimeAsync(3100);
      expect(calls.filter((c) => c.url === "/api/account/devices").length).toBeGreaterThan(n);
    } finally {
      vi.useRealTimers();
    }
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

describe("Global account prompt", () => {
  function prompt(requests: Record<string, unknown>) {
    const calls: { url: string; body?: string }[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string, init: RequestInit = {}) => {
        calls.push({ url, body: init.body as string | undefined });
        if (url === "/api/account") return ok({ status: "online" });
        if (url === "/api/account/requests") return ok(requests);
        return ok({ ok: true });
      }),
    );
    render(<AccountRequestPrompt />);
    return calls;
  }

  it("incoming request: alertdialog with Accept / Reject", async () => {
    const calls = prompt({ incoming: [{ request_id: "q1", from_name: "Laptop", state: "pending", code: "" }], outgoing: [] });
    expect(await screen.findByRole("alertdialog")).toHaveTextContent("Laptop wants to connect");
    fireEvent.click(screen.getByText("Accept"));
    await waitFor(() => expect(JSON.parse(calls.find((c) => c.url === "/api/account/requests/q1")!.body!)).toEqual({ accept: true }));
  });

  it("shows the code with Codes match / Cancel", async () => {
    const calls = prompt({ incoming: [], outgoing: [{ request_id: "q2", to_name: "Laptop", state: "accepted", code: "123456" }] });
    expect(await screen.findByTestId("account-prompt-code")).toHaveTextContent("123456");
    fireEvent.click(screen.getByText("Cancel"));
    await waitFor(() => expect(JSON.parse(calls.find((c) => c.url === "/api/account/requests/q2")!.body!)).toEqual({ confirm: false }));
  });

  it("renders nothing when signed out", async () => {
    vi.stubGlobal("fetch", vi.fn(() => ok({ status: "signed_out" })));
    render(<AccountRequestPrompt />);
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });
});
