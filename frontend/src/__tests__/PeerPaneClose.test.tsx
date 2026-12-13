/**
 * Closing the pane of a session that runs on another machine only hides it
 * here: no DELETE goes to that machine. Ending it stays the sidebar's explicit
 * "End?" action. (Owner found a pane close ended the real session there.)
 */
import React, { forwardRef, useImperativeHandle } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";

vi.mock("../components/TerminalPane", () => ({
  default: forwardRef(function TerminalFixture({ session, onClose }: { session: Record<string, string>; onClose?: () => void }, ref) {
    useImperativeHandle(ref, () => ({ focus() {}, fit() {} }), []);
    return <div data-testid={`pane-${session.name}`}><button aria-label="Close session" onClick={onClose}>x</button></div>;
  }),
}));
vi.mock("../hooks/useTheme", () => ({ useTheme: () => ({ theme: { accent: "#4ea1e8" } }) }));
import App from "../App.tsx";

let deletes: string[];
beforeEach(() => {
  deletes = [];
  localStorage.clear();
  localStorage.setItem("cockpit-onboarding-suppressed", "true");
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} unobserve() {} });
  vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener() {}, removeEventListener() {} }));
  vi.stubGlobal("WebSocket", class { static OPEN = 1; readyState = 1; close() {} send() {} addEventListener() {} removeEventListener() {} });
  HTMLElement.prototype.scrollIntoView = vi.fn();
  vi.stubGlobal("fetch", vi.fn(async (url: string, options?: RequestInit) => {
    if (options?.method === "DELETE") deletes.push(String(url));
    let body: unknown = { ok: true };
    if (url === "/api/terminals") body = { terminals: [] };
    else if (url === "/api/peers") body = { peers: [{ id: "p1", label: "Laptop" }] };
    else if (url === "/api/peers/p1/status") body = { reachable: true, authorized: true, reason: null };
    else if (url === "/api/peers/p1/sessions") body = { sessions: [{ id: "r1", name: "remote-one", harness: "claude-code", alive: true, activity_state: "idle" }] };
    return { ok: true, status: 200, json: async () => body, text: async () => JSON.stringify(body) };
  }));
});
afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.unstubAllGlobals(); localStorage.clear(); });

it("closing a remote session's pane hides it without ending it on that machine", async () => {
  render(<App />);
  fireEvent.click(await screen.findByText("remote-one"));
  const pane = await screen.findByTestId("pane-remote-one");
  fireEvent.click(pane.querySelector('[aria-label="Close session"]')!);
  await waitFor(() => expect(screen.queryByTestId("pane-remote-one")).not.toBeInTheDocument());
  expect(deletes.filter((u) => u.startsWith("/api/peers/"))).toEqual([]);
  expect(screen.getByText("remote-one")).toBeInTheDocument(); // still listed: reopen any time
});
