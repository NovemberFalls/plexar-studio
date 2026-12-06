/**
 * Desktop dictation capture: one module-scoped store, so the TopBar button, the
 * Ctrl+Shift+Space shortcut and Escape all read and drive the SAME recording.
 * Exactly one recording exists app-wide.
 *
 * Transcription does NOT hold the microphone. Stopping a recording hands the clip
 * to a queue and frees the recorder at once, so you can speak into the next
 * session while the earlier clip is still being turned into text (owner,
 * 2026-11-25). Each clip pastes into the pane it was started in. The queue runs
 * one clip at a time, in the order spoken, so two clips for the same session
 * can never land out of order.
 *
 * The microphone is released on EVERY exit (stop, failure, cancel, unmount): the
 * browser's recording indicator stays on until each track is stopped and the
 * AudioContext closed, and a lingering indicator reads as "still listening".
 *
 * The text goes into the pane that was focused when recording STARTED, through
 * that pane's xterm paste (bracketed-paste wrapped). It is never submitted.
 */
import { useSyncExternalStore } from "react";

// Twenty minutes. The first limit was two, and it cut the owner off mid-thought
// (2026-11-26). Audio is reduced to 16 kHz 16-bit as it arrives, so twenty
// minutes is about 38 MB in the page and on the wire, not ten times that.
export type DictationStatus = "idle" | "recording" | "transcribing";
export interface DictationState {
  status: DictationStatus;
  elapsedMs: number;
  level: number;
  targetName: string | null;
  pending: number;
  pendingNames: (string | null)[];
}
export interface DictationTarget { paste: (text: string) => void }
export type ToastAction = { label: string; onClick: () => void };
export interface DictationDeps {
  getTarget?: () => DictationTarget | null | undefined;
  targetName?: string | null;
  toast?: (message: string, type?: string, durationMs?: number, action?: ToastAction) => void;
  openSettings?: () => void;
}

interface TranscribeResponse {
  ok?: boolean; empty?: boolean; text?: string; seconds?: number;
  gpu_runtime_missing?: boolean; reason?: string; error?: string;
}
interface RecordingSession {
  deps: DictationDeps;
  target: DictationTarget;
  targetName: string | null;
  stream: MediaStream;
  ctx: AudioContext;
  chunks: Int16Array[];
  startedAt: number;
  cancelled: boolean;
  peak: number;
  source?: MediaStreamAudioSourceNode;
  node?: ScriptProcessorNode;
  timer?: ReturnType<typeof setInterval>;
  limit?: ReturnType<typeof setTimeout>;
}

export const MAX_RECORDING_MS = 20 * 60 * 1000;
const TARGET_RATE = 16000;

// `level` is the microphone's recent peak (0..1) and `targetName` the session the
// text will land in: both exist so the overlay can show that Studio is hearing you.
// `pending` is how many finished clips are still being transcribed and
// `pendingNames` the sessions they belong to, oldest first. `status` is
// "recording" while the microphone is open, else "transcribing" while clips are
// pending, else "idle".
const IDLE: DictationState = { status: "idle", elapsedMs: 0, level: 0, targetName: null, pending: 0, pendingNames: [] };
let state: DictationState = IDLE;
let queue: Promise<void> = Promise.resolve();
let pendingNames: (string | null)[] = [];

/** The not-recording state: "transcribing" while clips are queued, else idle. */
function settled(): DictationState {
  if (!pendingNames.length) return IDLE;
  return {
    status: "transcribing", elapsedMs: 0, level: 0,
    targetName: pendingNames[0], pending: pendingNames.length, pendingNames: [...pendingNames],
  };
}
function withPending(next: Pick<DictationState, "status" | "elapsedMs" | "level" | "targetName">): DictationState {
  return { ...next, pending: pendingNames.length, pendingNames: [...pendingNames] };
}
const listeners = new Set<() => void>();
function emit(next: DictationState): void {
  state = next;
  for (const l of listeners) l();
}
function subscribe(l: () => void): () => void {
  listeners.add(l);
  return () => listeners.delete(l);
}
const getSnapshot = () => state;

