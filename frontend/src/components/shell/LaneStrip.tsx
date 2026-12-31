/* eslint-disable react-refresh/only-export-components -- formatDuration is
   re-exported here so it stays unit-testable in isolation (see CLAUDE.md
   conventions for pure helpers alongside components). */
import { ExternalLink, ChevronDown, Cpu } from "lucide-react";
import { useState, type CSSProperties, type DragEvent } from "react";
import { groupWorkers } from "../../subsessions";
import type { SessionRecord } from "../../types/api";

export interface LaneSession {
  id: string | number;
  name?: string;
  terminalId?: string | null;
  status?: string;
  activityState?: string;
  [extra: string]: unknown;
}

/** Map a session's activity state/status to a --cc-* state color token.
 * Mirrors the STATE_COLOR semantics already established in Sidebar.jsx /
 * TopBar.jsx — do not recompute lane numbers here, they arrive as props. */
const STATE_COLOR: Record<string, string> = {
  busy: "var(--cc-working)",
  working: "var(--cc-working)",
  thinking: "var(--cc-thinking)",
  waiting: "var(--cc-waiting)",
  idle: "var(--cc-idle)",
  running: "var(--cc-idle)",
  error: "var(--cc-error)",
  starting: "var(--cc-muted)",
  history: "var(--cc-muted)",
};
function getStateColor(status: string | undefined): string {
  return (status ? STATE_COLOR[status] : undefined) || STATE_COLOR.idle;
}

/** Pure formatter: 130 -> "2m10s", 45 -> "45s", null/NaN -> "-". */
export function formatDuration(seconds: unknown): string {
  if (typeof seconds !== "number" || !isFinite(seconds) || seconds < 0) return "—";
  const s = Math.round(seconds);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return rem > 0 ? `${m}m${rem}s` : `${m}m`;
}

export function sortLaneSessions<T extends LaneSession>(
  list: readonly T[],
  paneSlotById?: Map<string | number, number> | null,
): T[] {
  if (!paneSlotById || typeof paneSlotById.get !== "function") return [...list];
  return [...list].sort((a, b) => {
    const sa = paneSlotById.get(a.id);
    const sb = paneSlotById.get(b.id);
    if (sa != null && sb != null) return sa - sb;
    if (sa != null) return -1;
    if (sb != null) return 1;
    return 0;
  });
}

function dropSide(e: DragEvent<HTMLDivElement>): "before" | "after" {
  const rect = e.currentTarget.getBoundingClientRect();
  return rect.width > 0 && e.clientX >= rect.left + rect.width / 2 ? "after" : "before";
}

interface SessionChipProps {
  session: LaneSession;
  isFocused: boolean;
  paneSlot?: number | null;
  isPoppedOut: boolean;
  isDragging?: boolean;
  dropSideHint?: "before" | "after" | null;
  onSelectSession?: (id: string | number) => void;
  onChipDragStart?: (e: DragEvent<HTMLDivElement>, id: string | number) => void;
  onChipDragEnd?: () => void;
  onChipDragOver?: (e: DragEvent<HTMLDivElement>, id: string | number) => void;
  onChipDragLeave?: (e: DragEvent<HTMLDivElement>, id: string | number) => void;
  onChipDrop?: (e: DragEvent<HTMLDivElement>, id: string | number) => void;
}

