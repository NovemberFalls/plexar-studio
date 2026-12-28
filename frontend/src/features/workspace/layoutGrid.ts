import { firstEmptySlot } from "../../utils/paneLayout";
import type { GitStatusResponse, SavedLocation, Session } from "./types";

export function gcd(a: number, b: number): number { return b === 0 ? a : gcd(b, a % b); }
export function lcm(a: number, b: number): number { return (a * b) / gcd(a, b); }

export const MAX_FILL_TRACKS = 120;
export function computeFillTracks(layout: number, groupSizes: number[]): { tracks: number; exact: boolean } {
  const cols = groupSizes.map((n) => Math.min(Math.max(1, n), layout));
  let tracks = layout;
  for (const c of cols) {
    tracks = lcm(tracks, c);
    if (tracks > MAX_FILL_TRACKS) return { tracks: layout, exact: false };
  }
  return { tracks, exact: true };
}

export function normalizeWorkdir(dir: unknown): string {
  if (typeof dir !== "string" || !dir) return "";
  return dir.replace(/\//g, "\\").replace(/\\$/, "");
}

export function computeLayout(n: number, flip: boolean) {
  const A = (col: string, row: string) => ({ col, row });
  switch (n) {
    case 1:
      return { cols: "1fr", rows: "1fr", areas: [A("1 / 2", "1 / 2")] };
    case 2:
      return { cols: "1fr 1fr", rows: "1fr", areas: [A("1 / 2", "1 / 2"), A("2 / 3", "1 / 2")] };
    case 3: {
      const fc = flip ? "2 / 3" : "1 / 2", sc = flip ? "1 / 2" : "2 / 3";
      return { cols: "1fr 1fr", rows: "1fr 1fr", areas: [A(fc, "1 / 3"), A(sc, "1 / 2"), A(sc, "2 / 3")] };
    }
    case 4:
      return {
        cols: "1fr 1fr", rows: "1fr 1fr",
        areas: [A("1 / 2", "1 / 2"), A("2 / 3", "1 / 2"), A("1 / 2", "2 / 3"), A("2 / 3", "2 / 3")],
      };
    case 5: {
      const fc = flip ? "2 / 3" : "1 / 2", sc = flip ? "1 / 2" : "2 / 3";
      const a = [A(fc, "1 / 5")];
      for (let i = 0; i < 4; i++) a.push(A(sc, (i + 1) + " / " + (i + 2)));
      return { cols: flip ? "1fr 1.5fr" : "1.5fr 1fr", rows: "repeat(4,1fr)", areas: a };
    }
    case 6: {
      const a: { col: string; row: string }[] = [];
      for (let i = 0; i < 6; i++) { const c = (i % 3) + 1, r = Math.floor(i / 3) + 1; a.push(A(c + " / " + (c + 1), r + " / " + (r + 1))); }
      return { cols: "repeat(3,1fr)", rows: "1fr 1fr", areas: a };
    }
    case 7: {
      const fc = flip ? "3 / 4" : "1 / 2";
      const others = flip ? ["1 / 2", "2 / 3"] : ["2 / 3", "3 / 4"];
      const a = [A(fc, "1 / 4")];
      for (let k = 0; k < 6; k++) { const r = Math.floor(k / 2) + 1; a.push(A(others[k % 2], r + " / " + (r + 1))); }
      return { cols: flip ? "1fr 1fr 1.5fr" : "1.5fr 1fr 1fr", rows: "repeat(3,1fr)", areas: a };
    }
    case 8:
    default: {
      const a: { col: string; row: string }[] = [];
      const count = 8;
      for (let i = 0; i < count; i++) { const c = (i % 4) + 1, r = Math.floor(i / 4) + 1; a.push(A(c + " / " + (c + 1), r + " / " + (r + 1))); }
      return { cols: "repeat(4,1fr)", rows: "1fr 1fr", areas: a };
    }
  }
}

export function locationKey(dir: unknown): string {
  const n = normalizeWorkdir(dir);
  return /^[A-Za-z]:/.test(n) ? n.toLowerCase() : n;
}

export function dedupeLocations(locations: SavedLocation[]): SavedLocation[] {
  const seen = new Set<string>();
  return locations.filter((loc) => {
    const key = locationKey(loc?.path);
    if (!key || seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

export function placeInView(ids: (string | number | null)[], id: string | number, from: number): (string | number | null)[] {
  if (ids.includes(id)) return ids;
  const slot = firstEmptySlot(ids as (string | null)[], from);
  const next = [...ids];
  while (next.length <= slot) next.push(null);
  next[slot] = id;
  return next;
}

export type RenderItem =
  | { type: "header"; folder: string; label: string; branch: string | null; count: number }
  | { type: "slot"; idx: number };
export interface RenderItemsResult { items: RenderItem[]; tracks: number; spans: Map<number, number>; }
export interface BuildRenderItemsArgs {
  scrollMode: boolean; layout: number; pageStart: number; fillWidth: boolean;
  activeIds: (string | number | null)[]; sessions: Session[]; gitStatuses: Record<string, GitStatusResponse>; groupOrder: string[];
}

export function buildRenderItems(args: BuildRenderItemsArgs): RenderItemsResult {
  const { scrollMode, layout, pageStart, fillWidth, activeIds, sessions, gitStatuses, groupOrder } = args;
  if (!scrollMode) {
    return {
      items: Array.from({ length: layout }, (_, i) => ({ type: "slot" as const, idx: pageStart + i })),
      tracks: layout,
      spans: new Map(),
    };
  }
  const groups = new Map<string, { label: string; branch: string | null; slots: number[] }>();
  for (let idx = 0; idx < activeIds.length; idx++) {
    const id = activeIds[idx];
    if (id == null) continue;
    const session = sessions.find((s) => s.id === id);
    if (!session) continue;
    const key = normalizeWorkdir(session.workdir) || "";
    if (!groups.has(key)) {
      groups.set(key, {
        label: key ? key.split("\\").filter(Boolean).pop() || key : "No folder",
        branch: gitStatuses[key]?.branch || null,
        slots: [],
      });
    }
    const group = groups.get(key)!;
    group.slots.push(idx);
  }
  const rank = new Map(groupOrder.map((k, i) => [k, i]));
  const ordered = [...groups.entries()].sort(
    (a, b) => (rank.get(a[0]) ?? Number.MAX_SAFE_INTEGER) - (rank.get(b[0]) ?? Number.MAX_SAFE_INTEGER),
  );

  const sizes = ordered.map(([, g]) => g.slots.length);
  const { tracks, exact } = fillWidth
    ? computeFillTracks(layout, sizes)
    : { tracks: layout, exact: true };

  const items: RenderItem[] = [];
  const spans = new Map<number, number>();
  for (const [key, g] of ordered) {
    items.push({ type: "header", folder: key, label: g.label, branch: g.branch, count: g.slots.length });
    const cols = Math.min(Math.max(1, g.slots.length), layout);
    const span = fillWidth && exact ? tracks / cols : tracks / layout;
    for (const idx of g.slots) {
      items.push({ type: "slot", idx });
      spans.set(idx, Math.max(1, Math.round(span)));
    }
  }
  return { items, tracks, spans };
}