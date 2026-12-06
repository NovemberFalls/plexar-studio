// @ts-nocheck
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, act, fireEvent } from "@testing-library/react";
import DictationButton from "../components/DictationButton";
import { toggleDictation, cancelDictation, __resetDictation } from "../hooks/useDictation";
import TopBar from "../components/TopBar";

function installAudio() {
  const stream = { getTracks: () => [{ stop() {} }] };
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: { getUserMedia: vi.fn().mockResolvedValue(stream) },
  });
  window.AudioContext = class {
    constructor() { this.sampleRate = 16000; this.destination = {}; }
    createMediaStreamSource() { return { connect() {}, disconnect() {} }; }
    createScriptProcessor() { return { connect() {}, disconnect() {}, onaudioprocess: null }; }
    close() {}
  };
}

beforeEach(() => {
  __resetDictation();
  installAudio();
});

describe("DictationButton", () => {
  it("idle: not pressed, enabled, no elapsed text", () => {
    render(<DictationButton onToggle={() => {}} />);
    const b = screen.getByTestId("dictation-toggle");
    expect(b.getAttribute("aria-pressed")).toBe("false");
    expect(b.disabled).toBe(false);
    expect(screen.queryByTestId("dictation-elapsed")).toBeNull();
  });

  it("recording: pressed and showing elapsed seconds", async () => {
    render(<DictationButton onToggle={() => {}} />);
    await act(async () => {
      await toggleDictation({ getTarget: () => ({ paste() {} }), toast() {} });
    });
    const b = screen.getByTestId("dictation-toggle");
    expect(b.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByTestId("dictation-elapsed").textContent).toBe("0s");
    act(() => cancelDictation());
  });

  it("transcribing: spinner, still clickable so the next recording can start", async () => {
    let release;
    globalThis.fetch = vi.fn(() => new Promise((r) => { release = r; }));
    const onToggle = vi.fn();
    render(<DictationButton onToggle={onToggle} />);
    const deps = { getTarget: () => ({ paste() {} }), toast() {} };
    await act(async () => { await toggleDictation(deps); });
    let pending;
    await act(async () => { pending = toggleDictation(deps); });
    const b = screen.getByTestId("dictation-toggle");
    expect(b.disabled).toBe(false);
    expect(screen.getByTestId("dictation-spinner")).toBeTruthy();
    fireEvent.click(b);
    expect(onToggle).toHaveBeenCalledTimes(1);
    await act(async () => {
      release({ ok: true, status: 200, json: async () => ({ ok: true, empty: "silence" }) });
      await pending;
    });
  });

  it("calls onToggle when clicked while idle", () => {
    const onToggle = vi.fn();
    render(<DictationButton onToggle={onToggle} />);
    fireEvent.click(screen.getByTestId("dictation-toggle"));
    expect(onToggle).toHaveBeenCalled();
  });
});

describe("TopBar wiring", () => {
  it("renders the button only when dictation is available", () => {
    const base = { model: "sonnet", embedded: true };
    const { rerender } = render(<TopBar {...base} />);
    expect(screen.queryByTestId("dictation-toggle")).toBeNull();
    rerender(<TopBar {...base} dictationAvailable onToggleDictation={() => {}} />);
    expect(screen.getByTestId("dictation-toggle")).toBeTruthy();
  });
});
