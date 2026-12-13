/** A paired machine's sessions group under its saved folders, like local ones. */
import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, within, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";
import Sidebar, { type SidebarPeer } from "../components/Sidebar.tsx";

const base = {
  activeIds: [], onSelect: vi.fn(), onNew: vi.fn(), onNewAt: vi.fn(), onDelete: vi.fn(),
  open: true, savedLocations: [], onAddLocations: vi.fn(),
  onRemoveLocation: vi.fn(), onToggleLocationBypass: vi.fn(), sessions: [],
};
const row = (id: string, dir: string) => ({ id, name: `s-${id}`, working_dir: dir, alive: true, activity_state: "idle" });
const peer = { id: "p1", label: "Desk PC", status: { reachable: true, authorized: true, reason: null },
  sessions: [row("a1", "D:\\Work\\A\\"), row("c1", "d:/work/c")] } as unknown as SidebarPeer;

const mockWorkdirs = (ok: boolean) => {
  globalThis.fetch = vi.fn(async (url: string) => (ok && url === "/api/peers/p1/workdirs"
    ? { ok: true, status: 200, json: async () => ({ workdirs: [
        { path: "D:\\work\\a", name: "Alpha", source: "saved" },
        { path: "D:\\work\\b", name: null, source: "saved" },
        { path: "D:\\work\\x", name: null, source: "session" },
      ] }) }
    : { ok: false, status: 404, json: async () => ({}) })) as unknown as typeof fetch;
};

beforeEach(() => mockWorkdirs(true));

describe("peer folders", () => {
  it("nests sessions under saved folders, shows empty ones, groups unsaved folders", async () => {
    const onNewPeerSession = vi.fn();
    render(<Sidebar {...base} peers={[peer]} onNewPeerSession={onNewPeerSession} />);
    await waitFor(() => expect(screen.getAllByTestId("peer-folder")).toHaveLength(3));
    const [a, b, c] = screen.getAllByTestId("peer-folder");
    expect(a).toHaveTextContent("Alpha");
    expect(within(a).getAllByTestId("peer-session-row")).toHaveLength(1);
    expect(b).toHaveTextContent("b");
    expect(within(b).queryAllByTestId("peer-session-row")).toHaveLength(0);
    expect(c).toHaveTextContent("c");
    expect(within(c).getAllByTestId("peer-session-row")).toHaveLength(1);
    expect(screen.queryByText("x")).toBeNull(); // source "session" is not a saved folder
    fireEvent.click(within(b).getByTestId("peer-folder-new"));
    expect(onNewPeerSession).toHaveBeenCalledWith("p1", "D:\\work\\b");
  });

  it("falls back to the flat list when workdirs fails", async () => {
    mockWorkdirs(false);
    render(<Sidebar {...base} peers={[peer]} />);
    await waitFor(() => expect(globalThis.fetch).toHaveBeenCalled());
    expect(screen.getAllByTestId("peer-session-row")).toHaveLength(2);
    expect(screen.queryByTestId("peer-folder")).toBeNull();
  });
});
