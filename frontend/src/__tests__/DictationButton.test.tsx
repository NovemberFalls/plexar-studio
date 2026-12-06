import type { MockBag, Resolver } from "./helpers/mockTypes";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, act, fireEvent } from "@testing-library/react";
import DictationButton from "../components/DictationButton";
import { toggleDictation, cancelDictation, __resetDictation } from "../hooks/useDictation";
import TopBar, { type TopBarProps } from "../components/TopBar";
const PartialTopBar = TopBar as unknown as React.ComponentType<Partial<TopBarProps>>;

function installAudio() {
  const stream = { getTracks: () => [{ stop() {} }] };
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: { getUserMedia: vi.fn().mockResolvedValue(stream) },
  });
  window.AudioContext = class {
    sampleRate: number;
    destination: object;
    constructor() { this.sampleRate = 16000; this.destination = {}; }
    createMediaStreamSource() { return { connect() {}, disconnect() {} }; }
    createScriptProcessor() { return { connect() {}, disconnect() {}, onaudioprocess: null }; }
    close() {}
  } as unknown as typeof AudioContext;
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
    expect((b as HTMLButtonElement).disabled).toBe(false);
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
    let release!: Resolver;
    globalThis.fetch = vi.fn(() => new Promise((r) => { release = r; })) as unknown as typeof fetch;
    const onToggle = vi.fn();
    render(<DictationButton onToggle={onToggle} />);
    const deps = { getTarget: () => ({ paste() {} }), toast() {} };
    await act(async () => { await toggleDictation(deps); });
    let pending!: Promise<unknown>;
    await act(async () => { pending = toggleDictation(deps); });
    const b = screen.getByTestId("dictation-toggle");
    expect((b as HTMLButtonElement).disabled).toBe(false);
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
    const { rerender } = render(<PartialTopBar {...base} />);
    expect(screen.queryByTestId("dictation-toggle")).toBeNull();
    rerender(<PartialTopBar {...base} dictationAvailable onToggleDictation={() => {}} />);
    expect(screen.getByTestId("dictation-toggle")).toBeTruthy();
  });
});