// The "download the graphics card runtime" hint is shown once per app run.
let gpuHintShown = false;

// Everything about the live recording; null while idle.
let session: RecordingSession | null = null;

/** Averaging decimation to 16 kHz. A lower input rate is returned as is (the caller sends its own rate). */
export function downsampleTo16k(float32: Float32Array, inRate: number): Float32Array {
  if (inRate <= TARGET_RATE) return float32;
  const ratio = inRate / TARGET_RATE;
  const outLen = Math.floor(float32.length / ratio);
  const out = new Float32Array(outLen);
  for (let i = 0; i < outLen; i++) {
    const start = Math.floor(i * ratio);
    const end = Math.min(Math.floor((i + 1) * ratio), float32.length);
    let sum = 0;
    for (let j = start; j < end; j++) sum += float32[j];
    out[i] = end > start ? sum / (end - start) : 0;
  }
  return out;
}

/** Float [-1, 1] to signed 16-bit, clamped. */
export function floatToPcm16(float32: Float32Array): Int16Array {
  const out = new Int16Array(float32.length);
  for (let i = 0; i < float32.length; i++) {
    const s = Math.max(-1, Math.min(1, float32[i]));
    out[i] = s < 0 ? Math.round(s * 0x8000) : Math.round(s * 0x7fff);
  }
  return out;
}

function release(s: RecordingSession | null): void {
  if (!s) return;
  clearInterval(s.timer);
  clearTimeout(s.limit);
  try { s.node?.disconnect(); } catch { /* already disconnected */ }
  try { s.source?.disconnect(); } catch { /* already disconnected */ }
  if (s.node) s.node.onaudioprocess = null;
  for (const t of s.stream?.getTracks?.() || []) t.stop();
  try { s.ctx?.close?.(); } catch { /* context already closed */ }
}

function concat(chunks: Int16Array[]): Int16Array {
  const total = chunks.reduce((n, c) => n + c.length, 0);
  const out = new Int16Array(total);
  let at = 0;
  for (const c of chunks) { out.set(c, at); at += c.length; }
  return out;
}

function finish(s: RecordingSession, { atLimit = false }: { atLimit?: boolean } = {}): Promise<void> {
  const { deps, target } = s;
  const rate = s.ctx.sampleRate > TARGET_RATE ? TARGET_RATE : Math.round(s.ctx.sampleRate);
  const pcm = concat(s.chunks);
  release(s);
  session = null;
  pendingNames.push(s.targetName);
  emit(settled());
  if (atLimit) deps.toast?.("Recording reached the 20 minute limit and was sent for transcription.", "info");
  const run = () => transcribe({ deps, target, pcm, rate }).finally(() => {
    pendingNames.shift();
    // A newer recording may be open: keep it, and only refresh its pending count.
    emit(state.status === "recording" ? withPending(state) : settled());
  });
  queue = queue.then(run, run);
  return queue;
}

async function transcribe({ deps, target, pcm, rate }: { deps: DictationDeps; target: DictationTarget; pcm: Int16Array; rate: number }): Promise<void> {
  try {
    const res = await fetch(`/api/dictation/transcribe?rate=${rate}`, {
      method: "POST",
      headers: { "Content-Type": "application/octet-stream" },
      body: pcm.buffer as ArrayBuffer,
    });
    let data: TranscribeResponse | null = null;
    try { data = (await res.json()) as TranscribeResponse; } catch { data = null; }
    if (res.ok && data?.ok) {
      if (data.empty) deps.toast?.("No speech heard.", "info");
      else if (data.text) {
        target.paste(`${data.text} `);
        if (data.gpu_runtime_missing && !gpuHintShown) {
          gpuHintShown = true;
          deps.toast?.(
            `That took ${Math.round(data.seconds as number)} s on the processor. Download the graphics card runtime to make dictation about ten times faster.`,
            "info", 12000,
            { label: "Open Settings", onClick: () => deps.openSettings?.() },
          );
        }
      }
      else deps.toast?.("No speech heard.", "info");
    } else if (res.status === 409 && data?.reason === "model_missing") {
      deps.toast?.("Download a dictation model first.", "error", 8000, {
        label: "Open Settings",
        onClick: () => deps.openSettings?.(),
      });
    } else if (res.status === 409 && data?.reason === "disabled") {
      deps.toast?.("Dictation is turned off in Settings.", "info");
    } else {
      deps.toast?.(data?.error || "Dictation failed.", "error");
    }
  } catch (err) {
    deps.toast?.(`Dictation failed: ${(err as Error | null)?.message || "could not reach Studio"}`, "error");
  }
}