function SessionChip({
  session, isFocused, paneSlot, isPoppedOut, isDragging = false, dropSideHint = null,
  onSelectSession, onChipDragStart, onChipDragEnd, onChipDragOver, onChipDragLeave, onChipDrop,
}: SessionChipProps) {
  // Mirror App.jsx's pane-grid derivation so the strip and the panes cannot
  // disagree: session.status only ever holds running/starting/exited — real
  // activity (busy/thinking/waiting/idle) lives on session.activityState.
  const actState = session?.activityState || (session?.status === "running" ? "idle" : session?.status);
  const color = getStateColor(actState);
  const needsAttention = actState === "waiting";

  const style: CSSProperties = {
    display: "flex",
    alignItems: "center",
    gap: 6,
    height: 26,
    borderRadius: 8,
    padding: "0 10px",
    fontSize: 11,
    whiteSpace: "nowrap",
    minWidth: 0,
    overflow: "hidden",
    flexShrink: 1,
    cursor: "pointer",
    background: "var(--cc-surface)",
    border: "1px solid var(--cc-border)",
    color: "var(--cc-fg)",
  };

  if (isFocused) {
    style.background = "color-mix(in srgb, var(--cc-accent) 12%, transparent)";
    style.border = "1px solid color-mix(in srgb, var(--cc-accent) 40%, transparent)";
  } else if (needsAttention) {
    style.background = "color-mix(in srgb, var(--cc-waiting) 12%, transparent)";
    style.border = "1px solid color-mix(in srgb, var(--cc-waiting) 40%, transparent)";
  }
  if (isDragging) style.opacity = 0.45;
  if (dropSideHint === "before") style.boxShadow = "-2px 0 0 0 var(--cc-accent)";
  else if (dropSideHint === "after") style.boxShadow = "2px 0 0 0 var(--cc-accent)";

  return (
    <div
      role="button"
      tabIndex={0}
      draggable
      onDragStart={(e) => onChipDragStart?.(e, session.id)}
      onDragEnd={() => onChipDragEnd?.()}
      onDragOver={(e) => onChipDragOver?.(e, session.id)}
      onDragLeave={(e) => onChipDragLeave?.(e, session.id)}
      onDrop={(e) => onChipDrop?.(e, session.id)}
      onClick={() => onSelectSession?.(session.id)}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") onSelectSession?.(session.id);
      }}
      className="hover-bg-elevated transition-colors"
      style={style}
      title={session?.name || String(session?.id)}
      aria-label={`Select session ${session?.name || session?.id}`}
    >
      <span
        style={{
          width: 6,
          height: 6,
          borderRadius: 999,
          flexShrink: 0,
          background: color,
        }}
      />
      <span style={{ overflow: "hidden", textOverflow: "ellipsis", minWidth: 0 }}>
        {session?.name || session?.id}
      </span>
      {needsAttention && (
        <span
          style={{
            flexShrink: 0,
            fontSize: 10,
            fontWeight: 500,
            color: "var(--cc-waiting)",
          }}
        >
          Needs you
        </span>
      )}
      {isPoppedOut ? (
        <span
          style={{
            flexShrink: 0,
            display: "flex",
            alignItems: "center",
            gap: 3,
            opacity: 0.6,
            fontSize: 9,
          }}
        >
          <ExternalLink size={9} />
          popped out
        </span>
      ) : (
        paneSlot != null && (
          <span
            style={{
              flexShrink: 0,
              fontSize: 9,
              minWidth: 13,
              height: 13,
              padding: "0 3px",
              borderRadius: 4,
              display: "flex",
              alignItems: "center",
              justifyContent: "center",
              background: "var(--cc-elev)",
              color: "var(--cc-muted)",
            }}
          >
            {paneSlot}
          </span>
        )
      )}
    </div>
  );
}

function NewChip({ onNew }: { onNew?: () => void }) {
  return (
    <button
      onClick={onNew}
      className="hover-bg-elevated transition-colors"
      style={{
        display: "flex",
        alignItems: "center",
        height: 26,
        borderRadius: 8,
        padding: "0 10px",
        fontSize: 11,
        flexShrink: 0,
        background: "transparent",
        border: "1px dashed var(--cc-border)",
        color: "var(--cc-dim)",
      }}
      title="Start a new session"
      aria-label="Start a new session"
    >
      + New
    </button>
  );
}

/* THE SHADOW NOTE IS GONE (T11, 2026-08-04).
 *
 * It rendered "queueing off · shadow" instead of the live meter, because a
 * shadow broker reports 0 in flight / 0 queued and that is indistinguishable
 * from a healthy idle lane. S10's ruling was that BOTH states must be visible
 * and must not look alike -- showing the meter was one lie ("nothing is
 * waiting"), and omitting the strip entirely was the other ("this build has no
 * queueing").
 *
 * That ruling is not overturned; its premise is. There is no broker and no
 * queue, so "queueing exists and is switched off" is no longer a state this
 * build can be in -- the honest reading of the strip's absence of a shadow
 * note is now simply TRUE. What remains is the in-engine readout, which counts
 * vLLM's own running/waiting sequences and was never a broker fact.
 */

