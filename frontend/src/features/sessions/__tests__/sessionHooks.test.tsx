import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useState } from "react";
import { useSessionLocations, allocLocalId } from "../useSessionLocations";
import { useSessionCrud } from "../useSessionCrud";

describe("useSessionLocations", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
  });
  afterEach(() => { vi.restoreAllMocks(); });

  it("addLocations, toggleLocationBypass, removeLocation", () => {
    const { result } = renderHook(() => useSessionLocations({
      layout: 4, setLayout: vi.fn(), scrollMode: false, activeIds: [], toast: vi.fn(),
    }));
    act(() => { result.current.addLocations(["C:/Code/App"]); });
    expect(result.current.savedLocations).toHaveLength(1);
    act(() => { result.current.toggleLocationBypass("C:/Code/App"); });
    expect(result.current.getLocationBypass("C:/Code/App")).toBe(true);
    act(() => { result.current.addLocations(["c:\\code\\app\\"]); });
    expect(result.current.savedLocations).toHaveLength(1);
    expect(result.current.getLocationBypass("C:/Code/App")).toBe(true);
    act(() => { result.current.removeLocation("C:/Code/App"); });
    expect(result.current.savedLocations).toHaveLength(0);
  });

  it("paging: setPage, clamp on shrink, no spring-back", () => {
    const ids = Array.from({ length: 10 }, (_, i) => `s${i}`);
    const { result, rerender } = renderHook(({ aIds }) => useSessionLocations({
      layout: 4, setLayout: vi.fn(), scrollMode: false, activeIds: aIds, toast: vi.fn(),
    }), { initialProps: { aIds: ids } });
    expect(result.current.gridPageCount).toBe(3);
    act(() => { result.current.setPage(2); });
    expect(result.current.page).toBe(2);
    expect(result.current.pageStart).toBe(8);
    rerender({ aIds: ids.slice(0, 2) });
    expect(result.current.page).toBe(0);
    rerender({ aIds: ids });
    expect(result.current.page).toBe(0);
  });

  it("layout resize preserves slot position", () => {
    const ids = Array.from({ length: 10 }, (_, i) => `s${i}`);
    const { result, rerender } = renderHook(({ aIds, lay }) => useSessionLocations({
      layout: lay, setLayout: vi.fn(), scrollMode: false, activeIds: aIds, toast: vi.fn(),
    }), { initialProps: { aIds: ids, lay: 4 } });
    act(() => { result.current.setPage(2); });
    expect(result.current.page).toBe(2);
    // layout 4 -> 2: page 2 (slot 8) becomes page 4
    rerender({ aIds: ids, lay: 2 });
    expect(result.current.page).toBe(4);
  });

  it("allocLocalId returns strictly increasing numbers", () => {
    const a = allocLocalId();
    const b = allocLocalId();
    expect(b).toBeGreaterThan(a);
  });
});

describe("useSessionCrud", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
  });
  afterEach(() => { vi.restoreAllMocks(); });

  it("placeSession grid mode overwrites occupied slot and pads nulls", () => {
    const { result } = renderHook(() => {
      const [ids, setIds] = useState<(string | number | null)[]>(["a", "b", "c"]);
      const crud = useSessionCrud({
        model: "m", harness: "h", permissionMode: "pm", effort: "e", fast: false,
        setActiveIds: setIds, addLocations: vi.fn(), setRecentLocations: vi.fn(),
        pagingRef: { current: { ids, pageStart: 0, layout: 4, scrollMode: false } },
        jumpToRef: { current: null },
        setPage: vi.fn(), peersRef: { current: [] }, toast: vi.fn(),
      });
      return { ids, crud };
    });
    act(() => { result.current.crud.placeSession("d", 0); });
    expect(result.current.ids[0]).toBe("d");
    expect(result.current.ids).toHaveLength(3);
  });

  it("placeSession scroll mode (insert:true) splices without evicting", () => {
    const { result } = renderHook(() => {
      const [ids, setIds] = useState<(string | number | null)[]>(["a", "b", "c"]);
      const crud = useSessionCrud({
        model: "m", harness: "h", permissionMode: "pm", effort: "e", fast: false,
        setActiveIds: setIds, addLocations: vi.fn(), setRecentLocations: vi.fn(),
        pagingRef: { current: { ids, pageStart: 0, layout: 4, scrollMode: false } },
        jumpToRef: { current: null },
        setPage: vi.fn(), peersRef: { current: [] }, toast: vi.fn(),
      });
      return { ids, crud };
    });
    act(() => { result.current.crud.placeSession("d", 1, { insert: true }); });
    expect(result.current.ids).toEqual(["a", "d", "b", "c"]);
  });

  it("placeSession already-placed session swaps in grid mode", () => {
    const { result } = renderHook(() => {
      const [ids, setIds] = useState<(string | number | null)[]>(["a", "b", "c"]);
      const crud = useSessionCrud({
        model: "m", harness: "h", permissionMode: "pm", effort: "e", fast: false,
        setActiveIds: setIds, addLocations: vi.fn(), setRecentLocations: vi.fn(),
        pagingRef: { current: { ids, pageStart: 0, layout: 4, scrollMode: false } },
        jumpToRef: { current: null },
        setPage: vi.fn(), peersRef: { current: [] }, toast: vi.fn(),
      });
      return { ids, crud };
    });
    act(() => { result.current.crud.placeSession("a", 2); });
    expect(result.current.ids).toEqual(["c", "b", "a"]);
  });

  it("swapPanes swaps two slots and pads with nulls past end", () => {
    const { result } = renderHook(() => {
      const [ids, setIds] = useState<(string | number | null)[]>(["a", "b"]);
      const crud = useSessionCrud({
        model: "m", harness: "h", permissionMode: "pm", effort: "e", fast: false,
        setActiveIds: setIds, addLocations: vi.fn(), setRecentLocations: vi.fn(),
        pagingRef: { current: { ids, pageStart: 0, layout: 4, scrollMode: false } },
        jumpToRef: { current: null },
        setPage: vi.fn(), peersRef: { current: [] }, toast: vi.fn(),
      });
      return { ids, crud };
    });
    act(() => { result.current.crud.swapPanes(0, 3); });
    // swapSlots(["a","b"], 0, 3): pads to ["a","b",null,null], swaps 0<->3
    expect(result.current.ids).toEqual([null, "b", null, "a"]);
  });
});