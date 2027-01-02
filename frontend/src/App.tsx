import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { Loader, ExternalLink } from "lucide-react";
import TopBar, { getModelProvider } from "./components/TopBar";
import {
  DEFAULT_HARNESS,
  modelOptionsForHarness,
  reconcileModelForHarness,
  defaultModelForHarness,
  useModelCatalog,
  findModelEntry,
  MODEL_ALIASES,
  DEFAULT_MODEL_ID,
  HARNESSES,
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
import FleetView, { dailyTotalTokens } from "./components/FleetView";
import type { ModelGroup, PeerEntry, SessionRecord } from "./types/api";
import type { TerminalPaneHandle } from "./components/TerminalPane";
import type { DictationTarget } from "./hooks/useDictation";
import ViewBoundary from "./components/ViewBoundary";
import ProviderPicker from "./components/ProviderPicker";
import EngineView from "./components/engine/EngineView";
import ReportsView from "./components/reports/ReportsView";
import { ZOOM_STORAGE_KEY, DEFAULT_ZOOM, MIN_ZOOM, MAX_ZOOM } from "./utils/terminalFit";
import { isTerminalState } from "./utils/bridgeEvents";
import MailboxOverlay from "./components/MailboxOverlay";
import Rail from "./components/shell/Rail";
import CommandBar, { CommandPalette, type PaletteCommand } from "./components/shell/CommandBar";
import LaneStrip from "./components/shell/LaneStrip";
import Inspector from "./components/shell/Inspector";
import StatusStrip from "./components/shell/StatusStrip";
import SettingsView from "./components/settings/SettingsView";
import AppBackground from "./components/AppBackground";
import DictationOverlay from "./components/DictationOverlay";
import ChatView from "./components/ChatView.tsx";
import TasksView, { prefetchFrameworkProbe } from "./components/TasksView.tsx";
import { DEFAULT_SETTINGS_SECTION } from "./components/settings/SettingsNav";
import { laneStripFrom } from "./utils/laneMath";
import { useLocalModelsPoller } from "./hooks/useLocalModels";
import { useOrchRunsPoller } from "./hooks/useOrchRuns";
import { orchestratorRows, runForSession } from "./utils/orchRuns";
import RunDock from "./components/RunDock";
import { FEATURED_LAYOUTS, clampFeatured, computePaneOrder } from "./utils/paneLayout";
import FamilyPullDialog from "./components/FamilyPullDialog";
import AgentApprovalDialog from "./components/AgentApprovalDialog";
import usePeers, { usePeersPoller, refreshPeers } from "./hooks/usePeers";
import { peersApi, parsePeerDragData } from "./utils/peers";

// Feature imports
import {
  APP_VERSION, EFFORT_KEY, FAST_KEY, FEATURED_KEY, FLIP_KEY, HARNESS_KEY,
  INSPECTOR_KEY, LAYOUT_KEY, LAYOUT_MODES, MODEL_KEY, ONBOARDING_KEY,
  PERMISSION_MODE_KEY, SHOW_AGENTS_KEY,
  type CreateOptions, type OrchRunRow, type SelectedProviderInfo, type Session, type WorkspacePreset,
} from "./features/workspace/types";
import {
  computeFillTracks, computeLayout, normalizeWorkdir,
  type RenderItem, type RenderItemsResult,
} from "./features/workspace/layoutGrid";
import { lsLoad, lsSave } from "./features/workspace/storage";
import {
  useFrameworkBadgesPoller, useGitStatusesPoller,
  useLocalProviderStatusPoller, useSubagentsPoller,
  useSystemStatsPoller, useUsagePoller, useWorkflowsPoller,
} from "./features/workspace/useWorkspacePollers";
import { useMailboxBridges } from "./features/bridges/useMailboxBridges";
import { useWorkspaceShortcuts } from "./features/shortcuts/useWorkspaceShortcuts";
import { useTauriUpdater } from "./features/shell/useTauriUpdater";
import { subscribeStudioEvents } from "./features/events/studioEventStream";
import { allocLocalId, useSessionLocations } from "./features/sessions/useSessionLocations";
import { useSessionCrud } from "./features/sessions/useSessionCrud";
import { useSessionLifecycle } from "./features/sessions/useSessionLifecycle";
import { useSessionPeersAndPopout } from "./features/sessions/useSessionPeersAndPopout";

const LAYOUT_MODE_KEY = "cockpit-layout-mode";
const FILL_WIDTH_KEY = "cockpit-scroll-fill";
const GROUP_ORDER_KEY = "cockpit-group-order";
const CHAT_URL_FALLBACK = "https://chat.plexar.tech";
// eslint-disable-next-line react-refresh/only-export-components -- shared with the shell
export const DRAWER_HIDDEN_SECTIONS: string[] = ["chat", "settings"];
const SECTION_TITLES = {
  work: "Workspace", chat: "Plexar Chat", tasks: "Tasks", attention: "Needs you",
  runlog: "Run log", fleet: "Fleet", engine: "Engine", reports: "Reports", settings: "Settings",
};
export type { SessionRecord };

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
  const { groups: modelGroups, source: modelCatalogSource } = useModelCatalog();
  const modelGroupsRef = useRef(modelGroups);
  useEffect(() => { modelGroupsRef.current = modelGroups; }, [modelGroups]);
  const modelMigrationDone = useRef(false);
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
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [modelCatalogSource, modelGroups, model]);
  const [harness, setHarness] = useState<string>(() => lsLoad<string>(HARNESS_KEY, DEFAULT_HARNESS));
  useEffect(() => { lsSave(HARNESS_KEY, harness); }, [harness]);
  const selectHarness = useCallback((next: string) => { setHarness(next); }, []);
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
  const [focusedIndex, setFocusedIndex] = useState(0);
  const [featuredIndex, setFeaturedIndex] = useState(() =>
    clampFeatured(lsLoad(FEATURED_KEY, 0), lsLoad(LAYOUT_KEY, 4)),
  );
  useEffect(() => { lsSave(FEATURED_KEY, featuredIndex); }, [featuredIndex]);
  useEffect(() => {
    setFeaturedIndex((prev) => clampFeatured(prev, layout));
  }, [layout]);
  const [activeIds, setActiveIds] = useState<(string | number | null)[]>([]);
  const [showNewDialog, setShowNewDialog] = useState(false);
  const [newDialogMachine, setNewDialogMachine] = useState("");
  const [newDialogWorkdir, setNewDialogWorkdir] = useState("");
  const [activeSection, setActiveSection] = useState("work");
  const [settingsSection, setSettingsSection] = useState<string>(DEFAULT_SETTINGS_SECTION);
  const [inspectorOpen, setInspectorOpen] = useState(
    () => lsLoad<unknown>(INSPECTOR_KEY, true) !== false,
  );
  useEffect(() => { lsSave(INSPECTOR_KEY, inspectorOpen); }, [inspectorOpen]);
  const [layoutMode, setLayoutMode] = useState(() => {
    const v = lsLoad<string>(LAYOUT_MODE_KEY, "grid");
    return LAYOUT_MODES.has(v) ? v : "grid";
  });
  useEffect(() => { lsSave(LAYOUT_MODE_KEY, layoutMode); }, [layoutMode]);
  const scrollMode = layoutMode === "scroll";
  const [fillWidth, setFillWidth] = useState(() => lsLoad<unknown>(FILL_WIDTH_KEY, true) !== false);
  useEffect(() => { lsSave(FILL_WIDTH_KEY, fillWidth); }, [fillWidth]);
  const [groupOrder, setGroupOrder] = useState<string[]>(() => {
    const v = lsLoad<string[]>(GROUP_ORDER_KEY, []);
    return Array.isArray(v) ? v.filter((k) => typeof k === "string") : [];
  });
  useEffect(() => { lsSave(GROUP_ORDER_KEY, groupOrder); }, [groupOrder]);
  const [dragGroup, setDragGroup] = useState<string | null>(null);
  const [dragOverGroup, setDragOverGroup] = useState<string | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const [visibleFolder, setVisibleFolder] = useState<string | null>(null);
  const [engineTab, setEngineTab] = useState("live");
  const [modelPickerOpen, setModelPickerOpen] = useState(false);
  const [localEnabled, setLocalEnabled] = useState(() => {
    try { return localStorage.getItem("cockpit-local-enabled") === "true"; } catch (_) { return false; }
  });
  useEffect(() => {
    try { localStorage.setItem("cockpit-local-enabled", String(localEnabled)); } catch (_) { /* ignore */ }
  }, [localEnabled]);
  const metricsWindow = "lifetime";
  const [selectedProvider, setSelectedProvider] = useState<SelectedProviderInfo | null>(null);
  const [dragSource, setDragSource] = useState<number | null>(null);
  const [dragOverSlot, setDragOverSlot] = useState<number | null>(null);
  const [showOnboarding, setShowOnboarding] = useState(() => {
    try { return localStorage.getItem(ONBOARDING_KEY) !== "true"; } catch (_) { return true; }
  });
  const [showWhatsNew, setShowWhatsNew] = useState(() => !showOnboarding && shouldOpenWhatsNew(import.meta.env?.VITE_APP_VERSION));
  const paneRefs = useRef<(TerminalPaneHandle | null)[]>([]);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [dockRunId, setDockRunId] = useState<string | null>(null);
  const [dockOpen, setDockOpen] = useState(() => {
    try { return localStorage.getItem("cockpit-run-dock-open") === "true"; } catch { return false; }
  });
  const setDockOpenPersist = useCallback((open: boolean) => {
    setDockOpen(open);
    try { localStorage.setItem("cockpit-run-dock-open", open ? "true" : "false"); } catch { /* unpersisted */ }
  }, []);
  const [tasksForcedBucket, setTasksForcedBucket] = useState<string | null>(null);
  const [tasksForcedRun, setTasksForcedRun] = useState<string | null>(null);
  const [reviewSessionId, setReviewSessionId] = useState<string | null>(null);
  const [dictationUsable, setDictationUsable] = useState(false);

  // ── Peers ──────────────────────────────────────────────────────────────
  const { peers, live: peerLive, loaded: peersLoaded } = usePeers();
  const peersRef = useRef<PeerEntry[]>(peers);
  useEffect(() => { peersRef.current = peers; }, [peers]);

  // ── Session hooks ──────────────────────────────────────────────────────
  const {
    savedLocations, savedLocationsRef, recentLocations, setRecentLocations,
    addLocations, removeLocation, toggleLocationBypass, getLocationBypass,
    workspacePresets, saveWorkspace, loadWorkspace, deleteWorkspace,
    page, setPage, pageStart, gridPageCount, pagingRef, jumpToRef,
  } = useSessionLocations({ layout, setLayout, scrollMode, activeIds, toast });

  const {
    sessions, setSessions, sessionsRef, createSession, removeSession,
    selectSession, placeSession, swapPanes, reorderSession, forkSession, renameSession,
  } = useSessionCrud({
    model, harness, permissionMode, effort, fast,
    setActiveIds, addLocations, setRecentLocations,
    pagingRef, jumpToRef, setPage, peersRef, toast,
  });

  const {
    user, backendReady, setBackendReady, backendError, setBackendError,
    pendingApproval, answerAgentApproval, dismissAgentApproval, paneSlotBySession,
  } = useSessionLifecycle({
    sessions, setSessions, activeIds, setActiveIds,
    addLocations, createSession, allocLocalId, modelGroupsRef, toast,
  });

  usePeersPoller(backendReady);

  const {
    poppedOutIds, handlePopout, popOutSession, reclaimPopout,
    peerLiveRef, adoptPeerSession, openPeerSession, endPeerSession,
    familyPull, setFamilyPull, confirmFamilyPull,
  } = useSessionPeersAndPopout({
    sessions, setSessions, sessionsRef, setActiveIds,
    removeSession, selectSession, allocLocalId, layout, scrollMode,
    peers, peerLive, peersLoaded, toast,
  });

  // ── Pollers & controllers ──────────────────────────────────────────────
  const gitStatuses = useGitStatusesPoller(backendReady, sessionsRef, savedLocationsRef);
  const systemStats = useSystemStatsPoller(backendReady);
  const subagentsByTerminal = useSubagentsPoller(backendReady);
  const workflowsByTerminal = useWorkflowsPoller(backendReady, sessionsRef);
  const { usageByTerminal, dailyUsage } = useUsagePoller(backendReady, sessionsRef);
  const { attentionCount, taskDoneTerminalIds, setTaskDoneTerminalIds, tasksBadge } = useFrameworkBadgesPoller({
    toast, sessions, setActiveSection, setTasksForcedBucket, setTasksForcedRun,
  });
  const { localStatus, localMetrics } = useLocalProviderStatusPoller({
    backendReady, localEnabled, selectedProvider, metricsWindow,
  });
  const { busyModelId: localBusyModelId, loadOrRestartModel: loadOrRestartLocalModel } = useLocalModelsPoller({
    enabled: backendReady && localEnabled,
    provider: selectedProvider,
    watching: activeSection === "engine" || modelPickerOpen,
    onToast: toast,
  });
  const {
    bridgeModal, mailboxes, handleOpenBridge, handleCloseBridge,
    fetchLatestAssistant, handleSendManual, handleStartMailbox,
    handleExtendMailbox, handleEndMailbox, getMailboxForTerminal, busyTerminalIds,
  } = useMailboxBridges({ backendReady, sessions, toast });
  const { chatUrl } = useTauriUpdater({ toast, chatUrlFallback: CHAT_URL_FALLBACK });
  const orch = useOrchRunsPoller();
  const dictation = useDictationState();

  // ── Callbacks & shortcuts ──────────────────────────────────────────────
  const openNewDialog = useCallback(() => setShowNewDialog(true), []);
  const toggleSidebar = useCallback(() => setSidebarOpen((p) => !p), []);
  const openPalette = useCallback(() => setPaletteOpen(true), []);
  const closePalette = useCallback(() => setPaletteOpen(false), []);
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
  useEffect(() => { dictationDepsRef.current = dictationDeps; }, [dictationDeps]);
  const dictationStatusRef = useRef(dictation.status);
  useEffect(() => { dictationStatusRef.current = dictation.status; }, [dictation.status]);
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
  useEffect(() => () => cancelDictation(), []);

  useWorkspaceShortcuts({
    activeIds, layout, pageStart, scrollMode, gridPageCount, paneRefs,
    onNewSession: openNewDialog, onToggleSidebar: toggleSidebar, onOpenPalette: openPalette,
    onSetLayout: setLayout, setPage, zoomIn, zoomOut, zoomReset,
    dictationDepsRef, dictationStatusRef,
  });

  // ── Derived memos & effects ────────────────────────────────────────────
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

  const gridLayout = computeLayout(layout, flipLayout);
  const paneOrder = useMemo(
    () => computePaneOrder(layout, featuredIndex),
    [layout, featuredIndex],
  );

  const selectSection = useCallback((section: string) => {
    if (section === "projects") { setSidebarOpen((v) => !v); return; }
    setActiveSection((prev) => (prev === section ? "work" : section));
  }, []);

  const applySessionOverride = useCallback((key: string, value: unknown) => {
    if (key === "model") setModel(value as string);
    else if (key === "permissionMode") setPermissionMode(value as string);
    else if (key === "effort") setEffort(value as string);
    else if (key === "fast") setFast(value as boolean);
  }, []);

  const inspectorModelOptions = useMemo(
    () => modelOptionsForHarness(modelGroups, harness),
    [modelGroups, harness],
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

  const orchRows = useMemo(() => orchestratorRows(orch.runs, sessions), [orch.runs, sessions]);
  const focusedRunId = runForSession(orch.runs, focusedSession?.terminalId)?.run_id || null;
  const dockFocusRef = useRef(focusedSessionId);
  useEffect(() => {
    const moved = dockFocusRef.current !== focusedSessionId;
    dockFocusRef.current = focusedSessionId;
    if (focusedRunId) setDockRunId(focusedRunId);
    else if (moved) setDockRunId(null);
  }, [focusedSessionId, focusedRunId]);
  const pickRun = useCallback((run: OrchRunRow, session?: Session | null) => {
    setDockRunId(run.run_id ?? null);
    setDockOpenPersist(true);
    if (session) selectSession(session.id);
  }, [selectSession, setDockOpenPersist]);
  const dockRun = dockRunId ? (orch.runs as readonly OrchRunRow[]).find((r) => r.run_id === dockRunId) || null : null;

  useEffect(() => { if (backendReady) prefetchFrameworkProbe(); }, [backendReady]);

  useEffect(() => {
    fetch("/api/harnesses").then((r) => (r.ok ? r.json() : null)).then((d) => {
      for (const h of d?.harnesses ?? []) {
        if (!h.builtin && !HARNESSES.some((x) => x.id === h.id)) HARNESSES.push({ id: h.id, label: h.label });
      }
    }).catch(() => {});
  }, []);

  useEffect(() => {
    const on = (e: Event) => setReviewSessionId((e as CustomEvent<string>).detail);
    window.addEventListener("plexar:review-session", on);
    return () => window.removeEventListener("plexar:review-session", on);
  }, []);

  useEffect(() => {
    const termId = focusedSession?.terminalId;
    if (!termId) return;
    setTaskDoneTerminalIds((prev) => {
      if (!prev.has(termId)) return prev;
      const next = new Set(prev);
      next.delete(termId);
      return next;
    });
  }, [focusedSession?.terminalId, setTaskDoneTerminalIds]);

  useEffect(() => {
    if (activeSection !== "tasks") { setTasksForcedBucket(null); setTasksForcedRun(null); }
  }, [activeSection, setTasksForcedBucket, setTasksForcedRun]);

  const reportsStatusByTerminal = useMemo(() => {
    const map: Record<string, string | null> = {};
    for (const s of sessions) {
      if (s.terminalId) map[s.terminalId] = s.activityState || s.status || null;
    }
    return map;
  }, [sessions]);

  const laneStripData = useMemo(() => laneStripFrom(localMetrics), [localMetrics]);

  const engineStatus = useMemo(() => {
    if (!localEnabled) return null;
    if (localStatus && localStatus.ok === false) return "down";
    return "serving";
  }, [localEnabled, localStatus]);

  const bridgeCount = useMemo(
    () => mailboxes.filter((m) => m?.state && !isTerminalState(m.state)).length,
    [mailboxes],
  );

  const todayTokens = useMemo(() => dailyTotalTokens(dailyUsage), [dailyUsage]);

  const inspectorGit = useMemo(() => {
    const wd = focusedSession?.workdir;
    if (!wd) return null;
    const g = gitStatuses[normalizeWorkdir(wd)];
    if (!g) return null;
    return { branch: g.branch, dirty: g.dirty, changedCount: g.files_changed };
  }, [focusedSession, gitStatuses]);

  const stripSystemStats = useMemo(() => {
    if (!systemStats) return null;
    return {
      cpu: systemStats.cpu_percent,
      ramUsed: systemStats.ram_used_gb,
      ramTotal: systemStats.ram_total_gb,
      gpu: systemStats.gpu_percent,
    };
  }, [systemStats]);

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
      hasTurns: u ? u.last_event_ts != null : undefined,
    };
  }, [focusedSession, usageByTerminal]);

  const inspectorWorkflows = focusedSession
    ? workflowsByTerminal[focusedSession.terminalId as string]?.items || []
    : [];

  const interruptSession = useCallback((sessionId: string | number) => {
    const idx = activeIds.indexOf(sessionId);
    if (idx < 0) return;
    const pane = paneRefs.current[idx];
    if (!pane?.interrupt) {
      toast("This session is popped out — interrupt it from its own window", "info");
      return;
    }
    if (pane.interrupt() === false) {
      toast("Session is not connected — nothing to interrupt", "error");
    }
  }, [activeIds, toast]);

  const focusSessionById = useCallback((id: string | number) => {
    const s = sessions.find((x) => x.terminalId === id || x.id === id);
    if (!s) return;
    setActiveSection("work");
    selectSession(s.id);
  }, [sessions, selectSession]);

  const pendingFocusRef = useRef<{ sessionId: string | number; focusInput: boolean } | null>(null);
  useEffect(() => {
    if (!backendReady) return;
    return subscribeStudioEvents({
      onFocusTerminal: (terminalId, focusInput) => {
        const s = sessionsRef.current.find((x) => x.terminalId === terminalId || String(x.id) === terminalId);
        if (!s) return;
        setActiveSection("work");
        selectSession(s.id);
        pendingFocusRef.current = { sessionId: s.id, focusInput };
        const slot = pagingRef.current.ids.indexOf(s.id);
        if (slot !== -1) {
          setFocusedIndex(slot);
          if (focusInput) requestAnimationFrame(() => paneRefs.current[slot]?.focus());
        }
      },
    });
  }, [backendReady, sessionsRef, selectSession, pagingRef]);

  useEffect(() => {
    const req = pendingFocusRef.current;
    if (!req || activeSection !== "work") return;
    const slot = activeIds.indexOf(req.sessionId);
    if (slot === -1) return;
    pendingFocusRef.current = null;
    setFocusedIndex(slot);
    if (req.focusInput) requestAnimationFrame(() => paneRefs.current[slot]?.focus());
  }, [activeIds, page, activeSection]);

  const hideSession = useCallback((localId: string | number) => {
    setActiveIds((prev) => prev.map((id) => id === localId ? null : id));
  }, []);

  const showFleetView = activeSection === "fleet";
  const showLocalBroker = activeSection === "engine";

    const renderItems = useMemo((): RenderItemsResult => {
    if (!scrollMode) {
      return {
        items: Array.from({ length: layout }, (_, i) => ({ type: "slot", idx: pageStart + i })),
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
      groups.get(key)!.slots.push(idx);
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
  }, [scrollMode, layout, pageStart, activeIds, sessions, gitStatuses, fillWidth, groupOrder]);

  const { items: renderRows, tracks: gridTracks, spans: spanBySlot } = renderItems;

  const orderedGroupKeys = useMemo(
    () => renderRows.filter((i) => i.type === "header").map((i) => i.folder),
    [renderRows],
  );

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

  const moveGroup = useCallback((fromKey: string, toKey: string) => {
    if (!fromKey || !toKey || fromKey === toKey) return;
    const keys = [...orderedGroupKeys];
    const fi = keys.indexOf(fromKey);
    const ti = keys.indexOf(toKey);
    if (fi < 0 || ti < 0) return;
    keys.splice(ti, 0, keys.splice(fi, 1)[0]);
    setGroupOrder(keys);
  }, [orderedGroupKeys]);

  const folderBySlot = useMemo(() => {
    const m = new Map<number, string>();
    activeIds.forEach((id, idx) => {
      if (id == null) return;
      const s = sessions.find((x) => x.id === id);
      if (s) m.set(idx, normalizeWorkdir(s.workdir) || "");
    });
    return m;
  }, [activeIds, sessions]);

  if (!backendReady) {
    return (
      <div className="flex flex-col h-screen w-screen overflow-hidden relative" style={{ background: "var(--cc-bg)" }}>
        <div className="relative z-10 flex items-center justify-center h-full">
          <div className="text-center" style={{ color: "var(--text-secondary)" }}>
            {backendError ? (
              <>
                <p className="text-lg mb-4" style={{ color: "var(--text-primary)" }}>Failed to connect to backend server</p>
                <button onClick={() => { setBackendError(false); setBackendReady(false); window.location.reload(); }}
                  className="px-4 py-2 rounded-md text-sm" style={{ border: "1px solid var(--border-color)", color: "var(--text-primary)" }}>
                  Retry
                </button>
              </>
            ) : (
              <>
                <Loader size={24} className="state-icon-spin" style={{ color: "var(--accent)", margin: "0 auto 12px" }} />
                <p className="text-lg mb-2" style={{ color: "var(--text-primary)" }}>Connecting...</p>
                <p className="text-sm">Waiting for connection</p>
              </>
            )}
          </div>
        </div>
      </div>
    );
  }

  const renderSlot = (idx: number) => {
    const sessionId = idx < activeIds.length ? activeIds[idx] : null;
    const session = sessionId != null ? sessions.find((s) => s.id === sessionId) : null;
    const cellIndex = paneOrder.indexOf(idx - pageStart);
    const area = gridLayout.areas[cellIndex] || gridLayout.areas[idx - pageStart] || { col: "auto", row: "auto" };
    const slotPlacement = scrollMode
      ? { gridColumn: `span ${spanBySlot.get(idx) || 1}` }
      : { gridColumn: area.col, gridRow: area.row };
    const isFeaturedSlot = FEATURED_LAYOUTS.has(layout) && cellIndex === 0;

    const dndHandlers = {
      onDragOver: (e: React.DragEvent) => {
        e.preventDefault(); e.dataTransfer.dropEffect = "move";
        if (dragOverSlot !== idx) setDragOverSlot(idx);
      },
      onDragLeave: (e: React.DragEvent) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDragOverSlot(null);
      },
      onDrop: (e: React.DragEvent) => {
        e.preventDefault(); setDragOverSlot(null); setDragSource(null);
        const data = e.dataTransfer.getData("text/plain");
        const peerDrop = parsePeerDragData(data);
        if (peerDrop) {
          const remote = peerLiveRef.current[peerDrop.peerId]?.sessions?.find((r) => r.id === peerDrop.remoteId) || { id: peerDrop.remoteId };
          placeSession(adoptPeerSession(peerDrop.peerId, remote), idx, { insert: scrollMode });
        } else if (data.startsWith("session:")) {
          const droppedId = parseInt(data.slice(8), 10);
          placeSession(droppedId, idx, { insert: scrollMode });
          const droppedSession = sessions.find((x) => x.id === droppedId);
          if (droppedSession?.terminalId && !droppedSession.parentTerminalId) {
            const shown = new Set(scrollMode ? activeIds : activeIds.slice(pageStart, pageStart + layout).filter((_, k) => pageStart + k !== idx));
            const workerIds = sessions.filter((w) => w.parentTerminalId === droppedSession.terminalId && !shown.has(w.id)).map((w) => w.id);
            if (workerIds.length > 0) setFamilyPull({ parentId: droppedId, parentName: droppedSession.name, workerIds, anchor: idx });
          }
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
          if (scrollMode && folderBySlot.get(from) !== folderBySlot.get(idx)) {
            toast("Panes can only be rearranged within their folder", "info");
            return;
          }
          swapPanes(from, idx);
        }
      },
    };

    const dropOverlay = dragOverSlot === idx && dragSource !== idx && (
      <div style={{ position: "absolute", inset: 4, border: "2px dashed var(--accent)", borderRadius: 8, backgroundColor: "rgba(122, 162, 247, 0.08)", animation: "drop-target-pulse 1.5s ease-in-out infinite", zIndex: 10, pointerEvents: "none", display: "flex", alignItems: "center", justifyContent: "center" }}>
        <span className="text-xs font-semibold px-3 py-1.5 rounded-full" style={{ backgroundColor: "var(--bg-elevated)", color: "var(--accent)", border: "1px solid var(--accent)", boxShadow: "0 4px 12px rgba(0,0,0,0.3)" }}>
          {isFeaturedSlot ? "Drop to feature" : dragSource != null ? "Drop to swap" : "Drop here"}
        </span>
      </div>
    );

    if (session) {
      const isPopped = poppedOutIds.has(session.terminalId);
      const activeMailbox = getMailboxForTerminal(session.terminalId);
      const actState = session.activityState || (session.status === "running" ? "idle" : session.status);
      const glowState = actState === "busy" ? "working" : ["thinking", "waiting", "error"].includes(actState as string) ? actState : "idle";
      return (
        <div key={session.id} data-glowable data-state={glowState}
          onFocusCapture={() => setFocusedIndex(idx)}
          onMouseDownCapture={() => setFocusedIndex(idx)}
          style={{ borderRadius: 10, overflow: "hidden", minHeight: scrollMode ? "clamp(240px, 42vh, 560px)" : 0, minWidth: 0, position: "relative", ...slotPlacement,
            opacity: dragSource === idx ? 0.4 : scrollMode && dragSource != null && folderBySlot.get(dragSource) !== folderBySlot.get(idx) ? 0.28 : 1,
            transition: "opacity 0.2s ease" }}
          {...dndHandlers}>
          {dropOverlay}
          {isPopped ? (
            <div className="popout-placeholder">
              <ExternalLink size={20} style={{ color: "var(--text-muted)" }} />
              <span className="popout-placeholder-name">{session.name}</span>
              <span className="popout-placeholder-label">Terminal open in separate window</span>
              <button type="button" className="popout-reclaim-btn" onClick={() => reclaimPopout(session.terminalId)}>Reclaim</button>
            </div>
          ) : (
            <TerminalPane ref={(el) => { paneRefs.current[idx] = el; }} session={session as unknown as SessionRecord}
              onClose={() => removeSession(session.id)} onHide={() => hideSession(session.id)} paneIndex={idx}
              onSwap={layout > 1 ? swapPanes : undefined}
              onMakeFeatured={FEATURED_LAYOUTS.has(layout) && !isFeaturedSlot ? () => setFeaturedIndex(idx - pageStart) : undefined}
              onDragSourceChange={layout > 1 ? setDragSource : undefined} terminalZoom={terminalZoom} toast={toast}
              onFork={session.machine ? undefined : () => forkSession(session.id)}
              onOpenBridge={session.machine ? undefined : () => handleOpenBridge(session.id)}
              onPopout={session.terminalId ? handlePopout : undefined}
              workflowSummary={workflowsByTerminal[session.terminalId as string] || null}
              usage={usageByTerminal[session.terminalId as string] || null}
              onRenameSession={session.machine ? undefined : (newName, syncClaude) => renameSession(session.id, newName, syncClaude)}
              taskDone={taskDoneTerminalIds.has(session.terminalId)} />
          )}
          <MailboxOverlay info={activeMailbox} onExtend={handleExtendMailbox} onStop={handleEndMailbox} />
        </div>
      );
    }

    return (
      <div key={`empty-${idx}`} className="flex items-center justify-center"
        style={{ color: "var(--cc-muted, var(--text-muted))", position: "relative", ...slotPlacement, borderRadius: 12, border: "1px dashed var(--cc-border, var(--border-color))", background: "color-mix(in srgb, var(--cc-surface, var(--bg-surface)) 40%, transparent)" }}
        {...dndHandlers}>
        {dropOverlay}
        <button onClick={() => setShowNewDialog(true)} className="text-sm px-4 py-2 rounded-md transition-colors hover-bg-surface" style={{ border: "1px solid var(--cc-border, var(--border-color))" }}>+ New Session</button>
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
        <div className="flex flex-col flex-1 min-w-0 min-h-0">
          <CommandBar
            title={(SECTION_TITLES as Record<string, string>)[activeSection] || "Workspace"}
            workspaceName={activeWorkspaceName}
            usageSession={focusedSession}
            onOpenPalette={openPalette}
            controls={
              <TopBar embedded harness={harness} setHarness={selectHarness} model={model} setModel={setModel}
                permissionMode={permissionMode} setPermissionMode={setPermissionMode} effort={effort} setEffort={setEffort}
                fast={fast} setFast={setFast} sidebarOpen={sidebarOpen} setSidebarOpen={setSidebarOpen}
                inspectorOpen={inspectorOpen} setInspectorOpen={setInspectorOpen}
                runDockOpen={dockOpen} setRunDockOpen={setDockOpenPersist as React.Dispatch<React.SetStateAction<boolean>>}
                layoutMode={layoutMode} setLayoutMode={setLayoutMode} fillWidth={fillWidth} setFillWidth={setFillWidth}
                user={user ? { ...user } : null} onToast={toast} localEnabled={localEnabled} setLocalEnabled={setLocalEnabled}
                localLaunchEnabled={localEnabled} localMetrics={localMetrics} localStatus={localStatus}
                onOpenLocalBroker={() => setActiveSection("engine")} onLoadLocalModel={loadOrRestartLocalModel}
                localBusyModelId={localBusyModelId} onPickerOpenChange={setModelPickerOpen}
                dictationAvailable={dictationUsable} onToggleDictation={() => toggleDictation(dictationDeps())} />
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
            onReorderSession={reorderSession}
            lane={laneStripData}
            onOpenLaneDetails={() => setActiveSection("engine")}
            showAgents={showAgents}
            onToggleAgents={() => setShowAgents((v) => !v)}
          />
          <div className="flex flex-1 min-h-0">
            {sidebarOpen && !DRAWER_HIDDEN_SECTIONS.includes(activeSection) && (
              <div className="flex flex-shrink-0" style={{ width: sidebarWidth, borderRight: "1px solid var(--border-color)", position: "relative", overflow: "hidden" }}>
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
                  onSaveWorkspace={(name) => saveWorkspace(name, sessions)}
                  onLoadWorkspace={(preset) => loadWorkspace(preset as WorkspacePreset, createSession)}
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
                <div onMouseDown={startSidebarResize} title="Drag to resize sidebar"
                  style={{ position: "absolute", top: 0, right: 0, bottom: 0, width: 5, cursor: "col-resize", zIndex: 5 }} className="hover-bg-surface" />
              </div>
            )}
            {showFleetView && (
              <ViewBoundary name="Fleet" resetKey={activeSection}>
                <FleetView sessions={sessions} usageByTerminal={usageByTerminal} dailyUsage={dailyUsage} workflowsByTerminal={workflowsByTerminal} onClose={() => setActiveSection("work")} />
              </ViewBoundary>
            )}
            {showLocalBroker && (
              <div className="flex-1 min-w-0 flex flex-col" style={{ background: "var(--cc-bg)" }}>
                <div style={{ height: 34, flexShrink: 0, display: "flex", alignItems: "center", padding: "0 18px", borderBottom: "1px solid var(--cc-line)" }}>
                  <ProviderPicker enabled={localEnabled} onSelect={setSelectedProvider} />
                </div>
                <ViewBoundary name={`Engine ▸ ${engineTab}`} resetKey={`${activeSection}:${engineTab}`}>
                  <EngineView active={showLocalBroker} provider={selectedProvider} status={localStatus} tab={engineTab} onSelectTab={setEngineTab}
                    localEnabled={localEnabled} setLocalEnabled={setLocalEnabled} onToast={toast}
                    onNavigate={(section: string, subsection?: string) => { setActiveSection(section); if (section === "settings" && subsection) setSettingsSection(subsection); }} />
                </ViewBoundary>
              </div>
            )}
            <main
              ref={stageRef}
              className="flex-1 min-w-0"
              style={{
                display: activeSection === "work" ? "grid" : "none",
                ...(scrollMode
                  ? {
                      gridTemplateColumns: `repeat(${Math.max(1, gridTracks)}, minmax(0, 1fr))`,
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
              {renderRows.map((item) =>
                item.type === "header" ? (
                  <div
                    key={`hdr-${item.folder}`}
                    data-folder-head={item.folder}
                    className="pane-group-head"
                    style={{
                      gridColumn: "1 / -1",
                      opacity: dragGroup === item.folder ? 0.4 : 1,
                      borderTop:
                        dragOverGroup === item.folder && dragGroup !== item.folder
                          ? "2px solid var(--cc-accent)"
                          : "2px solid transparent",
                    }}
                    draggable
                    onDragStart={(e) => {
                      e.dataTransfer.effectAllowed = "move";
                      e.dataTransfer.setData("text/plain", `group:${item.folder}`);
                      setDragGroup(item.folder);
                    }}
                    onDragEnd={() => { setDragGroup(null); setDragOverGroup(null); }}
                    onDragOver={(e) => {
                      // Only react to a group drag.
                      if (!dragGroup) return;
                      e.preventDefault(); e.stopPropagation();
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
            {activeSection === "settings" && (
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
            {activeSection === "chat" && (
              <ViewBoundary name="Plexar Chat" resetKey={activeSection}>
                <ChatView url={chatUrl} onError={(m: string) => toast(`Plexar Chat: ${m}`, "error")} />
              </ViewBoundary>
            )}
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
                <div className="flex-1 min-w-0 overflow-auto">
                  <RunLogView
                    sessions={sessions}
                    focusedSession={focusedSession}
                    subagentsByTerminal={subagentsByTerminal}
                    workflowsByTerminal={workflowsByTerminal}
                    orchRuns={orch.runs}
                    onFocusSession={focusSessionById}
                  />
                </div>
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
            {activeSection === "reports" && (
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
                onBridge={() => focusedSession && handleOpenBridge(focusedSession.id)}
                onPopOut={() => focusedSession && popOutSession(focusedSession.id)}
                onOpenTranscript={null}
                onCollapse={() => setInspectorOpen(false)}
                sessions={sessions}
                subagentsByTerminal={subagentsByTerminal}
                workflowsByTerminal={workflowsByTerminal}
                orchRuns={orch.runs}
                onFocusSession={focusSessionById}
              />
            )}
          </div>
          <StatusStrip
            connected={Boolean(localStatus?.ok)}
            brokerLabel={localStatus?.ok ? (selectedProvider?.label || "engine") : "Local engine off"}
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
          {zoomToast !== null && (
            <div style={{ position: "fixed", bottom: 48, left: "50%", transform: "translateX(-50%)", backgroundColor: "var(--bg-elevated)", color: "var(--text-primary)", border: "1px solid var(--border-color)", borderRadius: 6, padding: "4px 14px", fontSize: 13, fontWeight: 600, zIndex: 200, pointerEvents: "none", opacity: 0.95, boxShadow: "0 4px 16px rgba(0,0,0,0.3)" }}>
              {zoomToast}px
            </div>
          )}
        </div>
      </div>
      {showNewDialog && (
        <NewSessionDialog recentLocations={recentLocations} savedLocations={savedLocations} defaultModel={model}
          defaultPermissionMode={permissionMode} defaultEffort={effort} defaultHarness={harness} machines={peers}
          initialMachine={newDialogMachine} initialWorkdir={newDialogWorkdir}
          onConfirm={(name: string, workdir: string, bypassPermissions: boolean, overrides?: CreateOptions) => {
            setShowNewDialog(false); setNewDialogMachine(""); setNewDialogWorkdir("");
            createSession(name, workdir, overrides?.model, { bypassPermissions, ...overrides });
          }}
          onCancel={() => { setShowNewDialog(false); setNewDialogMachine(""); setNewDialogWorkdir(""); }} />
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