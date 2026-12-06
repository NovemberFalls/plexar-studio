/**
 * useOrchRuns -- the ONE owner of `GET /api/framework/orch-runs`.
 *
 * Module store + useSyncExternalStore, like useLocalModels, so one poller app-wide
 * is structural. `useOrchRunsPoller()` is called once from App; everyone else reads
 * with `useOrchRuns()`. The page never fetches the framework's own port: it sends no
 * CORS headers, so Studio's backend reads it.
 */
import { useEffect, useSyncExternalStore } from "react";

export interface OrchRunsState {
  up: boolean;
  base: string | null;
  runs: readonly unknown[];
  loaded: boolean;
}

const POLL_MS = 4000;
const EMPTY: OrchRunsState = Object.freeze({ up: false, base: null, runs: Object.freeze([]), loaded: false });

let state: OrchRunsState = EMPTY;
const listeners = new Set<() => void>();
let timer: ReturnType<typeof setInterval> | null = null;
let pollers = 0;

function publish(next: OrchRunsState): void {
  state = next;
  listeners.forEach((l) => l());
}

async function readOnce() {
  try {
    const res = await fetch("/api/framework/orch-runs");
    if (!res.ok) return;
    const data = (await res.json()) as { up?: unknown; base?: string | null; runs?: unknown } | null;
    if (!data || data.up !== true || !Array.isArray(data.runs)) {
      // Down or an older framework: no runs, but keep the last base so a frame
      // already on screen is not reloaded by a blip.
      publish({ up: false, base: data?.base || state.base, runs: EMPTY.runs, loaded: true });
      return;
    }
    publish({ up: true, base: data.base || null, runs: data.runs as unknown[], loaded: true });
  } catch {
    /* best-effort; the previous reading is left in place */
  }
}

function start() {
  if (timer) return;
  readOnce();
  timer = setInterval(readOnce, POLL_MS);
}

function stop() {
  if (timer) clearInterval(timer);
  timer = null;
}

function subscribe(l: () => void): () => void {
  listeners.add(l);
  return () => listeners.delete(l);
}

const getSnapshot = () => state;

/** Call ONCE, from App. */
export function useOrchRunsPoller(): OrchRunsState {
  useEffect(() => {
    pollers += 1;
    start();
    return () => {
      pollers -= 1;
      if (pollers <= 0) stop();
    };
  }, []);
  return useSyncExternalStore(subscribe, getSnapshot);
}

/** Read-only subscriber; never fetches. */
export function useOrchRuns(): OrchRunsState {
  return useSyncExternalStore(subscribe, getSnapshot);
}

/** Test seam. */
export function _resetOrchRunsForTests() {
  stop();
  pollers = 0;
  state = EMPTY;
  listeners.forEach((l) => l());
}
