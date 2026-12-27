import { describe, it, expect, vi, afterEach } from "vitest";
import { renderHook } from "@testing-library/react";
import { useWorkspaceShortcuts } from "../../shortcuts/useWorkspaceShortcuts";

function makeParams(overrides: Record<string, unknown> = {}) {
  return {
    activeIds: ["a", "b", null, "d"],
    layout: 4,
    pageStart: 0,
    scrollMode: false,
    gridPageCount: 3,
    paneRefs: {
      current: [
        { focus: vi.fn() },
        { focus: vi.fn() },
        null,
        { focus: vi.fn() },
      ],
    },
    onNewSession: vi.fn(),
    onToggleSidebar: vi.fn(),
    onOpenPalette: vi.fn(),
    onSetLayout: vi.fn(),
    setPage: vi.fn(),
    zoomIn: vi.fn(),
    zoomOut: vi.fn(),
    zoomReset: vi.fn(),
    ...overrides,
  };
}

describe("useWorkspaceShortcuts", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("Ctrl+Shift+! calls onSetLayout(1) and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "!", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onSetLayout).toHaveBeenCalledWith(1);
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+@ calls onSetLayout(2) and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "@", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onSetLayout).toHaveBeenCalledWith(2);
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+* calls onSetLayout(8) and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "*", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onSetLayout).toHaveBeenCalledWith(8);
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+K calls onOpenPalette and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onOpenPalette).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+N calls onNewSession and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "N", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onNewSession).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+B calls onToggleSidebar and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "B", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onToggleSidebar).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+E calls onToggleSidebar and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "E", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.onToggleSidebar).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+= calls zoomIn and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "=", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomIn).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl++ calls zoomIn and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "+", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomIn).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+- calls zoomOut and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "-", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomOut).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+0 calls zoomReset and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "0", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomReset).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+Shift+PageDown calls setPage with clamped updater when scrollMode is false", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "PageDown", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.setPage).toHaveBeenCalledWith(expect.any(Function));
    const updater = (params.setPage as ReturnType<typeof vi.fn>).mock.calls[0][0] as (prev: number) => number;
    expect(updater(0)).toBe(1);
    expect(updater(2)).toBe(2);
  });

  it("Ctrl+Shift+PageUp calls setPage with clamped updater when scrollMode is false", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "PageUp", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.setPage).toHaveBeenCalledWith(expect.any(Function));
    const updater = (params.setPage as ReturnType<typeof vi.fn>).mock.calls[0][0] as (prev: number) => number;
    expect(updater(0)).toBe(0);
  });

  it("Ctrl+Shift+PageDown does NOT call setPage when scrollMode is true", () => {
    const params = makeParams({ scrollMode: true });
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "PageDown", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    expect(params.setPage).not.toHaveBeenCalled();
  });

  it("Ctrl+1 focuses paneRefs.current[0] and prevents default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "1", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect((params.paneRefs.current[0] as { focus: ReturnType<typeof vi.fn> }).focus).toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it("Ctrl+3 does NOT focus (slot is null) and does NOT prevent default", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new KeyboardEvent("keydown", { key: "3", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
  });

  it("Ctrl+Wheel deltaY<0 calls zoomIn", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new WheelEvent("wheel", { deltaY: -100, ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomIn).toHaveBeenCalled();
  });

  it("Ctrl+Wheel deltaY>0 calls zoomOut", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new WheelEvent("wheel", { deltaY: 100, ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomOut).toHaveBeenCalled();
  });

  it("non-Ctrl wheel does not call zoomIn or zoomOut", () => {
    const params = makeParams();
    renderHook(() => useWorkspaceShortcuts(params));
    const event = new WheelEvent("wheel", { deltaY: -100, ctrlKey: false, bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(params.zoomIn).not.toHaveBeenCalled();
    expect(params.zoomOut).not.toHaveBeenCalled();
  });

  it("after unmount, Ctrl+K and Ctrl+Wheel call no callbacks", () => {
    const params = makeParams();
    const { unmount } = renderHook(() => useWorkspaceShortcuts(params));
    unmount();
    const keyEvent = new KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(keyEvent);
    const wheelEvent = new WheelEvent("wheel", { deltaY: -100, ctrlKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(wheelEvent);
    expect(params.onOpenPalette).not.toHaveBeenCalled();
    expect(params.zoomIn).not.toHaveBeenCalled();
    expect(params.zoomOut).not.toHaveBeenCalled();
  });
});