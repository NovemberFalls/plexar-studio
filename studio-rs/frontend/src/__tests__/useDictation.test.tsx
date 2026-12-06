import type { MockBag, Resolver } from "./helpers/mockTypes";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  downsampleTo16k,
  floatToPcm16,
  toggleDictation,
  cancelDictation,
  __resetDictation,
} from "../hooks/useDictation";

let tracks: Array<{ stop: ReturnType<typeof vi.fn> }>;
let processor: MockBag | null|null;
let ctxClosed: boolean;

function installAudio({ getUserMedia }: { getUserMedia?: unknown } = {}) {
  tracks = [{ stop: vi.fn() }];
  ctxClosed = false;
  processor = null;
  const stream = { getTracks: () => tracks };
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: { getUserMedia: getUserMedia || vi.fn().mockResolvedValue(stream) },
  });
  window.AudioContext = class {
    sampleRate: number;
    destination: object;
    constructor() {
      this.sampleRate = 48000;
      this.destination = {};
    }
    createMediaStreamSource() { return { connect() {}, disconnect() {} }; }
    createScriptProcessor() {
      processor = { connect() {}, disconnect() {}, onaudioprocess: null };
      return processor;
    }
    close() { ctxClosed = true; }
  } as unknown as typeof AudioContext;
}

function frame(n = 4800, v = 0.5) {
  return { inputBuffer: { getChannelData: () => new Float32Array(n).fill(v) } };
}

function makeDeps(target: { paste: ReturnType<typeof vi.fn> } | null = { paste: vi.fn() }) {
  return { getTarget: vi.fn(() => target), toast: vi.fn(), openSettings: vi.fn(), target };
}

function reply(status: number, body: unknown) {
  return vi.fn().mockResolvedValue({ ok: status < 400, status, json: async () => body });
}

async function record(deps: ReturnType<typeof makeDeps>) {
  await toggleDictation(deps as never);
  processor!.onaudioprocess!(frame());
  return toggleDictation(deps as never);
}

beforeEach(() => {
  __resetDictation();
  installAudio();
});
afterEach(() => {
  __resetDictation();
  vi.restoreAllMocks();
});

describe("helpers", () => {
  it("downsamples by averaging and passes a low rate through", () => {
    const out = downsampleTo16k(new Float32Array([1, 0, 1, 0, 1, 0]), 48000);
    expect(out.length).toBe(2);
    expect(out[0]).toBeCloseTo(2 / 3);
    const low = new Float32Array(10);
    expect(downsampleTo16k(low, 8000)).toBe(low);
  });
  it("clamps when converting to PCM16", () => {
    const out = floatToPcm16(new Float32Array([2, -2, 0, 0.5]));
    expect(Array.from(out)).toEqual([32767, -32768, 0, 16384]);
  });
});

