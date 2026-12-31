import { describe, expect, it, vi } from "vitest";
import { createEvent, fireEvent, render, screen } from "@testing-library/react";
import LaneStrip, { sortLaneSessions } from "../components/shell/LaneStrip";
import { reorderActiveSlots } from "../utils/paneLayout";

const chipLabels = () =>
  screen
    .getAllByRole("button")
    .map((el) => el.getAttribute("aria-label") || "")
    .filter((label) => label.startsWith("Select session "))
    .map((label) => label.replace("Select session ", ""));

function makeDataTransfer(initial = "") {
  const data: Record<string, string> = initial ? { "text/plain": initial } : {};
  return {
    effectAllowed: "none",
    dropEffect: "none",
    setData: (k: string, v: string) => { data[k] = v; },
    getData: (k: string) => data[k] || "",
  };
}

describe("LaneStrip slot ordering", () => {
  it("sorts placed sessions by ascending paneSlotById and keeps unplaced after", () => {
    const sessions = [
      { id: "m", name: "Modeling pipeline", status: "idle" },
      { id: "ps", name: "p.studio", status: "idle" },
      { id: "pm", name: "p.mobile", status: "idle" },
      { id: "imp", name: "implementor", status: "idle" },
      { id: "hid1", name: "hidden-a", status: "idle" },
      { id: "hid2", name: "hidden-b", status: "idle" },
    ];
    const slots = new Map<string | number, number>([
      ["m", 2], ["ps", 3], ["pm", 4], ["imp", 1],
    ]);
    expect(sortLaneSessions(sessions, slots).map((s) => s.id)).toEqual(["imp", "m", "ps", "pm", "hid1", "hid2"]);
    render(<LaneStrip sessions={sessions} paneSlotById={slots} />);
    expect(chipLabels()).toEqual(["implementor", "Modeling pipeline", "p.studio", "p.mobile", "hidden-a", "hidden-b"]);
  });

  it("calls onReorderSession when dropping one chip onto another", () => {
    const onReorderSession = vi.fn();
    const sessions = [
      { id: 1, name: "One", status: "idle" },
      { id: 2, name: "Two", status: "idle" },
      { id: 3, name: "Three", status: "idle" },
    ];
    const slots = new Map<string | number, number>([[1, 1], [2, 2], [3, 3]]);
    render(<LaneStrip sessions={sessions} paneSlotById={slots} onReorderSession={onReorderSession} />);

    const one = screen.getByLabelText("Select session One");
    const three = screen.getByLabelText("Select session Three");
    vi.spyOn(one, "getBoundingClientRect").mockReturnValue({
      left: 0, width: 100, top: 0, right: 100, bottom: 26, height: 26, x: 0, y: 0, toJSON: () => ({}),
    });

    const fireAt = (kind: "dragOver" | "drop", el: Element, dataTransfer: ReturnType<typeof makeDataTransfer>, clientX: number) => {
      const ev = createEvent[kind](el, { dataTransfer });
      Object.defineProperty(ev, "clientX", { value: clientX });
      fireEvent(el, ev);
    };

    const dt = makeDataTransfer();
    fireEvent.dragStart(three, { dataTransfer: dt });
    fireAt("dragOver", one, dt, 10);
    fireAt("drop", one, dt, 10);
    expect(onReorderSession).toHaveBeenCalledWith(3, 1, "before");

    fireEvent.dragStart(three, { dataTransfer: dt });
    fireAt("dragOver", one, dt, 90);
    fireAt("drop", one, dt, 90);
    expect(onReorderSession).toHaveBeenLastCalledWith(3, 1, "after");

    fireAt("drop", one, makeDataTransfer("session:2"), 10);
    expect(onReorderSession).toHaveBeenLastCalledWith(2, 1, "before");
  });
});

describe("reorderActiveSlots", () => {
  it("moves placed sessions before/after target while preserving null gaps", () => {
    expect(reorderActiveSlots(["a", "b", "c", "d"], "d", "b", "before")).toEqual(["a", "d", "b", "c"]);
    expect(reorderActiveSlots(["a", "b", "c", "d"], "a", "c", "after")).toEqual(["b", "c", "a", "d"]);
    expect(reorderActiveSlots(["a", null, "b", "c"], "c", "b", "before")).toEqual(["a", null, "c", "b"]);
  });

  it("inserts an unplaced session next to the target slot", () => {
    expect(reorderActiveSlots(["a", "b", "c"], "h", "b", "before")).toEqual(["a", "h", "b", "c"]);
    expect(reorderActiveSlots(["a", "b", "c"], "h", "b", "after")).toEqual(["a", "b", "h", "c"]);
  });
});
