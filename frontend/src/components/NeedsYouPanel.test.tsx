import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, cleanup } from "@testing-library/react";
import NeedsYouPanel from "./NeedsYouPanel";

const base = { machine: "box", since: "2026-12-19T00:00:00Z", action_hint: "hint" };
const items = [
  { ...base, id: "approval:a1", kind: "approval", session_id: "s1", session_title: "impl", summary: "impl wants to take over world", approval_id: "a1" },
  { ...base, id: "session:s1", kind: "question", session_id: "s1", session_title: "impl", summary: "Which db?" },
  { ...base, id: "mail:m1", kind: "mail", session_id: "s2", session_title: "lead", summary: "Bridge is waiting" },
];

afterEach(cleanup);

describe("NeedsYouPanel", () => {
  it("groups by session, focuses a session and approves through the existing route", async () => {
    const calls: [string, RequestInit | undefined][] = [];
    vi.stubGlobal("fetch", vi.fn(async (u: string, init?: RequestInit) => {
      calls.push([u, init]);
      return { ok: true, json: async () => ({ items }) };
    }));
    const onFocus = vi.fn();
    render(<NeedsYouPanel onFocusSession={onFocus} />);
    await screen.findByText("Which db?");
    expect(screen.getAllByText("Go to session")).toHaveLength(2);
    fireEvent.click(screen.getByTestId("needs-you-go-s2"));
    expect(onFocus).toHaveBeenCalledWith("s2");
    fireEvent.click(screen.getByTestId("needs-you-approve-approval:a1"));
    await waitFor(() => expect(calls.some(([u]) => u === "/api/agent-approvals/a1")).toBe(true));
    const post = calls.find(([u]) => u === "/api/agent-approvals/a1")![1]!;
    expect(JSON.parse(post.body as string)).toEqual({ approve: true });
    expect(screen.queryByTestId("needs-you-approve-session:s1")).toBeNull();
  });

  it("says so when nothing waits", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, json: async () => ({ items: [] }) })));
    render(<NeedsYouPanel onFocusSession={vi.fn()} />);
    await screen.findByText("Nothing is waiting on you.");
  });
});
