import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { Loader, ExternalLink } from "lucide-react";
import TopBar, { getModelProvider, MODELS } from "./components/TopBar";
import {
  parseLocalModelId,
  DEFAULT_HARNESS,
  getModelHarness,
  reconcileModelForHarness,
  defaultModelForHarness,
  useModelCatalog,
  resolveLiveModel,
  findModelEntry,
  MODEL_ALIASES,
  DEFAULT_MODEL_ID,
} from "./modelCatalog";
import Sidebar from "./components/Sidebar";
import TerminalPane from "./components/TerminalPane";
import NewSessionDialog from "./components/NewSessionDialog";
import { useToast, ToastContainer } from "./components/Toast";
import AccountRequestPrompt from "./components/AccountRequestPrompt";
import { toggleDictation, cancelDictation, useDictationState } from "./hooks/useDictation";
import OnboardingModal from "./components/OnboardingModal";
import WhatsNewDialog, { shouldOpenWhatsNew } from "./components/WhatsNewDialog";
import BridgeModal from "./components/BridgeModal";
import NeedsYouPanel from "./components/NeedsYouPanel";
import RunLogView from "./components/RunLogView";
import ChangeReview from "./components/ChangeReview";
import { HARNESSES } from "./modelCatalog";
import FleetView, { dailyTotalTokens } from "./components/FleetView";
// One boundary PER full-area view. The root ErrorBoundary in main.jsx is
// full-screen and never resets, so a fault in any one view took the whole
// product AND then blamed every view visited afterwards. See ViewBoundary.
import type { SessionRecord, PeerEntry, RemoteSessionRow } from "./types/api";
import type { TerminalPaneHandle } from "./components/TerminalPane";
import type { DictationTarget } from "./hooks/useDictation";
import ViewBoundary from "./components/ViewBoundary";
import ProviderPicker from "./components/ProviderPicker";
import EngineView from "./components/engine/EngineView";
import ReportsView from "./components/reports/ReportsView";
import { ZOOM_STORAGE_KEY, DEFAULT_ZOOM, MIN_ZOOM, MAX_ZOOM, DEFAULT_SPAWN_COLS, DEFAULT_SPAWN_ROWS } from "./utils/terminalFit";
import { computeEndEvents, computePauseEvents, formatEndEventToast, buildBusyTerminalIds, isTerminalState, MAILBOX_KIND } from "./utils/bridgeEvents";
import MailboxOverlay from "./components/MailboxOverlay";
// Redesigned shell chrome (design handoff "Workspace — the approved shell").
import Rail from "./components/shell/Rail";
import CommandBar, { CommandPalette } from "./components/shell/CommandBar";
import type { PaletteCommand } from "./components/shell/CommandBar";
import LaneStrip from "./components/shell/LaneStrip";
import Inspector from "./components/shell/Inspector";
import StatusStrip from "./components/shell/StatusStrip";
import SettingsView from "./components/settings/SettingsView";
import AppBackground from "./components/AppBackground";
import DictationOverlay from "./components/DictationOverlay";
import ChatView from "./components/ChatView.tsx";
import TasksView, { prefetchFrameworkProbe } from "./components/TasksView.tsx";
import { orchEventToast, nextOrchCursor } from "./utils/orchEvents";
import { reconcileWorkers, restoredGrid } from "./subsessions.ts";
import { DEFAULT_SETTINGS_SECTION } from "./components/settings/SettingsNav";
import { laneStripFrom } from "./utils/laneMath";
import { useLocalModelsPoller } from "./hooks/useLocalModels";
import { useOrchRunsPoller } from "./hooks/useOrchRuns";
import { orchestratorRows, runForSession } from "./utils/orchRuns";
import RunDock from "./components/RunDock";
import {
  FEATURED_LAYOUTS, clampFeatured, computePaneOrder, swapSlots,
  pageCount, pageOfSlot, firstEmptySlot, pullFamily, spliceFamilyAfter,
} from "./utils/paneLayout";
import FamilyPullDialog from "./components/FamilyPullDialog";
import AgentApprovalDialog from "./components/AgentApprovalDialog";
import usePeers, { usePeersPoller, refreshPeers } from "./hooks/usePeers";
import {
  peersApi, peerCreateBody, peerSessionRecord, reconcilePeerSessions,
  dropUnpairedPeerSessions, followPeerLabels, parsePeerDragData, describePeerStatus,
} from "./utils/peers";

const LOCATIONS_KEY = "cockpit-locations";
const RECENTS_KEY = "cockpit-recent-locations";
const SESSIONS_KEY = "cockpit-sessions";
const ONBOARDING_KEY = "cockpit-onboarding-suppressed";
const WORKSPACES_KEY = "cockpit-workspaces";
const MODEL_KEY = "cockpit-model";
/* Fresh-install default. A REAL catalog id, not the bare alias "sonnet" this
 * used to be: the alias is a legitimate CLI value but appears in no catalog, so
 * every display surface had to substitute something — and the substitute it
 * picked was "Opus 5". Same FAMILY as the old default on purpose; silently
 * upgrading a new user to Opus would change what their sessions cost. */

const HARNESS_KEY = "cockpit-harness";
const PERMISSION_MODE_KEY = "cockpit-permission-mode";
const EFFORT_KEY = "cockpit-effort";
const FAST_KEY = "cockpit-fast";
const LAYOUT_KEY = "cockpit-layout";
const FLIP_KEY = "cockpit-flip";
const FEATURED_KEY = "cockpit-featured-slot";
const INSPECTOR_KEY = "cockpit-inspector-open";
const LAYOUT_MODE_KEY = "cockpit-layout-mode";
const FILL_WIDTH_KEY = "cockpit-scroll-fill";
const SHOW_AGENTS_KEY = "cockpit-show-agents";
const GROUP_ORDER_KEY = "cockpit-group-order";

/** Layout modes. `grid` is the fixed-slot grid that has always shipped;
 *  `scroll` is one row per working folder, scrolled vertically.
 *
 *  BOTH MODES RENDER THE SAME SLOT LOOP INTO THE SAME PARENT. Only the
 *  container's CSS and the children's ORDER change. That is load-bearing:
 *  React reconciles by key within a parent, so reordering MOVES a pane's DOM
 *  node, while re-parenting it into a per-group wrapper would UNMOUNT it —
 *  destroying live scrollback and tearing down the WebSocket, which is exactly
 *  what App.jsx's "terminals never unmount" rule exists to prevent. Group
 *  headers are therefore siblings of the panes, never their parents. */
/** Dynamic JSON boundary: wire shapes this file reads field-by-field that have no named contract type yet. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
type Dyn = Record<string, any>;

/** Client-side session record. Extends the shared wire record with the local-only
 *  fields App stores; `id` is a local number for sessions not yet bound to a terminal. */
interface Session {
  id: number | string;
  name: string;
  terminalId: string | null;
  model?: string;
  status?: string;
  workdir?: string;
  harness?: string;
  permissionMode?: string;
  effort?: string;
  fast?: boolean;
  codex_session_id?: string | null;
  claude_session_id?: string | null;
  bypassPermissions?: boolean;
  backendName?: string;
  parentTerminalId?: string | null;
  fromPhone?: boolean;
  machine?: string | null;
  machineLabel?: string;
  remoteId?: string | null;
  activityState?: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  [extra: string]: any;
}
export type { SessionRecord };

/** Tauri injects these on `window` in the desktop shell. */
/** Session[] <-> SessionRecord[]: the sibling modules type ids as strings, but local ids are numbers until a terminal binds. */
const toRecords = (x: Session[]): SessionRecord[] => x as unknown as SessionRecord[];

const errMessage = (e: unknown): string => (e instanceof Error ? e.message : String(e));

interface TauriWindow extends Window { __TAURI_INTERNALS__?: unknown; __TAURI__?: unknown }

interface CreateOptions {
  model?: string;
  machine?: string;
  harness?: string;
  permissionMode?: string;
  effort?: string;
  fast?: boolean;
  bypassPermissions?: boolean;
  continueSession?: boolean;
  resumeSessionId?: string | null;
  /** Terminal id to fork: the server resumes that pane's exact conversation with --fork-session. */
  forkOf?: string;
}

interface SavedLocation { path: string; name?: string; bypassPermissions?: boolean; [extra: string]: unknown }

const LAYOUT_MODES = new Set(["grid", "scroll"]);

/** Greatest common divisor / least common multiple, for the fill-width track
 *  count below. */
function gcd(a: number, b: number): number { return b === 0 ? a : gcd(b, a % b); }
function lcm(a: number, b: number): number { return (a * b) / gcd(a, b); }

/**
 * Scroll mode's grid track count, and each group's per-pane span.
 *
 * Every pane is a direct child of ONE grid (re-parenting remounts terminals),
 * so a single column template has to serve every folder at once. With
 * fill-width on, a group of G sessions wants G equal columns across the full
 * width -- and G differs per group.
 *
 * Solved with a track count that is the LCM of every column count present, so
 * each group's panes span an exact whole number of tracks and come out
 * EXACTLY equal. Picking a fixed base instead (say `layout` tracks) forces
 * uneven panes whenever G does not divide it -- 3 sessions in 4 columns would
 * render 50/25/25, which reads as a bug rather than as a layout.
 *
 * The LCM is capped: pathological mixes (5 and 7 and 8 at once) would demand
 * hundreds of tracks, and beyond the cap it falls back to `layout` columns,
 * accepting the ragged edge rather than making the browser lay out 840 tracks.
 */
const MAX_FILL_TRACKS = 120;
function computeFillTracks(layout: number, groupSizes: number[]): { tracks: number; exact: boolean } {
  const cols = groupSizes.map((n) => Math.min(Math.max(1, n), layout));
  let tracks = layout;
  for (const c of cols) {
    tracks = lcm(tracks, c);
    if (tracks > MAX_FILL_TRACKS) return { tracks: layout, exact: false };
  }
  return { tracks, exact: true };
}

/** Canonical key for a working directory in path-keyed maps (`gitStatuses`).
 *  Backslash-normalized with any trailing separator stripped. Both the writer
 *  and every reader MUST go through this — indexing such a map with a raw
 *  `workdir` silently misses whenever the path uses forward slashes or ends in a
 *  separator, which is how the Inspector lost its git row while the sidebar kept
 *  showing one for the same folder. */
function normalizeWorkdir(dir: unknown): string {
  if (typeof dir !== "string" || !dir) return "";
  return dir.replace(/\//g, "\\").replace(/\\$/, "");
}

/** Where Plexar Chat lives when `chat.url` cannot be read from the server.
 *  The SAME default as settings_store.DEFAULT_SETTINGS["chat"]["url"] — a
 *  second spelling of a default is the drift this repo keeps paying for
 *  (DEFAULT_MODEL_ID exists for exactly this reason), so a test pins them
 *  equal rather than trusting the two files to stay in step. */
const CHAT_URL_FALLBACK = "https://chat.plexar.tech";

/** Command-bar title per rail destination. "projects" is absent by design — it
 *  opens the drawer over Workspace rather than replacing the content area. */
/** Sections that own the whole content width and hide the Projects drawer
 *  (the drawer would otherwise overlap Settings' own nav). `sidebarOpen` is
 *  never cleared, so leaving the section restores the drawer. */
// eslint-disable-next-line react-refresh/only-export-components -- a constant shared with the shell
export const DRAWER_HIDDEN_SECTIONS: string[] = ["chat", "settings"];

const SECTION_TITLES = {
  work: "Workspace",
  chat: "Plexar Chat",
  tasks: "Tasks",
  attention: "Needs you",
  runlog: "Run log",
  fleet: "Fleet",
  engine: "Engine",
  reports: "Reports",
  settings: "Settings",
};

/** Shown in the status strip. Sourced from the Vite-injected package version so
 *  it cannot drift from the installer the user actually ran. */
const APP_VERSION = import.meta.env?.VITE_APP_VERSION || null;

/**
 * Adaptive layout engine (README "Adaptive Layout Engine" table).
 * Returns { cols, rows, areas: [{ col, row }] } where col/row are
 * CSS grid-column / grid-row shorthand strings. `flip` mirrors the
 * featured column for n ∈ {3,5,7}.
 */
function computeLayout(n: number, flip: boolean) {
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
      const a = [];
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
      const a = [];
      const count = 8;
      for (let i = 0; i < count; i++) { const c = (i % 4) + 1, r = Math.floor(i / 4) + 1; a.push(A(c + " / " + (c + 1), r + " / " + (r + 1))); }
      return { cols: "repeat(4,1fr)", rows: "1fr 1fr", areas: a };
    }
  }
}

/** Safe localStorage helpers — silently swallow quota/security errors */
function lsLoad<T = unknown[]>(key: string, fallback: T = [] as unknown as T): T {
  try { return JSON.parse(localStorage.getItem(key) || JSON.stringify(fallback)); }
  catch (_) { return fallback; }
}
function lsSave(key: string, value: unknown): void {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch (_) {}
}

/** Identity of a saved location. Two spellings of one folder ("C:/x/" and
 *  "C:\x") used to be two sidebar rows, each listing the same sessions.
 *  Windows drive paths are case-insensitive, so those compare lowercased. */
function locationKey(dir: unknown): string {
  const n = normalizeWorkdir(dir);
  return /^[A-Za-z]:/.test(n) ? n.toLowerCase() : n;
}