async function start(deps: DictationDeps): Promise<void> {
  const target = deps.getTarget?.();
  if (!target || typeof target.paste !== "function") {
    deps.toast?.("Click a terminal first.", "info");
    return;
  }
  const targetName = deps.targetName || null;
  emit(withPending({ status: "recording", elapsedMs: 0, level: 0, targetName }));
  let stream: MediaStream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({ audio: true });
  } catch (err) {
    emit(settled());
    const errName = (err as { name?: string } | null)?.name;
    const denied = errName === "NotAllowedError" || errName === "SecurityError";
    deps.toast?.(
      denied ? "Microphone access was refused." : "No microphone was found.",
      "error",
    );
    return;
  }
  if (state.status !== "recording") {
    // Cancelled while the browser's microphone prompt was open.
    for (const t of stream.getTracks()) t.stop();
    return;
  }
  const Ctx = window.AudioContext || (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
  const ctx = new Ctx();
  const s: RecordingSession = { deps, target, targetName, stream, ctx, chunks: [], startedAt: Date.now(), cancelled: false, peak: 0 };
  session = s;
  try {
    s.source = ctx.createMediaStreamSource(stream);
    s.node = ctx.createScriptProcessor(4096, 1, 1);
    s.node.onaudioprocess = (e: AudioProcessingEvent) => {
      const data = e.inputBuffer.getChannelData(0);
      // Reduced here, per buffer, so a long recording never holds raw 48 kHz floats.
      s.chunks.push(floatToPcm16(downsampleTo16k(data, ctx.sampleRate)));
      let peak = 0;
      for (let i = 0; i < data.length; i += 8) {
        const v = data[i] < 0 ? -data[i] : data[i];
        if (v > peak) peak = v;
      }
      if (peak > s.peak) s.peak = peak;
    };
    s.source.connect(s.node);
    s.node.connect(ctx.destination);
  } catch (err) {
    release(s);
    session = null;
    emit(settled());
    deps.toast?.(`Could not start recording: ${(err as Error | null)?.message || "audio error"}`, "error");
    return;
  }
  s.timer = setInterval(() => {
    // Square root so ordinary speech (a peak near 0.1) fills a third of the meter.
    const level = Math.min(1, Math.sqrt(s.peak) * 1.2);
    s.peak = 0;
    emit(withPending({ status: "recording", elapsedMs: Date.now() - s.startedAt, level, targetName }));
  }, 100);
  s.limit = setTimeout(() => {
    if (session === s) finish(s, { atLimit: true });
  }, MAX_RECORDING_MS);
}

/**
 * Start or stop. `deps` = { getTarget: () => ({paste(text)}) | null, toast, openSettings }.
 * While earlier clips are transcribing, a toggle starts a new recording.
 */
export function toggleDictation(deps: DictationDeps): Promise<void> {
  if (state.status === "recording" && session) return finish(session);
  if (state.status === "recording") return Promise.resolve(); // still waiting on the mic prompt
  return start(deps);
}

/** Stop without transcribing (Escape). */
export function cancelDictation(): void {
  if (state.status !== "recording") return;
  if (session) {
    release(session);
    session = null;
  }
  emit(settled());
}

export function useDictationState(): DictationState {
  return useSyncExternalStore(subscribe, getSnapshot);
}

/** Test hook: drop any recording and reset the store. */
export function __resetDictation(): void {
  if (session) release(session);
  session = null;
  state = IDLE;
  queue = Promise.resolve();
  pendingNames = [];
  gpuHintShown = false;
  listeners.clear();
}