/** The live lane readout.
 *
 *  SPILL WAS REMOVED 2026-08-03 and this component lost three controls with
 *  it: the fill bar (it was the fraction of the way to a spill trigger), the
 *  spill on/off switch, and the "spill 30s" label. There is no threshold left,
 *  so there is nothing to be a fraction of -- a bar drawn against no trigger
 *  would be decoration pretending to be a measurement, and this strip exists
 *  to refuse exactly that.
 *
 *  What remains is what was always measured rather than compared: how many
 *  requests are in flight, how many are queued behind them, and how long the
 *  lane is expected to take to drain. */
export interface LaneData {
  inFlight?: number | null;
  queued?: number | null;
  predictedWaitSeconds?: number | null;
  estimatedClearSeconds?: number | null;
}

function LaneMeter({ lane, onOpenLaneDetails }: { lane?: LaneData | null; onOpenLaneDetails?: () => void }) {
  if (!lane) return null;

  const inFlight = Number.isFinite(lane.inFlight) ? (lane.inFlight as number) : 0;
  const queued = Number.isFinite(lane.queued) ? (lane.queued as number) : 0;
  const predictedWait = Number.isFinite(lane.predictedWaitSeconds) ? (lane.predictedWaitSeconds as number) : null;
  const clear = Number.isFinite(lane.estimatedClearSeconds) ? (lane.estimatedClearSeconds as number) : null;

  const sentence = `${inFlight} in flight, ${queued} queued. Predicted wait ${formatDuration(
    predictedWait
  )}. Estimated clear in ${formatDuration(clear)}.`;

  return (
    <div
      data-testid="lane-meter"
      style={{
        display: "flex",
        alignItems: "center",
        gap: 6,
        height: 28,
        borderRadius: 8,
        padding: "0 8px",
        flexShrink: 0,
        border: "1px solid color-mix(in srgb, var(--cc-waiting) 45%, transparent)",
        background: "color-mix(in srgb, var(--cc-waiting) 8%, transparent)",
      }}
      title={sentence}
      aria-label={sentence}
    >
      <Cpu size={12} style={{ color: "var(--cc-waiting)", flexShrink: 0 }} />
      <span style={{ fontSize: 11, fontWeight: 500, whiteSpace: "nowrap", color: "var(--cc-fg)" }}>
        {inFlight}
        <span style={{ color: "var(--cc-muted)" }}>{"▸"}</span>
        {queued}
      </span>
      <span style={{ fontSize: 10, whiteSpace: "nowrap", color: "var(--cc-dim)" }}>
        ~{formatDuration(clear)}
      </span>
      <button
        onClick={onOpenLaneDetails}
        className="hover-bg-elevated transition-colors"
        style={{ display: "flex", flexShrink: 0, color: "var(--cc-muted)", background: "transparent", border: "none", padding: 2 }}
        title="Open the lane in Engine"
        aria-label="Open the lane in Engine"
      >
        <ChevronDown size={12} />
      </button>
    </div>
  );
}

interface LaneStripProps {
  sessions?: LaneSession[] | null;
  paneSlotById?: Map<string | number, number> | null;
  focusedSessionId?: string | number | null;
  poppedOutIds?: Set<string | null | undefined> | null;
  onSelectSession?: (id: string | number) => void;
  onNew?: () => void;
  onChipDragStart?: (e: DragEvent<HTMLDivElement>, id: string | number) => void;
  onReorderSession?: (fromId: string | number, targetId: string | number, side: "before" | "after") => void;
  lane?: LaneData | null;
  onOpenLaneDetails?: () => void;
  showAgents?: boolean;
  onToggleAgents?: () => void;
}