/** Drop later duplicates by locationKey; the first entry (and its bypass flag) wins. */
function dedupeLocations(locations: SavedLocation[]): SavedLocation[] {
  const seen = new Set<string>();
  return locations.filter((loc) => {
    const key = locationKey(loc?.path);
    if (!key || seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

function loadSavedLocations() {
  const raw = lsLoad<(string | SavedLocation)[]>(LOCATIONS_KEY);
  return dedupeLocations(raw.map((item) =>
    typeof item === "string" ? { path: item, bypassPermissions: false } : item
  ));
}

function loadSavedSessions(): Session[] {
  return lsLoad<Session[]>(SESSIONS_KEY).map((s) => ({ ...s, harness: s.harness || getModelHarness(s.model) }));
}

/** `inGrid` records whether the pane was on screen, so a reload restores the grid the
 *  user left rather than every live session (workers and hidden panes included). */
function saveSessions(sessions: Session[], activeIds: (string | number | null | undefined)[] = []): void {
  const shown = new Set(activeIds.filter((id) => id != null));
  const toSave = sessions
    .filter((s) => s.status !== "history")
    .map(({ name, model, workdir, terminalId, harness, codex_session_id,
      claude_session_id, permissionMode, effort, fast, bypassPermissions, backendName, parentTerminalId, fromPhone, id,
      machine, machineLabel, remoteId }) => ({
      inGrid: shown.has(id), name, model, workdir, terminalId, harness, codex_session_id,
      claude_session_id, permissionMode, effort, fast, bypassPermissions, backendName, parentTerminalId, fromPhone,
      machine, machineLabel, remoteId,
    }));
  lsSave(SESSIONS_KEY, toSave);
}

// The browser Notification API is unreliable inside WebView2, so Tauri uses the plugin.
function notifyActivityChange(name: string, terminalId: string, prevState: string | undefined, currState: string | undefined): void {
  if (!prevState || !currState || document.hasFocus()) return;
  let title: string, body: string;
  if (currState === "waiting" && prevState !== "waiting") { title = "Action Required"; body = `${name} is waiting for you`; }
  else if (currState === "idle" && prevState === "busy") { title = "Task Complete"; body = `${name} has finished`; }
  else return;
  if ((window as TauriWindow).__TAURI_INTERNALS__) {
    void (async () => {
      try {
        const n = await import("@tauri-apps/plugin-notification");
        if (await n.isPermissionGranted() || (await n.requestPermission()) === "granted") n.sendNotification({ title, body });
        const { getCurrentWindow, UserAttentionType } = await import("@tauri-apps/api/window");
        await getCurrentWindow().requestUserAttention(UserAttentionType.Informational);
      } catch (e) { console.warn("desktop notification failed", e); }
    })();
  } else if ("Notification" in window && Notification.permission === "granted") {
    new Notification(title, { body, tag: `cockpit-${terminalId}` });
  }
}

// ZOOM_STORAGE_KEY/DEFAULT_ZOOM/MIN_ZOOM/MAX_ZOOM imported from utils/terminalFit —
// PopoutTerminal.jsx (a separate window/document) reads the same constants
// directly from localStorage, so both must stay in lockstep.

let nextLocalId = 1;

// New session / sidebar select: the first empty slot on the CURRENT page (from =
// its page start), else the first empty one after it, which may start a new page.
// "First empty at or after the page start" is both rules at once.
function placeInView(ids: (string | number | null)[], id: string | number, from: number): (string | number | null)[] {
  if (ids.includes(id)) return ids;
  const slot = firstEmptySlot(ids as (string | null)[], from);
  const next = [...ids];
  while (next.length <= slot) next.push(null);
  next[slot] = id;
  return next;
}

export default function App() {
  const { toasts, toast, dismiss: dismissToast } = useToast();
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [sidebarWidth, setSidebarWidth] = useState(() => {
    const v = parseInt(localStorage.getItem("cockpit-sidebar-width") || "", 10);
    return Number.isFinite(v) ? Math.min(520, Math.max(236, v)) : 236;
  });
  const startSidebarResize = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    const startX = e.clientX;
    const startW = sidebarWidth;
    const onMove = (ev: MouseEvent) => {
      const w = Math.min(520, Math.max(236, startW + (ev.clientX - startX)));
      setSidebarWidth(w);
    };
    const onUp = (ev: MouseEvent) => {
      const w = Math.min(520, Math.max(236, startW + (ev.clientX - startX)));
      localStorage.setItem("cockpit-sidebar-width", String(w));
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
    };
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  }, [sidebarWidth]);
  const [terminalZoom, setTerminalZoom] = useState<number>(() => {
    const saved = lsLoad<number>(ZOOM_STORAGE_KEY, DEFAULT_ZOOM);
    return (saved >= MIN_ZOOM && saved <= MAX_ZOOM) ? saved : DEFAULT_ZOOM;
  });
  const [zoomToast, setZoomToast] = useState<number | null>(null);
  const zoomToastTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [model, setModel] = useState<string>(() => lsLoad<string>(MODEL_KEY, DEFAULT_MODEL_ID));
  useEffect(() => { lsSave(MODEL_KEY, model); }, [model]);
  // The live catalog, read here ONLY to sanity-check the persisted selection —
  // the picker itself still owns display. `source` is what makes the check safe
  // to run at all (see the migration below).
  const { groups: modelGroups, source: modelCatalogSource } = useModelCatalog();
  const modelGroupsRef = useRef(modelGroups);
  modelGroupsRef.current = modelGroups;
  const modelMigrationDone = useRef(false);
  // ONE-TIME REPAIR of a stored id that names no model anywhere.
  //
  // Deliberately narrow, because getting it wrong silently changes which model
  // the user's sessions run on:
  //   - It NEVER runs against the fallback catalog. FALLBACK_MODEL_GROUPS is a
  //     small static list; a perfectly valid live-only id looks unknown to it,
  //     and "migrating" would throw away a working selection while offline.
  //   - A bare alias ("sonnet") is LEFT ALONE. `claude --model sonnet` works;
  //     rewriting it to a dated id changes which model the user gets, which is
  //     the same class of silent substitution this whole change removes.
  //   - local:/openrouter ids are left alone: their catalog groups come and go
  //     with provider reachability, so absence is not evidence of invalidity.
  //   - The ref guards a second run, so a catalog refresh mid-session cannot
  //     stomp a selection the user made in the meantime.
  useEffect(() => {
    if (modelMigrationDone.current) return;
    if (modelCatalogSource === "fallback") return;
    if (getModelProvider(model) !== "anthropic") { modelMigrationDone.current = true; return; }
    if (MODEL_ALIASES[model] || findModelEntry(model, modelGroups)) {
      modelMigrationDone.current = true;
      return;
    }
    modelMigrationDone.current = true;
    const replacement = defaultModelForHarness(harness);
    setModel(replacement);
    toast(`Model "${model}" is not in the catalog — reset to ${replacement}`, "info");
    // harness/toast are read, not tracked: re-running on a harness change would
    // be a SECOND migration, which the ref already forbids.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [modelCatalogSource, modelGroups, model]);
  const [harness, setHarness] = useState<string>(() => lsLoad<string>(HARNESS_KEY, DEFAULT_HARNESS));
  useEffect(() => { lsSave(HARNESS_KEY, harness); }, [harness]);
  // Switching harness carries NO correction of its own — see the reconciler
  // effect below, which owns that rule for every path that can move either
  // half of the pair.
  const selectHarness = useCallback((next: string) => { setHarness(next); }, []);

  /* THE HARNESS/MODEL COHERENCE CHOKE POINT.
   *
   * `harness` and `model` are two independent pieces of state, each restored
   * from its own localStorage key, and FOUR different things can move one
   * without the other:
   *
   *   1. selectHarness      — the harness pill
   *   2. setModel           — the model pill
   *   3. applySessionOverride("model", …) — the Inspector's model dropdown
   *   4. mount              — lsLoad(HARNESS_KEY) and lsLoad(MODEL_KEY) restore
   *                           INDEPENDENTLY, so yesterday's pair comes back
   *                           exactly as incoherent as it was saved
   *
   * Only (1) used to check, which is why 2.1.0 shipped a TopBar reading
   * "Codex · Opus 5" — a pair that spawns `codex -m claude-opus-5`. Guarding
   * each writer is what R-169 already proved does not hold: the guard is not
   * on the writers, it is HERE, on the state, so a fifth writer added later
   * inherits it without knowing this rule exists.
   *
   * Watching [model, harness] rather than wrapping the setters is deliberate:
   * an effect cannot be bypassed by a new call site, and it covers the mount
   * restore that no setter wrapper ever sees. The cost is one render showing
   * the incoherent pair before it self-corrects, which is why pty_manager
   * refuses the pair independently rather than trusting this.
   *
   * `changed` gates the toast, so a coherent pair (the overwhelmingly common
   * case, every render) is silent. */
  useEffect(() => {
    const { model: fixed, changed } = reconcileModelForHarness(model, harness);
    if (!changed) return;
    setModel(fixed);
    toast(`Model reset to ${fixed} — the previous model does not run on this harness`, "info");
  }, [model, harness, toast]);
  const [permissionMode, setPermissionMode] = useState<string>(() => lsLoad<string>(PERMISSION_MODE_KEY, "default"));
  useEffect(() => { lsSave(PERMISSION_MODE_KEY, permissionMode); }, [permissionMode]);
  const [effort, setEffort] = useState<string>(() => lsLoad<string>(EFFORT_KEY, ""));
  useEffect(() => { lsSave(EFFORT_KEY, effort); }, [effort]);
  const [fast, setFast] = useState<boolean>(() => lsLoad<boolean>(FAST_KEY, false));
  useEffect(() => { lsSave(FAST_KEY, fast); }, [fast]);
  const [showAgents, setShowAgents] = useState<boolean>(() => lsLoad<boolean>(SHOW_AGENTS_KEY, true));
  useEffect(() => { lsSave(SHOW_AGENTS_KEY, showAgents); }, [showAgents]);
  const [layout, setLayout] = useState(() => {
    const v = lsLoad<unknown>(LAYOUT_KEY, 4);
    return typeof v === "number" && v >= 1 && v <= 8 ? v : 4;
  });
  useEffect(() => { lsSave(LAYOUT_KEY, layout); }, [layout]);
  const [flipLayout, setFlipLayout] = useState(() => lsLoad<unknown>(FLIP_KEY, false) === true);
  useEffect(() => { lsSave(FLIP_KEY, flipLayout); }, [flipLayout]);
  // Focus: which pane the user last clicked into. Drives the Inspector
  // ("INSPECTOR · follows focus") and nothing about grid geometry.
  const [focusedIndex, setFocusedIndex] = useState(0);
  // Featured: which SLOT occupies the big cell in the 3/5/7 layouts. Separate
  // from focus on purpose — see computePaneOrder. Persisted alongside
  // layout/flipLayout because it is part of the same "how my grid is arranged"
  // decision: those two already survive a restart, and restoring a 3-pane
  // layout whose big cell silently jumped back to slot 0 would be a partial,
  // more confusing restore than restoring none of it.
  const [featuredIndex, setFeaturedIndex] = useState(() =>
    clampFeatured(lsLoad(FEATURED_KEY, 0), lsLoad(LAYOUT_KEY, 4)),
  );
  useEffect(() => { lsSave(FEATURED_KEY, featuredIndex); }, [featuredIndex]);
  // Keep the featured slot inside the layout. Shrinking 7 -> 3 with slot 5
  // featured must not leave a dangling index: clamp to 0 (which always exists).
  // Reads are clamped too (computePaneOrder), so this only stops the value from
  // "springing back" to the old slot if the user later grows the layout again.
  useEffect(() => {
    setFeaturedIndex((prev) => clampFeatured(prev, layout));
  }, [layout]);
  const [user, setUser] = useState<Dyn | null>(null);
  const [backendReady, setBackendReady] = useState(false);
  const [backendError, setBackendError] = useState(false);

  // Sessions: { id (local), name, terminalId (backend), model, status, workdir }
  const [sessions, setSessions] = useState<Session[]>([]);
  const [activeIds, setActiveIds] = useState<(string | number | null)[]>([]);
  const [savedLocations, setSavedLocations] = useState<SavedLocation[]>(loadSavedLocations);
  const [recentLocations, setRecentLocations] = useState<string[]>(() => lsLoad<string[]>(RECENTS_KEY));
  const [showNewDialog, setShowNewDialog] = useState(false);
  const [newDialogMachine, setNewDialogMachine] = useState("");
  const [newDialogWorkdir, setNewDialogWorkdir] = useState("");
  const [gitStatuses, setGitStatuses] = useState<Dyn>({});
  const [bridgeModal, setBridgeModal] = useState<{ open: boolean; fromSessionId: string | number | null }>({ open: false, fromSessionId: null });
  const [mailboxes, setMailboxes] = useState<Dyn[]>([]); // array of V4 mailbox-bridge dicts from /api/bridge/mb
  // Set of TERMINAL IDs (backend strings), NOT local session ids. The comment
  // here used to say "session IDs", which is how a consumer came to call
  // .has(session.id) — always false, since session.id is a local number. Every
  // read must use session.terminalId.
  const [poppedOutIds, setPoppedOutIds] = useState<Set<string | null>>(new Set());
  const [subagentsByTerminal, setSubagentsByTerminal] = useState<Dyn>({}); // Claude Agent-tool subagents, read-only
  const [workflowsByTerminal, setWorkflowsByTerminal] = useState<Dyn>({}); // { [terminalId]: { count, inProgressCount, items } }
  const [usageByTerminal, setUsageByTerminal] = useState<Dyn>({}); // { [terminalId]: { ...session_summary, effort, tokensPerSec } }
  const [dailyUsage, setDailyUsage] = useState<Dyn | null>(null); // usage_tracker.daily_summary() shape
  // ── Shell navigation ──────────────────────────────────────────────────────
  // ONE source of truth for which destination is showing. The legacy
  // showFleetView / showLocalBroker booleans are DERIVED from it below, so
  // every existing call site keeps working while the rail gains Projects /
  // Reports / Settings. Two independent booleans is what previously allowed
  // Fleet and Broker to both be "open" at once, each clearing the other by
  // hand at every call site.
  const [activeSection, setActiveSection] = useState("work"); // work|projects|fleet|engine|reports|settings
  // Which Settings page is showing. Kept in App rather than inside SettingsView
  // so it survives navigating away to Workspace and back, and so a future
  // command-palette deep link ("go to Settings > Design tokens") can set it.
  const [settingsSection, setSettingsSection] = useState<string>(DEFAULT_SETTINGS_SECTION);
  // Inspector visibility. Persisted for the same reason layout/flip/featured
  // are: it is part of "how my workspace is arranged", and a panel the user
  // deliberately closed should not be back on the next launch. Defaults OPEN,
  // so only an explicit `false` on disk hides it.
  const [inspectorOpen, setInspectorOpen] = useState(
    () => lsLoad<unknown>(INSPECTOR_KEY, true) !== false,
  );
  useEffect(() => { lsSave(INSPECTOR_KEY, inspectorOpen); }, [inspectorOpen]);
  // Grid vs scroll. Persisted beside layout/flip/featured/inspector because all
  // five are one "how my workspace is arranged" decision — restoring four of
  // five is a partial restore, which reads as a bug rather than as a default.
  const [layoutMode, setLayoutMode] = useState(() => {
    const v = lsLoad<string>(LAYOUT_MODE_KEY, "grid");
    return LAYOUT_MODES.has(v) ? v : "grid";
  });
  useEffect(() => { lsSave(LAYOUT_MODE_KEY, layoutMode); }, [layoutMode]);
  const scrollMode = layoutMode === "scroll";
  /** Scroll mode only: let each folder's panes divide the FULL width, instead
   *  of every group sharing one column rhythm. A folder with one session then
   *  gets the whole row rather than 1/layout of it with dead space beside it.
   *  Off restores the shared rhythm, which is easier to scan across folders --
   *  hence a toggle rather than a ruling. */
  const [fillWidth, setFillWidth] = useState(() => lsLoad<unknown>(FILL_WIDTH_KEY, true) !== false);
  useEffect(() => { lsSave(FILL_WIDTH_KEY, fillWidth); }, [fillWidth]);
  /**
   * User-chosen order of the folder groups, as normalized workdir keys.
   *
   * This IS stored state, unlike the grouping itself — and the distinction is
   * the point. Group MEMBERSHIP stays derived from each session's `workdir`
   * (storing it would be a second source of truth about where a session
   * lives). Group ORDER has no derivation to disagree with: nothing else in
   * the app has an opinion about whether browser-rpg sits above l2j-dev.
   *
   * Folders absent from the list sort last in first-appearance order, so a new
   * folder appears at the bottom instead of jumping into the middle, and a
   * folder whose sessions all close leaves its position behind for when it
   * comes back.
   */
  const [groupOrder, setGroupOrder] = useState<string[]>(() => {
    const v = lsLoad<string[]>(GROUP_ORDER_KEY, []);
    return Array.isArray(v) ? v.filter((k) => typeof k === "string") : [];
  });
  useEffect(() => { lsSave(GROUP_ORDER_KEY, groupOrder); }, [groupOrder]);
  /** Folder key currently being dragged by its header, or null. */
  const [dragGroup, setDragGroup] = useState<string | null>(null);
  const [dragOverGroup, setDragOverGroup] = useState<string | null>(null);
  /** The pane container, so a folder click can scroll it. */
  const stageRef = useRef<HTMLDivElement | null>(null);
  const [visibleFolder, setVisibleFolder] = useState<string | null>(null);
  // Grid paging. There is NO slot ceiling anywhere: the grid shows `layout`
  // panes per page and the rest live on later pages. `page` is deliberately not
  // persisted (a restart opens on page 0). `idx` everywhere else stays the
  // GLOBAL slot; only the rendered window moves with `pageStart`.
  const [page, setPage] = useState(0);
  const pageStart = scrollMode ? 0 : page * layout;
  const gridPageCount = pageCount(activeIds as (string | null)[], layout);
  // Latest paging facts for callbacks that must not re-create on every change.
  const pagingRef = useRef<{ ids: (string | number | null)[]; pageStart: number; layout: number; scrollMode: boolean }>({ ids: [], pageStart: 0, layout, scrollMode });
  pagingRef.current = { ids: activeIds, pageStart, layout, scrollMode };
  // A session just placed by createSession/selectSession: once its slot exists,
  // the view jumps to that slot's page.
  const jumpToRef = useRef<string | number | null>(null);
  // Resizing the grid keeps the first visible slot visible. Must run BEFORE the
  // clamp below: both queue updaters on `page`, applied in order.
  const prevLayoutRef = useRef(layout);
  useEffect(() => {
    const prev = prevLayoutRef.current;
    if (prev === layout) return;
    prevLayoutRef.current = layout;
    setPage((p) => Math.floor((p * prev) / layout));
  }, [layout]);
  // Closing panes can leave `page` past the last occupied one.
  useEffect(() => {
    setPage((p) => Math.min(p, gridPageCount - 1));
  }, [gridPageCount]);
  useEffect(() => {
    const id = jumpToRef.current;
    if (id == null) return;
    jumpToRef.current = null;
    const slot = activeIds.indexOf(id);
    if (slot !== -1 && !scrollMode) setPage(pageOfSlot(slot, layout));
  }, [activeIds, layout, scrollMode]);
  /** Pending "open this parent's workers too?" prompt, or null. */
  const [familyPull, setFamilyPull] = useState<Dyn | null>(null);
  /** Agent requests awaiting the user (adopt / self-refresh), from the terminals poll. */
  const [agentApprovals, setAgentApprovals] = useState<Dyn[]>([]);
  /** Ids dismissed without an answer this run; they stay pending server-side. */
  const [dismissedApprovals, setDismissedApprovals] = useState<Set<string>>(() => new Set());
  const pendingApproval = agentApprovals.find((a) => !dismissedApprovals.has(a.id)) || null;
  const answerAgentApproval = useCallback(async (id: string, approve: boolean) => {
    try {
      const res = await fetch(`/api/agent-approvals/${encodeURIComponent(id)}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ approve }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        return { ok: false, error: data.approval?.detail || data.error || `Studio answered ${res.status}` };
      }
      setAgentApprovals((prev) => prev.filter((a) => a.id !== id));
      return { ok: true };
    } catch (_) {
      return { ok: false, error: "Studio did not answer; try again." };
    }
  }, []);
  const dismissAgentApproval = useCallback(() => {
    if (!pendingApproval) return;
    const id = pendingApproval.id;
    setDismissedApprovals((prev) => new Set(prev).add(id));
  }, [pendingApproval]);
  const confirmFamilyPull = () => {
    const fp = familyPull;
    setFamilyPull(null);
    if (!fp) return;
    setActiveIds((prev) => (
      scrollMode
        ? spliceFamilyAfter(prev as (string | null)[], fp.workerIds, fp.parentId)
        : pullFamily(prev as (string | null)[], fp.workerIds, fp.anchor, layout)
    ));
  };
  // Engine's selected tab (Live|Models|Requests|API|Logs). Held here so it
  // survives leaving and re-entering the section.
  const [engineTab, setEngineTab] = useState("live");
  // terminal_id → live activity state, so Reports can put a state dot on rows
  // for sessions that are still running. Historical rows have no live state and
  // are left undotted rather than shown as idle — "not running now" and "idle"
  // are different facts.
  const reportsStatusByTerminal = useMemo(() => {
    const map: Record<string, string | null> = {};
    for (const s of sessions) {
      if (s.terminalId) map[s.terminalId] = s.activityState || s.status || null;
    }
    return map;
  }, [sessions]);
  // Last pane slot each session occupied, so activating a session from
  // Projects/Fleet/palette focuses its own pane instead of reshuffling the grid.
  const [paneSlotBySession, setPaneSlotBySession] = useState<Map<string, number>>(() => new Map());
  const showFleetView = activeSection === "fleet";
  const showLocalBroker = activeSection === "engine";
  // True while the model picker's drop-down is open. Named for what it is now:
  // it used to gate a whole "DEFAULTS" drop-down bar, which no longer exists.
  // Its one remaining job is telling useLocalModels to poll on the fast cadence
  // while a human is actually looking at the list.
  const [modelPickerOpen, setModelPickerOpen] = useState(false);
  // Local model broker (machine-global): queue + metrics. Polling is gated on
  // localEnabled so a disabled feature does zero background work.
  const [localEnabled, setLocalEnabled] = useState(() => {
    try { return localStorage.getItem("cockpit-local-enabled") === "true"; } catch (_) { return false; }
  });
  const [localMetrics, setLocalMetrics] = useState<Dyn | null>(null); // GET /api/local/metrics
  const [localStatus, setLocalStatus] = useState<Dyn | null>(null); // GET /api/local/{id}/health — is the provider reachable
  const [metricsWindow] = useState("lifetime"); // lifetime | 24h | session (legacy TopBar quick-glance poller)
  // Provider registry (ProviderPicker owns the fetch + localStorage selection;
  // this mirrors the full selected provider object back up so App can gate
  // per-capability polling and panel rendering).
  const [selectedProvider, setSelectedProvider] = useState<Dyn | null>(null); // {id,label,kind,scope,capabilities} | null
  // GET /api/local/{id}/models and the load/unload busy marker live in the
  // shared useLocalModels store (one poller, every surface reads it) — see the
  // useLocalModelsPoller call below.
  // Drag-and-drop state for pane reordering
  const [dragSource, setDragSource] = useState<number | null>(null);   // pane index being dragged
  const [dragOverSlot, setDragOverSlot] = useState<number | null>(null); // slot index being hovered
  const [showOnboarding, setShowOnboarding] = useState(() => {
    try { return localStorage.getItem(ONBOARDING_KEY) !== "true"; } catch (_) { return true; }
  });
  const [showWhatsNew, setShowWhatsNew] = useState(() => !showOnboarding && shouldOpenWhatsNew(import.meta.env?.VITE_APP_VERSION));
  const [workspacePresets, setWorkspacePresets] = useState<Dyn[]>(() => lsLoad<Dyn[]>(WORKSPACES_KEY, []));
  const paneRefs = useRef<(TerminalPaneHandle | null)[]>([]);
  const prevStatesRef = useRef<Record<string, string>>({});
  // Bridge end-event tracking (see utils/bridgeEvents.js) — last-seen
  // record per id + a permanent "already toasted" set, so a bridge
  // ending fires exactly one Toast regardless of how many more polls observe
  // its terminal state before the backend's TTL prunes it.
  const prevMailboxStatesRef = useRef<Map<string, Dyn>>(new Map());
  const seenMailboxIdsRef = useRef<Set<string>>(new Set());
  // Mailbox pauses announce once each, and re-announce after a resume — see
  // computePauseEvents. Separate from seenMailboxIdsRef, which is permanent.
  const pausedMailboxIdsRef = useRef<Set<string>>(new Set());

  // System stats (polled from /api/system every 5s)
  const [systemStats, setSystemStats] = useState<Dyn | null>(null);

  // Auto-update check (Tauri desktop only)
  useEffect(() => {
    let cancelled = false;
    // Held outside the promise so cleanup can actually STOP the poll. Previously
    // only the `cancelled` flag was set on unmount, which gated the async
    // continuation but left this interval running for up to 2s — and its callback
    // touches `window`, so an unmount mid-poll threw "window is not defined"
    // after teardown. Harmless in the browser, but it makes tests flaky and
    // would leak a timer on any future remount.
    let tauriPoll: ReturnType<typeof setInterval> | null = null;

    // Poll for Tauri IPC bridge (may not be injected immediately on remote URLs)
    const waitForTauri = () => new Promise((resolve) => {
      const isTauri = () => !!(
        typeof window !== "undefined" && ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__)
      );
      if (isTauri()) return resolve(true);
      let attempts = 0;
      tauriPoll = setInterval(() => {
        attempts++;
        if (cancelled) { if (tauriPoll) clearInterval(tauriPoll); resolve(false); return; }
        if (isTauri()) { if (tauriPoll) clearInterval(tauriPoll); resolve(true); }
        else if (attempts >= 20) { if (tauriPoll) clearInterval(tauriPoll); resolve(false); } // 2s max
      }, 100);
    });

    (async () => {
      const hasTauri = await waitForTauri();
      console.log("[updater] IPC bridge:", hasTauri ? "available" : "not found (browser mode)");
      if (!hasTauri || cancelled) return;
      try {
        console.log("[updater] Checking for updates...");
        const { check } = await import("@tauri-apps/plugin-updater");
        const update = await check();
        console.log("[updater] Result:", update ? `v${update.version} available` : "up to date");
        if (cancelled || !update) return;
        toast(
          `Update available: v${update.version}`,
          "info",
          0, // persistent until dismissed
          {
            label: "Install & Restart",
            onClick: async () => {
              try {
                toast("Downloading update...", "info", 0);
                // Shut down the backend sidecar before the NSIS installer runs.
                // Without this, Windows locks the sidecar exe and the installer
                // cannot replace it, leaving the old version running after restart.
                // `reason=update` makes the sidecar exit with a code the
                // supervisor will NOT restart (it used to respawn after 2 s, mid-
                // download, re-locking the exe so the install never took). Then
                // wait until it has really stopped answering, instead of a fixed
                // 800 ms guess, capped so a stuck server cannot block the update.
                try { await fetch("/api/shutdown?reason=update", { method: "POST" }); } catch (_) {}
                for (let i = 0; i < 40; i++) {
                  await new Promise((r) => setTimeout(r, 250));
                  try { await fetch("/api/version", { cache: "no-store" }); } catch (_) { break; }
                }
                await update.downloadAndInstall();
                const { relaunch } = await import("@tauri-apps/plugin-process");
                await relaunch();
              } catch (err) {
                toast(`Update failed: ${err instanceof Error ? err.message : String(err)}`, "error");
              }
            },
          }
        );
      } catch (err) {
        console.error("[updater] check failed:", err);
      }
    })();
    return () => { cancelled = true; if (tauriPoll) clearInterval(tauriPoll); };
  // eslint-disable-next-line react-hooks/exhaustive-deps -- toast is stable (useCallback with empty deps); adding it would not cause re-runs but the rule can't verify stability across files
  }, []);


  // Health-check polling: wait for backend to be ready (re-runs on crash recovery)
  useEffect(() => {
    if (backendReady) return; // Already connected, nothing to do
    let cancelled = false;
    let attempts = 0;
    const maxAttempts = 60; // 30s at 500ms intervals (longer for crash recovery)

    const check = async () => {
      while (!cancelled && attempts < maxAttempts) {
        try {
          const res = await fetch("/api/me");
          if (res.ok) {
            const data = await res.json();
            if (!cancelled) {
              setBackendReady(true);
              setBackendError(false);
              setUser(data);
            }
            return;
          }
        } catch (_) {
          // Backend not up yet
        }
        attempts++;
        await new Promise((r) => setTimeout(r, 500));
      }
      if (!cancelled) setBackendError(true);
    };

    check();
    return () => { cancelled = true; };
  }, [backendReady]);

  // Add locations to the curated list (deduped by path, no cap)
  /** Update savedLocations with a transform and persist */
  const updateLocations = useCallback((fn: (prev: SavedLocation[]) => SavedLocation[]) => {
    setSavedLocations((prev) => {
      const next = fn(prev);
      lsSave(LOCATIONS_KEY, next);
      return next;
    });
  }, []);

  const addLocations = useCallback((dirs: string[]) => {
    updateLocations((prev) => {
      const added = dirs.filter(Boolean).map((d) => ({ path: d, bypassPermissions: false }));
      return dedupeLocations([...prev, ...added]);
    });
  }, [updateLocations]);

  const removeLocation = useCallback((dir: string) => {
    updateLocations((prev) => prev.filter((l) => l.path !== dir));
  }, [updateLocations]);

  const toggleLocationBypass = useCallback((dir: string) => {
    updateLocations((prev) =>
      prev.map((l) => l.path === dir ? { ...l, bypassPermissions: !l.bypassPermissions } : l)
    );
  }, [updateLocations]);

  // Check if a location has bypass enabled
  const getLocationBypass = useCallback((dir: string) => {
    return savedLocations.find((l) => l.path === dir)?.bypassPermissions || false;
  }, [savedLocations]);

  // Publish savedLocations to the desktop's remote gateway so Plexar Mobile's
  // folder picker can offer them (Studio Remote v1, SPEC §2). Debounced 1s,
  // fire-and-forget: this is background sync, never a user-facing error.
  // An empty list is skipped UNTIL something has actually been published —
  // otherwise a fresh install with no saved locations would PUT an empty
  // array on every mount — but once a location has been published, a later
  // removal down to zero MUST still be sent so the phone's list clears too.
  const remoteLocationsTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const remoteLocationsPublishedRef = useRef(false);
  useEffect(() => {
    if (savedLocations.length === 0 && !remoteLocationsPublishedRef.current) return;
    remoteLocationsPublishedRef.current = true;
    if (remoteLocationsTimerRef.current) clearTimeout(remoteLocationsTimerRef.current);
    remoteLocationsTimerRef.current = setTimeout(() => {
      fetch("/api/remote/locations", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          locations: savedLocations.map((l) => ({ path: l.path, name: l.name || null })),
        }),
      }).catch((err) => console.debug("[cockpit] remote locations publish failed", err));
    }, 1000);
    return () => { if (remoteLocationsTimerRef.current) clearTimeout(remoteLocationsTimerRef.current); };
  }, [savedLocations]);

  // Paired machines (Studio peers). One poller app-wide; Settings, the sidebar
  // and the New session dialog all read the same store.
  const { peers, live: peerLive, loaded: peersLoaded } = usePeers();
  usePeersPoller(backendReady);
  const peersRef = useRef(peers);
  peersRef.current = peers;
  const peerLiveRef = useRef(peerLive);
  peerLiveRef.current = peerLive;

  /** A session created on another machine: POST /api/peers/{id}/sessions, then
   *  an ordinary pane attached through /ws/peer. */
  const createPeerSession = useCallback(async (name: string, workdir: string | undefined, sessionModel: string | undefined, options: CreateOptions) => {
    const localId = nextLocalId++;
    const sessionName = name || `Session ${localId}`;
    const machineId = options.machine ?? "";
    const peer = (peersRef.current.find((p) => p.id === machineId) || { id: machineId }) as PeerEntry;
    setSessions((prev) => [...prev, {
      ...peerSessionRecord(peer, { id: null, name: sessionName, model: sessionModel, harness: options.harness, working_dir: workdir } as unknown as RemoteSessionRow, localId as unknown as string),
      status: "starting",
      permissionMode: options.permissionMode,
      effort: options.effort,
      bypassPermissions: !!options.bypassPermissions,
    }]);
    jumpToRef.current = localId;
    setActiveIds((prev) => placeInView(prev, localId, pagingRef.current.pageStart));
    const r = await peersApi.createSession(machineId, peerCreateBody({
      name: sessionName, workdir: workdir as string, harness: options.harness ?? "", model: sessionModel ?? "",
      permissionMode: options.permissionMode, effort: options.effort, bypassPermissions: options.bypassPermissions,
    }));
    const remoteSession = r.data?.session as { id?: string } | undefined;
    if (!r.ok || !remoteSession?.id) {
      toast(r.reason ? `${peer.label || peer.id}: ${describePeerStatus({ reason: r.reason }).label}` : r.error || "Failed to create session", "error");
      setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, status: "error" } : s)));
      return;
    }
    setSessions((prev) => prev.map((s) => (s.id === localId
      ? { ...s, remoteId: remoteSession.id, status: "running", adoptedAt: Date.now() } : s)));
  }, [toast]);

  // Create a new terminal session
  const createSession = useCallback(async (name: string, workdir: string | undefined, sessionModel: string | undefined, options: CreateOptions = {}) => {
    if (options.machine) return createPeerSession(name, workdir, sessionModel, options);
    const localId = nextLocalId++;
    const sessionName = name || `Session ${localId}`;
    const dir = workdir || "C:\\Code";
    const useModel = sessionModel || model;
    // Per-session overrides from the New Session dialog. Each falls back to the
    // TopBar state, so every existing caller (which passes none) is unchanged.
    // `??` not `||`: effort's "" is a real value meaning "no effort flag", and
    // `||` would silently promote it to the TopBar's setting.
    const usePermissionMode = options.permissionMode ?? permissionMode;
    const useEffort = options.effort ?? effort;
    const useHarness = options.harness ?? harness;
    const useFast = options.fast ?? fast;

    // Plexar Harness is a PTY harness like codex: the same /api/terminals POST,
    // with the model and effort taken from the TopBar's harness pills (they
    // persist to these keys) rather than the Claude/Codex model pill.
    let harnessModel = "";
    let harnessEffort = "";
    if (useHarness === "plexar-harness") {
      try {
        harnessModel = localStorage.getItem("cockpit-harness-model") || "";
        harnessEffort = localStorage.getItem("cockpit-harness-effort") || "";
      } catch { /* per-viewer convenience only */ }
    }
    const isPlexarHarness = useHarness === "plexar-harness";
    // A shell runs no model: no model, effort, fast or provider ever rides the spawn.
    const isShellHarness = useHarness === "shell";
    const spawnModel = isShellHarness ? "" : isPlexarHarness ? harnessModel : useModel;
    const spawnEffort = isShellHarness ? "" : isPlexarHarness ? harnessEffort : useEffort;

    addLocations([dir]);

    setRecentLocations((prev) => {
      const next = [dir, ...prev.filter((l) => l !== dir)].slice(0, 5);
      lsSave(RECENTS_KEY, next);
      return next;
    });

    const newSession = {
      id: localId,
      name: sessionName,
      terminalId: null,
      model: spawnModel,
      harness: useHarness,
      permissionMode: usePermissionMode,
      effort: spawnEffort,
      fast: useFast,
      codex_session_id: useHarness === "codex" ? options.resumeSessionId || null : null,
      status: "starting",
      workdir: dir,
      bypassPermissions: !!options.bypassPermissions,
    };
    setSessions((prev) => [...prev, newSession]);
    jumpToRef.current = localId;
    setActiveIds((prev) => placeInView(prev, localId, pagingRef.current.pageStart));

    try {
      const isOpus = (
        useModel === "opus" ||
        useModel === "claude-opus-4-6[1m]" ||
        useModel === "claude-opus-4-7" ||
        useModel === "claude-opus-4-7[1m]" ||
        useModel === "claude-opus-4-8" ||
        useModel === "claude-opus-4-8[1m]"
      );
      const body = {
        name: sessionName,
        model: spawnModel,
        workdir: dir,
        // No mounted pane to measure yet at this point (see DEFAULT_SPAWN_COLS
        // doc comment in terminalFit.js) — TerminalPane's first safeFit()
        // corrects this immediately after mount.
        cols: DEFAULT_SPAWN_COLS,
        rows: DEFAULT_SPAWN_ROWS,
        permissionMode: usePermissionMode,
        effort: spawnEffort,
        // Which CLI to spawn ("claude-code" | "codex" | "plexar-harness"); the backend validates it.
        harness: useHarness,
        fast: !isPlexarHarness && !isShellHarness && isOpus && useFast,
        ...(!isPlexarHarness && !isShellHarness && getModelProvider(useModel) === "openrouter"
          ? { provider: "openrouter", providerModel: useModel }
          : {}),
        ...(!isPlexarHarness && !isShellHarness && getModelProvider(useModel) === "local"
          ? (() => {
              const parsed = parseLocalModelId(useModel);
              return parsed
                ? { provider: "local", providerModel: `${parsed.providerId}::${parsed.modelId}` }
                : {};
            })()
          : {}),
        ...(options.continueSession ? { continue: true } : {}),
        ...(options.bypassPermissions ? { bypassPermissions: true } : {}),
        ...(options.resumeSessionId ? { resume_session_id: options.resumeSessionId } : {}),
        ...(options.forkOf ? { fork_of: options.forkOf } : {}),
      };

      const res = await fetch("/api/terminals", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      const data = await res.json();

      if (!res.ok || data.error) {
        toast(data.error || "Failed to create session", "error");
        setSessions((prev) =>
          prev.map((s) => s.id === localId ? { ...s, status: "error" } : s)
        );
        return;
      }

      setSessions((prev) =>
        prev.map((s) =>
          s.id === localId ? { ...s, terminalId: data.id, status: "running",
            codex_session_id: data.codex_session_id || s.codex_session_id } : s
        )
      );
    } catch (_err) {
      toast("Failed to create session", "error");
      setSessions((prev) =>
        prev.map((s) => s.id === localId ? { ...s, status: "error" } : s)
      );
    }
  }, [model, harness, permissionMode, effort, fast, addLocations, toast, createPeerSession]);

  // Remove a session (kills terminal on server) with 12s undo window.
  // Codex undo requires its exact chat identity; Claude retains its established
  // most-recent-in-directory fallback when no exact identity is available.
  const removeSession = useCallback(async (localId: string | number) => {
    const session = sessions.find((s) => s.id === localId);
    if (!session) return;

    // Closing a pane of another machine's session only hides it here: the session
    // keeps running there and stays in the sidebar. Ending it is endPeerSession.
    if (session.machine) {
      setSessions((prev) => prev.filter((s) => s.id !== localId));
      setActiveIds((prev) => prev.map((id) => id === localId ? null : id));
      return;
    }

    // Kill backend terminal (best-effort — same behavior as before)
    if (session.terminalId) {
      fetch(`/api/terminals/${session.terminalId}`, { method: "DELETE" })
        .catch(() => toast("Failed to kill session on server", "error"));
    }

    // Remove from local state
    setSessions((prev) => prev.filter((s) => s.id !== localId));
    setActiveIds((prev) => prev.map((id) => id === localId ? null : id));

    // Quick Resume: 12s undo window. Skip the offer if the session never
    // produced any meaningful state (status was 'starting' or 'error' and
    // there is no claude_session_id to resume from).
    const canResume = session.terminalId && (
      session.harness === "codex" ? !!session.codex_session_id
        : !!session.claude_session_id || session.status === "running"
    );
    if (!canResume) return;

    toast(
      `Closed "${session.name}"`,
      "info",
      12000,
      {
        label: "Undo",
        onClick: () => {
          createSession(
            session.name,
            session.workdir,
            session.model,
            { harness: session.harness, permissionMode: session.permissionMode,
              effort: session.effort, fast: session.fast, bypassPermissions: session.bypassPermissions,
              ...(session.codex_session_id || session.claude_session_id
                ? { resumeSessionId: session.codex_session_id || session.claude_session_id }
                : { continueSession: true }) }
          );
        },
      }
    );
  }, [sessions, toast, createSession]);

  // Hide: take a pane off the grid WITHOUT ending it. The session stays in the
  // sidebar (still running, still polled) and a click there puts it back. Only the
  // slot is nulled -- never compacted, same as removeSession, so slot indices stay
  // stable. X (removeSession) still ends the session; owner 2026-10-01: "the X
  // closed the full thing" when he only wanted the pane gone.
  const hideSession = useCallback((localId: string | number) => {
    setActiveIds((prev) => prev.map((id) => (id === localId ? null : id)));
  }, []);

  // Select a session: fill an empty pane slot if available, never auto-rearrange
  const selectSession = useCallback((id: string | number) => {
    // Already placed (on ANY page): just jump to its page, never a second slot.
    const at = pagingRef.current.ids.indexOf(id);
    if (at !== -1) {
      if (!pagingRef.current.scrollMode) setPage(pageOfSlot(at, pagingRef.current.layout));
      return;
    }
    jumpToRef.current = id;
    setActiveIds((prev) => placeInView(prev, id, pagingRef.current.pageStart));
  }, []);

  /**
   * Bring a folder's panes into view. Scroll mode only — in the grid there is
   * nothing to scroll, and silently switching modes on a sidebar click would
   * rearrange the whole workspace for someone who just wanted to look at a
   * folder. Returns false when it did nothing, so callers can fall back.
   */
  const scrollToFolder = useCallback((workdir: string) => {
    if (!scrollMode || !stageRef.current) return false;
    const key = normalizeWorkdir(workdir) || "";
    const head = stageRef.current.querySelector(`[data-folder-head="${CSS.escape(key)}"]`);
    if (!head) return false;
    head.scrollIntoView({
      block: "start",
      behavior: window.matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth",
    });
    return true;
  }, [scrollMode]);

  /**
   * The children to render, in order.
   *
   * GRID: exactly `layout` slots, no headers — byte-for-byte the old behaviour.
   * SCROLL: every filled slot, ordered by working folder, with a header item
   * before each group. Groups are DERIVED from `workdir` and never stored:
   * `activeIds` stays a flat positional array, so `swapPanes` is untouched and
   * there is no second source of truth about where a session lives.
   *
   * Keyed through `normalizeWorkdir` — indexing by raw `workdir` silently
   * misses whenever a path uses forward slashes or a trailing separator, which
   * is exactly how the Inspector lost its git row.
   */
  const renderItems = useMemo(() => {
    if (!scrollMode) {
      return {
        items: Array.from({ length: layout }, (_, i) => ({ type: "slot", idx: pageStart + i })),
        tracks: layout,
        spans: new Map(),
      };
    }
    const groups = new Map(); // normalized dir -> {label, branch, slots[]}
    for (let idx = 0; idx < activeIds.length; idx++) {
      const id = activeIds[idx];
      if (id == null) continue; // empty slots are a GRID concept; scroll omits them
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
      groups.get(key).slots.push(idx);
    }
    // Apply the user's order. Unknown folders keep first-appearance order and
    // sort after the known ones -- a Map preserves insertion order, so the
    // sort only has to be STABLE, which Array#sort is.
    const rank = new Map(groupOrder.map((k, i) => [k, i]));
    const ordered = [...groups.entries()].sort(
      (a, b) => (rank.get(a[0]) ?? Number.MAX_SAFE_INTEGER) - (rank.get(b[0]) ?? Number.MAX_SAFE_INTEGER),
    );

    const sizes = ordered.map(([, g]) => g.slots.length);
    const { tracks, exact } = fillWidth
      ? computeFillTracks(layout, sizes)
      : { tracks: layout, exact: true };

    const items = [];
    const spans = new Map();
    for (const [key, g] of ordered) {
      items.push({ type: "header", folder: key, label: g.label, branch: g.branch, count: g.slots.length });
      // Columns this group gets. Never more than `layout` -- the 1-8 control is
      // still the ceiling on panes per row; fill-width only stops a SHORT group
      // from leaving the rest of its row empty.
      const cols = Math.min(Math.max(1, g.slots.length), layout);
      const span = fillWidth && exact ? tracks / cols : tracks / layout;
      for (const idx of g.slots) {
        items.push({ type: "slot", idx });
        spans.set(idx, Math.max(1, Math.round(span)));
      }
    }
    return { items, tracks, spans };
  }, [scrollMode, layout, pageStart, activeIds, sessions, gitStatuses, fillWidth, groupOrder]);

  const { items: renderRows, tracks: gridTracks, spans: spanBySlot } = renderItems;

  /** The folder keys in the order they are currently rendered. */
  const orderedGroupKeys = useMemo(
    () => renderRows.filter((i) => i.type === "header").map((i) => i.folder),
    [renderRows],
  );

  // Track the first folder whose panes still occupy the viewport. Sticky
  // headers keep their screen position after their original row has passed,
  // so use each group's final pane as its end boundary instead of comparing
  // header tops. This reads layout only; pane order and terminal identity stay
  // untouched. Coalesce wheel/trackpad events to one measurement per frame.
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage || !scrollMode || activeSection !== "work") return;
    let frame: number | null = null;
    const measure = () => {
      frame = null;
      const headers = [...stage.querySelectorAll<HTMLElement>("[data-folder-head]")];
      const top = stage.getBoundingClientRect().top;
      const current = headers.find((header, index) => {
        const lastPane = headers[index + 1]?.previousElementSibling || stage.lastElementChild;
        return lastPane && lastPane.getBoundingClientRect().bottom > top + header.getBoundingClientRect().height;
      }) || headers.at(-1);
      setVisibleFolder(current?.dataset.folderHead ?? null);
    };
    const schedule = () => {
      if (frame === null) frame = requestAnimationFrame(measure);
    };
    stage.addEventListener("scroll", schedule, { passive: true });
    window.addEventListener("resize", schedule);
    const observer = new ResizeObserver(schedule);
    observer.observe(stage);
    schedule();
    return () => {
      stage.removeEventListener("scroll", schedule);
      window.removeEventListener("resize", schedule);
      observer.disconnect();
      if (frame !== null) cancelAnimationFrame(frame);
    };
  }, [scrollMode, activeSection, backendReady, orderedGroupKeys]);

  /** Move a folder group so it takes `toKey`'s position. Writes the WHOLE
   *  visible order, not just the moved pair, so the stored list always
   *  describes what the user is looking at. */
  const moveGroup = useCallback((fromKey: string, toKey: string) => {
    if (!fromKey || !toKey || fromKey === toKey) return;
    const keys = [...orderedGroupKeys];
    const fi = keys.indexOf(fromKey);
    const ti = keys.indexOf(toKey);
    if (fi < 0 || ti < 0) return;
    keys.splice(ti, 0, keys.splice(fi, 1)[0]);
    setGroupOrder(keys);
  }, [orderedGroupKeys]);

  /** Slot index -> normalized folder, so a drop can be refused across groups
   *  without recomputing the grouping inside an event handler. */
  const folderBySlot = useMemo(() => {
    const m = new Map();
    activeIds.forEach((id, idx) => {
      if (id == null) return;
      const s = sessions.find((x) => x.id === id);
      if (s) m.set(idx, normalizeWorkdir(s.workdir) || "");
    });
    return m;
  }, [activeIds, sessions]);

  // Explicitly place a session into a specific pane slot index
  /**
   * Put a session into a pane slot.
   *
   * `insert` decides what happens when the session is NOT already on screen,
   * and the two modes want opposite things:
   *
   * - GRID (insert=false): write into the target slot. The grid DRAWS its
   *   empty slots, so the user aims at a gap; landing on an occupied slot is
   *   a deliberate replace.
   * - SCROLL (insert=true): SPLICE in. Scroll mode omits empty slots -- there
   *   is nothing to aim at but occupied panes -- so an overwrite is never what
   *   the user meant. It silently evicted the pane they dropped onto, which is
   *   why adding a second session to a folder looked impossible without
   *   closing and reopening one.
   */
  const placeSession = useCallback((sessionId: string | number, slotIndex: number, { insert = false }: { insert?: boolean } = {}) => {
    setActiveIds((prev) => {
      const from = prev.indexOf(sessionId);
      if (from === slotIndex) return prev;
      const next = [...prev];
      if (from !== -1) {
        // Already on screen: swap positions (target may be null = empty slot).
        while (next.length <= slotIndex) next.push(null);
        const tmp = next[slotIndex];
        next[slotIndex] = sessionId;
        next[from] = tmp;
      } else if (insert) {
        // Lands exactly where dropped and displaces NOTHING; slots after it
        // shift along by one.
        next.splice(Math.max(0, Math.min(slotIndex, next.length)), 0, sessionId);
      } else {
        while (next.length <= slotIndex) next.push(null);
        next[slotIndex] = sessionId;
      }
      return next;
    });
  }, []);

  // Persist sessions to localStorage
  const [sessionsHydrated, setSessionsHydrated] = useState(false);
  useEffect(() => {
    if (sessionsHydrated) saveSessions(sessions, activeIds);
  }, [sessions, activeIds, sessionsHydrated]);

  // Restore saved sessions once backend is ready.
  // Reattach by identity, or resume a known Codex chat after a backend restart.
  // Never substitute an arbitrary most-recent chat for a missing identity.
  const restoredRef = useRef(false);
  useEffect(() => {
    if (!backendReady || restoredRef.current) return;
    restoredRef.current = true;

    (async () => {
      const saved = loadSavedSessions();
      if (!saved.length) { setSessionsHydrated(true); return; }

      try {
        const res = await fetch("/api/terminals");
        if (!res.ok) throw new Error("Session restore unavailable");
        const data = await res.json();
        const backendTerminals: Dyn[] = data.terminals || [];

        // Exact identity takes precedence over the legacy name/directory match.
        const claimed = new Set<string>();
        const reattached: Session[] = [];
        const toResume: Session[] = [];
        for (const s of saved) {
          // A session on another machine reattaches by its peer id and remote id;
          // the peer poll drops it if that machine no longer has it.
          if (s.machine) {
            if (s.remoteId) reattached.push({ ...s, id: nextLocalId++, terminalId: null, status: "running" });
            continue;
          }
          const available = backendTerminals.filter((t) => t.alive && !claimed.has(t.id));
          let match = available.find((t) => t.id === s.terminalId);
          if (!match && s.codex_session_id) {
            match = available.find((t) => t.harness === "codex" && t.codex_session_id === s.codex_session_id);
          }
          // Legacy records have no identity. Only accept a unique name AND
          // directory match; never attach a known identity to a different chat.
          if (!match && !s.terminalId && !s.codex_session_id) {
            const candidates = available.filter((t) => t.name === s.name &&
              t.working_dir === s.workdir && (t.harness || getModelHarness(t.model)) === s.harness);
            if (candidates.length === 1) match = candidates[0];
          }
          if (match) {
            claimed.add(match.id);
            reattached.push({
              id: nextLocalId++,
              name: s.name,
              terminalId: match.id,
              model: s.model || match.model || "sonnet",
              harness: match.harness || s.harness || "claude-code",
              permissionMode: s.permissionMode,
              effort: s.effort,
              fast: s.fast,
              codex_session_id: match.codex_session_id || s.codex_session_id || null,
              status: "running",
              workdir: s.workdir || match.working_dir || "",
              bypassPermissions: match.bypass_permissions || false,
              activityState: match.activity_state,
              tokens: match.tokens || 0,
              cost: match.cost || 0,
              context_percent: match.context_percent ?? null,
              // claude_session_id allows precise --resume on close/undo.
              // If the backend doesn't expose this field yet, it will be undefined
              // and removeSession will fall back to continueSession: true.
              claude_session_id: match.claude_session_id || null,
              // Without this a reloaded worker looked top-level and joined the grid.
              ...(match.parent_id ? { parentTerminalId: match.parent_id } : {}),
              ...(s.fromPhone ? { fromPhone: true } : {}),
              inGrid: s.inGrid,
            });
          } else if (s.harness === "codex") {
            if (s.codex_session_id) toResume.push(s);
            else {
              reattached.push({ ...s, id: nextLocalId++, terminalId: null, status: "error" });
              toast(`Cannot restore "${s.name}": its Codex session ID was not recorded. Saved details were preserved.`, "error");
            }
          }
        }

        if (reattached.length > 0) {
          console.log(`[cockpit] Reattached ${reattached.length} session(s) to surviving backend terminals`);
          setSessions(reattached);
          // No slot ceiling: panes beyond `layout` simply land on later pages.
          setActiveIds(restoredGrid(toRecords(reattached)));
          addLocations(reattached.filter((s) => !s.machine).map((s) => s.workdir).filter((d): d is string => !!d));
        } else {
          setSessions([]);
          setActiveIds([]);
        }
        for (const s of toResume) {
          await createSession(s.name, s.workdir, s.model, {
            harness: "codex", resumeSessionId: s.codex_session_id,
            permissionMode: s.permissionMode, effort: s.effort, fast: s.fast,
            bypassPermissions: s.bypassPermissions,
          });
        }
        setSessionsHydrated(true);
      } catch (_) {
        // Backend unreachable — don't restore, don't clear
        return;
      }
    })();
  }, [backendReady, addLocations, createSession, toast]);

  // Warm the TASKS probe as soon as the backend answers, so opening TASKS
  // never waits on it (see the load-time note in TasksView.jsx).
  useEffect(() => { if (backendReady) prefetchFrameworkProbe(); }, [backendReady]);

  // Request notification permission
  const notifRequested = useRef(false);
  useEffect(() => {
    if (sessions.length > 0 && !notifRequested.current && "Notification" in window) {
      notifRequested.current = true;
      if (Notification.permission === "default") {
        Notification.requestPermission();
      }
    }
  }, [sessions.length]);

  // Poll /api/terminals every 3s — detect backend death and trigger recovery
  const pollFailCount = useRef(0);
  useEffect(() => {
    if (!backendReady) return;
    pollFailCount.current = 0;
    const poll = async () => {
      try {
        const res = await fetch("/api/terminals");
        if (!res.ok) throw new Error("not ok");
        pollFailCount.current = 0; // Reset on success
        const data = await res.json();
        const approvals = Array.isArray(data.agent_approvals) ? data.agent_approvals : [];
        setAgentApprovals((prev) => (
          prev.length === approvals.length && prev.every((a, i) => a.id === approvals[i].id) ? prev : approvals
        ));
        const termMap: Record<string, Dyn> = {};
        for (const t of data.terminals) {
          termMap[t.id] = t;
        }

        setSessions((prev) => {
            let changed = false;

            const updated = prev.map((s) => {
              if (!s.terminalId || !termMap[s.terminalId]) return s;
              const t = termMap[s.terminalId];
              const newState = t.activity_state;
              const newTokens = t.tokens || 0;
              const newCost = t.cost || 0;
              const newContextPercent = t.context_percent ?? null;
              const newClaudeSessionId = t.claude_session_id || null;
              const newCodexSessionId = t.codex_session_id || s.codex_session_id || null;
              const followsRename = typeof t.name === "string" && t.name.length > 0 && t.name !== s.backendName;
              const newName = followsRename ? t.name : s.name;
              const newBackendName = followsRename ? t.name : s.backendName;
              // A /model switch inside the CLI: the server reports it as live_model
              // once the transcript shows it. Never taken from t.model, which for
              // other providers is not in the picker's vocabulary.
              const newModel = (typeof t.live_model === "string" && t.live_model && resolveLiveModel(t.live_model, modelGroupsRef.current)) || s.model;
              if (
                s.model === newModel &&
                s.activityState === newState &&
                s.tokens === newTokens &&
                s.cost === newCost &&
                s.context_percent === newContextPercent &&
                s.claude_session_id === newClaudeSessionId &&
                s.codex_session_id === newCodexSessionId &&
                s.backendName === newBackendName
              ) {
                return s;
              }
              changed = true;
              return { ...s, model: newModel, activityState: newState, tokens: newTokens, cost: newCost, context_percent: newContextPercent, claude_session_id: newClaudeSessionId, codex_session_id: newCodexSessionId, name: newName, backendName: newBackendName };
            });

            // Adopt agent-spawned workers and phone-created sessions (and drop ones whose terminal is gone).
            const result = reconcileWorkers(toRecords(changed ? updated : prev), data.terminals, () => nextLocalId++ as unknown as string) as unknown as Session[];

            for (const s of result) {
              if (!s.terminalId) continue;
              notifyActivityChange(s.name, s.terminalId, prevStatesRef.current[s.terminalId], s.activityState);
              prevStatesRef.current[s.terminalId] = s.activityState as string;
            }

            return result;
          });
      } catch (_) {
        pollFailCount.current++;
        // After 3 consecutive failures (~9s), backend is dead — trigger recovery
        if (pollFailCount.current >= 3) {
          console.warn("[cockpit] Backend unreachable — entering recovery mode");
          setBackendReady(false);
          setSessionsHydrated(false);
          restoredRef.current = false; // Allow session restore on reconnect
        }
      }
    };
    const id = setInterval(poll, 3000);
    poll();
    return () => clearInterval(id);
  }, [backendReady]);

  // Claude Code's in-process subagents (Agent tool), one request for all sessions.
  // Read-only; best-effort like the workflows poll -- a failure keeps the last answer.
  useEffect(() => {
    if (!backendReady) return undefined;
    let cancelled = false;
    const load = async () => {
      try {
        const res = await fetch("/api/subagents");
        if (!res.ok) return;
        const data = await res.json();
        if (!cancelled) setSubagentsByTerminal(data.subagents || {});
      } catch { /* best-effort */ }
    };
    load();
    const id = setInterval(load, 4000);
    return () => { cancelled = true; clearInterval(id); };
  }, [backendReady]);

  // Poll git status (local mode only)
  const sessionsRef = useRef(sessions);
  sessionsRef.current = sessions;
  const savedLocationsRef = useRef(savedLocations);
  savedLocationsRef.current = savedLocations;

  /** The local record for a session on a paired machine, created on first use.
   *  Returns its local id; placing it is the caller's choice. */
  const adoptPeerSession = useCallback((peerId: string, remote: RemoteSessionRow) => {
    const existing = sessionsRef.current.find((s) => s.machine === peerId && s.remoteId === remote.id);
    if (existing) return existing.id;
    const peer = (peersRef.current.find((p) => p.id === peerId) || { id: peerId }) as PeerEntry;
    const id = nextLocalId++;
    const record = peerSessionRecord(peer, remote, id as unknown as string) as unknown as Session;
    sessionsRef.current = [...sessionsRef.current, record];
    setSessions((prev) => [...prev, record]);
    return id;
  }, []);
  const openPeerSession = useCallback((peerId: string, remote: RemoteSessionRow) => {
    selectSession(adoptPeerSession(peerId, remote));
  }, [adoptPeerSession, selectSession]);

  // End one session on a paired machine from the sidebar (the explicit action):
  // drop its pane here if open, then end it there. A 404 counts as already ended.
  const endPeerSession = useCallback(async (peerId: string, remote: RemoteSessionRow) => {
    const rec = sessionsRef.current.find((s) => s.machine === peerId && s.remoteId === remote.id);
    if (rec) await removeSession(rec.id); // drop the pane, then end it there
    const r = await peersApi.endSession(peerId, remote.id);
    if (!r.ok && r.status !== 404) {
      const peer = peersRef.current.find((p) => p.id === peerId);
      toast(`Could not end "${remote.name || remote.id}" on ${peer?.label || peerId}: ${r.error}`, "error");
    }
  }, [removeSession, toast]);

  // Each successful peer poll updates that machine's records; an unpaired
  // machine's records go. An unreachable peer keeps its panes.
  useEffect(() => {
    setSessions((prev) => {
      let next: SessionRecord[] = peersLoaded ? dropUnpairedPeerSessions(toRecords(prev), peers.map((p) => p.id)) : toRecords(prev);
      // A rename or relabel shows on open panes and the sidebar without a reload.
      if (peersLoaded) next = followPeerLabels(next, peers);
      for (const [id, l] of Object.entries(peerLive)) {
        if (Array.isArray(l.sessions) && l.status && !l.status.reason) next = reconcilePeerSessions(next, id, l.sessions);
      }
      return next as unknown as Session[];
    });
  }, [peerLive, peers, peersLoaded]);

  useEffect(() => {
    if (!backendReady) return;
    const fetchGit = async () => {
      const dirs = new Set([
        ...sessionsRef.current.filter((s) => !s.machine).map((s) => s.workdir).filter(Boolean),
        ...savedLocationsRef.current.map((l) => l.path),
      ]);
      if (dirs.size === 0) return;
      const results: Record<string, unknown> = {};
      const entries = [...dirs];
      const fetches = entries.map(async (dir) => {
        try {
          const url = `/api/git/status?path=${encodeURIComponent(dir as string)}`;
          const res = await fetch(url);
          if (res.ok) {
            const data = await res.json();
            results[normalizeWorkdir(dir)] = data;
          }
        } catch (_) { /* skip */ }
      });
      await Promise.all(fetches);
      setGitStatuses(results);
    };
    fetchGit();
    const id = setInterval(fetchGit, 30000);
    return () => clearInterval(id);
  }, [backendReady]);

  // Poll /api/system every 5s for CPU/RAM/GPU stats
  useEffect(() => {
    if (!backendReady) return;
    const fetchStats = async () => {
      try {
        const res = await fetch("/api/system");
        if (!res.ok) return;
        const data = await res.json();
        setSystemStats(data);
      } catch (_) {
        // leave systemStats unchanged on error
      }
    };
    fetchStats();
    const id = setInterval(fetchStats, 5000);
    return () => clearInterval(id);
  }, [backendReady]);

  // Poll /api/bridge/mb every 3s for V4 mailbox bridges. Two signals come out
  // of this: the usual end events, and PAUSE events — a bridge that hit its
  // round cap is waiting on the user and nothing resumes until they answer, so
  // it gets its own toast rather than only a badge on a pane that may not even
  // be on screen in the current layout.
  useEffect(() => {
    if (!backendReady) return;
    const fetchMailboxes = async () => {
      try {
        const res = await fetch("/api/bridge/mb");
        if (!res.ok) return;
        const data = await res.json();
        const list = data.bridges || [];
        setMailboxes(list);

        computePauseEvents(list, pausedMailboxIdsRef.current).forEach((rec) => {
          toast(
            `Bridge paused at its round cap (${rec.rounds_used}/${rec.max_rounds}) — grant more rounds or end it`,
            "warning",
          );
        });

        const events = computeEndEvents(MAILBOX_KIND, list, prevMailboxStatesRef.current, seenMailboxIdsRef.current);
        events.forEach((evt) => {
          const { message, type } = formatEndEventToast(evt);
          toast(message, type);
        });
      } catch (_) {
        // soft-fail — stale bridge state is not critical
      }
    };
    fetchMailboxes();
    const id = setInterval(fetchMailboxes, 3000);
    return () => clearInterval(id);
  }, [backendReady, toast]);

  // Poll /api/terminals/{id}/workflows every 3s — best-effort background polling
  const sessionsForWorkflows = useRef(sessions);
  sessionsForWorkflows.current = sessions;
  useEffect(() => {
    if (!backendReady) return;
    const controller = new AbortController();
    const { signal } = controller;

    const fetchWorkflows = async () => {
      const activeSessions = sessionsForWorkflows.current.filter((s) => s.terminalId);
      await Promise.all(
        activeSessions.map(async (s) => {
          try {
            const res = await fetch(`/api/terminals/${s.terminalId}/workflows`, { signal });
            if (!res.ok) return;
            const data = await res.json();
            const items = data.workflows || [];
            const inProgressCount = items.filter((w: Dyn) => w.status === "in_progress").length;
            setWorkflowsByTerminal((prev) => {
              const next = { ...prev, [s.terminalId as string]: { count: items.length, inProgressCount, items } };
              return next;
            });
          } catch (_) {
            // silently swallow — workflow polling is best-effort
          }
        })
      );
    };

    fetchWorkflows();
    const id = setInterval(fetchWorkflows, 3000);
    return () => {
      clearInterval(id);
      controller.abort();
    };
  }, [backendReady]);

  // Poll /api/terminals/{id}/usage + /api/usage/daily every 3s — best-effort background polling
  const sessionsForUsage = useRef(sessions);
  sessionsForUsage.current = sessions;
  const usageSamplesRef = useRef<Record<string, { output_tokens: number; t: number }>>({}); // { [terminalId]: { output_tokens, t } } — previous sample for client-side tok/s
  useEffect(() => {
    if (!backendReady) return;
    const controller = new AbortController();
    const { signal } = controller;

    const fetchUsage = async () => {
      const activeSessions = sessionsForUsage.current.filter((s) => s.terminalId);
      await Promise.all(
        activeSessions.map(async (s) => {
          try {
            const res = await fetch(`/api/terminals/${s.terminalId}/usage`, { signal });
            if (!res.ok) return;
            const data = await res.json();
            const now = performance.now();
            const prevSample = usageSamplesRef.current[s.terminalId as string];
            let tokensPerSec = 0;
            if (prevSample) {
              const dt = (now - prevSample.t) / 1000;
              if (dt > 0) {
                tokensPerSec = Math.round(
                  Math.max(0, (data.output_tokens - prevSample.output_tokens) / dt)
                );
              }
            }
            usageSamplesRef.current[s.terminalId as string] = { output_tokens: data.output_tokens, t: now };
            setUsageByTerminal((prev) => ({ ...prev, [s.terminalId as string]: { ...data, tokensPerSec } }));
          } catch (_) {
            // silently swallow — usage polling is best-effort
          }
        })
      );
      try {
        const res = await fetch("/api/usage/daily", { signal });
        if (res.ok) {
          const data = await res.json();
          setDailyUsage(data);
        }
      } catch (_) {
        // silently swallow — daily usage polling is best-effort
      }
    };

    fetchUsage();
    const id = setInterval(fetchUsage, 3000);
    return () => {
      clearInterval(id);
      controller.abort();
    };
  }, [backendReady]);

  // Persist the local-broker enable flag.
  useEffect(() => {
    try { localStorage.setItem("cockpit-local-enabled", String(localEnabled)); } catch (_) { /* ignore */ }
  }, [localEnabled]);

  // Poll the SELECTED provider's health every 3s while enabled.
  //
  // This replaced a machine-global `GET /api/local/status` poll when the lane
  // broker was removed (T11). That route fingerprinted whatever was listening
  // at the BROKER's address, so the indicator it fed was really reporting the
  // broker's liveness -- not the engine's. With no broker there is no such
  // address to probe, and `/health` is the surviving route that answers
  // exactly "is this provider reachable". The signal is therefore now
  // PER-PROVIDER rather than machine-global, which is the more truthful shape
  // anyway: the dot sits next to a provider you chose.
  useEffect(() => {
    if (!backendReady || !localEnabled || !selectedProvider) {
      setLocalStatus(null);
      return;
    }
    const providerId = selectedProvider.id;
    if (!(selectedProvider.capabilities || []).includes("health")) {
      setLocalStatus(null);
      return;
    }
    const controller = new AbortController();
    const { signal } = controller;
    const fetchStatus = async () => {
      try {
        const res = await fetch(`/api/local/${encodeURIComponent(providerId)}/health`, { signal });
        if (res.ok) setLocalStatus(await res.json());
      } catch (_) {
        // swallow — best-effort
      }
    };
    fetchStatus();
    const id = setInterval(fetchStatus, 3000);
    return () => {
      clearInterval(id);
      controller.abort();
    };
  }, [backendReady, localEnabled, selectedProvider]);

  // Poll the selected provider's metrics (10s) — gated so a disabled feature
  // or unselected provider costs nothing. Best-effort: errors/offline are
  // swallowed and surfaced as a null (offline) state. Gated on the provider
  // actually listing the capability.
  //
  // THE 3s QUEUE POLL IS GONE (T11). `/api/local/{id}/queue` was the lane
  // broker's snapshot and no provider serves that shape any more.
  useEffect(() => {
    if (!backendReady || !localEnabled || !selectedProvider) {
      setLocalMetrics(null);
      return;
    }
    const providerId = selectedProvider.id;
    const caps = selectedProvider.capabilities || [];
    const controller = new AbortController();
    const { signal } = controller;

    const fetchMetrics = async () => {
      if (caps.includes("metrics")) {
        try {
          const res = await fetch(`/api/local/${encodeURIComponent(providerId)}/metrics?window=${encodeURIComponent(metricsWindow)}`, { signal });
          setLocalMetrics(res.ok ? await res.json() : { reachable: false });
        } catch (_) {
          // swallow — best-effort
        }
      } else {
        setLocalMetrics(null);
      }
    };

    fetchMetrics();
    const slowId = setInterval(fetchMetrics, 10000);
    return () => {
      clearInterval(slowId);
      controller.abort();
    };
  }, [backendReady, localEnabled, selectedProvider, metricsWindow]);

  // `/api/local/{provider}/models` has exactly ONE poller app-wide, and it lives
  // in useLocalModels — App and Engine used to each run their own, asking the
  // same question twice every 10s whenever Engine was open. `watching` is the
  // "is anyone actually looking" gate: Engine visible, or the Defaults drop-down
  // (which hosts the TopBar model picker) open. When neither is true and no load
  // is in flight nothing is polled at all — strictly less traffic than before,
  // and the marker's own 2s cadence keeps the spinner prompt regardless.
  const {
    busyModelId: localBusyModelId,
    loadOrRestartModel: loadOrRestartLocalModel,
  } = useLocalModelsPoller({
    enabled: backendReady && localEnabled,
    provider: selectedProvider,
    watching: showLocalBroker || modelPickerOpen,
    onToast: toast,
  });

  // Bridge modal handlers
  const handleOpenBridge = useCallback((sessionId: string | number) => {
    setBridgeModal({ open: true, fromSessionId: sessionId });
  }, []);

  const handleCloseBridge = useCallback(() => {
    setBridgeModal({ open: false, fromSessionId: null });
  }, []);

  const fetchLatestAssistant = useCallback(async (terminalId: string | number) => {
    try {
      const res = await fetch(`/api/terminals/${terminalId}/latest-assistant`);
      if (!res.ok) return null;
      const data = await res.json();
      return data.text || null;
    } catch (_) {
      return null;
    }
  }, []);

  const handleSendManual = useCallback(async ({ to, text, prefix }: { to: string | number; text: string; prefix?: string }) => {
    // 'to' is a local sessionId; look up terminalIds for both sides
    const fromSession = sessions.find((s) => s.id === bridgeModal.fromSessionId);
    const toSession = sessions.find((s) => s.id === to);
    if (!fromSession?.terminalId || !toSession?.terminalId) {
      toast("Session not running", "error");
      return;
    }
    try {
      const res = await fetch("/api/bridge/manual", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          from_terminal_id: fromSession.terminalId,
          to_terminal_id: toSession.terminalId,
          message: text,
          prefix,
        }),
      });
      const data = await res.json();
      if (data.ok) toast(`Bridged to "${toSession.name}"`, "success");
      else toast(`Bridge failed: ${data.error || "unknown"}`, "error");
    } catch (err) {
      toast(`Bridge failed: ${errMessage(err)}`, "error");
    }
    handleCloseBridge();
  }, [sessions, bridgeModal.fromSessionId, toast, handleCloseBridge]);

  // ---- V4 mailbox bridge ----

  const handleStartMailbox = useCallback(async ({ leadId, workerIds, topic, maxRounds }: { leadId: string | number; workerIds: (string | number)[]; topic: string; maxRounds?: number }) => {
    // The modal picks LOCAL session ids; the API speaks terminal ids. Sending
    // the wrong one 400s with "session not found" against ids that plainly
    // exist on screen.
    const leadSession = sessions.find((s) => s.id === leadId);
    const workerSessions = workerIds.map((id) => sessions.find((s) => s.id === id)).filter((s): s is Session => !!s);
    if (!leadSession?.terminalId || workerSessions.length !== workerIds.length
        || workerSessions.some((s) => !s.terminalId)) {
      const msg = "One or more selected sessions are not running";
      toast(msg, "error");
      return { ok: false, error: msg };
    }
    try {
      const res = await fetch("/api/bridge/mailbox", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          lead_id: leadSession.terminalId,
          worker_ids: workerSessions.map((s) => s.terminalId),
          topic,
          max_rounds: maxRounds,
        }),
      });
      const data = await res.json();
      if (data.ok) {
        toast(`Bridge started — ${workerSessions.length + 1} sessions linked`, "info");
        handleCloseBridge();
      } else {
        toast(data.error || "Failed to start bridge", "error");
      }
      return data;
    } catch (err) {
      toast(`Failed to start bridge: ${errMessage(err)}`, "error");
      return { ok: false, error: errMessage(err) };
    }
  }, [sessions, toast, handleCloseBridge]);

  const handleExtendMailbox = useCallback(async (mailboxId: string, additional: number) => {
    try {
      const res = await fetch(`/api/bridge/mb/${mailboxId}/extend`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ additional }),
      });
      const data = await res.json();
      if (!data.ok) {
        toast(data.error || "Could not grant more rounds", "error");
        return;
      }
      toast(`Granted ${additional} more round${additional === 1 ? "" : "s"} — bridge resumed`, "info");
      // Reflect it immediately rather than waiting up to 3s for the next poll:
      // the user just clicked a button and a badge that keeps saying PAUSED
      // reads as the click having failed.
      setMailboxes((prev) =>
        prev.map((m) => (m.mailbox_id === mailboxId ? { ...m, ...data } : m)),
      );
    } catch (err) {
      toast(`Could not grant more rounds: ${errMessage(err)}`, "error");
    }
  }, [toast]);

  const handleEndMailbox = useCallback(async (mailboxId: string) => {
    try {
      await fetch(`/api/bridge/mb/${mailboxId}`, { method: "DELETE" });
      toast("Bridge ended", "info");
      setMailboxes((prev) => prev.filter((m) => m.mailbox_id !== mailboxId));
    } catch (err) {
      toast(`Failed to end bridge: ${errMessage(err)}`, "error");
    }
  }, [toast]);

  /** Given a terminalId, find the live mailbox bridge it belongs to.
   *  Returns the overlay's props, or null.
   *
   *  A PAUSED bridge must still resolve here — it is the state whose badge
   *  carries the only control that unpauses it. */
  const getMailboxForTerminal = useCallback((terminalId: string | null | undefined) => {
    if (!terminalId) return null;
    for (const mbx of mailboxes) {
      if (!mbx?.state || isTerminalState(mbx.state)) continue;
      const me = (mbx.participants || []).find((p: Dyn) => p.terminal_id === terminalId);
      if (!me) continue;
      return {
        mailbox_id: mbx.mailbox_id,
        state: mbx.state,
        handle: me.handle,
        isLead: me.role === "lead",
        rounds_used: mbx.rounds_used,
        max_rounds: mbx.max_rounds,
      };
    }
    return null;
  }, [mailboxes]);

  /** Map of terminalId -> "mailbox" for every session taking part in
   *  a live bridge. Passed to BridgeModal so its session pickers
   *  can disable already-busy sessions instead of letting the user hit a 409 on
   *  Send. Built by the shared helper (which documents why it must be a Map and
   *  not a Set) so App and its tests exercise the same code. */
  const busyTerminalIds = useMemo(
    () => buildBusyTerminalIds(mailboxes),
    [mailboxes],
  );

  // BroadcastChannel: receive CLOSED from popout windows to clear their placeholder
  useEffect(() => {
    const bc = new BroadcastChannel("cockpit-popout");
    bc.onmessage = (event) => {
      if (event.data?.type === "CLOSED") {
        setPoppedOutIds((prev) => {
          const next = new Set(prev);
          next.delete(event.data.terminalId);
          return next;
        });
      }
    };
    return () => bc.close();
  }, []);

  const handlePopout = useCallback(async (session: Session) => {
    const terminalId = session.terminalId;
    const url = `/?popout=${encodeURIComponent(terminalId as string)}&name=${encodeURIComponent(session.name)}&model=${encodeURIComponent(session.model as string)}`;

    setPoppedOutIds((prev) => new Set([...prev, terminalId]));

    if ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__) {
      try {
        const { WebviewWindow } = await import("@tauri-apps/api/webviewWindow");
        const label = `popout-${(terminalId as string).replace(/[^a-zA-Z0-9-]/g, "-")}`;
        const webview = new WebviewWindow(label, {
          url,
          title: `${session.name} — Plexar Studio`,
          width: 900,
          height: 700,
          minWidth: 600,
          minHeight: 400,
          center: true,
          dragDropEnabled: false,
        });
        webview.once("tauri://error", () => {
          setPoppedOutIds((prev) => { const next = new Set(prev); next.delete(terminalId); return next; });
        });
      } catch {
        window.open(url, `popout-${terminalId}`, "width=900,height=700,menubar=no,toolbar=no,location=no");
      }
    } else {
      window.open(url, `popout-${terminalId}`, "width=900,height=700,menubar=no,toolbar=no,location=no");
    }
  }, []);

  // Fork a session: a new pane on that pane's exact conversation (server resolves it)
  const forkSession = useCallback((sessionId: string | number) => {
    const session = sessions.find((s) => s.id === sessionId);
    if (!session) return;
    createSession(
      `${session.name} (fork)`,
      session.workdir,
      session.model,
      session.terminalId
        ? { forkOf: String(session.terminalId), bypassPermissions: session.bypassPermissions }
        : { continueSession: true, bypassPermissions: session.bypassPermissions }
    );
  }, [sessions, createSession]);

  // Rename a session — PATCH /api/terminals/{id} always commits the Studio-side
  // name first; sync_claude best-effort injects /rename into the live session
  // and may report claude_synced: false without the whole request failing.
  // Owns the sessions-state mutation here (not in TerminalPane) so the sidebar
  // name updates immediately alongside the pane header.
  // Optimistic: the new name is shown before the PATCH resolves — with
  // sync_claude the request blocks up to ~5s waiting for the session to go
  // idle, and the header showing the stale name that whole time reads as a
  // hang. Rolled back if the server rejects the rename.
  const renameSession = useCallback(async (localId: string | number, newName: string, syncClaude?: boolean) => {
    const session = sessions.find((s) => s.id === localId);
    if (!session?.terminalId) return;
    const prevName = session.name;
    setSessions((prev) =>
      prev.map((s) => (s.id === localId ? { ...s, name: newName } : s))
    );
    const rollback = () =>
      setSessions((prev) =>
        prev.map((s) => (s.id === localId ? { ...s, name: prevName } : s))
      );
    try {
      const res = await fetch(`/api/terminals/${session.terminalId}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: newName, sync_claude: syncClaude }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok || !data.ok) {
        rollback();
        toast(data.error || "Rename failed", "error");
        return;
      }
      if (syncClaude && data.claude_synced === false) {
        toast(`Renamed to "${newName}" — Claude session sync did not go through`, "info");
      }
      setSessions((prev) =>
        prev.map((s) => (s.id === localId ? { ...s, backendName: newName } : s))
      );
    } catch (err) {
      rollback();
      toast(`Rename failed: ${errMessage(err)}`, "error");
    }
  }, [sessions, toast]);

  // Workspace preset management
  const saveWorkspace = useCallback((name: string) => {
    const preset = {
      name,
      layout,
      sessions: sessions
        .filter((s) => s.status === "running" && !s.machine)
        .map(({ name, model, workdir }) => ({ name, model, workdir })),
      activeIds: activeIds.slice(0, layout).map((id) => {
        if (id == null) return null;
        const s = sessions.find((s) => s.id === id);
        return s ? sessions.filter((x) => x.status === "running").indexOf(s) : null;
      }),
    };
    setWorkspacePresets((prev) => {
      const next = [...prev.filter((p) => p.name !== name), preset];
      lsSave(WORKSPACES_KEY, next);
      return next;
    });
    toast(`Workspace "${name}" saved`, "success");
  }, [layout, sessions, activeIds, toast]);

  const loadWorkspace = useCallback(async (preset: Dyn) => {
    setLayout(preset.layout);
    // Create sessions from preset
    for (const s of preset.sessions as Dyn[]) {
      await createSession(s.name, s.workdir, s.model);
    }
    toast(`Workspace "${preset.name}" loaded`, "success");
  }, [createSession, toast]);

  const deleteWorkspace = useCallback((name: string) => {
    setWorkspacePresets((prev) => {
      const next = prev.filter((p) => p.name !== name);
      lsSave(WORKSPACES_KEY, next);
      return next;
    });
  }, []);

  /** Apply a zoom level: persist, show toast, update state */
  const applyZoom = useCallback((value: number) => {
    setTerminalZoom(value);
    lsSave(ZOOM_STORAGE_KEY, value);
    if (zoomToastTimer.current) clearTimeout(zoomToastTimer.current);
    setZoomToast(value);
    zoomToastTimer.current = setTimeout(() => setZoomToast(null), 1200);
  }, []);

  const zoomIn = useCallback(() => {
    setTerminalZoom((prev) => { const next = Math.min(prev + 1, MAX_ZOOM); applyZoom(next); return next; });
  }, [applyZoom]);

  const zoomOut = useCallback(() => {
    setTerminalZoom((prev) => { const next = Math.max(prev - 1, MIN_ZOOM); applyZoom(next); return next; });
  }, [applyZoom]);

  const zoomReset = useCallback(() => applyZoom(DEFAULT_ZOOM), [applyZoom]);

  /** Ctrl+K command palette: jump to a session, open a view, start a session.
   *  It used to only focus the Projects filter, which is not rendered outside
   *  the workspace and so visibly did nothing (QA D3). */
  const [paletteOpen, setPaletteOpen] = useState(false);
  const openPalette = useCallback(() => setPaletteOpen(true), []);
  const closePalette = useCallback(() => setPaletteOpen(false), []);

  // Dictation: the pane focused NOW is the target, resolved at record start.
  const dictationDeps = useCallback(() => ({
    getTarget: () => {
      const id = focusedIndex >= 0 ? activeIds[focusedIndex] : null;
      const s = id != null ? sessions.find((x) => x.id === id) : null;
      if (!s) return null;
      return (paneRefs.current[focusedIndex] as unknown as DictationTarget | null) || null;
    },
    targetName: (focusedIndex >= 0
      ? sessions.find((x) => x.id === activeIds[focusedIndex])?.name
      : null) || null,
    toast,
    openSettings: () => { setSettingsSection("dictation"); setActiveSection("settings"); },
  }), [focusedIndex, activeIds, sessions, toast]);
  const dictationDepsRef = useRef(dictationDeps);
  dictationDepsRef.current = dictationDeps;
  const dictation = useDictationState();
  const dictationStatusRef = useRef(dictation.status);
  dictationStatusRef.current = dictation.status;

  const [dictationUsable, setDictationUsable] = useState(false);
  const refreshDictationStatus = useCallback(() => {
    fetch("/api/dictation/status")
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => setDictationUsable(Boolean(d && d.enabled && d.engine?.available)))
      .catch(() => setDictationUsable(false));
  }, []);
  useEffect(() => { if (backendReady) refreshDictationStatus(); }, [backendReady, refreshDictationStatus]);
  const prevSectionRef = useRef(activeSection);
  useEffect(() => {
    if (prevSectionRef.current === "settings" && activeSection !== "settings") refreshDictationStatus();
    prevSectionRef.current = activeSection;
  }, [activeSection, refreshDictationStatus]);
  // Never leave the microphone open if the app goes away mid-recording.
  useEffect(() => () => cancelDictation(), []);

  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.ctrlKey && e.shiftKey && e.code === "Space") {
        e.preventDefault();
        toggleDictation(dictationDepsRef.current());
        return;
      }
      if (e.key === "Escape" && dictationStatusRef.current === "recording") {
        e.preventDefault();
        cancelDictation();
        return;
      }
      if (e.ctrlKey && e.shiftKey && e.key === "N") {
        e.preventDefault();
        setShowNewDialog(true);
      }
      // Ctrl+Shift+B (legacy) and Ctrl+Shift+E (redesign) both toggle the
      // Projects drawer — the spec renames the shortcut but the old one is
      // muscle memory, so both are kept rather than breaking it.
      if (e.ctrlKey && e.shiftKey && (e.key === "B" || e.key === "E")) {
        e.preventDefault();
        setSidebarOpen((p) => !p);
      }
      // Ctrl+K opens the command palette.
      if (e.ctrlKey && !e.shiftKey && (e.key === "k" || e.key === "K")) {
        e.preventDefault();
        openPalette();
      }
      if (e.ctrlKey && e.shiftKey && e.key === "!") {
        e.preventDefault();
        setLayout(1);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "@") {
        e.preventDefault();
        setLayout(2);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "#") {
        e.preventDefault();
        setLayout(3);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "$") {
        e.preventDefault();
        setLayout(4);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "%") {
        e.preventDefault();
        setLayout(5);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "^") {
        e.preventDefault();
        setLayout(6);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "&") {
        e.preventDefault();
        setLayout(7);
      }
      if (e.ctrlKey && e.shiftKey && e.key === "*") {
        e.preventDefault();
        setLayout(8);
      }
      if (e.ctrlKey && e.shiftKey && (e.key === "PageUp" || e.key === "PageDown")) {
        e.preventDefault();
        const step = e.key === "PageDown" ? 1 : -1;
        if (!scrollMode) setPage((p) => Math.max(0, Math.min(p + step, gridPageCount - 1)));
      }
      if (e.ctrlKey && !e.shiftKey && e.key >= "1" && e.key <= "8") {
        const i = parseInt(e.key) - 1;
        if (i < layout && activeIds[pageStart + i] != null) {
          e.preventDefault();
          paneRefs.current[pageStart + i]?.focus();
        }
      }
      // Zoom: Ctrl+= / Ctrl+- / Ctrl+0
      if (e.ctrlKey && !e.shiftKey && (e.key === "=" || e.key === "+")) {
        e.preventDefault();
        zoomIn();
      }
      if (e.ctrlKey && !e.shiftKey && e.key === "-") {
        e.preventDefault();
        zoomOut();
      }
      if (e.ctrlKey && !e.shiftKey && e.key === "0") {
        e.preventDefault();
        zoomReset();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [createSession, activeIds, layout, pageStart, scrollMode, gridPageCount, zoomIn, zoomOut, zoomReset, openPalette]);

  // Ctrl+MouseWheel zoom
  useEffect(() => {
    const handler = (e: WheelEvent) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      if (e.deltaY < 0) zoomIn();
      else if (e.deltaY > 0) zoomOut();
    };
    window.addEventListener("wheel", handler, { passive: false });
    return () => window.removeEventListener("wheel", handler);
  }, [zoomIn, zoomOut]);

  const swapPanes = useCallback((fromIdx: number, toIdx: number) => {
    setActiveIds((prev) => swapSlots(prev as (string | null)[], fromIdx, toIdx));
  }, []);

  const gridLayout = computeLayout(layout, flipLayout);
  // Featured layouts (3/5/7) put the FEATURED slot in the featured cell.
  // NOTE: featured is deliberately NOT focus. Focus moves on every click (the
  // Inspector follows it); if it also drove this, typing into a pane would
  // reshuffle the grid under the user. Featured only moves on an explicit
  // gesture — a drop into the featured cell, or "Make featured" in the pane
  // actions menu.
  const paneOrder = useMemo(
    () => computePaneOrder(layout, featuredIndex),
    [layout, featuredIndex],
  );

  // ── Shell derivations ─────────────────────────────────────────────────────
  // Everything the redesigned chrome renders is DERIVED from state that already
  // existed; the shell restructure adds no new polling and no duplicate stores.

  /** The address Plexar Chat lives at, resolved once and handed to ChatView.
   *
   *  A SETTING, not a constant: DEC-175 makes Chat's address "known and shown,
   *  editable only behind 'Use a different address' for self-hosters", so a
   *  self-hoster points Studio at their own Chat without a rebuild.
   *
   *  Fetched once on mount rather than polled — it changes about never. A
   *  failed read falls back to the built-in default, because being unable to
   *  read a preference is not a reason to render nothing.
   *
   *  Only ever http(s). `settings.json` is an operator-editable file, and a
   *  `javascript:`/`file:` value there would otherwise be handed to a browsing
   *  context carrying the app's own trust. */
  const [chatUrl, setChatUrl] = useState(CHAT_URL_FALLBACK);
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const res = await fetch("/api/settings");
        if (!res.ok) return;
        const data = await res.json();
        const configured = data?.settings?.chat?.url;
        if (cancelled || typeof configured !== "string" || !configured.trim()) return;
        const trimmed = configured.trim();
        if (!/^https?:\/\//i.test(trimmed)) {
          toast(`Plexar Chat address must start with http:// or https:// — got "${trimmed}"`, "error");
          return;
        }
        setChatUrl(trimmed);
      } catch {
        /* keep the default */
      }
    })();
    return () => { cancelled = true; };
  }, [toast]);

  /** Switch destination. Selecting the section you are already in returns to
   *  Workspace, preserving the old rail's toggle feel. "projects" opens the
   *  drawer rather than a full-area section — the tree overlays the panes. */
  const selectSection = useCallback((section: string) => {
    if (section === "projects") {
      setSidebarOpen((v) => !v);
      return;
    }
    // (The DEFAULTS drop-down used to be force-closed here: it was an
    // absolutely-positioned full-width overlay that would otherwise land on top
    // of Engine/Reports/Settings' own header. It is gone -- the controls live in
    // the command bar now, and their popovers close on outside click.)
    setActiveSection((prev) => (prev === section ? "work" : section));
  }, []);

  /** Per-session override. Phase 1 writes the WORKSPACE default (the existing
   *  behaviour) — true per-session overrides need a backend hop to re-spawn or
   *  re-key a live session, which is Phase 3. Keeping it honest here rather
   *  than silently no-oping the control. */
  const applySessionOverride = useCallback((key: string, value: unknown) => {
    if (key === "model") setModel(value as string);
    else if (key === "permissionMode") setPermissionMode(value as string);
    else if (key === "effort") setEffort(value as string);
    else if (key === "fast") setFast(value as boolean);
  }, []);

  /* Harness-filtered, because this list is WRITTEN STRAIGHT INTO the workspace
   * default by applySessionOverride("model", …). Offering the full Anthropic
   * list under Codex put a model the harness cannot run one click away, and
   * the reconciler above would then reset it — a control that visibly undoes
   * itself is worse than one that never offered the option. Same rule the
   * model picker already follows via groupsForHarness. */
  const inspectorModelOptions = useMemo(
    () => MODELS
      .filter((m) => {
        const owner = getModelHarness(m.id);
        return owner === "any" || owner === harness;
      })
      .map((m) => ({ value: m.id, label: m.label })),
    [harness],
  );

  const sidebarPeers = useMemo(() => peers.map((p) => ({
    ...p,
    status: peerLive[p.id]?.status,
    sessions: peerLive[p.id]?.sessions ?? null,
    subagents: peerLive[p.id]?.subagents || {},
    error: peerLive[p.id]?.error || null,
  })), [peers, peerLive]);

  const activeWorkspaceName = useMemo(() => {
    const active = workspacePresets.find((w) => w?.active);
    return active?.name || null;
  }, [workspacePresets]);


  const focusedSessionId = focusedIndex >= 0 && focusedIndex < activeIds.length ? activeIds[focusedIndex] : null;
  const focusedSession = focusedSessionId != null ? sessions.find((s) => s.id === focusedSessionId) || null : null;

  // ── Plexar-Framework / TASKS (HANDOFF-studio-framework-pilot.md §3, §6) ────
  // TRAP, stated once: neither poll below ever calls `:8430` directly — the
  // framework sends no CORS headers, so a fetch from this origin could not
  // read the response anyway. Both go through Studio's own backend routes.

  // Orchestrators list + run dock. One poller (hooks/useOrchRuns); the dock follows
  // pane focus, and a run picked from an "outside Studio" row stays until another
  // row or pane is chosen. Neither touches paneOrder, so no terminal remounts.
  const orch = useOrchRunsPoller();
  const orchRows = useMemo(() => orchestratorRows(orch.runs, sessions), [orch.runs, sessions]);
  const [dockRunId, setDockRunId] = useState<string | null>(null);
  const [dockOpen, setDockOpen] = useState(() => {
    // Closed until the user opens it (a row in the Orchestrators list, or the
    // top bar toggle): it takes 42% of the grid, which nobody asked for unprompted.
    try { return localStorage.getItem("cockpit-run-dock-open") === "true"; } catch { return false; }
  });
  const setDockOpenPersist = useCallback((open: boolean) => {
    setDockOpen(open);
    try { localStorage.setItem("cockpit-run-dock-open", open ? "true" : "false"); } catch { /* unpersisted */ }
  }, []);
  const focusedRunId = runForSession(orch.runs, focusedSession?.terminalId)?.run_id || null;
  const dockFocusRef = useRef(focusedSessionId);
  useEffect(() => {
    const moved = dockFocusRef.current !== focusedSessionId;
    dockFocusRef.current = focusedSessionId;
    if (focusedRunId) setDockRunId(focusedRunId);
    // Focusing a pane with no open run drops a run picked earlier, so the dock
    // follows the pane. A run that merely CLOSED while its pane stayed focused is
    // kept, so its result can still be read.
    else if (moved) setDockRunId(null);
  }, [focusedSessionId, focusedRunId]);
  const pickRun = useCallback((run: Dyn, session?: Session | null) => {
    setDockRunId(run.run_id);
    setDockOpenPersist(true);
    if (session) selectSession(session.id);
  }, [selectSession, setDockOpenPersist]);
  const dockRun = dockRunId ? (orch.runs as Dyn[]).find((r) => r.run_id === dockRunId) || null : null;

  // B10: rail badge, polled every 10s regardless of which section is open —
  // the badge must be visible from anywhere, not just while TASKS is open.
  const [frameworkSummary, setFrameworkSummary] = useState<Dyn | null>(null);
  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const res = await fetch("/api/framework/summary");
        if (!res.ok) return;
        const data = await res.json();
        if (!cancelled) setFrameworkSummary(data);
      } catch {
        /* best-effort; the previous reading (if any) is left in place */
      }
    };
    poll();
    const id = setInterval(poll, 10000);
    return () => { cancelled = true; clearInterval(id); };
  }, []);
  // "Needs you" rail badge: polled count of things waiting on the user.
  const [attentionCount, setAttentionCount] = useState(0);
  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const r = await fetch("/api/attention/count");
        if (!r.ok) return;
        const d = await r.json();
        if (!cancelled) setAttentionCount(Number(d?.count) || 0);
      } catch { /* next poll retries */ }
    };
    poll();
    const id = setInterval(poll, 5000);
    return () => { cancelled = true; clearInterval(id); };
  }, []);
  // Custom harnesses join the picker; the builtins stay as the fallback when the fetch fails.
  useEffect(() => {
    fetch("/api/harnesses").then((r) => (r.ok ? r.json() : null)).then((d) => {
      for (const h of d?.harnesses ?? []) {
        if (!h.builtin && !HARNESSES.some((x) => x.id === h.id)) HARNESSES.push({ id: h.id, label: h.label });
      }
    }).catch(() => {});
  }, []);
  // "Review changes" on a sidebar row (Sidebar dispatches this event).
  const [reviewSessionId, setReviewSessionId] = useState<string | null>(null);
  useEffect(() => {
    const on = (e: Event) => setReviewSessionId((e as CustomEvent<string>).detail);
    window.addEventListener("plexar:review-session", on);
    return () => window.removeEventListener("plexar:review-session", on);
  }, []);
  const tasksBadge = useMemo(() => {
    if (!frameworkSummary?.up) return null; // hidden when up:false or 0
    return frameworkSummary.pending_approvals > 0 ? frameworkSummary.pending_approvals : null;
  }, [frameworkSummary]);

  // Phase D: "task finished" toasts. Polled every 10s while Studio is open.
  // The cursor lives ONLY in this ref (never persisted, never in state) per
  // the handoff's explicit instruction. The FIRST successful call only seeds
  // the cursor -- it must never toast for history that predates this poll
  // starting.
  const frameworkEventsCursorRef = useRef(null);
  const frameworkEventsSeededRef = useRef(false);
  const [taskDoneTerminalIds, setTaskDoneTerminalIds] = useState(() => new Set());
  const [tasksForcedBucket, setTasksForcedBucket] = useState(null);
  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const cursor = frameworkEventsCursorRef.current;
        const qs = cursor ? `?since=${encodeURIComponent(cursor)}` : "";
        const res = await fetch(`/api/framework/events${qs}`);
        if (!res.ok) return;
        const data = await res.json();
        if (cancelled || !data?.up) return;
        const firstRun = !frameworkEventsSeededRef.current;
        frameworkEventsSeededRef.current = true;
        if (!firstRun && Array.isArray(data.events)) {
          for (const ev of data.events) {
            if (["done", "failed", "abandoned"].includes(ev?.to)) {
              const bits = [`T-${ev.task_id} ${ev.to}`];
              if (ev.gate_exit != null) bits.push(`gate ${ev.gate_exit}`);
              if (ev.branch) bits.push(ev.branch);
              toast(bits.join(" · "), ev.to === "done" ? "success" : "error", 8000, {
                label: "View",
                onClick: () => {
                  setTasksForcedBucket(ev.bucket || null);
                  setActiveSection("tasks");
                },
              });
            }
            // session_id "" is normalised to null by the backend contract.
            if (ev?.session_id) {
              const match = sessions.find((s) => s.terminalId === ev.session_id);
              if (match) {
                setTaskDoneTerminalIds((prev) => {
                  if (prev.has(match.terminalId)) return prev;
                  const next = new Set(prev);
                  next.add(match.terminalId);
                  return next;
                });
              }
            }
          }
        }
        if (typeof data.cursor === "string") frameworkEventsCursorRef.current = data.cursor;
      } catch {
        /* best-effort; the cursor is simply not advanced this tick */
      }
    };
    poll();
    const id = setInterval(poll, 10000);
    return () => { cancelled = true; clearInterval(id); };
  }, [toast, sessions]);

  // Orch run feed (the framework that enforces the orchestration skill): a
  // refusal, a failed gate, a halt for the user's decision, a closed run. The
  // backend seeds the cursor on the first call and returns nothing to toast, so
  // history is never replayed; an older framework answers up:false, which is
  // silence. Same ref-only cursor rule as the poll above.
  const orchCursorRef = useRef<number | null>(null);
  const [tasksForcedRun, setTasksForcedRun] = useState(null);
  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const cursor = orchCursorRef.current;
        const res = await fetch(`/api/framework/orch-events${cursor === null ? "" : `?since=${cursor}`}`);
        if (!res.ok) return;
        const data = await res.json();
        if (cancelled || !data?.up) return;
        for (const ev of Array.isArray(data.events) ? data.events : []) {
          // Name the pane the run belongs to. The feed only carries its id, and
          // an id on its own cannot be traced back to a session by eye.
          const owner = ev?.session_id ? sessions.find((s) => s.terminalId === ev.session_id) : null;
          const shown = orchEventToast(ev, owner?.name);
          if (shown) {
            toast(shown.message, shown.type, 8000, ev.run_id ? {
              label: "View",
              onClick: () => {
                setTasksForcedRun(ev.run_id);
                setActiveSection("tasks");
              },
            } : null);
          }
          if (owner) {
            setTaskDoneTerminalIds((prev) => {
              if (prev.has(owner.terminalId)) return prev;
              const next = new Set(prev);
              next.add(owner.terminalId);
              return next;
            });
          }
        }
        orchCursorRef.current = nextOrchCursor(cursor, data);
      } catch {
        /* best-effort; the cursor is simply not advanced this tick */
      }
    };
    poll();
    const id = setInterval(poll, 10000);
    return () => { cancelled = true; clearInterval(id); };
  }, [toast, sessions]);

  // A pane's "task done" dot stands until the pane is FOCUSED, never cleared
  // by the poll itself (D56: never write into the terminal, and clearing on
  // arrival would mean the user never gets to notice it).
  useEffect(() => {
    const termId = focusedSession?.terminalId;
    if (!termId) return;
    setTaskDoneTerminalIds((prev) => {
      if (!prev.has(termId)) return prev;
      const next = new Set(prev);
      next.delete(termId);
      return next;
    });
  }, [focusedSession?.terminalId]);

  // Leaving TASKS clears a forced deep-link so the NEXT open falls back to
  // the normal active-Location match (B9) rather than silently re-opening
  // whatever a toast last pointed at.
  useEffect(() => {
    if (activeSection !== "tasks") { setTasksForcedBucket(null); setTasksForcedRun(null); }
  }, [activeSection]);

  // Track which slot each session last occupied so activating it from
  // Projects/Fleet/palette focuses ITS pane instead of reshuffling the grid.
  // RECONCILES, not just inserts: a session evicted from its slot must LOSE its
  // badge, otherwise its chip keeps advertising a pane that now belongs to
  // someone else (and the map grows unbounded over a long uptime). Returning
  // `prev` unchanged when nothing moved avoids a pointless extra App re-render on
  // every activation.
  useEffect(() => {
    setPaneSlotBySession((prev) => {
      const next = new Map();
      activeIds.forEach((id, idx) => { if (id != null) next.set(id, idx + 1); });
      if (next.size === prev.size && [...next].every(([id, slot]) => prev.get(id) === slot)) {
        return prev;
      }
      return next;
    });
  }, [activeIds]);

  // Lane readout, from the shared math (utils/laneMath.js) so the strip, the
  // TopBar pill and Engine > Live cannot disagree.
  // The mapping itself lives in utils/laneMath.js as `laneStripFrom` so it can
  // be tested -- it used to be inline here and was the one untested link
  // between two proven halves (R26). See laneMath.js::laneStripFrom.
  const laneStripData = useMemo(
    () => laneStripFrom(localMetrics),
    [localMetrics]
  );

  /** Engine rail dot: down when something is configured but unreachable, else
   *  serving. null (no dot) when the local engine is switched off entirely.
   *
   *  THE "pressure" STATE WENT WITH SPILL (2026-08-03). It was defined as
   *  "predicted wait has reached the spill trigger"; with no trigger there is
   *  no such threshold, and inventing a new one -- some depth or wall-clock
   *  number nobody chose -- would be a vocabulary this program did not decide
   *  on. Two honest states beat three with one made up. */
  const engineStatus = useMemo(() => {
    if (!localEnabled) return null;
    // Field names pinned to GET /api/local/{id}/health, which returns
    // {broker, provider:{reachable, models_loaded}, ok}. `ok` is now exactly
    // "the provider answered", because nothing is broker-probed any more.
    //
    // THIS USED TO READ /api/local/status's {reachable, compatible} (T11).
    // Those described the LANE BROKER's address, and the historic bug worth
    // remembering is the mirror of this one: reading `ok` back when the route
    // did not have it made the "down" branch dead code, so killing the
    // backend still painted a green dot. The field set and the route must
    // move together -- which is why this comment names the route.
    if (localStatus && localStatus.ok === false) return "down";
    return "serving";
  }, [localEnabled, localStatus]);

  // A paused bridge counts: it is live and it is the one that most needs the
  // user's attention, so hiding it from the count would be backwards.
  const bridgeCount = useMemo(
    () => mailboxes.filter((m) => m?.state && !isTerminalState(m.state)).length,
    [mailboxes],
  );

  /** Today's total tokens for the status strip. Keys pinned to
   *  usage_tracker.daily_summary(): input_tokens / output_tokens /
   *  cache_read_tokens / cache_creation_tokens and est_cost_usd — there is no
   *  `total_tokens` field, so the total is summed here. Stays null (rendered
   *  "—") when no rollup has arrived, rather than reporting a fabricated 0. */
  const todayTokens = useMemo(() => dailyTotalTokens(dailyUsage), [dailyUsage]);

  /**
   * Adapt the git payload for the Inspector, and normalize the LOOKUP KEY.
   *
   * `gitStatuses` is keyed by a normalized path (forward slashes converted to
   * backslashes, trailing separator stripped — see where setGitStatuses builds
   * `normPath`), and Sidebar goes through the same normalization. Indexing with a
   * raw `workdir` silently missed for any session whose path carried forward
   * slashes or a trailing separator, so the Inspector showed no git row while the
   * sidebar showed one for the very same folder.
   *
   * The endpoint returns `files_changed`; the component's contract is
   * `changedCount`, so translate rather than teaching the component the API name.
   */
  const inspectorGit = useMemo(() => {
    const wd = focusedSession?.workdir;
    if (!wd) return null;
    const g = gitStatuses[normalizeWorkdir(wd)];
    if (!g) return null;
    return { branch: g.branch, dirty: g.dirty, changedCount: g.files_changed };
  }, [focusedSession, gitStatuses]);

  /**
   * Adapt GET /api/system to the StatusStrip contract. The endpoint speaks
   * snake_case (cpu_percent / ram_used_gb / ram_total_gb / gpu_percent); the old
   * StatusBar read those correctly, so passing the raw object to a camelCase
   * component was a live regression that read "CPU — RAM — GPU —" on a healthy
   * machine. VRAM is deliberately absent: no endpoint reports it, so there is
   * nothing honest to show.
   */
  const stripSystemStats = useMemo(() => {
    if (!systemStats) return null;
    return {
      cpu: systemStats.cpu_percent,
      ramUsed: systemStats.ram_used_gb,
      ramTotal: systemStats.ram_total_gb,
      gpu: systemStats.gpu_percent,
    };
  }, [systemStats]);

  /**
   * Adapt the backend's usage payload to the Inspector's prop contract.
   *
   * The API speaks snake_case (usage_tracker.session_summary(): input_tokens,
   * output_tokens, cache_creation_tokens, cache_read_tokens, est_cost_usd) while
   * the presentational component takes camelCase. Translating HERE, at the
   * integration boundary, keeps the component free of backend field names and
   * means there is exactly one place to look when the payload changes.
   *
   * Context is NOT in that payload at all — it rides on the session object as
   * `context_percent`, so the ring is fed a percentage directly rather than the
   * used/max pair the payload never had.
   *
   * Missing values stay undefined and render "n/a": a 0 here would claim "no
   * tokens used", which is a different and false statement.
   *
   * `hasTurns` is the honesty discriminator the Inspector needs. It keys off
   * `last_event_ts`, which session_summary() sets to null ONLY when the terminal
   * has no usage_events rows whatsoever. Without it, a freshly-spawned session
   * (real zeros) and a failed lookup (unknown) both rendered n/a, so a working
   * system looked broken while the status strip showed large global totals.
   */
  const inspectorUsage = useMemo(() => {
    if (!focusedSession) return null;
    const u = usageByTerminal[focusedSession.terminalId as string];
    const pct = focusedSession.context_percent;
    const haveCtx = typeof pct === "number" && isFinite(pct);
    if (!u && !haveCtx) return null;
    return {
      contextUsed: haveCtx ? pct : undefined,
      contextMax: haveCtx ? 100 : undefined,
      inputTokens: u?.input_tokens,
      outputTokens: u?.output_tokens,
      cacheRead: u?.cache_read_tokens,
      cacheWrite: u?.cache_creation_tokens,
      costUsd: u?.est_cost_usd,
      // undefined when we have no payload at all -- only a payload can testify
      // about whether turns exist.
      hasTurns: u ? u.last_event_ts != null : undefined,
    };
  }, [focusedSession, usageByTerminal]);
  const inspectorWorkflows = focusedSession
    ? workflowsByTerminal[focusedSession.terminalId as string]?.items || []
    : [];

  /** Interrupt = ESC to the focused pane's PTY, via the pane's imperative
   *  handle so it travels the same WebSocket as a keystroke. */
  const interruptSession = useCallback((sessionId: string | number) => {
    const idx = activeIds.indexOf(sessionId);
    if (idx < 0) return;
    const pane = paneRefs.current[idx];
    // Three outcomes, and they must be distinguished: no pane mounted (the
    // session is popped out, so its TerminalPane lives in the other window),
    // socket closed (returns false), or sent (true). Treating only `false` as
    // failure made Interrupt a completely silent no-op on a popped-out pane —
    // no ESC, no toast, no clue.
    if (!pane?.interrupt) {
      toast("This session is popped out — interrupt it from its own window", "info");
      return;
    }
    if (pane.interrupt() === false) {
      toast("Session is not connected — nothing to interrupt", "error");
    }
  }, [activeIds, toast]);

  const popOutSession = useCallback((sessionId: string | number) => {
    const s = sessions.find((x) => x.id === sessionId);
    if (s) handlePopout(s);
  }, [sessions, handlePopout]);

  // Splash screen while waiting for backend
  if (!backendReady) {
    return (
      <div className="flex flex-col h-screen w-screen overflow-hidden relative" style={{ background: "var(--cc-bg)" }}>
        <div className="relative z-10 flex items-center justify-center h-full">
          <div className="text-center" style={{ color: "var(--text-secondary)" }}>
            {backendError ? (
              <>
                <p className="text-lg mb-4" style={{ color: "var(--text-primary)" }}>
                  Failed to connect to backend server
                </p>
                <button
                  onClick={() => {
                    setBackendError(false);
                    setBackendReady(false);
                    window.location.reload();
                  }}
                  className="px-4 py-2 rounded-md text-sm"
                  style={{
                    border: "1px solid var(--border-color)",
                    color: "var(--text-primary)",
                  }}
                >
                  Retry
                </button>
              </>
            ) : (
              <>
                <Loader size={24} className="state-icon-spin" style={{ color: "var(--accent)", margin: "0 auto 12px" }} />
                <p className="text-lg mb-2" style={{ color: "var(--text-primary)" }}>
                  Connecting...
                </p>
                <p className="text-sm">Waiting for connection</p>
              </>
            )}
          </div>
        </div>
      </div>
    );
  }

  /** Render ONE slot. Extracted from the JSX so both layout modes can call
   *  it and emit panes as DIRECT children of the same container -- see
   *  LAYOUT_MODES. Wrapping panes in per-group elements (or even in keyed
   *  Fragments) would re-parent them on a swap and remount the terminal. */
  const renderSlot = (idx: number) => {
              const sessionId = idx < activeIds.length ? activeIds[idx] : null;
              const session = sessionId != null ? sessions.find((s) => s.id === sessionId) : null;
              // Grid placement from the adaptive layout engine. `paneOrder`
              // lists SLOTS in CELL order, so this slot's cell index is its
              // position in paneOrder; cell 0 is the big featured cell in
              // 3/5/7. Hence "featured cell" === "slot paneOrder[0]".
              // `idx` is the GLOBAL slot; featuredIndex and the cell maths are
              // PAGE-relative, hence `idx - pageStart` (0 in scroll mode).
              const cellIndex = paneOrder.indexOf(idx - pageStart);
              const area = gridLayout.areas[cellIndex] || gridLayout.areas[idx - pageStart] || { col: "auto", row: "auto" };
              // Featured/cell placement is a GRID concept. In scroll mode the
              // auto-flow places panes and `featuredIndex` is left untouched --
              // reinterpreting it here would give the slot/cell/order triple a
              // fourth meaning, which is how that code rots.
              const slotPlacement = scrollMode
                ? { gridColumn: `span ${spanBySlot.get(idx) || 1}` }
                : { gridColumn: area.col, gridRow: area.row };
              // Dropping a pane onto this slot moves that session INTO the
              // slot (swapPanes/placeSession act on slots), so when this is
              // the featured slot the dragged pane lands in the big cell —
              // "it should be whatever we drag", with no extra state write.
              const isFeaturedSlot = FEATURED_LAYOUTS.has(layout) && cellIndex === 0;

              // Shared drop handlers for all slots
              const dndHandlers = {
                onDragOver: (e: React.DragEvent) => {
                  e.preventDefault();
                  e.dataTransfer.dropEffect = "move";
                  if (dragOverSlot !== idx) setDragOverSlot(idx);
                },
                onDragLeave: (e: React.DragEvent) => {
                  if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                    setDragOverSlot(null);
                  }
                },
                onDrop: (e: React.DragEvent) => {
                  e.preventDefault();
                  setDragOverSlot(null);
                  setDragSource(null);
                  const data = e.dataTransfer.getData("text/plain");
                  const peerDrop = parsePeerDragData(data);
                  if (peerDrop) {
                    const remote = peerLiveRef.current[peerDrop.peerId]?.sessions?.find((r) => r.id === peerDrop.remoteId)
                      || { id: peerDrop.remoteId };
                    placeSession(adoptPeerSession(peerDrop.peerId, remote), idx, { insert: scrollMode });
                  } else if (data.startsWith("session:")) {
                    const droppedId = parseInt(data.slice(8), 10);
                    placeSession(droppedId, idx, { insert: scrollMode });
                    // A parent dropped on screen offers to bring its workers
                    // along. "On screen" is this page in the grid and any
                    // placed slot in scroll; a worker never prompts. In the
                    // grid the slot dropped on is excluded: a replace-drop
                    // evicts whatever sat there, so that worker is not shown.
                    const droppedSession = sessions.find((x) => x.id === droppedId);
                    if (droppedSession?.terminalId && !droppedSession.parentTerminalId) {
                      const shown = new Set(
                        scrollMode
                          ? activeIds
                          : activeIds.slice(pageStart, pageStart + layout).filter((_, k) => pageStart + k !== idx),
                      );
                      const workerIds = sessions
                        .filter((w) => w.parentTerminalId === droppedSession.terminalId && !shown.has(w.id))
                        .map((w) => w.id);
                      if (workerIds.length > 0) {
                        setFamilyPull({ parentId: droppedId, parentName: droppedSession.name, workerIds, anchor: idx });
                      }
                    }
                    // A session's GROUP follows its working directory, so
                    // dropping one into another folder's row does not re-home
                    // it -- it appears under its own folder. Say so, rather
                    // than letting the pane seem to jump somewhere random.
                    if (scrollMode) {
                      const dropped = sessions.find((x) => x.id === droppedId);
                      const targetFolder = folderBySlot.get(idx);
                      const ownFolder = dropped ? normalizeWorkdir(dropped.workdir) || "" : null;
                      if (dropped && targetFolder != null && ownFolder !== targetFolder) {
                        toast(`"${dropped.name}" stays under its own folder — a group follows the session's directory`, "info");
                      }
                    }
                  } else if (data.startsWith("pane:")) {
                    const from = parseInt(data.slice(5), 10);
                    if (isNaN(from) || from === idx) return;
                    // Scroll mode groups by folder, so POSITION MEANS FOLDER: a
                    // cross-group drop would file a session under a directory it
                    // has nothing to do with. Refused, not reinterpreted.
                    if (scrollMode && folderBySlot.get(from) !== folderBySlot.get(idx)) {
                      toast("Panes can only be rearranged within their folder", "info");
                      return;
                    }
                    swapPanes(from, idx);
                  }
                },
              };

              // Drop target overlay (shared between filled and empty slots)
              const dropOverlay = dragOverSlot === idx && dragSource !== idx && (
                <div
                  style={{
                    position: "absolute",
                    inset: 4,
                    border: "2px dashed var(--accent)",
                    borderRadius: 8,
                    backgroundColor: "rgba(122, 162, 247, 0.08)",
                    animation: "drop-target-pulse 1.5s ease-in-out infinite",
                    zIndex: 10,
                    pointerEvents: "none",
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  <span
                    className="text-xs font-semibold px-3 py-1.5 rounded-full"
                    style={{
                      backgroundColor: "var(--bg-elevated)",
                      color: "var(--accent)",
                      border: "1px solid var(--accent)",
                      boxShadow: "0 4px 12px rgba(0,0,0,0.3)",
                    }}
                  >
                    {isFeaturedSlot
                      ? "Drop to feature"
                      : dragSource != null ? "Drop to swap" : "Drop here"}
                  </span>
                </div>
              );

              if (session) {
                const isPopped = poppedOutIds.has(session.terminalId);

                const activeMailbox = getMailboxForTerminal(session.terminalId);

                // Glow state lives on the SLOT wrapper, not inside TerminalPane:
                // the slot's overflow:hidden clips any child's outer box-shadow,
                // but an element's own overflow never clips its own shadow.
                const actState = session.activityState || (session.status === "running" ? "idle" : session.status);
                const glowState =
                  actState === "busy" ? "working"
                  : ["thinking", "waiting", "error"].includes(actState as string) ? actState
                  : "idle";

                return (
                  <div
                    key={session.id}
                    data-glowable
                    data-state={glowState}
                    onFocusCapture={() => setFocusedIndex(idx)}
                    onMouseDownCapture={() => setFocusedIndex(idx)}
                    style={{
                      borderRadius: 10,
                      overflow: "hidden",
                      // Scroll mode's rows are min-content, so the pane states
                      // its own height. Viewport-relative so a taller window
                      // gets taller terminals rather than more dead space,
                      // clamped so it stays usable on a laptop and does not
                      // become a single pane per screen on a 4K display.
                      minHeight: scrollMode ? "clamp(240px, 42vh, 560px)" : 0,
                      minWidth: 0,
                      position: "relative",
                      ...slotPlacement,
                      // 0.4 = the pane being dragged. 0.28 = a pane in ANOTHER
                      // folder while a drag is in flight: scroll mode refuses
                      // cross-folder drops, so the rule is shown rather than
                      // only discovered by trying and getting a toast.
                      opacity:
                        dragSource === idx ? 0.4
                        : scrollMode && dragSource != null
                          && folderBySlot.get(dragSource) !== folderBySlot.get(idx) ? 0.28
                        : 1,
                      transition: "opacity 0.2s ease",
                    }}
                    {...dndHandlers}
                  >
                    {dropOverlay}
                    {isPopped ? (
                      <div className="popout-placeholder">
                        <ExternalLink size={20} style={{ color: "var(--text-muted)" }} />
                        <span className="popout-placeholder-name">{session.name}</span>
                        <span className="popout-placeholder-label">Terminal open in separate window</span>
                        <button
                          type="button"
                          className="popout-reclaim-btn"
                          onClick={async () => {
                            // Post RECLAIM so the popout window can self-close (browser path)
                            const bc = new BroadcastChannel("cockpit-popout");
                            bc.postMessage({ type: "RECLAIM", terminalId: session.terminalId });
                            bc.close();
                            // Optimistically clear the placeholder immediately
                            setPoppedOutIds((prev) => { const next = new Set(prev); next.delete(session.terminalId); return next; });
                            // Under Tauri, window.close() in a WebviewWindow has no effect —
                            // close the popout window directly via the Tauri window API.
                            if ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__) {
                              try {
                                const { WebviewWindow } = await import("@tauri-apps/api/webviewWindow");
                                const label = `popout-${(session.terminalId as string).replace(/[^a-zA-Z0-9-]/g, "-")}`;
                                const w = await WebviewWindow.getByLabel(label);
                                await w?.close();
                              } catch {
                                // fall back: BroadcastChannel RECLAIM already posted above
                              }
                            }
                          }}
                        >
                          Reclaim
                        </button>
                      </div>
                    ) : (
                      <TerminalPane
                        ref={(el) => { paneRefs.current[idx] = el; }}
                        session={session as unknown as SessionRecord}
                        onClose={() => removeSession(session.id)}
                        onHide={() => hideSession(session.id)}
                        paneIndex={idx}
                        onSwap={layout > 1 ? swapPanes : undefined}
                        onMakeFeatured={
                          FEATURED_LAYOUTS.has(layout) && !isFeaturedSlot
                            ? () => setFeaturedIndex(idx - pageStart)
                            : undefined
                        }
                        onDragSourceChange={layout > 1 ? setDragSource : undefined}
                        terminalZoom={terminalZoom}
                        toast={toast}
                        // Fork, bridge and rename are LOCAL terminal acts; a pane on
                        // another machine does not offer them.
                        onFork={session.machine ? undefined : () => forkSession(session.id)}
                        onOpenBridge={session.machine ? undefined : () => handleOpenBridge(session.id)}
                        onPopout={session.terminalId ? handlePopout : undefined}
                        workflowSummary={workflowsByTerminal[session.terminalId as string] || null}
                        usage={usageByTerminal[session.terminalId as string] || null}
                        onRenameSession={session.machine ? undefined : (newName, syncClaude) => renameSession(session.id, newName, syncClaude)}
                        taskDone={taskDoneTerminalIds.has(session.terminalId)}
                      />
                    )}
                    {/* Mailbox bridge overlay (V4) — also carries the grant-rounds
                        control when the bridge is paused at its cap. */}
                    <MailboxOverlay
                      info={activeMailbox}
                      onExtend={handleExtendMailbox}
                      onStop={handleEndMailbox}
                    />
                  </div>
                );
              }

              return (
                <div
                  key={`empty-${idx}`}
                  className="flex items-center justify-center"
                  style={{
                    color: "var(--cc-muted, var(--text-muted))",
                    position: "relative",
                    ...slotPlacement,
                    borderRadius: 12,
                    border: "1px dashed var(--cc-border, var(--border-color))",
                    background: "color-mix(in srgb, var(--cc-surface, var(--bg-surface)) 40%, transparent)",
                  }}
                  {...dndHandlers}
                >
                  {dropOverlay}
                  <button
                    onClick={() => setShowNewDialog(true)}
                    className="text-sm px-4 py-2 rounded-md transition-colors hover-bg-surface"
                    style={{ border: "1px solid var(--cc-border, var(--border-color))" }}
                  >
                    + New Session
                  </button>
                </div>
              );
  };

  const paletteCommands: PaletteCommand[] = [
    ...sessions.map((s) => ({
      id: `session:${s.id}`,
      label: s.name || String(s.id),
      hint: "session",
      run: () => { setActiveSection("work"); selectSession(s.id); },
    })),
    { id: "new-session", label: "New session", hint: "Ctrl Shift N", run: () => setShowNewDialog(true) },
    ...Object.entries(SECTION_TITLES).map(([key, title]) => ({
      id: `view:${key}`,
      label: `Go to ${title}`,
      hint: "view",
      run: () => setActiveSection(key),
    })),
    { id: "toggle-projects", label: "Toggle Projects drawer", hint: "Ctrl Shift E", run: () => setSidebarOpen((p) => !p) },
  ];

  return (
    <div className="flex flex-col h-screen w-screen overflow-hidden relative" style={{ background: "var(--cc-bg)" }}>
        <AppBackground />
        <CommandPalette open={paletteOpen} onClose={closePalette} commands={paletteCommands} />
        {/* The rail is now FULL HEIGHT and the command bar / status strip live
            inside the content column to its right — the redesigned shell. */}
        <div className="relative z-10 flex h-full min-h-0">
          <Rail
            activeSection={activeSection}
            onSelectSection={selectSection}
            engineStatus={engineStatus}
            tasksBadge={tasksBadge}
            attentionBadge={attentionCount > 0 ? attentionCount : null}
            user={user}
            projectsDrawerOpen={sidebarOpen && !DRAWER_HIDDEN_SECTIONS.includes(activeSection)}
          />

          {/* Content column: command bar 44 -> lane strip 40 -> panes+inspector -> status strip 24 */}
          <div className="flex flex-col flex-1 min-w-0 min-h-0">
            <CommandBar
              title={(SECTION_TITLES as Record<string, string>)[activeSection] || "Workspace"}
              workspaceName={activeWorkspaceName}
              usageSession={focusedSession}
              onOpenPalette={openPalette}
              controls={
                <TopBar
                  embedded
                  harness={harness}
                  setHarness={selectHarness}
                  model={model}
                  setModel={setModel}
                  permissionMode={permissionMode}
                  setPermissionMode={setPermissionMode}
                  effort={effort}
                  setEffort={setEffort}
                  fast={fast}
                  setFast={setFast}
                  sidebarOpen={sidebarOpen}
                  setSidebarOpen={setSidebarOpen}
                  inspectorOpen={inspectorOpen}
                  setInspectorOpen={setInspectorOpen}
                  runDockOpen={dockOpen}
                  setRunDockOpen={setDockOpenPersist as React.Dispatch<React.SetStateAction<boolean>>}
                  layoutMode={layoutMode}
                  setLayoutMode={setLayoutMode}
                  fillWidth={fillWidth}
                  setFillWidth={setFillWidth}
                  user={user}
                  onToast={toast}
                  localEnabled={localEnabled}
                  setLocalEnabled={setLocalEnabled}
                  localLaunchEnabled={localEnabled}
                  localMetrics={localMetrics}
                  localStatus={localStatus}
                  onOpenLocalBroker={() => setActiveSection("engine")}
                  onLoadLocalModel={loadOrRestartLocalModel}
                  localBusyModelId={localBusyModelId}
                  onPickerOpenChange={setModelPickerOpen}
                  dictationAvailable={dictationUsable}
                  onToggleDictation={() => toggleDictation(dictationDeps())}
                />
              }
            />

            <LaneStrip
              sessions={sessions}
              paneSlotById={paneSlotBySession}
              focusedSessionId={focusedSessionId}
              poppedOutIds={poppedOutIds}
              onSelectSession={selectSession}
              onNew={() => setShowNewDialog(true)}
              onChipDragStart={(e: React.DragEvent, sessionId: string | number) => {
                e.dataTransfer.effectAllowed = "move";
                e.dataTransfer.setData("text/plain", `session:${sessionId}`);
              }}
              lane={laneStripData}
              onOpenLaneDetails={() => setActiveSection("engine")}
              showAgents={showAgents}
              onToggleAgents={() => setShowAgents((v) => !v)}
            />

          <div className="flex flex-1 min-h-0">
            {/* CHAT hides the Projects drawer to reclaim the width -- the one
                section that does. `sidebarOpen` is NOT cleared, so leaving Chat
                restores the drawer exactly as the user had it; forcing it shut
                would silently discard their layout. */}
            {sidebarOpen && !DRAWER_HIDDEN_SECTIONS.includes(activeSection) && (
              <div
                className="flex flex-shrink-0"
                style={{
                  width: sidebarWidth,
                  borderRight: "1px solid var(--border-color)",
                  position: "relative",
                  overflow: "hidden",
                }}
              >
                <Sidebar
                  welcomeDismissed={!showOnboarding}
                  sessions={sessions}
                  subagentsByTerminal={subagentsByTerminal}
                  activeIds={(scrollMode ? activeIds : activeIds.slice(pageStart, pageStart + layout)).filter((id) => id != null)}
                  onSelect={selectSession}
                  onFocusFolder={scrollToFolder}
                  visibleFolder={scrollMode ? visibleFolder : null}
                  onNew={() => setShowNewDialog(true)}
                  onNewAt={(dir: string) => createSession("", dir, undefined, { bypassPermissions: getLocationBypass(dir) })}
                  onToggleLocationBypass={toggleLocationBypass}
                  onDelete={removeSession}
                  open={sidebarOpen}
                  savedLocations={savedLocations}
                  onAddLocations={addLocations}
                  onRemoveLocation={removeLocation}
                  gitStatuses={gitStatuses}
                  backendReady={backendReady}
                  workspacePresets={workspacePresets}
                  onSaveWorkspace={saveWorkspace}
                  onLoadWorkspace={loadWorkspace}
                  onDeleteWorkspace={deleteWorkspace}
                  peers={sidebarPeers}
                  onSelectPeerSession={openPeerSession}
                  onNewPeerSession={(peerId: string, path?: string) => { setNewDialogMachine(peerId); setNewDialogWorkdir(path || ""); setShowNewDialog(true); }}
                  onEndPeerSession={endPeerSession}
                  onRenamePeer={async (peerId: string, label: string) => {
                    const r = await peersApi.rename(peerId, label);
                    if (!r.ok) return r.error || "Could not rename";
                    await refreshPeers();
                    return null;
                  }}
                  orchRows={orchRows}
                  selectedRunId={dockRunId}
                  onPickRun={pickRun}
                />
                <div
                  onMouseDown={startSidebarResize}
                  title="Drag to resize sidebar"
                  style={{
                    position: "absolute", top: 0, right: 0, bottom: 0, width: 5,
                    cursor: "col-resize", zIndex: 5,
                  }}
                  className="hover-bg-surface"
                />
              </div>
            )}

            {/* Full-area views render IN the content area — the rail, sidebar,
                and top bar stay visible so navigation never disappears. The
                rail icons are the way in AND out (toggles, mutually exclusive). */}
            {showFleetView && (
              <ViewBoundary name="Fleet" resetKey={activeSection}>
                <FleetView
                  sessions={sessions}
                  usageByTerminal={usageByTerminal}
                  dailyUsage={dailyUsage}
                  workflowsByTerminal={workflowsByTerminal}
                  onClose={() => setActiveSection("work")}
                />
              </ViewBoundary>
            )}
            {/* ENGINE owns "now" (Phase 6). Replaces LocalBrokerView, whose
                config moved to Settings and whose reporting moved to Reports.
                The ProviderPicker rides ABOVE the view on purpose: it used to
                live inside the broker view, and it is the only thing that sets
                `selectedProvider` — dropping it would silently kill every
                /api/local poll in App. "Which provider am I looking at" is a
                machine-now question, so Engine is its right home. */}
            {showLocalBroker && (
              <div className="flex-1 min-w-0 flex flex-col" style={{ background: "var(--cc-bg)" }}>
                <div
                  style={{
                    height: 34,
                    flexShrink: 0,
                    display: "flex",
                    alignItems: "center",
                    padding: "0 18px",
                    borderBottom: "1px solid var(--cc-line)",
                  }}
                >
                  <ProviderPicker enabled={localEnabled} onSelect={setSelectedProvider} />
                </div>
                {/* The boundary wraps EngineView ONLY, deliberately — the
                    ProviderPicker above it is the sole writer of
                    `selectedProvider`, so taking it down with a failed Engine
                    tab would silently kill every /api/local poll in App. The
                    reset key carries the TAB as well as the section, because
                    Engine's tabs switch without remounting: keyed on the
                    section alone, a bad Logs tab would keep showing its error
                    over Live, which is the latching bug one layer down. */}
                <ViewBoundary name={`Engine ▸ ${engineTab}`} resetKey={`${activeSection}:${engineTab}`}>
                <EngineView
                  active={showLocalBroker}
                  provider={selectedProvider}
                  status={localStatus}
                  tab={engineTab}
                  onSelectTab={setEngineTab}
                  localEnabled={localEnabled}
                  setLocalEnabled={setLocalEnabled}
                  onToast={toast}
                  /* Engine hands off rather than dead-ending. The subsection IS
                     honoured for Settings, where it is a real settings section id
                     (e.g. "providers"): dropping it landed every "Thresholds are
                     set in Settings > Providers" link on General & startup, which
                     is worse than no link because it looks like the page moved.
                     Reports names its tabs differently, so its subsection is not
                     a settings id and is ignored rather than guessed at. */
                  onNavigate={(section: string, subsection?: string) => {
                    setActiveSection(section);
                    if (section === "settings" && subsection) setSettingsSection(subsection);
                  }}
                />
                </ViewBoundary>
              </div>
            )}

            {/* Pane grid — always mounted, terminals never unmount. Hidden
                (NOT unmounted — xterm/WS must survive) while a view is open. */}
            <main
              ref={stageRef}
              className="flex-1 min-w-0"
              style={{
                display: activeSection === "work" ? "grid" : "none",
                // Scroll mode is a plain overflow container, NOT a virtualized
                // list: windowing would unmount off-screen panes and take live
                // scrollback and the WebSocket with them.
                ...(scrollMode
                  ? {
                      // Panes per ROW come from the SAME 1-8 control the grid
                      // uses (StatusStrip's layout cells). auto-fill was wrong:
                      // it derived a column count from pane width instead, so
                      // the number the user picked did nothing and the row
                      // silently capped at whatever fitted -- 5 on a 4K window.
                      gridTemplateColumns: `repeat(${Math.max(1, gridTracks)}, minmax(0, 1fr))`,
                      // min-content, NOT a minmax floor. A floor applies to
                      // EVERY implicit row including the folder headers, which
                      // is what padded each header out to a 230px band of dead
                      // space. Panes carry their own height instead (below).
                      gridAutoRows: "min-content",
                      alignContent: "start",
                      overflowY: "auto",
                    }
                  : {
                      gridTemplateColumns: gridLayout.cols,
                      gridTemplateRows: gridLayout.rows,
                    }),
                gap: 14,
                padding: 14,
                background: "var(--cc-bg)",
              }}
              onDragEnd={() => { setDragSource(null); setDragOverSlot(null); }}
            >
              {/* Slot-based rendering: each slot is either a session pane or an empty placeholder */}
              {renderRows.map((item) =>
                item.type === "header" ? (
                  <div
                    key={`hdr-${item.folder}`}
                    data-folder-head={item.folder}
                    className="pane-group-head"
                    style={{
                      gridColumn: "1 / -1",
                      opacity: dragGroup === item.folder ? 0.4 : 1,
                      // The insertion line goes on TOP because a drop puts the
                      // dragged folder AT this one's position, pushing it down.
                      borderTop:
                        dragOverGroup === item.folder && dragGroup !== item.folder
                          ? "2px solid var(--cc-accent)"
                          : "2px solid transparent",
                    }}
                    // Whole-header drag: the grip is an affordance, not the
                    // only handle -- a one-line strip is a small target.
                    draggable
                    onDragStart={(e) => {
                      e.dataTransfer.effectAllowed = "move";
                      // Distinct prefix from "pane:"/"session:" so the slot drop
                      // handlers ignore this and vice versa.
                      e.dataTransfer.setData("text/plain", `group:${item.folder}`);
                      setDragGroup(item.folder);
                    }}
                    onDragEnd={() => { setDragGroup(null); setDragOverGroup(null); }}
                    onDragOver={(e) => {
                      // Only react to a GROUP drag. Without this the header
                      // would light up while a pane is being dragged past it
                      // and promise a drop it does not accept.
                      if (!dragGroup) return;
                      e.preventDefault();
                      e.stopPropagation();
                      e.dataTransfer.dropEffect = "move";
                      if (dragOverGroup !== item.folder) setDragOverGroup(item.folder);
                    }}
                    onDragLeave={(e: React.DragEvent) => {
                      if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDragOverGroup(null);
                    }}
                    onDrop={(e) => {
                      if (!dragGroup) return;
                      e.preventDefault();
                      e.stopPropagation();
                      moveGroup(dragGroup, item.folder);
                      setDragGroup(null);
                      setDragOverGroup(null);
                    }}
                    title="Drag to reorder this folder"
                  >
                    <span className="pane-group-grip" aria-hidden="true">&#10283;</span>
                    <span className="pane-group-name">{item.label}</span>
                    {item.branch && <span className="pane-group-branch">&#9095; {item.branch}</span>}
                    <span className="pane-group-count">{item.count}</span>
                    <span className="pane-group-rule" />
                  </div>
                ) : (
                  renderSlot(item.idx)
                )
              )}
            </main>

            {activeSection === "work" && dockOpen && (
              <RunDock
                base={orch.base}
                runId={dockRunId}
                run={dockRun}
                sessionId={focusedSession?.terminalId || null}
                sessionName={focusedSession?.name || null}
                onClose={() => setDockOpenPersist(false)}
              />
            )}

            {/* Settings owns INTENT (Phase 4). It renders instead of the panes +
                Inspector, but the pane grid above is only display:none'd — the
                terminals stay mounted so xterm and every WebSocket survive the
                trip through Settings. */}
            {activeSection === "settings" && (
              /* Keyed on the settings PAGE too — SettingsView swaps pages
                 without remounting, so a section alone would latch a broken
                 page's error over every other page. */
              <ViewBoundary
                name={`Settings ▸ ${settingsSection}`}
                resetKey={`${activeSection}:${settingsSection}`}
              >
                <SettingsView
                  section={settingsSection}
                  onSelectSection={setSettingsSection}
                />
              </ViewBoundary>
            )}

            {/* CHAT renders Plexar Chat in the content area, exactly where the
                pane grid was. The grid above is display:none'd like every other
                section, so terminals and their WebSockets survive the trip.
                ChatView owns the native child webview; see its header for why
                this is not an iframe. */}
            {activeSection === "chat" && (
              <ViewBoundary name="Plexar Chat" resetKey={activeSection}>
                <ChatView url={chatUrl} onError={(m: string) => toast(`Plexar Chat: ${m}`, "error")} />
              </ViewBoundary>
            )}

            {/* TASKS renders the Plexar-Framework's own page (B1-B9). Same
                idiom as CHAT: display:none'd grid above, own child webview,
                own ViewBoundary. B9's bucket match uses the FOCUSED pane's
                workdir as "the active Location's folder". */}
            {activeSection === "tasks" && (
              <ViewBoundary name="Plexar Tasks" resetKey={activeSection}>
                <TasksView
                  activeLocationFolder={focusedSession?.workdir || null}
                  forcedBucket={tasksForcedBucket}
                  sessionId={focusedSession?.terminalId || null}
                  runId={tasksForcedRun}
                  onError={(m) => toast(`Plexar-Framework: ${m}`, "error")}
                />
              </ViewBoundary>
            )}

            {activeSection === "attention" && (
              <ViewBoundary name="Needs you" resetKey={activeSection}>
                <div className="flex-1 min-w-0 overflow-auto">
                  <NeedsYouPanel
                    onFocusSession={(id: string) => {
                      const s = sessions.find((x) => x.terminalId === id || x.id === id);
                      if (!s) return;
                      setActiveSection("work");
                      selectSession(s.id);
                    }}
                  />
                </div>
              </ViewBoundary>
            )}
            {activeSection === "runlog" && (
              <ViewBoundary name="Run log" resetKey={activeSection}>
                <div className="flex-1 min-w-0 overflow-auto"><RunLogView /></div>
              </ViewBoundary>
            )}
            {reviewSessionId && (
              <div role="dialog" aria-label="Review changes" style={{ position: "fixed", inset: 0, zIndex: 60, background: "rgba(0,0,0,.5)", display: "flex", alignItems: "center", justifyContent: "center" }}>
                <div style={{ background: "var(--cc-bg)", border: "1px solid var(--cc-border)", borderRadius: 10, width: "min(900px, 92vw)", maxHeight: "86vh", overflow: "auto", padding: 12 }}>
                  <button type="button" data-testid="review-close" onClick={() => setReviewSessionId(null)} style={{ float: "right", color: "var(--cc-dim)" }}>Close</button>
                  <ChangeReview sessionId={reviewSessionId} onDone={() => setReviewSessionId(null)} />
                </div>
              </div>
            )}

            {/* REPORTS owns "the past" (Phase 7). Clicking a session row obeys
                the handoff's navigation rule — go to Workspace and focus that
                session — rather than opening a trace view that does not exist. */}
            {activeSection === "reports" && (
              /* Reports owns its own tab state internally, so the key is the
                 section. The fallback replaces the tab strip with it, and
                 "Try again" is the way back — an honest dead end rather than
                 a strip whose other tabs are also gone. */
              <ViewBoundary name="Reports" resetKey={activeSection}>
                <ReportsView
                  statusByTerminalId={reportsStatusByTerminal}
                  onOpenTrace={(terminalId: string) => {
                    const s = sessions.find((x) => x.terminalId === terminalId);
                    if (!s) return;
                    setActiveSection("work");
                    selectSession(s.id);
                  }}
                />
              </ViewBoundary>
            )}

            {/* Inspector follows pane focus. Only in Workspace — the full-area
                sections own the whole content width. */}
            {inspectorOpen && activeSection === "work" && (
              <Inspector
                session={focusedSession}
                git={inspectorGit}
                usage={inspectorUsage}
                workflows={inspectorWorkflows}
                overrides={{ model, permissionMode, effort, fast }}
                onOverrideChange={applySessionOverride}
                modelOptions={inspectorModelOptions}
                onInterrupt={() => focusedSession && interruptSession(focusedSession.id)}
                onFork={() => focusedSession && forkSession(focusedSession.id)}
                onBridge={() => focusedSession && setBridgeModal({ open: true, fromSessionId: focusedSession.id })}
                onPopOut={() => focusedSession && popOutSession(focusedSession.id)}
                onOpenTranscript={null}
                onCollapse={() => setInspectorOpen(false)}
              />
            )}
          </div>

          <StatusStrip
            connected={Boolean(localStatus?.ok)}
            brokerLabel={localStatus?.ok ? (selectedProvider?.label || "engine") : "Local engine off"}
            /* The Claude CLI version is not reported by any endpoint yet —
               resolving the CLI binary + detected version is Settings > Claude
               CLI (backlog 03, Phase 4). Passing null so the strip honestly
               renders "—" rather than reading a field that does not exist. */
            cliVersion={null}
            appVersion={APP_VERSION}
            systemStats={stripSystemStats}
            bridgeCount={bridgeCount}
            todayTokens={todayTokens}
            todayCost={dailyUsage?.est_cost_usd ?? null}
            zoom={terminalZoom}
            onZoomIn={zoomIn}
            onZoomOut={zoomOut}
            layout={layout}
            onLayoutChange={setLayout}
            page={page}
            pageCount={scrollMode ? 1 : gridPageCount}
            onPageChange={setPage}
            onFlip={() => setFlipLayout((v) => !v)}
          />

          {/* Zoom toast */}
          {zoomToast !== null && (
            <div
              style={{
                position: "fixed",
                bottom: 48,
                left: "50%",
                transform: "translateX(-50%)",
                backgroundColor: "var(--bg-elevated)",
                color: "var(--text-primary)",
                border: "1px solid var(--border-color)",
                borderRadius: 6,
                padding: "4px 14px",
                fontSize: 13,
                fontWeight: 600,
                zIndex: 200,
                pointerEvents: "none",
                opacity: 0.95,
                boxShadow: "0 4px 16px rgba(0,0,0,0.3)",
              }}
            >
              {zoomToast}px
            </div>
          )}
          </div>
        </div>

        {showNewDialog && (
          <NewSessionDialog
            recentLocations={recentLocations}
            savedLocations={savedLocations}
            // The dialog OPENS on the TopBar's current settings rather than an
            // arbitrary first catalog entry — the same "never substitute a
            // plausible model" rule the pill now follows.
            defaultModel={model}
            defaultPermissionMode={permissionMode}
            defaultEffort={effort}
            defaultHarness={harness}
            machines={peers}
            initialMachine={newDialogMachine}
            initialWorkdir={newDialogWorkdir}
            onConfirm={(name: string, workdir: string, bypassPermissions: boolean, overrides?: CreateOptions) => {
              setShowNewDialog(false);
              setNewDialogMachine("");
              setNewDialogWorkdir("");
              // The dialog's Model/Permission/Effort/Harness selects used to be
              // decorative. They are wired now, so the dialog's choice — not the
              // TopBar's — is what this session spawns on.
              createSession(name, workdir, overrides?.model, { bypassPermissions, ...overrides });
            }}
            onCancel={() => { setShowNewDialog(false); setNewDialogMachine(""); setNewDialogWorkdir(""); }}
          />
        )}

        <AgentApprovalDialog
          key={pendingApproval?.id ?? "none"}
          request={pendingApproval}
          onAnswer={answerAgentApproval}
          onDismiss={dismissAgentApproval}
        />

        <FamilyPullDialog
          open={familyPull !== null}
          parentName={familyPull?.parentName ?? ""}
          count={familyPull?.workerIds.length ?? 0}
          onConfirm={confirmFamilyPull}
          onCancel={() => setFamilyPull(null)}
        />

        {bridgeModal.open && (() => {
          const fromSession = sessions.find((s) => s.id === bridgeModal.fromSessionId);
          if (!fromSession) return null;
          return (
            <BridgeModal
              open={true}
              fromSession={fromSession}
              allSessions={sessions}
              busyTerminalIds={busyTerminalIds}
              onSendManual={handleSendManual}
              onStartMailbox={handleStartMailbox}
              onClose={handleCloseBridge}
              fetchLatestAssistant={fetchLatestAssistant}
            />
          );
        })()}

        {showOnboarding && <OnboardingModal onDismiss={() => setShowOnboarding(false)} />}
        {showWhatsNew && !showOnboarding && <WhatsNewDialog onClose={() => setShowWhatsNew(false)} />}
        <DictationOverlay />
        <ToastContainer toasts={toasts} onDismiss={dismissToast} />
        <AccountRequestPrompt />
      </div>
  );
}
