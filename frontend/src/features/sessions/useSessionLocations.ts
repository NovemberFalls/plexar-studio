import { useCallback, useEffect, useRef, useState } from "react";
import type { Dispatch, ReactNode, RefObject, SetStateAction } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";
import { pageCount, pageOfSlot } from "../../utils/paneLayout";
import { LOCATIONS_KEY, RECENTS_KEY, WORKSPACES_KEY, type SavedLocation, type Session, type WorkspacePreset } from "../workspace/types";
import { dedupeLocations } from "../workspace/layoutGrid";
import { lsLoad, lsSave, loadSavedLocations } from "../workspace/storage";

let nextLocalId = 1;
export function allocLocalId(): number { return nextLocalId++; }

export interface PagingSnapshot {
  ids: (string | number | null)[]; pageStart: number; layout: number; scrollMode: boolean;
}

export interface UseSessionLocationsArgs {
  layout: number;
  setLayout: Dispatch<SetStateAction<number>>;
  scrollMode: boolean;
  activeIds: (string | number | null)[];
  toast: (message: ReactNode, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
}

export interface UseSessionLocationsResult {
  savedLocations: SavedLocation[];
  savedLocationsRef: RefObject<SavedLocation[]>;
  recentLocations: string[];
  setRecentLocations: Dispatch<SetStateAction<string[]>>;
  addLocations: (dirs: string[]) => void;
  removeLocation: (dir: string) => void;
  toggleLocationBypass: (dir: string) => void;
  getLocationBypass: (dir: string) => boolean;
  workspacePresets: WorkspacePreset[];
  saveWorkspace: (name: string, sessions: Session[]) => void;
  loadWorkspace: (preset: WorkspacePreset, createSession: (name: string, workdir: string | undefined, sessionModel: string | undefined) => Promise<void>) => Promise<void>;
  deleteWorkspace: (name: string) => void;
  page: number;
  setPage: Dispatch<SetStateAction<number>>;
  pageStart: number;
  gridPageCount: number;
  pagingRef: RefObject<PagingSnapshot>;
  jumpToRef: RefObject<string | number | null>;
}

export function useSessionLocations(args: UseSessionLocationsArgs): UseSessionLocationsResult {
  const { layout, setLayout, scrollMode, activeIds, toast } = args;

  // ── Locations ──────────────────────────────────────────────────────
  const [savedLocations, setSavedLocations] = useState<SavedLocation[]>(loadSavedLocations);
  const [recentLocations, setRecentLocations] = useState<string[]>(() => lsLoad<string[]>(RECENTS_KEY));
  const savedLocationsRef = useRef<SavedLocation[]>(savedLocations);

  useEffect(() => { savedLocationsRef.current = savedLocations; }, [savedLocations]);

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

  const getLocationBypass = useCallback((dir: string) => {
    return savedLocations.find((l) => l.path === dir)?.bypassPermissions || false;
  }, [savedLocations]);

  // Debounced 1s PUT /api/remote/locations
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

  // ── Workspace presets ──────────────────────────────────────────────
  const [workspacePresets, setWorkspacePresets] = useState<WorkspacePreset[]>(() => lsLoad<WorkspacePreset[]>(WORKSPACES_KEY, []));

  const saveWorkspace = useCallback((name: string, sessions: Session[]) => {
    const preset = {
      name,
      layout,
      sessions: sessions
        .filter((s) => s.status === "running" && !s.machine)
        .map(({ name: n, model, workdir }) => ({ name: n, model, workdir })),
      activeIds: activeIds.slice(0, layout).map((id) => {
        if (id == null) return null;
        const s = sessions.find((x) => x.id === id);
        return s ? sessions.filter((x) => x.status === "running").indexOf(s) : null;
      }),
    };
    setWorkspacePresets((prev) => {
      const next = [...prev.filter((p) => p.name !== name), preset];
      lsSave(WORKSPACES_KEY, next);
      return next;
    });
    toast(`Workspace "${name}" saved`, "success");
  }, [layout, activeIds, toast]);

  const loadWorkspace = useCallback(async (preset: WorkspacePreset, createSession: (name: string, workdir: string | undefined, sessionModel: string | undefined) => Promise<void>) => {
    setLayout(preset.layout);
    for (const s of preset.sessions) {
      await createSession(s.name, s.workdir, s.model);
    }
    toast(`Workspace "${preset.name}" loaded`, "success");
  }, [setLayout, toast]);

  const deleteWorkspace = useCallback((name: string) => {
    setWorkspacePresets((prev) => {
      const next = prev.filter((p) => p.name !== name);
      lsSave(WORKSPACES_KEY, next);
      return next;
    });
  }, []);

  // ── Paging ─────────────────────────────────────────────────────────
  const gridPageCount = pageCount(activeIds as (string | null)[], layout);
  const [page, setPage] = useState(0);
  const pageStart = scrollMode ? 0 : page * layout;

  const [prevLayout, setPrevLayout] = useState(layout);
  const [prevPages, setPrevPages] = useState(gridPageCount);
  if (prevLayout !== layout) {
    setPrevLayout(layout);
    setPage((p) => Math.floor((p * prevLayout) / layout));
  }
  if (prevPages !== gridPageCount) {
    setPrevPages(gridPageCount);
    if (page > gridPageCount - 1) setPage((p) => Math.min(p, Math.max(0, gridPageCount - 1)));
  }

  const pagingRef = useRef<PagingSnapshot>({ ids: activeIds, pageStart, layout, scrollMode });
  useEffect(() => { pagingRef.current = { ids: activeIds, pageStart, layout, scrollMode }; }, [activeIds, pageStart, layout, scrollMode]);

  const jumpToRef = useRef<string | number | null>(null);
  useEffect(() => {
    const id = jumpToRef.current;
    if (id == null) return;
    jumpToRef.current = null;
    const slot = activeIds.indexOf(id);
    if (slot !== -1 && !scrollMode) setPage(pageOfSlot(slot, layout));
  }, [activeIds, layout, scrollMode]);

  return {
    savedLocations, savedLocationsRef, recentLocations, setRecentLocations,
    addLocations, removeLocation, toggleLocationBypass, getLocationBypass,
    workspacePresets, saveWorkspace, loadWorkspace, deleteWorkspace,
    page, setPage, pageStart, gridPageCount, pagingRef, jumpToRef,
  };
}