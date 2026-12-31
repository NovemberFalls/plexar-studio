import { useCallback, useEffect, useRef, useState } from "react";
import type { Dispatch, ReactNode, RefObject, SetStateAction } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";
import { getModelProvider } from "../../components/TopBar";
import { parseLocalModelId } from "../../modelCatalog";
import { DEFAULT_SPAWN_COLS, DEFAULT_SPAWN_ROWS } from "../../utils/terminalFit";
import { pageOfSlot, reorderActiveSlots, swapSlots } from "../../utils/paneLayout";
import { peersApi, peerCreateBody, peerSessionRecord, describePeerStatus } from "../../utils/peers";
import type { PeerEntry, RemoteSessionRow } from "../../types/api";
import { RECENTS_KEY, errMessage, type CreateOptions, type Session } from "../workspace/types";
import { placeInView } from "../workspace/layoutGrid";
import { lsSave } from "../workspace/storage";
import { allocLocalId, type PagingSnapshot } from "./useSessionLocations";

export type CreateSessionFn = (
  name: string, workdir: string | undefined, sessionModel: string | undefined, options?: CreateOptions,
) => Promise<void>;
export interface UseSessionCrudArgs {
  model: string; harness: string; permissionMode: string; effort: string; fast: boolean;
  setActiveIds: Dispatch<SetStateAction<(string | number | null)[]>>;
  addLocations: (dirs: string[]) => void; setRecentLocations: Dispatch<SetStateAction<string[]>>;
  pagingRef: RefObject<PagingSnapshot>; jumpToRef: RefObject<string | number | null>;
  setPage: Dispatch<SetStateAction<number>>; peersRef: RefObject<PeerEntry[]>;
  toast: (message: ReactNode, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
}
export interface UseSessionCrudResult {
  sessions: Session[];
  setSessions: Dispatch<SetStateAction<Session[]>>;
  sessionsRef: RefObject<Session[]>;
  createSession: CreateSessionFn;
  removeSession: (localId: string | number) => Promise<void>;
  selectSession: (id: string | number) => void;
  placeSession: (sessionId: string | number, slotIndex: number, opts?: { insert?: boolean }) => void;
  swapPanes: (fromIdx: number, toIdx: number) => void;
  reorderSession: (fromId: string | number, targetId: string | number, side: "before" | "after") => void;
  forkSession: (sessionId: string | number) => void;
  renameSession: (localId: string | number, newName: string, syncClaude?: boolean) => Promise<void>;
}
const OPUS_MODELS = new Set(["opus", "claude-opus-4-6[1m]", "claude-opus-4-7", "claude-opus-4-7[1m]", "claude-opus-4-8", "claude-opus-4-8[1m]"]);

export function useSessionCrud(args: UseSessionCrudArgs): UseSessionCrudResult {
  const { model, harness, permissionMode, effort, fast, setActiveIds, addLocations, setRecentLocations, pagingRef, jumpToRef, setPage, peersRef, toast } = args;
  const [sessions, setSessions] = useState<Session[]>([]);
  const sessionsRef = useRef<Session[]>(sessions);
  useEffect(() => { sessionsRef.current = sessions; }, [sessions]);

  const createPeerSession = useCallback(async (name: string, workdir: string | undefined, sessionModel: string | undefined, options: CreateOptions) => {
    const localId = allocLocalId();
    const sessionName = name || `Session ${localId}`;
    const machineId = options.machine ?? "";
    const peer = (peersRef.current.find((p) => p.id === machineId) || { id: machineId }) as PeerEntry;
    setSessions((prev) => [...prev, {
      ...peerSessionRecord(peer, { id: null, name: sessionName, model: sessionModel, harness: options.harness, working_dir: workdir } as unknown as RemoteSessionRow, localId as unknown as string),
      status: "starting", permissionMode: options.permissionMode, effort: options.effort, bypassPermissions: !!options.bypassPermissions,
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
    setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, remoteId: remoteSession.id, status: "running", adoptedAt: Date.now() } : s)));
  }, [peersRef, setActiveIds, jumpToRef, pagingRef, toast]);

