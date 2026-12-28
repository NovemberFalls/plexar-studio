import { describe, it, expect, vi } from "vitest";
import { consumeReplayFrame, createReplayCursor, createReplayHold, REPLAY_HOLD_MAX_MS, replayQuery, BINARY_OUTPUT_TAG } from "../utils/terminalReplay";

// Owner, 2026-11-22: changing pages made every terminal run its history from the
// top down. A full replay is now buffered out of sight and shown at the bottom.

const frame = (o: unknown) => JSON.stringify(o);

function rig() {
  const log: string[] = [];
  let pending = "";
  let timerFn: (() => void) | null = null;
  const hold = createReplayHold({
    hide: () => log.push("hide"),
    show: () => log.push("show"),
    takePending: () => { const d = pending; pending = ""; return d; },
    write: (data, done) => { log.push(`write:${data}`); done(); },
    scrollToBottom: () => log.push("bottom"),
    setTimer: (fn, ms) => { timerFn = fn; log.push(`timer:${ms}`); return 1; },
    clearTimer: () => { timerFn = null; },
  });
  return { hold, log, add: (d: unknown) => { pending += d; }, fire: () => timerFn?.() };
}

describe("consumeReplayFrame begin/end", () => {
  it("reports a fresh view and a replacement snapshot as full, a reconnect delta as not", () => {
    const seen: unknown[] = [];
    const h = { reset: vi.fn(), enqueue: vi.fn(), warning: vi.fn(), begin: (b: { full: boolean }) => seen.push(b.full), end: () => seen.push("end") };
    const fresh = createReplayCursor();
    consumeReplayFrame(frame({ type: "replay_start", reset: false }), fresh, h as never);
    consumeReplayFrame(frame({ type: "replay_end", seq: 5 }), fresh, h as never);
    consumeReplayFrame(frame({ type: "replay_start", reset: false }), fresh, h as never); // reconnect, cursor at 5
    consumeReplayFrame(frame({ type: "replay_start", reset: true }), fresh, h as never);
    expect(seen).toEqual([true, "end", false, true]);
  });

  it("still works for a caller that passes neither callback", () => {
    const c = createReplayCursor();
    const h = { reset: vi.fn(), enqueue: vi.fn(), warning: vi.fn() };
    expect(consumeReplayFrame(frame({ type: "replay_start", reset: false }), c, h)).toBe(true);
    expect(consumeReplayFrame(frame({ type: "replay_end", seq: 3 }), c, h)).toBe(true);
    expect(c.seq).toBe(3);
  });
});

describe("createReplayHold", () => {
  it("hides, then writes the whole buffer once, pins to the bottom, then shows", () => {
    const { hold, log, add } = rig();
    hold.begin();
    add("a"); add("b");
    expect(hold.active).toBe(true);
    hold.release();
    expect(log).toEqual(["hide", `timer:${REPLAY_HOLD_MAX_MS}`, "write:ab", "bottom", "show"]);
    expect(hold.active).toBe(false);
  });

  it("shows an empty session too, and a second release does nothing", () => {
    const { hold, log } = rig();
    hold.begin();
    hold.release();
    hold.release();
    expect(log.filter((x) => x === "show")).toHaveLength(1);
    expect(log.some((x) => x.startsWith("write"))).toBe(false);
  });

  it("the deadline releases a replay whose end never arrives", () => {
    const { hold, log, add, fire } = rig();
    hold.begin();
    add("partial");
    fire();
    expect(hold.active).toBe(false);
    expect(log.slice(-3)).toEqual(["write:partial", "bottom", "show"]);
  });

  it("cancel shows the pane without writing, and release without begin is inert", () => {
    const { hold, log, add } = rig();
    hold.release();
    expect(log).toEqual([]);
    hold.begin();
    add("x");
    hold.cancel();
    expect(log.some((x) => x.startsWith("write"))).toBe(false);
    expect(log.at(-1)).toBe("show");
  });
});

describe("replayQuery", () => {
  it("returns correct query strings with and without binary flag", () => {
    const cursor = createReplayCursor();
    expect(replayQuery(cursor)).toBe("?replay=1");
    expect(replayQuery(cursor, { binary: true })).toBe("?replay=1&binary=1");
    cursor.seq = 7;
    expect(replayQuery(cursor)).toBe("?replay=1&after=7");
    expect(replayQuery(cursor, { binary: true })).toBe("?replay=1&binary=1&after=7");
  });
});

