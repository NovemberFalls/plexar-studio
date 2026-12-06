import type { MockBag, Resolver } from "./helpers/mockTypes";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, act } from "@testing-library/react";
import DictationOverlay from "../components/DictationOverlay";
import { toggleDictation, cancelDictation, __resetDictation } from "../hooks/useDictation";

let processor: MockBag | null|null;

function installAudio() {
  processor = null;
  const stream = { getTracks: () => [{ stop: vi.fn() }] };
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: { getUserMedia: vi.fn().mockResolvedValue(stream) },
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
    close() {}
  } as unknown as typeof AudioContext;
}

function frame(v: number) {
  return { inputBuffer: { getChannelData: () => new Float32Array(4096).fill(v) } };
}

function deps(extra = {}) {
  return { getTarget: () => ({ paste: vi.fn() }), toast: vi.fn(), targetName: "Session 3", ...extra };
}

beforeEach(() => {
  __resetDictation();
  installAudio();
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
  __resetDictation();
  vi.restoreAllMocks();
});

describe("DictationOverlay", () => {
  it("renders nothing while idle", () => {
    render(<DictationOverlay />);
    expect(screen.queryByTestId("dictation-overlay")).toBeNull();
  });

  it("says Listening, names the session and shows the keys while recording", async () => {
    render(<DictationOverlay />);
    await act(async () => { await toggleDictation(deps()); });
    const overlay = screen.getByTestId("dictation-overlay");
    expect(overlay.dataset.state).toBe("recording");
    expect(overlay.textContent).toContain("Listening");
    expect(screen.getByTestId("dictation-overlay-target").textContent).toBe("into Session 3");
    expect(overlay.textContent).toContain("Esc to cancel");
    // Never takes a click meant for a terminal.
    expect(overlay.style.pointerEvents).toBe("none");
  });

  it("the meter follows the microphone: flat for silence, raised for speech", async () => {
    render(<DictationOverlay />);
    await act(async () => { await toggleDictation(deps()); });
    act(() => { processor!.onaudioprocess!(frame(0)); vi.advanceTimersByTime(100); });
    expect(Number(screen.getByTestId("dictation-meter").dataset.level)).toBe(0);
    act(() => { processor!.onaudioprocess!(frame(0.25)); vi.advanceTimersByTime(100); });
    expect(Number(screen.getByTestId("dictation-meter").dataset.level)).toBeGreaterThan(0.5);
    // The peak is per interval: silence afterwards drops the meter again.
    act(() => { processor!.onaudioprocess!(frame(0)); vi.advanceTimersByTime(100); });
    expect(Number(screen.getByTestId("dictation-meter").dataset.level)).toBe(0);
  });

  it("counts elapsed time", async () => {
    render(<DictationOverlay />);
    await act(async () => { await toggleDictation(deps()); });
    act(() => { vi.advanceTimersByTime(65000); });
    expect(screen.getByTestId("dictation-overlay-clock").textContent).toBe("1:05");
  });

  it("says Transcribing after stop, then disappears", async () => {
    let resolve!: Resolver;
    vi.stubGlobal("fetch", vi.fn(() => new Promise((r) => { resolve = r; })));
    render(<DictationOverlay />);
    const d = deps();
    await act(async () => { await toggleDictation(d); });
    let done!: Promise<unknown>;
    act(() => { processor!.onaudioprocess!(frame(0.2)); done = toggleDictation(d); });
    const overlay = screen.getByTestId("dictation-overlay");
    expect(overlay.dataset.state).toBe("transcribing");
    expect(overlay.textContent).toContain("Transcribing");
    expect(screen.queryByTestId("dictation-meter")).toBeNull();
    await act(async () => {
      // The clip is sent from the queue, one microtask turn after stop.
      for (let i = 0; i < 5 && !resolve; i++) await Promise.resolve();
      resolve({ ok: true, status: 200, json: async () => ({ ok: true, text: "hello" }) });
      await done;
    });
    expect(screen.queryByTestId("dictation-overlay")).toBeNull();
    vi.unstubAllGlobals();
  });

  it("disappears on cancel", async () => {
    render(<DictationOverlay />);
    await act(async () => { await toggleDictation(deps()); });
    act(() => { cancelDictation(); });
    expect(screen.queryByTestId("dictation-overlay")).toBeNull();
  });

  it("while recording, says how many earlier clips are still transcribing", async () => {
    vi.stubGlobal("fetch", vi.fn(() => new Promise(() => {})));
    render(<DictationOverlay />);
    const d = deps();
    await act(async () => { await toggleDictation(d); });
    act(() => { processor!.onaudioprocess!(frame(0.2)); toggleDictation(d); });
    await act(async () => { await toggleDictation(deps({ targetName: "Session 4" })); });
    const overlay = screen.getByTestId("dictation-overlay");
    expect(overlay.dataset.state).toBe("recording");
    expect(screen.getByTestId("dictation-overlay-target").textContent).toBe("into Session 4");
    expect(screen.getByTestId("dictation-overlay-pending").textContent).toContain("1 transcribing");
    vi.unstubAllGlobals();
  });
});