  const createSession = useCallback<CreateSessionFn>(async (name, workdir, sessionModel, options = {}) => {
    if (options.machine) return createPeerSession(name, workdir, sessionModel, options);
    const localId = allocLocalId();
    const sessionName = name || `Session ${localId}`;
    const dir = workdir || "C:\\Code";
    const useModel = sessionModel || model;
    const usePermissionMode = options.permissionMode ?? permissionMode;
    const useEffort = options.effort ?? effort;
    const useHarness = options.harness ?? harness;
    const useFast = options.fast ?? fast;
    let harnessModel = "", harnessEffort = "";
    if (useHarness === "plexar-harness") {
      try { harnessModel = localStorage.getItem("cockpit-harness-model") || ""; harnessEffort = localStorage.getItem("cockpit-harness-effort") || ""; } catch { /* noop */ }
    }
    const isPlexarHarness = useHarness === "plexar-harness";
    const isShellHarness = useHarness === "shell";
    const spawnModel = isShellHarness ? "" : isPlexarHarness ? harnessModel : useModel;
    const spawnEffort = isShellHarness ? "" : isPlexarHarness ? harnessEffort : useEffort;
    addLocations([dir]);
    setRecentLocations((prev) => { const next = [dir, ...prev.filter((l) => l !== dir)].slice(0, 5); lsSave(RECENTS_KEY, next); return next; });
    const newSession: Session = {
      id: localId, name: sessionName, terminalId: null, model: spawnModel, harness: useHarness,
      permissionMode: usePermissionMode, effort: spawnEffort, fast: useFast,
      codex_session_id: useHarness === "codex" ? options.resumeSessionId || null : null,
      antigravity_session_id: useHarness === "antigravity" ? options.resumeSessionId || null : null,
      status: "starting", workdir: dir, bypassPermissions: !!options.bypassPermissions,
    };
    setSessions((prev) => [...prev, newSession]);
    jumpToRef.current = localId;
    setActiveIds((prev) => placeInView(prev, localId, pagingRef.current.pageStart));
    try {
      const isOpus = OPUS_MODELS.has(useModel);
      const body = {
        name: sessionName, model: spawnModel, workdir: dir, cols: DEFAULT_SPAWN_COLS, rows: DEFAULT_SPAWN_ROWS,
        permissionMode: usePermissionMode, effort: spawnEffort, harness: useHarness,
        fast: !isPlexarHarness && !isShellHarness && isOpus && useFast,
        ...(!isPlexarHarness && !isShellHarness && getModelProvider(useModel) === "openrouter" ? { provider: "openrouter", providerModel: useModel } : {}),
        ...(!isPlexarHarness && !isShellHarness && getModelProvider(useModel) === "local"
          ? (() => { const p = parseLocalModelId(useModel); return p ? { provider: "local", providerModel: `${p.providerId}::${p.modelId}` } : {}; })()
          : {}),
        ...(options.continueSession ? { continue: true } : {}),
        ...(options.bypassPermissions ? { bypassPermissions: true } : {}),
        ...(options.resumeSessionId ? { resume_session_id: options.resumeSessionId } : {}),
        ...(options.forkOf ? { fork_of: options.forkOf } : {}),
      };
      const res = await fetch("/api/terminals", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
      const data = await res.json();
      if (!res.ok || data.error) {
        toast(data.error || "Failed to create session", "error");
        setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, status: "error" } : s)));
        return;
      }
      setSessions((prev) => prev.map((s) => s.id === localId ? { ...s, terminalId: data.id, status: "running", codex_session_id: data.codex_session_id || s.codex_session_id, antigravity_session_id: data.antigravity_session_id || s.antigravity_session_id } : s));
    } catch (_err) {
      toast("Failed to create session", "error");
      setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, status: "error" } : s)));
    }
  }, [model, harness, permissionMode, effort, fast, addLocations, setRecentLocations, jumpToRef, pagingRef, setActiveIds, toast, createPeerSession]);

  const removeSession = useCallback(async (localId: string | number) => {
    const session = sessions.find((s) => s.id === localId);
    if (!session) return;
    if (session.machine) {
      setSessions((prev) => prev.filter((s) => s.id !== localId));
      setActiveIds((prev) => prev.map((id) => id === localId ? null : id));
      return;
    }
    if (session.terminalId) {
      fetch(`/api/terminals/${session.terminalId}`, { method: "DELETE" }).catch(() => toast("Failed to kill session on server", "error"));
    }
    setSessions((prev) => prev.filter((s) => s.id !== localId));
    setActiveIds((prev) => prev.map((id) => id === localId ? null : id));
    const canResume = session.terminalId && (
      session.harness === "codex" ? !!session.codex_session_id
        : session.harness === "antigravity" ? !!session.antigravity_session_id
          : !!session.claude_session_id || session.status === "running"
    );
    if (!canResume) return;
    toast(`Closed "${session.name}"`, "info", 12000, {
      label: "Undo",
      onClick: () => {
        createSession(session.name, session.workdir, session.model, {
          harness: session.harness, permissionMode: session.permissionMode, effort: session.effort,
          fast: session.fast, bypassPermissions: session.bypassPermissions,
          ...(session.codex_session_id || session.antigravity_session_id || session.claude_session_id
            ? { resumeSessionId: session.codex_session_id || session.antigravity_session_id || session.claude_session_id }
            : { continueSession: true }),
        });
      },
    });
  }, [sessions, setActiveIds, toast, createSession]);

  const selectSession = useCallback((id: string | number) => {
    const at = pagingRef.current.ids.indexOf(id);
    if (at !== -1) { if (!pagingRef.current.scrollMode) setPage(pageOfSlot(at, pagingRef.current.layout)); return; }
    jumpToRef.current = id;
    setActiveIds((prev) => placeInView(prev, id, pagingRef.current.pageStart));
  }, [pagingRef, setPage, jumpToRef, setActiveIds]);

  const placeSession = useCallback((sessionId: string | number, slotIndex: number, { insert = false }: { insert?: boolean } = {}) => {
    setActiveIds((prev) => {
      const from = prev.indexOf(sessionId);
      if (from === slotIndex) return prev;
      const next = [...prev];
      if (from !== -1) {
        while (next.length <= slotIndex) next.push(null);
        const tmp = next[slotIndex]; next[slotIndex] = sessionId; next[from] = tmp;
      } else if (insert) {
        next.splice(Math.max(0, Math.min(slotIndex, next.length)), 0, sessionId);
      } else {
        while (next.length <= slotIndex) next.push(null);
        next[slotIndex] = sessionId;
      }
      return next;
    });
  }, [setActiveIds]);

  const swapPanes = useCallback((fromIdx: number, toIdx: number) => {
    setActiveIds((prev) => swapSlots(prev as (string | null)[], fromIdx, toIdx));
  }, [setActiveIds]);

  const reorderSession = useCallback((fromId: string | number, targetId: string | number, side: "before" | "after") => {
    if (fromId === targetId) return;
    setActiveIds((prev) => {
      if (prev.includes(targetId)) return reorderActiveSlots(prev, fromId, targetId, side);
      const fromIdx = prev.indexOf(fromId);
      if (fromIdx === -1) return prev;
      const lastPlaced = [...prev].reverse().find((id): id is string | number => id != null);
      if (lastPlaced == null || lastPlaced === fromId) return prev;
      return reorderActiveSlots(prev, fromId, lastPlaced, "after");
    });
    setSessions((prev) => {
      const fi = prev.findIndex((s) => s.id === fromId);
      const ti = prev.findIndex((s) => s.id === targetId);
      if (fi < 0 || ti < 0) return prev;
      const next = [...prev];
      const [moved] = next.splice(fi, 1);
      const newTi = next.findIndex((s) => s.id === targetId);
      next.splice(side === "after" ? newTi + 1 : newTi, 0, moved);
      return next;
    });
  }, [setActiveIds]);

  const forkSession = useCallback((sessionId: string | number) => {
    const session = sessions.find((s) => s.id === sessionId);
    if (!session) return;
    createSession(`${session.name} (fork)`, session.workdir, session.model,
      session.terminalId
        ? { forkOf: String(session.terminalId), bypassPermissions: session.bypassPermissions }
        : { continueSession: true, bypassPermissions: session.bypassPermissions });
  }, [sessions, createSession]);

  const renameSession = useCallback(async (localId: string | number, newName: string, syncClaude?: boolean) => {
    const session = sessions.find((s) => s.id === localId);
    if (!session?.terminalId) return;
    const prevName = session.name;
    setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, name: newName } : s)));
    const rollback = () => setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, name: prevName } : s)));
    try {
      const res = await fetch(`/api/terminals/${session.terminalId}`, {
        method: "PATCH", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: newName, sync_claude: syncClaude }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok || !data.ok) { rollback(); toast(data.error || "Rename failed", "error"); return; }
      if (syncClaude && data.claude_synced === false) toast(`Renamed to "${newName}" — Claude session sync did not go through`, "info");
      setSessions((prev) => prev.map((s) => (s.id === localId ? { ...s, backendName: newName } : s)));
    } catch (err) {
      rollback(); toast(`Rename failed: ${errMessage(err)}`, "error");
    }
  }, [sessions, toast]);

  return { sessions, setSessions, sessionsRef, createSession, removeSession, selectSession, placeSession, swapPanes, reorderSession, forkSession, renameSession };
}