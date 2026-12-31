import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { Dispatch, ReactNode, RefObject, SetStateAction } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";
import { getModelHarness, resolveLiveModel } from "../../modelCatalog";
import { reconcileWorkers, restoredGrid } from "../../subsessions.ts";
import type { ModelGroup } from "../../types/api";
import { toRecords, type AgentApprovalRow, type CreateOptions, type MeResponse, type Session, type TerminalRecord } from "../workspace/types";
import { loadSavedSessions, notifyActivityChange, saveSessions } from "../workspace/storage";
import { isPushSupported, subscribeStudioEvents } from "../events/studioEventStream";

export interface UseSessionLifecycleArgs {
  sessions: Session[]; setSessions: Dispatch<SetStateAction<Session[]>>;
  activeIds: (string | number | null)[]; setActiveIds: Dispatch<SetStateAction<(string | number | null)[]>>;
  addLocations: (dirs: string[]) => void;
  createSession: (name: string, workdir: string | undefined, sessionModel: string | undefined, options?: CreateOptions) => Promise<unknown>;
  allocLocalId: () => number; modelGroupsRef: RefObject<ModelGroup[]>;
  toast: (message: ReactNode, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
}

export function useSessionLifecycle({ sessions, setSessions, activeIds, setActiveIds, addLocations, createSession, allocLocalId, modelGroupsRef, toast }: UseSessionLifecycleArgs) {
  const [user, setUser] = useState<MeResponse | null>(null);
  const [backendReady, setBackendReady] = useState(false);
  const [backendError, setBackendError] = useState(false);
  const [sessionsHydrated, setSessionsHydrated] = useState(false);
  const [agentApprovals, setAgentApprovals] = useState<AgentApprovalRow[]>([]);
  const [dismissedApprovals, setDismissedApprovals] = useState<Set<string>>(() => new Set());
  const prevStatesRef = useRef<Record<string, string>>({});
  const restoredRef = useRef(false);
  const notifRequested = useRef(false);
  const pollFailCount = useRef(0);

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

  const paneSlotBySession = useMemo(() => {
    const map = new Map<string | number, number>();
    activeIds.forEach((id, idx) => { if (id != null) map.set(id, idx + 1); });
    return map;
  }, [activeIds]);

  useEffect(() => {
    if (backendReady) return;
    let cancelled = false;
    let attempts = 0;
    const maxAttempts = 60;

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

  useEffect(() => {
    if (sessionsHydrated) saveSessions(sessions, activeIds);
  }, [sessions, activeIds, sessionsHydrated]);

  useEffect(() => {
    if (!backendReady || restoredRef.current) return;
    restoredRef.current = true;

    (async () => {
      const saved = loadSavedSessions();
      if (!saved.length) { await Promise.resolve(); setSessionsHydrated(true); return; }

      try {
        const res = await fetch("/api/terminals");
        if (!res.ok) throw new Error("Session restore unavailable");
        const data = await res.json();
        const backendTerminals: TerminalRecord[] = data.terminals || [];

        const claimed = new Set<string>();
        const reattached: Session[] = [];
        const toResume: Session[] = [];
        for (const s of saved) {
          if (s.machine) {
            if (s.remoteId) reattached.push({ ...s, id: allocLocalId(), terminalId: null, status: "running" });
            continue;
          }
          const available = backendTerminals.filter((t) => t.alive && !claimed.has(t.id));
          let match = available.find((t) => t.id === s.terminalId);
          if (!match && s.codex_session_id) {
            match = available.find((t) => t.harness === "codex" && t.codex_session_id === s.codex_session_id);
          }
          if (!match && s.antigravity_session_id) {
            match = available.find((t) => t.harness === "antigravity" && t.antigravity_session_id === s.antigravity_session_id);
          }
          if (!match && !s.terminalId && !s.codex_session_id && !s.antigravity_session_id) {
            const candidates = available.filter((t) => t.name === s.name &&
              t.working_dir === s.workdir && (t.harness || getModelHarness(t.model)) === s.harness);
            if (candidates.length === 1) match = candidates[0];
          }
          if (match) {
            claimed.add(match.id);
            const resolvedName = match.name_source === "cli" && match.name ? match.name : (s.name || match.name);
            reattached.push({
              id: allocLocalId(),
              name: resolvedName,
              backendName: match.name,
              terminalId: match.id,
              model: s.model || match.model || "sonnet",
              harness: match.harness || s.harness || "claude-code",
              permissionMode: s.permissionMode,
              effort: s.effort,
              fast: s.fast,
              codex_session_id: match.codex_session_id || s.codex_session_id || null,
              antigravity_session_id: match.antigravity_session_id || s.antigravity_session_id || null,
              status: "running",
              workdir: s.workdir || match.working_dir || "",
              bypassPermissions: match.bypass_permissions || false,
              activityState: match.activity_state,
              tokens: match.tokens || 0,
              cost: match.cost || 0,
              context_percent: match.context_percent ?? null,
              claude_session_id: match.claude_session_id || null,
              ...(match.parent_id ? { parentTerminalId: match.parent_id } : {}),
              ...(s.fromPhone ? { fromPhone: true } : {}),
              inGrid: s.inGrid,
              ...(typeof s.gridSlot === "number" ? { gridSlot: s.gridSlot } : {}),
            });
          } else if (s.harness === "codex") {
            if (s.codex_session_id) toResume.push(s);
            else {
              reattached.push({ ...s, id: allocLocalId(), terminalId: null, status: "error" });
              toast(`Cannot restore "${s.name}": its Codex session ID was not recorded. Saved details were preserved.`, "error");
            }
          } else if (s.harness === "antigravity" && s.antigravity_session_id) {
            toResume.push(s);
          }
        }

        if (reattached.length > 0) {
          setSessions(reattached);
          setActiveIds(restoredGrid(toRecords(reattached)));
          addLocations(reattached.filter((s) => !s.machine).map((s) => s.workdir).filter((d): d is string => !!d));
        } else {
          setSessions([]);
          setActiveIds([]);
        }
        for (const s of toResume) {
          await createSession(s.name, s.workdir, s.model, {
            harness: s.harness || "codex", resumeSessionId: s.codex_session_id || s.antigravity_session_id,
            permissionMode: s.permissionMode, effort: s.effort, fast: s.fast,
            bypassPermissions: s.bypassPermissions,
          });
        }
        setSessionsHydrated(true);
      } catch (_) {
        return;
      }
    })();
  }, [backendReady, addLocations, createSession, toast, setSessions, setActiveIds, allocLocalId]);

  useEffect(() => {
    if (sessions.length > 0 && !notifRequested.current && "Notification" in window) {
      notifRequested.current = true;
      if (Notification.permission === "default") {
        Notification.requestPermission();
      }
    }
  }, [sessions.length]);

  const applyApprovals = useCallback((approvals: AgentApprovalRow[]) => {
    setAgentApprovals((prev) => (
      prev.length === approvals.length && prev.every((a, i) => a.id === approvals[i].id) ? prev : approvals
    ));
  }, []);

  const applyTerminalSnapshot = useCallback((terminals: TerminalRecord[], approvals?: AgentApprovalRow[]) => {
    if (approvals !== undefined) applyApprovals(approvals);
    const termMap: Record<string, TerminalRecord> = {};
    for (const t of terminals) {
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
          const newAgySessionId = t.antigravity_session_id || s.antigravity_session_id || null;
          const followsRename = typeof t.name === "string" && t.name.length > 0 && t.name !== s.backendName;
          const newName = followsRename ? t.name : s.name;
          const newBackendName = followsRename ? t.name : s.backendName;
          const newModel = (typeof t.live_model === "string" && t.live_model && resolveLiveModel(t.live_model, modelGroupsRef.current)) || s.model;
          if (
            s.model === newModel &&
            s.activityState === newState &&
            s.tokens === newTokens &&
            s.cost === newCost &&
            s.context_percent === newContextPercent &&
            s.claude_session_id === newClaudeSessionId &&
            s.codex_session_id === newCodexSessionId &&
            s.antigravity_session_id === newAgySessionId &&
            s.backendName === newBackendName
          ) {
            return s;
          }
          changed = true;
          return { ...s, model: newModel, activityState: newState, tokens: newTokens, cost: newCost, context_percent: newContextPercent, claude_session_id: newClaudeSessionId, codex_session_id: newCodexSessionId, antigravity_session_id: newAgySessionId, name: newName, backendName: newBackendName };
        });

        const result = reconcileWorkers(toRecords(changed ? updated : prev), terminals as unknown as import("../../types/api").TerminalListItem[], () => allocLocalId() as unknown as string) as unknown as Session[];

        for (const s of result) {
          if (!s.terminalId) continue;
          notifyActivityChange(s.name, s.terminalId, prevStatesRef.current[s.terminalId], s.activityState);
          prevStatesRef.current[s.terminalId] = s.activityState as string;
        }

        return result;
      });
  }, [applyApprovals, allocLocalId, modelGroupsRef, setSessions]);