describe("consumeReplayFrame binary", () => {
  const makeBin = (seq: number, data: string) => {
    const enc = new TextEncoder();
    const bytes = enc.encode(data);
    const buf = new ArrayBuffer(9 + bytes.length);
    const view = new DataView(buf);
    view.setUint8(0, BINARY_OUTPUT_TAG);
    view.setBigUint64(1, BigInt(seq), false);
    new Uint8Array(buf, 9).set(bytes);
    return buf;
  };

  it("decodes multibyte UTF-8 and updates cursor", () => {
    const cursor = createReplayCursor();
    const enqueue = vi.fn();
    const buf = makeBin(1, "héllo 🦀");
    expect(consumeReplayFrame(buf, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(true);
    expect(enqueue).toHaveBeenCalledWith("héllo 🦀");
    expect(cursor.seq).toBe(1);
  });

  it("handles sliced Uint8Array view with non-zero byteOffset", () => {
    const cursor = createReplayCursor();
    const enqueue = vi.fn();
    const enc = new TextEncoder();
    const bytes = enc.encode("test");
    // Build a buffer with 2 extra bytes at the start to create a non-zero byteOffset
    const buf = new ArrayBuffer(2 + 9 + bytes.length);
    const view = new DataView(buf, 2);
    view.setUint8(0, BINARY_OUTPUT_TAG);
    view.setBigUint64(1, BigInt(2), false);
    new Uint8Array(buf, 2 + 9).set(bytes);
    // Create a sliced view starting at offset 2 (non-zero byteOffset)
    const slicedView = new Uint8Array(buf, 2);
    expect(consumeReplayFrame(slicedView, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(true);
    expect(enqueue).toHaveBeenCalledWith("test");
    expect(cursor.seq).toBe(2);
  });

  it("handles sliced Uint8Array view with non-zero byteOffset (offset 1)", () => {
    const cursor = createReplayCursor();
    const enqueue = vi.fn();
    const enc = new TextEncoder();
    const bytes = enc.encode("test");
    // Build a buffer with 1 extra byte at the start to create byteOffset 1
    const buf = new ArrayBuffer(1 + 9 + bytes.length);
    const view = new DataView(buf, 1);
    view.setUint8(0, BINARY_OUTPUT_TAG);
    view.setBigUint64(1, BigInt(3), false);
    new Uint8Array(buf, 1 + 9).set(bytes);
    // Create a sliced view starting at offset 1 (non-zero byteOffset)
    const slicedView = new Uint8Array(buf, 1);
    expect(consumeReplayFrame(slicedView, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(true);
    expect(enqueue).toHaveBeenCalledWith("test");
    expect(cursor.seq).toBe(3);
  });

  it("deduplicates when seq <= cursor.seq", () => {
    const cursor = createReplayCursor();
    cursor.seq = 5;
    const enqueue = vi.fn();
    const buf = makeBin(3, "old");
    expect(consumeReplayFrame(buf, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(true);
    expect(enqueue).not.toHaveBeenCalled();
  });

  it("handles empty payload", () => {
    const cursor = createReplayCursor();
    const enqueue = vi.fn();
    const buf = makeBin(10, "");
    expect(consumeReplayFrame(buf, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(true);
    expect(enqueue).toHaveBeenCalledWith("");
    expect(cursor.seq).toBe(10);
  });

  it("rejects unknown tag and short buffer", () => {
    const cursor = createReplayCursor();
    const enqueue = vi.fn();
    const badTag = new Uint8Array([0x02, 0, 0, 0, 0, 0, 0, 0, 1]);
    expect(consumeReplayFrame(badTag, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(false);
    expect(enqueue).not.toHaveBeenCalled();
    expect(cursor.seq).toBeNull();

    const short = new Uint8Array([0x01, 0, 0]);
    expect(consumeReplayFrame(short, cursor, { reset: vi.fn(), enqueue, warning: vi.fn() })).toBe(false);
    expect(enqueue).not.toHaveBeenCalled();
    expect(cursor.seq).toBeNull();
  });
});
