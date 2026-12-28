import { useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import {
  AlertCircle,
  ArrowDown,
  ArrowUp,
  Bell,
  BellOff,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Circle,
  Image as ImageIcon,
  ListChecks,
  Loader2,
  Map as MapIcon,
  RotateCcw,
  Users,
  X,
} from "lucide-react";
import type {
  OrchRunRow,
  Session,
  SubagentRow,
  TerminalWorkflowSummary,
} from "../features/workspace/types";
import { VendorIcon, vendorOf } from "./VendorIcon";
import { cwdFolderName, stageLabel } from "../utils/orchRuns";
import {
  DEFAULT_CARD_ORDER,
  classifyAgentRole,
  computeHistoricalMedians,
  deriveAgentMood,
  estimateAgentEta,
  formatElapsed,
  isChimeEnabled,
  loadCardOrder,
  moveCardOrder,
  playStatusChime,
  resetCardOrder,
  saveCardOrder,
  setChimeEnabled,
} from "../utils/liveStatus";
import type { AgentMood, LiveCardId, RoleMeta, RunLogEntry } from "../utils/liveStatus";

export interface LiveStatusDeckProps {
  sessions?: Session[];
  focusedSession?: Session | null;
  subagentsByTerminal?: Record<string, SubagentRow[]>;
  workflowsByTerminal?: Record<string, TerminalWorkflowSummary>;
  orchRuns?: readonly OrchRunRow[];
  historyRuns?: readonly RunLogEntry[];
  compact?: boolean;
  onFocusSession?: (sessionIdOrTerminalId: string | number) => void;
}

interface PictureItem {
  path: string;
  name: string;
  workdir?: string;
  mtime_ms?: number;
  size_bytes?: number;
}

interface RoadmapStep {
  title?: string;
  name?: string;
  label?: string;
  status?: string;
  done?: boolean;
}

interface RoadmapPhase {
  id?: string;
  title?: string;
  name?: string;
  status?: string;
  hours?: [number, number] | number[];
  steps?: Array<string | RoadmapStep>;
}

interface RoadmapDoc {
  goal?: string;
  phases?: RoadmapPhase[];
}

interface RoadmapResponse {
  present?: boolean;
  workdir?: string;
  roadmap?: RoadmapDoc;
  error?: string;
}

interface LiveAgentRow {
  key: string;
  name: string;
  vendor: ReturnType<typeof vendorOf>;
  roleMeta: RoleMeta;
  mood: AgentMood;
  kind: string;
  startedAtMs: number | null;
  endedAtMs: number | null;
  doneSteps?: number;
  totalSteps?: number;
  focusTarget?: string | number | null;
  sourceLabel?: string;
}

const ORCH_STAGES = ["prompt", "build", "workers", "gate", "validate", "final", "ship"];

const MOOD_META: Record<AgentMood, { label: string; color: string; pulse?: boolean; spin?: boolean }> = {
  waiting: { label: "Needs you", color: "var(--cc-waiting)", pulse: true },
  long_tool: { label: "Deep tool", color: "var(--cc-fn)", spin: true },
  working: { label: "Working", color: "var(--cc-working)", spin: true },
  thinking: { label: "Thinking", color: "var(--cc-thinking)", pulse: true },
  celebrating: { label: "Done", color: "var(--cc-ok)" },
  error: { label: "Error", color: "var(--cc-error)" },
  idle: { label: "Idle", color: "var(--cc-muted)" },
};

function parseTs(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v)) return v > 1e12 ? v : v * 1000;
  if (typeof v === "string" && v.trim()) {
    const t = Date.parse(v);
    return Number.isFinite(t) ? t : null;
  }
  return null;
}

function sameOrder(a: readonly LiveCardId[], b: readonly LiveCardId[]): boolean {
  return a.length === b.length && a.every((v, i) => v === b[i]);
}

function hasValidHours(h: unknown): h is [number, number] {
  return Array.isArray(h) && h.length === 2 && Number.isFinite(h[0]) && Number.isFinite(h[1]);
}

const cardStyle: CSSProperties = {
  background: "var(--cc-surface)",
  border: "1px solid var(--cc-border)",
  borderRadius: 8,
  overflow: "hidden",
  display: "flex",
  flexDirection: "column",
  minWidth: 0,
};

const cardHeaderStyle: CSSProperties = {
  display: "flex",
  alignItems: "center",
  justifyContent: "space-between",
  gap: 8,
  padding: "8px 10px",
  borderBottom: "1px solid var(--cc-line)",
  fontSize: 12,
  fontWeight: 600,
  color: "var(--cc-fg)",
};

const iconBtnStyle: CSSProperties = {
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  width: 22,
  height: 22,
  borderRadius: 4,
  border: "1px solid transparent",
  background: "transparent",
  color: "var(--cc-dim)",
  cursor: "pointer",
  padding: 0,
};