export default function LaneStrip({
  sessions,
  paneSlotById,
  focusedSessionId,
  poppedOutIds,
  onSelectSession,
  onNew,
  onChipDragStart,
  onReorderSession,
  lane,
  onOpenLaneDetails,
  showAgents = true,
  onToggleAgents,
}: LaneStripProps) {
  const [dragId, setDragId] = useState<string | number | null>(null);
  const [overState, setOverState] = useState<{ id: string | number; side: "before" | "after" } | null>(null);
  const all = Array.isArray(sessions) ? sessions : [];
  const { top } = groupWorkers(all as unknown as SessionRecord[]);
  const agentCount = all.length - top.length;
  const rawList = showAgents ? all : (top as unknown as LaneSession[]);
  const hasSlot = paneSlotById && typeof paneSlotById.get === "function";
  const hasPoppedOut = poppedOutIds && typeof poppedOutIds.has === "function";
  const list = sortLaneSessions(rawList, hasSlot ? paneSlotById : null);

  const handleDragStart = (e: DragEvent<HTMLDivElement>, id: string | number) => {
    setDragId(id);
    onChipDragStart?.(e, id);
  };
  const handleDragEnd = () => {
    setDragId(null);
    setOverState(null);
  };
  const handleDragOver = (e: DragEvent<HTMLDivElement>, targetId: string | number) => {
    if (!onReorderSession || dragId === targetId) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = "move";
    const side = dropSide(e);
    if (overState?.id !== targetId || overState.side !== side) setOverState({ id: targetId, side });
  };
  const handleDragLeave = (e: DragEvent<HTMLDivElement>, targetId: string | number) => {
    if (overState?.id === targetId && !e.currentTarget.contains(e.relatedTarget as Node | null)) setOverState(null);
  };
  const handleDrop = (e: DragEvent<HTMLDivElement>, targetId: string | number) => {
    if (!onReorderSession) return;
    e.preventDefault();
    e.stopPropagation();
    const raw = e.dataTransfer?.getData?.("text/plain") || "";
    const parsedId = raw.startsWith("session:") ? all.find((s) => String(s.id) === raw.slice(8))?.id ?? null : null;
    const sourceId = dragId ?? parsedId;
    const rect = e.currentTarget.getBoundingClientRect();
    const side = rect.width > 0 ? dropSide(e) : (overState?.id === targetId ? overState.side : "before");
    setDragId(null);
    setOverState(null);
    if (sourceId != null && sourceId !== targetId) onReorderSession(sourceId, targetId, side);
  };

  return (
    <div
      style={{
        display: "flex",
        alignItems: "center",
        height: 40,
        padding: "0 12px",
        gap: 8,
      }}
    >
      {/* Scroll wrapper: sized by the outer strip (flex:1, minWidth:0) but
          scrolls its own content horizontally rather than shrinking chips
          into illegibility. The inner row is width:max-content so it sizes
          to the chips' natural widths — flexShrink on the chips only ever
          matters if a chip itself needs to truncate a long name, never as a
          side effect of the row running out of room. */}
      <div style={{ flex: 1, minWidth: 0, overflowX: "auto", overflowY: "hidden" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 8, width: "max-content" }}>
          {list.map((session) => (
            <SessionChip
              key={session.id}
              session={session}
              isFocused={session.id === focusedSessionId}
              paneSlot={hasSlot ? (paneSlotById as Map<string | number, number>).get(session.id) : null}
              isPoppedOut={hasPoppedOut ? (poppedOutIds as Set<string | null | undefined>).has(session.terminalId) : false}
              isDragging={dragId === session.id}
              dropSideHint={overState?.id === session.id && dragId !== session.id ? overState.side : null}
              onSelectSession={onSelectSession}
              onChipDragStart={handleDragStart}
              onChipDragEnd={handleDragEnd}
              onChipDragOver={handleDragOver}
              onChipDragLeave={handleDragLeave}
              onChipDrop={handleDrop}
            />
          ))}
          <NewChip onNew={onNew} />
        </div>
      </div>
      {agentCount > 0 && (
        <button
          onClick={onToggleAgents}
          className="hover-bg-elevated transition-colors"
          style={{
            display: "flex",
            alignItems: "center",
            height: 26,
            borderRadius: 8,
            padding: "0 10px",
            fontSize: 11,
            flexShrink: 0,
            background: "transparent",
            border: "1px solid var(--cc-border)",
            color: showAgents ? "var(--cc-accent)" : "var(--cc-dim)",
          }}
          title={showAgents ? "Hide agents" : "Show agents"}
          aria-label="Show agents"
          aria-pressed={showAgents}
        >
          Agents {agentCount}
        </button>
      )}
      <LaneMeter lane={lane} onOpenLaneDetails={onOpenLaneDetails} />
    </div>
  );
}
