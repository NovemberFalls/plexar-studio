import { useEffect, useMemo, useRef, useState } from "react";
import type { Dispatch, ReactNode, RefObject, SetStateAction } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";
import { orchEventToast, nextOrchCursor } from "../../utils/orchEvents";
import { normalizeWorkdir } from "./layoutGrid";
import type { DailyUsageSummary, FrameworkSummary, GitStatusResponse, LocalProviderHealth, LocalProviderMetrics, SavedLocation, SelectedProviderInfo, Session, SubagentRow, SystemStats, TerminalUsageSummary, TerminalWorkflowItem, TerminalWorkflowSummary } from "./types";
import { isPushSupported, subscribeStudioEvents } from "../events/studioEventStream";

async function fetchWithTimeout(url: string, parentSignal: AbortSignal, timeoutMs = 8000): Promise<Response> {
  const controller = new AbortController();
  const onParentAbort = () => controller.abort();
  if (parentSignal.aborted) controller.abort();
  else parentSignal.addEventListener("abort", onParentAbort, { once: true });
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, { signal: controller.signal });
  } finally {
    clearTimeout(timer);
    parentSignal.removeEventListener("abort", onParentAbort);
  }
}

export function useSystemStatsPoller(backendReady: boolean): SystemStats | null {
  const [systemStats, setSystemStats] = useState<SystemStats | null>(null);
  useEffect(() => {
    if (!backendReady) return;
    if (isPushSupported()) {
      return subscribeStudioEvents({ onSystemStats: setSystemStats });
    }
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
  return systemStats;
}

export function useSubagentsPoller(backendReady: boolean): Record<string, SubagentRow[]> {
  const [subagentsByTerminal, setSubagentsByTerminal] = useState<Record<string, SubagentRow[]>>({});
  useEffect(() => {
    if (!backendReady) return undefined;
    if (isPushSupported()) {
      return subscribeStudioEvents({
        onSubagents: (s) => {
          const map = s && typeof s === "object" && !Array.isArray(s) ? (s as unknown as Record<string, SubagentRow[]>) : {};
          setSubagentsByTerminal(map);
        },
      });
    }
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
  return subagentsByTerminal;
}

export function useGitStatusesPoller(backendReady: boolean, sessionsRef: RefObject<Session[]>, savedLocationsRef: RefObject<SavedLocation[]>): Record<string, GitStatusResponse> {
  const [gitStatuses, setGitStatuses] = useState<Record<string, GitStatusResponse>>({});
  useEffect(() => {
    if (!backendReady) return;
    const fetchGit = async () => {
      const dirs = new Set([
        ...sessionsRef.current.filter((s) => !s.machine).map((s) => s.workdir).filter(Boolean),
        ...savedLocationsRef.current.map((l) => l.path),
      ]);
      if (dirs.size === 0) return;
      const results: Record<string, GitStatusResponse> = {};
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
  }, [backendReady, sessionsRef, savedLocationsRef]);
  return gitStatuses;
}

export function useWorkflowsPoller(backendReady: boolean, sessionsRef: RefObject<Session[]>): Record<string, TerminalWorkflowSummary> {
  const [workflowsByTerminal, setWorkflowsByTerminal] = useState<Record<string, TerminalWorkflowSummary>>({});
  useEffect(() => {
    if (!backendReady) return;
    const controller = new AbortController();
    const { signal } = controller;
    let inFlight = false;

    const fetchWorkflows = async () => {
      if (inFlight) return;
      inFlight = true;
      try {
        const activeSessions = sessionsRef.current.filter((s) => s.terminalId);
        await Promise.all(
          activeSessions.map(async (s) => {
            try {
              const res = await fetchWithTimeout(`/api/terminals/${s.terminalId}/workflows`, signal, 8000);
              if (!res.ok) return;
              const data = await res.json();
              const items: TerminalWorkflowItem[] = data.workflows || [];
              const inProgressCount = items.filter((w) => w.status === "in_progress").length;
              setWorkflowsByTerminal((prev) => {
                const next = { ...prev, [s.terminalId as string]: { count: items.length, inProgressCount, items } };
                return next;
              });
            } catch (_) {
              // silently swallow — workflow polling is best-effort
            }
          })
        );
      } finally {
        inFlight = false;
      }
    };

    fetchWorkflows();
    const id = setInterval(fetchWorkflows, 3000);
    return () => {
      clearInterval(id);
      controller.abort();
    };
  }, [backendReady, sessionsRef]);
  return workflowsByTerminal;
}

export function useUsagePoller(backendReady: boolean, sessionsRef: RefObject<Session[]>): { usageByTerminal: Record<string, TerminalUsageSummary>; dailyUsage: DailyUsageSummary | null } {
  const [usageByTerminal, setUsageByTerminal] = useState<Record<string, TerminalUsageSummary>>({});
  const [dailyUsage, setDailyUsage] = useState<DailyUsageSummary | null>(null);
  const usageSamplesRef = useRef<Record<string, { output_tokens: number; t: number }>>({});
  useEffect(() => {
    if (!backendReady) return;
    const controller = new AbortController();
    const { signal } = controller;
    let inFlight = false;

    const fetchUsage = async () => {
      if (inFlight) return;
      inFlight = true;
      try {
        const activeSessions = sessionsRef.current.filter((s) => s.terminalId);
        await Promise.all(
          activeSessions.map(async (s) => {
            try {
              const res = await fetchWithTimeout(`/api/terminals/${s.terminalId}/usage`, signal, 8000);
              if (!res.ok) return;
              const data = (await res.json()) as TerminalUsageSummary;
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
          const res = await fetchWithTimeout("/api/usage/daily", signal, 8000);
          if (res.ok) {
            const data = await res.json();
            setDailyUsage(data);
          }
        } catch (_) {
          // silently swallow — daily usage polling is best-effort
        }
      } finally {
        inFlight = false;
      }
    };

    fetchUsage();
    const id = setInterval(fetchUsage, 3000);
    return () => {
      clearInterval(id);
      controller.abort();
    };
  }, [backendReady, sessionsRef]);
  return { usageByTerminal, dailyUsage };
}

export interface UseFrameworkBadgesPollerArgs {
  toast: (message: ReactNode, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
  sessions: Session[];
  setActiveSection: Dispatch<SetStateAction<string>>;
  setTasksForcedBucket: Dispatch<SetStateAction<string | null>>;
  setTasksForcedRun: Dispatch<SetStateAction<string | null>>;
}

export function useFrameworkBadgesPoller(args: UseFrameworkBadgesPollerArgs) {
  const { toast, sessions, setActiveSection, setTasksForcedBucket, setTasksForcedRun } = args;
  const [frameworkSummary, setFrameworkSummary] = useState<FrameworkSummary | null>(null);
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

  const [attentionCount, setAttentionCount] = useState(0);
  useEffect(() => {
    if (isPushSupported()) {
      return subscribeStudioEvents({ onAttentionChanged: setAttentionCount });
    }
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

  const tasksBadge = useMemo(() => {
    if (!frameworkSummary?.up) return null;
    const pending = frameworkSummary.pending_approvals ?? 0;
    return pending > 0 ? pending : null;
  }, [frameworkSummary]);

  const frameworkEventsCursorRef = useRef<string | null>(null);
  const frameworkEventsSeededRef = useRef(false);
  const [taskDoneTerminalIds, setTaskDoneTerminalIds] = useState<Set<string | null>>(() => new Set());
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
            if (ev?.session_id) {
              const match = sessions.find((s) => s.terminalId === ev.session_id);
              if (match?.terminalId) {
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
  }, [toast, sessions, setActiveSection, setTasksForcedBucket]);

  const orchCursorRef = useRef<number | null>(null);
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
          if (owner?.terminalId) {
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
  }, [toast, sessions, setActiveSection, setTasksForcedRun]);

  return { frameworkSummary, attentionCount, taskDoneTerminalIds, setTaskDoneTerminalIds, tasksBadge };
}

export interface UseLocalProviderStatusPollerArgs {
  backendReady: boolean;
  localEnabled: boolean;
  selectedProvider: SelectedProviderInfo | Record<string, any> | null;
  metricsWindow: string;
}

export function useLocalProviderStatusPoller(args: UseLocalProviderStatusPollerArgs): { localStatus: LocalProviderHealth | null; localMetrics: LocalProviderMetrics | null } {
  const { backendReady, localEnabled, selectedProvider, metricsWindow } = args;
  const [localStatus, setLocalStatus] = useState<LocalProviderHealth | null>(null);
  const [localMetrics, setLocalMetrics] = useState<LocalProviderMetrics | null>(null);
  const active = Boolean(backendReady && localEnabled && selectedProvider);
  const caps: string[] = selectedProvider?.capabilities || [];
  const hasHealth = active && caps.includes("health");
  const hasMetrics = active && caps.includes("metrics");

  useEffect(() => {
    if (!hasHealth || !selectedProvider) return;
    const providerId = selectedProvider.id;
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
  }, [hasHealth, selectedProvider]);

  useEffect(() => {
    if (!hasMetrics || !selectedProvider) return;
    const providerId = selectedProvider.id;
    const controller = new AbortController();
    const { signal } = controller;

    const fetchMetrics = async () => {
      try {
        const res = await fetch(`/api/local/${encodeURIComponent(providerId)}/metrics?window=${encodeURIComponent(metricsWindow)}`, { signal });
        setLocalMetrics(res.ok ? await res.json() : { reachable: false });
      } catch (_) {
        // swallow — best-effort
      }
    };

    fetchMetrics();
    const slowId = setInterval(fetchMetrics, 10000);
    return () => {
      clearInterval(slowId);
      controller.abort();
    };
  }, [hasMetrics, selectedProvider, metricsWindow]);

  return {
    localStatus: hasHealth ? localStatus : null,
    localMetrics: hasMetrics ? localMetrics : null,
  };
}