describe("toggleDictation", () => {
  it("posts PCM and pastes text plus a space into the pane focused at start", async () => {
    globalThis.fetch = reply(200, { ok: true, text: "hello world" }) as unknown as typeof fetch;
    const deps = makeDeps();
    await record(deps);
    const [url, init] = vi.mocked(globalThis.fetch).mock.calls[0];
    expect(url).toBe("/api/dictation/transcribe?rate=16000");
    expect(init!.method).toBe("POST");
    expect((init!.body as ArrayBuffer).byteLength).toBe(1600 * 2);
    expect(deps.target!.paste).toHaveBeenCalledWith("hello world ");
    expect(deps.getTarget).toHaveBeenCalledTimes(1);
    expect(tracks[0].stop).toHaveBeenCalled();
    expect(ctxClosed).toBe(true);
  });

  it("does not call getUserMedia without a focused pane", async () => {
    const deps = makeDeps(null);
    await toggleDictation(deps);
    expect(navigator.mediaDevices.getUserMedia).not.toHaveBeenCalled();
    expect(deps.toast).toHaveBeenCalledWith("Click a terminal first.", "info");
  });

  it("stops the tracks on a failed request", async () => {
    globalThis.fetch = vi.fn().mockRejectedValue(new Error("offline")) as unknown as typeof fetch;
    const deps = makeDeps();
    await record(deps);
    expect(tracks[0].stop).toHaveBeenCalled();
    expect(ctxClosed).toBe(true);
    expect(deps.toast.mock.calls[0][1]).toBe("error");
  });

  it("stops the tracks on cancel and never transcribes", async () => {
    globalThis.fetch = reply(200, { ok: true, text: "x" }) as unknown as typeof fetch;
    const deps = makeDeps();
    await toggleDictation(deps);
    cancelDictation();
    expect(tracks[0].stop).toHaveBeenCalled();
    expect(ctxClosed).toBe(true);
    expect(globalThis.fetch).not.toHaveBeenCalled();
  });

  it("says which when the microphone is refused or absent", async () => {
    installAudio({ getUserMedia: vi.fn().mockRejectedValue(Object.assign(new Error("x"), { name: "NotAllowedError" })) });
    let deps = makeDeps();
    await toggleDictation(deps);
    expect(deps.toast.mock.calls[0][0]).toMatch(/refused/);
    installAudio({ getUserMedia: vi.fn().mockRejectedValue(Object.assign(new Error("x"), { name: "NotFoundError" })) });
    deps = makeDeps();
    await toggleDictation(deps);
    expect(deps.toast.mock.calls[0][0]).toMatch(/No microphone/);
  });

  it("maps each server refusal to its toast", async () => {
    let deps = makeDeps();
    globalThis.fetch = reply(200, { ok: true, text: "", empty: "silence" }) as unknown as typeof fetch;
    await record(deps);
    expect(deps.toast).toHaveBeenCalledWith("No speech heard.", "info");
    expect(deps.target!.paste).not.toHaveBeenCalled();

    installAudio();
    deps = makeDeps();
    globalThis.fetch = reply(409, { ok: false, reason: "model_missing", error: "x" }) as unknown as typeof fetch;
    await record(deps);
    expect(deps.toast.mock.calls[0][0]).toBe("Download a dictation model first.");
    deps.toast.mock.calls[0][3].onClick();
    expect(deps.openSettings).toHaveBeenCalled();

    installAudio();
    deps = makeDeps();
    globalThis.fetch = reply(409, { ok: false, reason: "disabled", error: "x" }) as unknown as typeof fetch;
    await record(deps);
    expect(deps.toast.mock.calls[0][0]).toBe("Dictation is turned off in Settings.");

    installAudio();
    deps = makeDeps();
    globalThis.fetch = reply(500, { ok: false, reason: "failed", error: "engine broke" }) as unknown as typeof fetch;
    await record(deps);
    expect(deps.toast).toHaveBeenCalledWith("engine broke", "error");
  });
  it("hints once at the graphics card runtime after a processor-only run", async () => {
    vi.stubGlobal("fetch", reply(200, { ok: true, text: "hi", seconds: 24.4, device: "cpu", gpu_runtime_missing: true }));
    const deps = makeDeps();
    await record(deps);
    await record(deps);
    const hints = deps.toast.mock.calls.filter((c) => /graphics card runtime/.test(c[0]));
    expect(hints).toHaveLength(1);
    expect(hints[0][0]).toContain("24 s");
    hints[0][3].onClick();
    expect(deps.openSettings).toHaveBeenCalled();
    expect(deps.target!.paste).toHaveBeenCalledTimes(2);
  });
  it("records into a second session while the first clip is still transcribing", async () => {
    const releases: Resolver[] = [];
    globalThis.fetch = vi.fn(() => new Promise((r) => { releases.push(r); })) as unknown as typeof fetch;
    const ok = (text: string) => ({ ok: true, status: 200, json: async () => ({ ok: true, text }) });
    const a = { ...makeDeps(), targetName: "A" };
    const b = { ...makeDeps(), targetName: "B" };

    await toggleDictation(a);
    processor!.onaudioprocess!(frame());
    const first = toggleDictation(a); // stop: clip A is now transcribing
    await vi.waitFor(() => expect(globalThis.fetch).toHaveBeenCalledTimes(1));

    await toggleDictation(b); // the recorder is free at once
    expect(navigator.mediaDevices.getUserMedia).toHaveBeenCalledTimes(2);
    processor!.onaudioprocess!(frame());
    const second = toggleDictation(b); // stop: clip B waits its turn
    await Promise.resolve();
    expect(globalThis.fetch).toHaveBeenCalledTimes(1);

    releases[0](ok("first"));
    await first;
    expect(a.target!.paste).toHaveBeenCalledWith("first ");
    expect(b.target!.paste).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(globalThis.fetch).toHaveBeenCalledTimes(2));
    releases[1](ok("second"));
    await second;
    expect(b.target!.paste).toHaveBeenCalledWith("second ");
    expect(a.target!.paste).toHaveBeenCalledTimes(1);
  });

  it("a failed clip does not block the ones behind it", async () => {
    const a = makeDeps();
    globalThis.fetch = vi.fn()
      .mockRejectedValueOnce(new Error("down"))
      .mockResolvedValueOnce({ ok: true, status: 200, json: async () => ({ ok: true, text: "later" }) }) as unknown as typeof fetch;
    await record(a);
    await record(a);
    expect(a.target!.paste).toHaveBeenCalledTimes(1);
    expect(a.target!.paste).toHaveBeenCalledWith("later ");
  });

  it("Escape during a second recording leaves the first clip transcribing", async () => {
    let release!: Resolver;
    globalThis.fetch = vi.fn(() => new Promise((r) => { release = r; })) as unknown as typeof fetch;
    const a = makeDeps();
    await toggleDictation(a);
    processor!.onaudioprocess!(frame());
    const first = toggleDictation(a);
    await toggleDictation(a);
    cancelDictation();
    await vi.waitFor(() => expect(globalThis.fetch).toHaveBeenCalledTimes(1));
    release({ ok: true, status: 200, json: async () => ({ ok: true, text: "kept" }) });
    await first;
    expect(a.target!.paste).toHaveBeenCalledWith("kept ");
    expect(globalThis.fetch).toHaveBeenCalledTimes(1);
  });
});