  useEffect(() => {
    if (!backendReady) return;
    pollFailCount.current = 0;

    if (isPushSupported()) {
      const live = new Map<string, TerminalRecord>();
      return subscribeStudioEvents({
        onSnapshot: (terminals, approvals) => { live.clear(); for (const t of terminals) live.set(t.id, t); applyTerminalSnapshot([...live.values()], approvals as unknown as AgentApprovalRow[]); },
        onTerminalUpdated: (t) => { live.set(t.id, t); applyTerminalSnapshot([...live.values()]); },
        onTerminalRemoved: (id) => { live.delete(id); applyTerminalSnapshot([...live.values()]); },
        onApprovalsUpdated: (approvals) => applyApprovals(approvals as unknown as AgentApprovalRow[]),
        onDisconnect: () => { console.warn("[cockpit] Backend unreachable — entering recovery mode"); setBackendReady(false); setSessionsHydrated(false); restoredRef.current = false; },
      });
    }

    const poll = async () => {
      try {
        const res = await fetch("/api/terminals");
        if (!res.ok) throw new Error("not ok");
        pollFailCount.current = 0;
        const data = await res.json();
        const approvals: AgentApprovalRow[] = Array.isArray(data.agent_approvals) ? data.agent_approvals : [];
        const terminals: TerminalRecord[] = Array.isArray(data.terminals) ? data.terminals : [];
        applyTerminalSnapshot(terminals, approvals);
      } catch (_) {
        pollFailCount.current++;
        if (pollFailCount.current >= 3) {
          console.warn("[cockpit] Backend unreachable — entering recovery mode");
          setBackendReady(false);
          setSessionsHydrated(false);
          restoredRef.current = false;
        }
      }
    };
    const id = setInterval(poll, 3000);
    poll();
    return () => clearInterval(id);
  }, [backendReady, applyTerminalSnapshot, applyApprovals]);

  return {
    user, backendReady, setBackendReady, backendError, setBackendError,
    sessionsHydrated, setSessionsHydrated, pendingApproval, answerAgentApproval,
    dismissAgentApproval, paneSlotBySession,
  };
}