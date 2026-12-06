/** Visual-QA closure: Shell harness in the dialog, Settings subtitle, drawer rule, Welcome dismissal. */
import React from "react";
import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import "@testing-library/jest-dom";
import NewSessionDialog from "../components/NewSessionDialog";
import Sidebar from "../components/Sidebar.tsx";
import { DRAWER_HIDDEN_SECTIONS } from "../App";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const sidebarProps = {
  sessions: [], activeIds: [], onSelect: vi.fn(), onNew: vi.fn(), onNewAt: vi.fn(), onDelete: vi.fn(),
  open: true, savedLocations: [], onAddLocations: vi.fn(), onRemoveLocation: vi.fn(), onToggleLocationBypass: vi.fn(),
};

describe("NewSessionDialog Shell harness", () => {
  it("offers Shell, hides model/permission/effort, and submits harness shell", () => {
    globalThis.fetch = vi.fn(async () => ({ ok: true, status: 200, json: async () => ({}) })) as unknown as typeof fetch;
    const onConfirm = vi.fn();
    render(<NewSessionDialog onConfirm={onConfirm} onCancel={vi.fn()} defaultModel="sonnet" />);
    expect(screen.getByLabelText("Model")).toBeInTheDocument();
    fireEvent.click(screen.getByLabelText("Harness"));
    fireEvent.click(screen.getByRole("button", { name: "Shell" }));
    expect(screen.queryByLabelText("Model")).toBeNull();
    expect(screen.queryByLabelText("Permission")).toBeNull();
    expect(screen.queryByLabelText("Effort")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Create session" }));
    expect(onConfirm.mock.calls[0][3]).toEqual(expect.objectContaining({ harness: "shell" }));
  });
});

describe("Settings theme subtitle", () => {
  it("no longer promises a light variant", () => {
    const src = readFileSync(resolve(__dirname, "../components/settings/SettingsView.tsx"), "utf8");
    expect(src).not.toMatch(/dark\/light variant/);
    expect(src).toContain("Palette and the activity glow intensity.");
  });
});

describe("Projects drawer rule", () => {
  it("hides on chat and settings only", () => {
    expect(DRAWER_HIDDEN_SECTIONS).toEqual(["chat", "settings"]);
  });
});

describe("Welcome card", () => {
  it("shows with no sessions, and stays hidden once onboarding was dismissed", () => {
    const { unmount } = render(<Sidebar {...sidebarProps} />);
    expect(screen.getByText("Welcome to Plexar Studio")).toBeInTheDocument();
    unmount();
    render(<Sidebar {...sidebarProps} welcomeDismissed />);
    expect(screen.queryByText("Welcome to Plexar Studio")).toBeNull();
  });
});