export default function LiveStatusDeck({
  sessions = [],
  focusedSession = null,
  subagentsByTerminal = {},
  workflowsByTerminal = {},
  orchRuns = [],
  historyRuns = [],
  compact = false,
  onFocusSession,
}: LiveStatusDeckProps) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [cardOrder, setCardOrder] = useState<LiveCardId[]>(() => loadCardOrder());
  const [chimeOn, setChimeOn] = useState<boolean>(() => isChimeEnabled());
  const [scope, setScope] = useState<"focused" | "all">(() => (compact && focusedSession ? "focused" : "all"));
  const [pictures, setPictures] = useState<PictureItem[]>([]);
  const [picIndex, setPicIndex] = useState(0);
  const [lightboxPic, setLightboxPic] = useState<PictureItem | null>(null);
  const [roadmaps, setRoadmaps] = useState<Record<string, RoadmapResponse>>({});

  // Track first-seen active time per agent key when explicit started_at is missing.
  const [firstSeen, setFirstSeen] = useState<Record<string, number>>({});
  const prevMoodsRef = useRef<Map<string, AgentMood> | null>(null);

  useEffect(() => {
    const id = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, []);

  useEffect(() => {
    if (!lightboxPic) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setLightboxPic(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [lightboxPic]);

  const effectiveFocused = compact && scope === "focused" && focusedSession ? focusedSession : null;

  const scopedSessions = useMemo(
    () => (effectiveFocused ? [effectiveFocused] : sessions),
    [effectiveFocused, sessions],
  );

  const scopedSubagentEntries = useMemo(() => {
    const entries = Object.entries(subagentsByTerminal);
    if (!effectiveFocused?.terminalId) return effectiveFocused ? [] : entries;
    return entries.filter(([tid]) => tid === effectiveFocused.terminalId);
  }, [effectiveFocused, subagentsByTerminal]);

  const scopedWorkflowEntries = useMemo(() => {
    const entries = Object.entries(workflowsByTerminal);
    if (!effectiveFocused?.terminalId) return effectiveFocused ? [] : entries;
    return entries.filter(([tid]) => tid === effectiveFocused.terminalId);
  }, [effectiveFocused, workflowsByTerminal]);

  const scopedOrchRuns = useMemo(() => {
    if (!effectiveFocused?.terminalId) return effectiveFocused ? [] : orchRuns;
    return orchRuns.filter((r) => r.orchestrator_session_id === effectiveFocused.terminalId);
  }, [effectiveFocused, orchRuns]);

  const activeWorkdirs = useMemo(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const s of scopedSessions) {
      const wd = typeof s.workdir === "string" ? s.workdir.trim() : "";
      if (wd && !seen.has(wd)) {
        seen.add(wd);
        out.push(wd);
      }
    }
    return out;
  }, [scopedSessions]);

  const pictureWorkdir = effectiveFocused?.workdir ? effectiveFocused.workdir.trim() : "";

  useEffect(() => {
    let alive = true;
    const url = pictureWorkdir
      ? `/api/runlog/pictures?workdir=${encodeURIComponent(pictureWorkdir)}`
      : "/api/runlog/pictures";

    const load = async () => {
      if (typeof fetch !== "function") return;
      try {
        const res = await fetch(url);
        if (!res.ok) return;
        const data = (await res.json()) as { pictures?: unknown };
        if (!alive) return;
        if (Array.isArray(data?.pictures)) {
          const valid = data.pictures.filter(
            (p): p is PictureItem =>
              !!p && typeof p === "object" && typeof (p as PictureItem).path === "string" && typeof (p as PictureItem).name === "string",
          );
          setPictures(valid);
          setPicIndex((idx) => (valid.length === 0 ? 0 : Math.min(idx, valid.length - 1)));
        }
      } catch {
        // silent failure — keep existing pictures or empty note
      }
    };

    void load();
    const id = window.setInterval(() => void load(), 15_000);
    return () => {
      alive = false;
      window.clearInterval(id);
    };
  }, [pictureWorkdir]);

  const workdirsKey = activeWorkdirs.join("\n");
  useEffect(() => {
    let alive = true;
    const dirs = workdirsKey ? workdirsKey.split("\n") : [];
    if (dirs.length === 0) return;

    const loadAll = async () => {
      if (typeof fetch !== "function") return;
      const next: Record<string, RoadmapResponse> = {};
      await Promise.all(
        dirs.map(async (wd) => {
          try {
            const res = await fetch(`/api/runlog/roadmap?workdir=${encodeURIComponent(wd)}`);
            if (!res.ok) return;
            const data = (await res.json()) as RoadmapResponse;
            if (data && data.present === true && data.roadmap) {
              next[wd] = data;
            }
          } catch {
            // silent failure — hide roadmap when unavailable
          }
        }),
      );
      if (alive) setRoadmaps(next);
    };

    void loadAll();
    const id = window.setInterval(() => void loadAll(), 15_000);
    return () => {
      alive = false;
      window.clearInterval(id);
    };
  }, [workdirsKey]);

  const medians = useMemo(() => computeHistoricalMedians(historyRuns), [historyRuns]);

  const sessionNameByTerminal = useMemo(() => {
    const map = new Map<string, string>();
    for (const s of sessions) {
      if (s.terminalId) map.set(s.terminalId, s.name);
    }
    return map;
  }, [sessions]);

  const liveAgents = useMemo(() => {
    const rows: LiveAgentRow[] = [];

    const fallbackStart = (key: string, explicit: number | null, mood: AgentMood): number | null => {
      if (explicit != null) return explicit;
      if (mood === "working" || mood === "long_tool" || mood === "thinking") {
        return firstSeen[key] ?? null;
      }
      return null;
    };

    for (const s of scopedSessions) {
      const key = `session:${String(s.id)}`;
      const explicitStart = parseTs(s.started_at ?? s.startedAt ?? s.activityChangedAt);
      const explicitEnd = parseTs(s.ended_at ?? s.endedAt ?? s.completed_at);
      const preliminaryMood = deriveAgentMood({
        status: s.status,
        activityState: s.activityState,
        startedAtMs: explicitStart,
        endedAtMs: explicitEnd,
        nowMs,
      });
      if (preliminaryMood === "idle") continue;
      const startedAtMs = fallbackStart(key, explicitStart, preliminaryMood);
      const mood = deriveAgentMood({
        status: s.status,
        activityState: s.activityState,
        startedAtMs,
        endedAtMs: explicitEnd,
        nowMs,
      });
      const wf = s.terminalId ? workflowsByTerminal[s.terminalId] : undefined;
      const doneSteps = wf?.items.filter((i) => i.status === "completed").length;
      const totalSteps = wf?.items.length;

      rows.push({
        key,
        name: s.name || s.terminalId || "Session",
        vendor: vendorOf(s.harness),
        roleMeta: classifyAgentRole({ description: s.name, model: s.model, harness: s.harness }),
        mood,
        kind: s.harness || "session",
        startedAtMs,
        endedAtMs: explicitEnd,
        doneSteps,
        totalSteps,
        focusTarget: s.terminalId ?? s.id,
      });
    }

    for (const [tid, list] of scopedSubagentEntries) {
      if (!Array.isArray(list)) continue;
      for (const sub of list) {
        const key = `sub:${tid}:${sub.id}`;
        const explicitStart = parseTs(sub.started_at ?? sub.startedAt);
        const explicitEnd = parseTs(sub.ended_at ?? sub.completed_at ?? sub.updated_at ?? sub.updatedAt);
        const preliminaryMood = deriveAgentMood({
          status: sub.status,
          startedAtMs: explicitStart,
          endedAtMs: explicitEnd,
          nowMs,
        });
        if (preliminaryMood === "idle") continue;
        const startedAtMs = fallbackStart(key, explicitStart, preliminaryMood);
        const mood = deriveAgentMood({
          status: sub.status,
          startedAtMs,
          endedAtMs: explicitEnd,
          nowMs,
        });
        rows.push({
          key,
          name: sub.description || sub.agent_type || sub.id,
          vendor: vendorOf(sub.agent_type, true),
          roleMeta: classifyAgentRole({
            agentType: sub.agent_type,
            description: sub.description,
            model: sub.model,
          }),
          mood,
          kind: sub.agent_type === "codex" ? "codex_exec" : sub.agent_type?.startsWith("agy:") || sub.agent_type === "antigravity" ? "antigravity_agent" : "subagent",
          startedAtMs,
          endedAtMs: explicitEnd,
          focusTarget: tid,
          sourceLabel: sessionNameByTerminal.get(tid),
        });
      }
    }

    for (const run of scopedOrchRuns) {
      const ws = Array.isArray(run.workers) ? run.workers : [];
      for (let i = 0; i < ws.length; i++) {
        const w = ws[i] as Record<string, unknown>;
        const wid = String(w.id ?? w.worker_id ?? w.name ?? i);
        const key = `orch:${run.run_id ?? "run"}:${wid}`;
        const explicitStart = parseTs(w.started_at ?? w.dispatched_at ?? run.started_at);
        const explicitEnd = parseTs(w.ended_at ?? w.updated_at ?? w.completed_at);
        const status = typeof w.status === "string" ? w.status : "";
        const preliminaryMood = deriveAgentMood({
          status,
          startedAtMs: explicitStart,
          endedAtMs: explicitEnd,
          nowMs,
        });
        if (preliminaryMood === "idle") continue;
        const startedAtMs = fallbackStart(key, explicitStart, preliminaryMood);
        const mood = deriveAgentMood({
          status,
          startedAtMs,
          endedAtMs: explicitEnd,
          nowMs,
        });
        const desc = String(w.description ?? w.title ?? w.name ?? wid);
        const agentType = typeof w.agent_type === "string" ? w.agent_type : typeof w.lane === "string" ? w.lane : null;
        rows.push({
          key,
          name: desc,
          vendor: vendorOf(agentType ?? (typeof w.model === "string" && /codex/i.test(w.model) ? "codex" : undefined), true),
          roleMeta: classifyAgentRole({
            agentType,
            description: desc,
            model: typeof w.model === "string" ? w.model : null,
          }),
          mood,
          kind: "orch_worker",
          startedAtMs,
          endedAtMs: explicitEnd,
          focusTarget: run.orchestrator_session_id ?? null,
          sourceLabel: run.run_id ? String(run.run_id) : undefined,
        });
      }
    }

    return rows;
  }, [scopedSessions, scopedSubagentEntries, scopedOrchRuns, workflowsByTerminal, sessionNameByTerminal, firstSeen, nowMs]);

  useEffect(() => {
    const activeMissing = new Set<string>();
    const activeKeys = new Set<string>();
    for (const row of liveAgents) {
      if (row.mood === "working" || row.mood === "long_tool" || row.mood === "thinking") {
        activeKeys.add(row.key);
        if (row.startedAtMs == null) activeMissing.add(row.key);
      }
    }
    const t = window.setTimeout(() => {
      setFirstSeen((prev) => {
        let changed = false;
        const next: Record<string, number> = {};
        for (const [k, v] of Object.entries(prev)) {
          if (activeKeys.has(k)) next[k] = v;
          else changed = true;
        }
        const ts = Date.now();
        for (const k of activeMissing) {
          if (next[k] == null) {
            next[k] = ts;
            changed = true;
          }
        }
        return changed ? next : prev;
      });
    }, 0);
    return () => window.clearTimeout(t);
  }, [liveAgents]);

  // Chime on live mood transitions only (skip initial mount snapshot).
  useEffect(() => {
    const nextMap = new Map<string, AgentMood>();
    for (const row of liveAgents) nextMap.set(row.key, row.mood);

    const prev = prevMoodsRef.current;
    if (prev !== null && chimeOn) {
      let waitingHit = false;
      let doneHit = false;
      for (const [key, mood] of nextMap.entries()) {
        const oldMood = prev.get(key);
        if (mood === oldMood) continue;
        if (mood === "waiting") waitingHit = true;
        else if (mood === "celebrating" && oldMood && oldMood !== "celebrating" && oldMood !== "idle") {
          doneHit = true;
        }
      }
      if (waitingHit) playStatusChime("waiting");
      else if (doneHit) playStatusChime("done");
    }
    prevMoodsRef.current = nextMap;
  }, [liveAgents, chimeOn]);

  const toggleChime = () => {
    const next = !chimeOn;
    setChimeOn(next);
    setChimeEnabled(next);
  };

  const handleMove = (id: LiveCardId, dir: -1 | 1) => {
    const vIdx = visibleOrder.indexOf(id);
    const neighbor = vIdx >= 0 ? visibleOrder[vIdx + dir] : undefined;
    if (!neighbor) return;
    setCardOrder((prev) => {
      const a = prev.indexOf(id);
      const b = prev.indexOf(neighbor);
      if (a === -1 || b === -1) return moveCardOrder(prev, id, dir);
      const next = [...prev];
      next[a] = prev[b];
      next[b] = prev[a];
      saveCardOrder(next);
      return next;
    });
  };

  const handleResetOrder = () => {
    setCardOrder(resetCardOrder());
  };

  const roadmapEntries = activeWorkdirs
    .map((wd) => [wd, roadmaps[wd]] as const)
    .filter((entry): entry is readonly [string, RoadmapResponse] => !!entry[1] && entry[1].present === true && !!entry[1].roadmap);

  const visibleOrder = cardOrder.filter((id) => (id === "roadmap" ? roadmapEntries.length > 0 : true));

  const isCustomOrder = !sameOrder(cardOrder, DEFAULT_CARD_ORDER);

  const renderCardHeader = (id: LiveCardId, icon: ReactNode, title: string, extra?: ReactNode) => {
    const idx = visibleOrder.indexOf(id);
    return (
      <div style={cardHeaderStyle}>
        <div style={{ display: "flex", alignItems: "center", gap: 6, minWidth: 0 }}>
          {icon}
          <span style={{ whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{title}</span>
          {extra}
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: 2, flexShrink: 0 }}>
          <button
            type="button"
            aria-label={`Move ${title} up`}
            disabled={idx <= 0}
            onClick={() => handleMove(id, -1)}
            style={{ ...iconBtnStyle, opacity: idx <= 0 ? 0.3 : 1 }}
            className="hover-bg-elevated"
          >
            <ArrowUp size={12} />
          </button>
          <button
            type="button"
            aria-label={`Move ${title} down`}
            disabled={idx === -1 || idx >= visibleOrder.length - 1}
            onClick={() => handleMove(id, 1)}
            style={{ ...iconBtnStyle, opacity: idx === -1 || idx >= visibleOrder.length - 1 ? 0.3 : 1 }}
            className="hover-bg-elevated"
          >
            <ArrowDown size={12} />
          </button>
        </div>
      </div>
    );
  };

  const renderAgentsCard = () => {
    const activeCount = liveAgents.filter((a) => a.mood !== "idle").length;
    return (
      <section key="agents" data-testid="live-card-agents" style={cardStyle}>
        {renderCardHeader(
          "agents",
          <Users size={13} style={{ color: "var(--cc-accent)", flexShrink: 0 }} />,
          "Agents at work",
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <span
              style={{
                fontSize: 10,
                padding: "1px 6px",
                borderRadius: 999,
                background: activeCount > 0 ? "color-mix(in srgb, var(--cc-working) 18%, transparent)" : "var(--cc-elev)",
                color: activeCount > 0 ? "var(--cc-working)" : "var(--cc-muted)",
              }}
            >
              {activeCount}
            </span>
            <button
              type="button"
              data-testid="live-chime-toggle"
              aria-pressed={chimeOn}
              aria-label={chimeOn ? "Mute status chime" : "Enable status chime"}
              title={chimeOn ? "Chime on" : "Chime off"}
              onClick={toggleChime}
              style={{ ...iconBtnStyle, color: chimeOn ? "var(--cc-accent)" : "var(--cc-muted)" }}
              className="hover-bg-elevated"
            >
              {chimeOn ? <Bell size={12} /> : <BellOff size={12} />}
            </button>
          </div>,
        )}
        <div style={{ display: "flex", flexDirection: "column", gap: 6, padding: 8 }}>
          {liveAgents.length === 0 ? (
            <div style={{ fontSize: 11, color: "var(--cc-muted)", padding: "8px 4px" }}>
              No agents working right now.
            </div>
          ) : (
            liveAgents.map((a) => {
              const moodMeta = MOOD_META[a.mood];
              const elapsedMs = a.startedAtMs != null ? Math.max(0, (a.endedAtMs ?? nowMs) - a.startedAtMs) : 0;
              const eta =
                a.mood === "celebrating"
                  ? { remainingMs: 0, progressPct: 100, label: "done" }
                  : a.mood === "waiting"
                    ? { remainingMs: null, progressPct: null, label: "waiting on you" }
                    : a.mood === "error"
                      ? { remainingMs: null, progressPct: null, label: "failed" }
                      : estimateAgentEta({
                          kind: a.kind,
                          role: a.roleMeta.role,
                          elapsedMs,
                          doneSteps: a.doneSteps,
                          totalSteps: a.totalSteps,
                          medians,
                        });
              const clickable = !!onFocusSession && a.focusTarget != null;

              return (
                <div
                  key={a.key}
                  data-testid="live-agent-row"
                  style={{
                    display: "flex",
                    flexDirection: "column",
                    gap: 4,
                    padding: "6px 8px",
                    borderRadius: 6,
                    background: "var(--cc-bg2)",
                    border: "1px solid var(--cc-line)",
                  }}
                >
                  <div style={{ display: "flex", alignItems: "center", gap: 6, minWidth: 0 }}>
                    <VendorIcon vendor={a.vendor} size={11} />
                    {moodMeta.spin ? (
                      <Loader2
                        size={11}
                        className="state-icon-spin"
                        style={{ color: moodMeta.color, flexShrink: 0 }}
                        aria-hidden="true"
                      />
                    ) : (
                      <span
                        className={moodMeta.pulse ? "state-icon-busy" : undefined}
                        style={{
                          width: 7,
                          height: 7,
                          borderRadius: "50%",
                          background: moodMeta.color,
                          flexShrink: 0,
                        }}
                        aria-hidden="true"
                      />
                    )}
                    <span
                      style={{
                        fontSize: 9,
                        fontWeight: 600,
                        padding: "1px 5px",
                        borderRadius: 4,
                        color: a.roleMeta.color,
                        background: a.roleMeta.bg,
                        flexShrink: 0,
                      }}
                    >
                      {a.roleMeta.label}
                    </span>
                    {clickable ? (
                      <button
                        type="button"
                        onClick={() => onFocusSession?.(a.focusTarget!)}
                        style={{
                          background: "transparent",
                          border: "none",
                          padding: 0,
                          color: "var(--cc-fg)",
                          fontSize: 11,
                          textAlign: "left",
                          cursor: "pointer",
                          whiteSpace: "nowrap",
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          flex: 1,
                          minWidth: 0,
                        }}
                        title={a.name}
                      >
                        {a.name}
                      </button>
                    ) : (
                      <span
                        style={{
                          color: "var(--cc-fg)",
                          fontSize: 11,
                          whiteSpace: "nowrap",
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          flex: 1,
                          minWidth: 0,
                        }}
                        title={a.name}
                      >
                        {a.name}
                      </span>
                    )}
                    <span
                      style={{
                        fontSize: 9,
                        padding: "1px 5px",
                        borderRadius: 4,
                        color: moodMeta.color,
                        background: `color-mix(in srgb, ${moodMeta.color} 14%, transparent)`,
                        flexShrink: 0,
                      }}
                    >
                      {moodMeta.label}
                    </span>
                  </div>
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8, fontSize: 10, color: "var(--cc-dim)" }}>
                    <span style={{ whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>
                      {a.sourceLabel ? `${a.sourceLabel} · ` : ""}
                      {a.startedAtMs != null ? formatElapsed(elapsedMs) : "active"}
                    </span>
                    <span style={{ flexShrink: 0, color: "var(--cc-muted)" }}>{eta.label}</span>
                  </div>
                  {eta.progressPct !== null && (
                    <div
                      style={{
                        height: 3,
                        borderRadius: 999,
                        background: "var(--cc-elev)",
                        overflow: "hidden",
                      }}
                    >
                      <div
                        style={{
                          height: "100%",
                          width: `${eta.progressPct}%`,
                          background: moodMeta.color,
                          transition: "width 0.3s ease",
                        }}
                      />
                    </div>
                  )}
                </div>
              );
            })
          )}
        </div>
      </section>
    );
  };

  const renderStepsCard = () => {
    const hasWorkflows = scopedWorkflowEntries.some(([, wf]) => wf && wf.items.length > 0);
    const hasOrch = scopedOrchRuns.length > 0;
    return (
      <section key="steps" data-testid="live-card-steps" style={cardStyle}>
        {renderCardHeader(
          "steps",
          <ListChecks size={13} style={{ color: "var(--cc-type)", flexShrink: 0 }} />,
          "Steps & Run Progress",
        )}
        <div style={{ display: "flex", flexDirection: "column", gap: 10, padding: 8 }}>
          {!hasWorkflows && !hasOrch ? (
            <div style={{ fontSize: 11, color: "var(--cc-muted)", padding: "8px 4px" }}>
              No active steps or orch runs.
            </div>
          ) : (
            <>
              {scopedOrchRuns.map((run, idx) => {
                const currentStage = String(run.stage ?? "").toLowerCase();
                const currentIdx = ORCH_STAGES.indexOf(currentStage);
                return (
                  <div
                    key={run.run_id ?? `orch-${idx}`}
                    data-testid="live-orch-rail"
                    style={{
                      display: "flex",
                      flexDirection: "column",
                      gap: 6,
                      padding: 8,
                      borderRadius: 6,
                      background: "var(--cc-bg2)",
                      border: "1px solid var(--cc-line)",
                    }}
                  >
                    <div style={{ display: "flex", justifyContent: "space-between", fontSize: 11, color: "var(--cc-fg)" }}>
                      <span style={{ fontWeight: 600, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        {run.run_id || "Orch run"}
                      </span>
                      {currentStage && (
                        <span style={{ fontSize: 10, color: "var(--cc-accent)", flexShrink: 0 }}>
                          {stageLabel(currentStage)}
                        </span>
                      )}
                    </div>
                    <div style={{ display: "flex", flexWrap: "wrap", gap: 4, alignItems: "center" }}>
                      {ORCH_STAGES.map((stage, sIdx) => {
                        const isDone = currentIdx >= 0 && sIdx < currentIdx;
                        const isCurr = sIdx === currentIdx;
                        const color = isCurr ? "var(--cc-accent)" : isDone ? "var(--cc-ok)" : "var(--cc-muted)";
                        return (
                          <span
                            key={stage}
                            style={{
                              fontSize: 9,
                              padding: "2px 6px",
                              borderRadius: 4,
                              color,
                              border: `1px solid ${isCurr ? "var(--cc-accent)" : "var(--cc-line)"}`,
                              background: isCurr
                                ? "color-mix(in srgb, var(--cc-accent) 16%, transparent)"
                                : isDone
                                  ? "color-mix(in srgb, var(--cc-ok) 12%, transparent)"
                                  : "transparent",
                            }}
                          >
                            {stageLabel(stage)}
                          </span>
                        );
                      })}
                    </div>
                  </div>
                );
              })}

              {scopedWorkflowEntries.map(([tid, wf]) => {
                if (!wf || wf.items.length === 0) return null;
                const done = wf.items.filter((i) => i.status === "completed").length;
                const total = wf.items.length;
                return (
                  <div
                    key={tid}
                    style={{
                      display: "flex",
                      flexDirection: "column",
                      gap: 4,
                      padding: 8,
                      borderRadius: 6,
                      background: "var(--cc-bg2)",
                      border: "1px solid var(--cc-line)",
                    }}
                  >
                    <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", fontSize: 11, color: "var(--cc-fg)" }}>
                      <span style={{ fontWeight: 600, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        {sessionNameByTerminal.get(tid) || tid}
                      </span>
                      <span style={{ fontSize: 10, color: "var(--cc-dim)", flexShrink: 0 }}>
                        {done} / {total}
                      </span>
                    </div>
                    {wf.items.map((item) => {
                      const isErr = !!item.is_error;
                      const isDone = item.status === "completed";
                      const isRun = item.status === "in_progress";
                      return (
                        <div
                          key={item.tool_id}
                          style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11, color: isDone ? "var(--cc-dim)" : "var(--cc-fg)" }}
                        >
                          {isErr ? (
                            <AlertCircle size={12} style={{ color: "var(--cc-error)", flexShrink: 0 }} />
                          ) : isDone ? (
                            <CheckCircle2 size={12} style={{ color: "var(--cc-ok)", flexShrink: 0 }} />
                          ) : isRun ? (
                            <Loader2 size={12} className="state-icon-spin" style={{ color: "var(--cc-working)", flexShrink: 0 }} />
                          ) : (
                            <Circle size={12} style={{ color: "var(--cc-muted)", flexShrink: 0 }} />
                          )}
                          <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                            {item.description || item.name || item.tool_id}
                          </span>
                        </div>
                      );
                    })}
                  </div>
                );
              })}
            </>
          )}
        </div>
      </section>
    );
  };

  const renderPicturesCard = () => {
    const pic = pictures[picIndex] ?? null;
    const count = pictures.length;
    return (
      <section key="pictures" data-testid="live-card-pictures" style={cardStyle}>
        {renderCardHeader(
          "pictures",
          <ImageIcon size={13} style={{ color: "var(--cc-a-image)", flexShrink: 0 }} />,
          "Project Pictures",
          count > 0 ? (
            <span style={{ fontSize: 10, color: "var(--cc-dim)", flexShrink: 0 }}>
              {picIndex + 1} / {count}
            </span>
          ) : undefined,
        )}
        <div style={{ padding: 8, display: "flex", flexDirection: "column", gap: 6 }}>
          {!pic ? (
            <div style={{ fontSize: 11, color: "var(--cc-muted)", padding: "8px 4px" }}>
              No project pictures found yet.
            </div>
          ) : (
            <>
              <div style={{ position: "relative", background: "var(--cc-bg2)", borderRadius: 6, overflow: "hidden", border: "1px solid var(--cc-line)" }}>
                <button
                  type="button"
                  onClick={() => setLightboxPic(pic)}
                  style={{ display: "block", width: "100%", padding: 0, border: "none", background: "transparent", cursor: "zoom-in" }}
                  aria-label={`Open ${pic.name} full size`}
                >
                  <img
                    src={`/api/runlog/picture?path=${encodeURIComponent(pic.path)}`}
                    alt={pic.name}
                    style={{ display: "block", width: "100%", maxHeight: compact ? 150 : 220, objectFit: "cover" }}
                  />
                </button>
                {count > 1 && (
                  <>
                    <button
                      type="button"
                      data-testid="live-picture-prev"
                      aria-label="Previous picture"
                      onClick={() => setPicIndex((i) => (i - 1 + count) % count)}
                      style={{
                        ...iconBtnStyle,
                        position: "absolute",
                        left: 6,
                        top: "50%",
                        transform: "translateY(-50%)",
                        background: "rgba(0,0,0,0.65)",
                        color: "var(--cc-fg)",
                        border: "1px solid var(--cc-border)",
                      }}
                    >
                      <ChevronLeft size={14} />
                    </button>
                    <button
                      type="button"
                      data-testid="live-picture-next"
                      aria-label="Next picture"
                      onClick={() => setPicIndex((i) => (i + 1) % count)}
                      style={{
                        ...iconBtnStyle,
                        position: "absolute",
                        right: 6,
                        top: "50%",
                        transform: "translateY(-50%)",
                        background: "rgba(0,0,0,0.65)",
                        color: "var(--cc-fg)",
                        border: "1px solid var(--cc-border)",
                      }}
                    >
                      <ChevronRight size={14} />
                    </button>
                  </>
                )}
              </div>
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8, fontSize: 10, color: "var(--cc-dim)" }}>
                <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{pic.name}</span>
                {pic.workdir && <span style={{ color: "var(--cc-muted)", flexShrink: 0 }}>{cwdFolderName(pic.workdir)}</span>}
              </div>
            </>
          )}
        </div>
      </section>
    );
  };

  const renderRoadmapCard = () => {
    if (roadmapEntries.length === 0) return null;
    return (
      <section key="roadmap" data-testid="live-card-roadmap" style={cardStyle}>
        {renderCardHeader(
          "roadmap",
          <MapIcon size={13} style={{ color: "var(--cc-macro)", flexShrink: 0 }} />,
          "Project Roadmap",
        )}
        <div style={{ display: "flex", flexDirection: "column", gap: 10, padding: 8 }}>
          {roadmapEntries.map(([wd, resp]) => {
            const doc = resp.roadmap!;
            const phases = Array.isArray(doc.phases) ? doc.phases : [];
            let minHours = 0;
            let maxHours = 0;
            let hasHours = false;
            for (const p of phases) {
              const st = String(p.status ?? "open").toLowerCase();
              if ((st === "open" || st === "running" || st === "review") && hasValidHours(p.hours)) {
                minHours += p.hours[0];
                maxHours += p.hours[1];
                hasHours = true;
              }
            }
            return (
              <div key={wd} style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <div style={{ display: "flex", justifyContent: "space-between", alignItems: "baseline", gap: 8 }}>
                  <span style={{ fontSize: 11, fontWeight: 600, color: "var(--cc-fg)", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                    {cwdFolderName(wd)}
                  </span>
                  {hasHours && (
                    <span style={{ fontSize: 10, color: "var(--cc-dim)", flexShrink: 0 }}>
                      {minHours}–{maxHours} h ahead
                    </span>
                  )}
                </div>
                {doc.goal && (
                  <div style={{ fontSize: 11, color: "var(--cc-dim)", lineHeight: 1.4 }}>{doc.goal}</div>
                )}
                <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                  {phases.map((p, idx) => {
                    const st = String(p.status ?? "open").toLowerCase();
                    const pillColor =
                      st === "done"
                        ? "var(--cc-ok)"
                        : st === "review"
                          ? "var(--cc-waiting)"
                          : st === "running"
                            ? "var(--cc-working)"
                            : "var(--cc-muted)";
                    const pillLabel = st === "review" ? "Review" : st === "done" ? "Done" : st === "running" ? "Running" : "Open";
                    const steps = st === "running" && Array.isArray(p.steps) ? p.steps : [];
                    return (
                      <div
                        key={p.id ?? idx}
                        style={{
                          padding: "5px 7px",
                          borderRadius: 6,
                          background: "var(--cc-bg2)",
                          border: `1px solid ${st === "review" ? "color-mix(in srgb, var(--cc-waiting) 45%, var(--cc-line))" : "var(--cc-line)"}`,
                          display: "flex",
                          flexDirection: "column",
                          gap: 4,
                        }}
                      >
                        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
                          <span style={{ fontSize: 11, color: "var(--cc-fg)", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                            {p.title || p.name || `Phase ${idx + 1}`}
                          </span>
                          <span
                            title={st === "review" ? "Awaiting approval" : undefined}
                            style={{
                              fontSize: 9,
                              padding: "1px 5px",
                              borderRadius: 4,
                              color: pillColor,
                              background: `color-mix(in srgb, ${pillColor} 15%, transparent)`,
                              flexShrink: 0,
                            }}
                          >
                            {pillLabel}
                          </span>
                        </div>
                        {steps.length > 0 && (
                          <div style={{ display: "flex", flexDirection: "column", gap: 2, paddingLeft: 4 }}>
                            {steps.map((step, sIdx) => {
                              const label =
                                typeof step === "string" ? step : step.title || step.name || step.label || `Step ${sIdx + 1}`;
                              const done = typeof step === "object" && (step.done === true || step.status === "done" || step.status === "completed");
                              return (
                                <div key={sIdx} style={{ display: "flex", alignItems: "center", gap: 5, fontSize: 10, color: done ? "var(--cc-dim)" : "var(--cc-fg)" }}>
                                  {done ? (
                                    <CheckCircle2 size={10} style={{ color: "var(--cc-ok)", flexShrink: 0 }} />
                                  ) : (
                                    <Circle size={10} style={{ color: "var(--cc-muted)", flexShrink: 0 }} />
                                  )}
                                  <span>{label}</span>
                                </div>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
            );
          })}
        </div>
      </section>
    );
  };

  const renderCard = (id: LiveCardId) => {
    switch (id) {
      case "agents":
        return renderAgentsCard();
      case "steps":
        return renderStepsCard();
      case "pictures":
        return renderPicturesCard();
      case "roadmap":
        return renderRoadmapCard();
    }
  };

  return (
    <div data-testid="live-status-deck" style={{ display: "flex", flexDirection: "column", gap: 10 }}>
      {(compact || isCustomOrder) && (
        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
          {compact ? (
            <div style={{ display: "inline-flex", border: "1px solid var(--cc-border)", borderRadius: 6, overflow: "hidden", background: "var(--cc-bg2)" }}>
              {(["focused", "all"] as const).map((mode) => (
                <button
                  key={mode}
                  type="button"
                  aria-pressed={scope === mode}
                  onClick={() => setScope(mode)}
                  style={{
                    fontSize: 10,
                    padding: "3px 8px",
                    border: "none",
                    cursor: "pointer",
                    background: scope === mode ? "var(--cc-elev)" : "transparent",
                    color: scope === mode ? "var(--cc-fg)" : "var(--cc-dim)",
                  }}
                >
                  {mode === "focused" ? "Focused" : "All"}
                </button>
              ))}
            </div>
          ) : (
            <div />
          )}
          {isCustomOrder && (
            <button
              type="button"
              onClick={handleResetOrder}
              style={{
                display: "inline-flex",
                alignItems: "center",
                gap: 4,
                fontSize: 10,
                padding: "3px 7px",
                borderRadius: 5,
                border: "1px solid var(--cc-border)",
                background: "var(--cc-bg2)",
                color: "var(--cc-dim)",
                cursor: "pointer",
              }}
            >
              <RotateCcw size={10} />
              Reset order
            </button>
          )}
        </div>
      )}

      <div
        style={{
          display: "grid",
          gridTemplateColumns: compact ? "minmax(0, 1fr)" : "repeat(auto-fit, minmax(300px, 1fr))",
          gap: 10,
          alignItems: "start",
        }}
      >
        {visibleOrder.map(renderCard)}
      </div>

      {lightboxPic && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label={lightboxPic.name}
          onClick={() => setLightboxPic(null)}
          style={{
            position: "fixed",
            inset: 0,
            zIndex: 1000,
            background: "rgba(0, 0, 0, 0.85)",
            display: "flex",
            flexDirection: "column",
            alignItems: "center",
            justifyContent: "center",
            padding: 24,
            gap: 10,
          }}
        >
          <button
            type="button"
            aria-label="Close picture"
            onClick={() => setLightboxPic(null)}
            style={{
              position: "absolute",
              top: 16,
              right: 16,
              ...iconBtnStyle,
              width: 32,
              height: 32,
              background: "var(--cc-surface)",
              color: "var(--cc-fg)",
              border: "1px solid var(--cc-border)",
            }}
          >
            <X size={16} />
          </button>
          <img
            src={`/api/runlog/picture?path=${encodeURIComponent(lightboxPic.path)}`}
            alt={lightboxPic.name}
            onClick={(e) => e.stopPropagation()}
            style={{ maxWidth: "92vw", maxHeight: "82vh", objectFit: "contain", borderRadius: 6, border: "1px solid var(--cc-border)" }}
          />
          <div style={{ fontSize: 12, color: "var(--cc-fg)" }}>
            {lightboxPic.name}
            {lightboxPic.workdir ? ` · ${cwdFolderName(lightboxPic.workdir)}` : ""}
          </div>
        </div>
      )}
    </div>
  );
}
