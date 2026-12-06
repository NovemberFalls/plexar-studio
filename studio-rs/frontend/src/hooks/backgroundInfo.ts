// What the background layer knows about the current image, shared with the
// Settings card so its Speed slider can be honest. `type` is the server's
// content type; `animated` is null until a decode has answered (it can only be
// known by decoding), then true or false.
import { useSyncExternalStore } from "react";

export interface BackgroundInfo {
  type: string | null;
  animated: boolean | null;
}

let state: BackgroundInfo = { type: null, animated: null };
const listeners = new Set<() => void>();

export function setBackgroundInfo(patch: Partial<BackgroundInfo>): void {
  const next: BackgroundInfo = { ...state, ...patch };
  if (next.type === state.type && next.animated === state.animated) return;
  state = next;
  listeners.forEach((l) => l());
}

const subscribe = (l: () => void) => { listeners.add(l); return () => listeners.delete(l); };
const snapshot = (): BackgroundInfo => state;

export function useBackgroundInfo(): BackgroundInfo {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}