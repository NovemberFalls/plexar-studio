/** Persistent agent run log & live status deck: live agents, steps, pictures, roadmap, searchable run history, details, retention. */
import { useCallback, useEffect, useMemo, useState } from "react";
import type { CSSProperties } from "react";
import { X } from "lucide-react";
import type {
  OrchRunRow,
  Session,
  SubagentRow,
  TerminalWorkflowSummary,
} from "../features/workspace/types";
import LiveStatusDeck from "./LiveStatusDeck";
import { VendorIcon, vendorOf } from "./VendorIcon";
import { classifyAgentRole, formatElapsed } from "../utils/liveStatus";
import type { RunLogEntry } from "../utils/liveStatus";

export interface RunLogViewProps {
  sessions?: Session[];
  focusedSession?: Session | null;
  subagentsByTerminal?: Record<string, SubagentRow[]>;
  workflowsByTerminal?: Record<string, TerminalWorkflowSummary>;
  orchRuns?: readonly OrchRunRow[] | readonly unknown[];
  onFocusSession?: (sessionIdOrTerminalId: string | number) => void;
}

const KIND_FILTERS: Array<{ value: string; label: string }> = [
  { value: "", label: "All" },
  { value: "claude_agent", label: "Claude" },
  { value: "antigravity_agent", label: "Antigravity" },
  { value: "codex_exec", label: "Codex" },
  { value: "qwen_local", label: "Qwen / Orch" },
];

function vendorForKind(kind: string): ReturnType<typeof vendorOf> {
  if (kind === "claude_agent") return vendorOf("claude-code", true);
  if (kind === "antigravity_agent") return vendorOf("antigravity", true);
  if (kind === "codex_exec") return vendorOf("codex", true);
  if (kind === "qwen_local") return vendorOf("qwen", true);
  return vendorOf(kind, true);
}

function durationMsOf(r: Pick<RunLogEntry, "started" | "ended">): number | null {
  if (!r.started || !r.ended) return null;
  const s = Date.parse(r.started);
  const e = Date.parse(r.ended);
  const d = e - s;
  return Number.isFinite(d) && d >= 0 ? d : null;
}

function statusColors(status?: string | null): { color: string; label: string } {
  const s = (status ?? "").toLowerCase();
  if (s === "done" || s === "completed") return { color: "var(--cc-ok)", label: status || "done" };
  if (s === "error" || s === "failed") return { color: "var(--cc-error)", label: status || "error" };
  if (s === "stopped") return { color: "var(--cc-waiting)", label: status || "stopped" };
  return { color: "var(--cc-dim)", label: status || "unknown" };
}

const cellStyle: CSSProperties = {
  padding: "7px 8px",
  textAlign: "left",
  borderBottom: "1px solid var(--cc-line)",
  verticalAlign: "middle",
};

const headerCellStyle: CSSProperties = {
  ...cellStyle,
  fontSize: 10,
  fontWeight: 600,
  color: "var(--cc-muted)",
  textTransform: "uppercase",
  letterSpacing: "0.04em",
  borderBottom: "1px solid var(--cc-border)",
};

export default function RunLogView({
  sessions = [],
  focusedSession = null,
  subagentsByTerminal = {},
  workflowsByTerminal = {},
  orchRuns = [],
  onFocusSession,
}: RunLogViewProps) {
  const [runs, setRuns] = useState<RunLogEntry[]>([]);
  const [q, setQ] = useState("");
  const [kind, setKind] = useState("");
  const [open, setOpen] = useState<RunLogEntry | null>(null);
  const [days, setDays] = useState("90");
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    try {
      const base = `/api/runlog?q=${encodeURIComponent(q)}`;
      const url = kind ? `${base}&kind=${encodeURIComponent(kind)}` : base;
      const r = await fetch(url);
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      setRuns(((await r.json()) as { runs?: RunLogEntry[] }).runs ?? []);
      setError("");
    } catch {
      setError("Could not load the run log");
    }
  }, [q, kind]);

  useEffect(() => {
    const t = setTimeout(load, 200);
    return () => clearTimeout(t);
  }, [load]);

  useEffect(() => {
    fetch("/api/runlog/settings")
      .then((r) => r.json())
      .then((s: { retention_days?: number }) => setDays(String(s.retention_days ?? 90)))
      .catch(() => {});
  }, []);

  const saveDays = async () => {
    const n = Number(days);
    if (!Number.isInteger(n) || n < 0) return setError("Retention must be a whole number of days (0 keeps forever)");
    const r = await fetch("/api/runlog/settings", { method: "PUT", body: JSON.stringify({ retention_days: n }) });
    setError(r.ok ? "" : "Could not save retention");
  };

  const summary = useMemo(() => {
    const durations: number[] = [];
    let costSum = 0;
    let hasCost = false;
    for (const r of runs) {
      const d = durationMsOf(r);
      if (d !== null && d > 0) durations.push(d);
      if (typeof r.cost_usd === "number" && Number.isFinite(r.cost_usd)) {
        costSum += r.cost_usd;
        hasCost = true;
      }
    }
    durations.sort((a, b) => a - b);
    const mid = Math.floor(durations.length / 2);
    const medianMs =
      durations.length === 0
        ? null
        : durations.length % 2 === 1
          ? durations[mid]
          : (durations[mid - 1] + durations[mid]) / 2;
    return { total: runs.length, medianMs, hasCost, costSum };
  }, [runs]);

  const openDuration = open ? durationMsOf(open) : null;

  return (
    <div
      data-testid="runlog-view"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: 14,
        padding: 16,
        background: "var(--cc-bg)",
        color: "var(--cc-fg)",
        fontSize: 12,
        minHeight: "100%",
      }}
    >
      <LiveStatusDeck
        compact={false}
        sessions={sessions}
        focusedSession={focusedSession}
        subagentsByTerminal={subagentsByTerminal}
        workflowsByTerminal={workflowsByTerminal}
        orchRuns={orchRuns as readonly OrchRunRow[]}
        historyRuns={runs}
        onFocusSession={onFocusSession}
      />

      <section
        style={{
          background: "var(--cc-surface)",
          border: "1px solid var(--cc-border)",
          borderRadius: 8,
          overflow: "hidden",
        }}
      >
        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            gap: 10,
            alignItems: "center",
            justifyContent: "space-between",
            padding: "10px 12px",
            borderBottom: "1px solid var(--cc-line)",
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
            <span style={{ fontSize: 13, fontWeight: 600, color: "var(--cc-fg)" }}>Run History</span>
            <div style={{ display: "flex", alignItems: "center", gap: 10, fontSize: 11, color: "var(--cc-dim)" }}>
              <span>{summary.total} runs</span>
              <span>Median: {summary.medianMs !== null ? formatElapsed(summary.medianMs) : "—"}</span>
              <span>Cost: {summary.hasCost ? `$${summary.costSum.toFixed(2)}` : "—"}</span>
            </div>
          </div>
          <label style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11, color: "var(--cc-dim)" }}>
            Keep days{" "}
            <input
              data-testid="runlog-retention"
              type="number"
              min={0}
              value={days}
              onChange={(e) => setDays(e.target.value)}
              onBlur={saveDays}
              style={{
                width: 60,
                height: 26,
                padding: "0 6px",
                borderRadius: 5,
                border: "1px solid var(--cc-border)",
                background: "var(--cc-elev)",
                color: "var(--cc-fg)",
                fontSize: 11,
              }}
            />
          </label>
        </div>

        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            gap: 8,
            alignItems: "center",
            padding: "8px 12px",
            borderBottom: "1px solid var(--cc-line)",
            background: "var(--cc-bg2)",
          }}
        >
          <input
            data-testid="runlog-search"
            placeholder="Search runs"
            value={q}
            onChange={(e) => setQ(e.target.value)}
            style={{
              flex: "1 1 200px",
              height: 28,
              padding: "0 8px",
              borderRadius: 6,
              border: "1px solid var(--cc-border)",
              background: "var(--cc-elev)",
              color: "var(--cc-fg)",
              fontSize: 12,
            }}
          />
          <div style={{ display: "flex", flexWrap: "wrap", gap: 4 }}>
            {KIND_FILTERS.map((f) => {
              const active = kind === f.value;
              return (
                <button
                  key={f.value || "all"}
                  type="button"
                  data-testid={`runlog-kind-${f.value || "all"}`}
                  aria-pressed={active}
                  onClick={() => setKind(f.value)}
                  style={{
                    height: 24,
                    padding: "0 8px",
                    borderRadius: 999,
                    border: `1px solid ${active ? "var(--cc-accent)" : "var(--cc-border)"}`,
                    background: active ? "color-mix(in srgb, var(--cc-accent) 16%, transparent)" : "var(--cc-surface)",
                    color: active ? "var(--cc-fg)" : "var(--cc-dim)",
                    fontSize: 11,
                    cursor: "pointer",
                  }}
                >
                  {f.label}
                </button>
              );
            })}
          </div>
        </div>

        {error && (
          <div role="alert" style={{ padding: "8px 12px", color: "var(--cc-error)", fontSize: 12 }}>
            {error}
          </div>
        )}

        <div style={{ overflowX: "auto" }}>
          <table style={{ width: "100%", borderCollapse: "collapse" }}>
            <thead>
              <tr>
                {["Time", "Role", "Kind", "Parent", "Description", "Status", "Duration", "Model", "Cost"].map((h) => (
                  <th key={h} style={headerCellStyle}>
                    {h}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {runs.map((r) => {
                const role = classifyAgentRole({ agentType: r.kind, description: r.description, model: r.model });
                const st = statusColors(r.status);
                const dMs = durationMsOf(r);
                const parentLabel = r.parent_title || r.parent_session_id || "";
                const isSelected = open?.id === r.id;
                return (
                  <tr
                    key={r.id}
                    data-testid="runlog-row"
                    onClick={() => setOpen(r)}
                    className="hover-bg-elevated"
                    style={{
                      cursor: "pointer",
                      background: isSelected ? "var(--cc-elev)" : undefined,
                    }}
                  >
                    <td style={{ ...cellStyle, color: "var(--cc-dim)", whiteSpace: "nowrap", fontSize: 11 }}>
                      {r.ended ? new Date(r.ended).toLocaleString() : ""}
                    </td>
                    <td style={{ ...cellStyle, whiteSpace: "nowrap" }}>
                      <span
                        style={{
                          fontSize: 10,
                          fontWeight: 600,
                          padding: "2px 6px",
                          borderRadius: 4,
                          color: role.color,
                          background: role.bg,
                        }}
                      >
                        {role.label}
                      </span>
                    </td>
                    <td style={{ ...cellStyle, whiteSpace: "nowrap" }}>
                      <span style={{ display: "inline-flex", alignItems: "center", gap: 5, fontSize: 11, color: "var(--cc-dim)" }}>
                        <VendorIcon vendor={vendorForKind(r.kind)} size={12} />
                        <span>{r.kind}</span>
                      </span>
                    </td>
                    <td style={{ ...cellStyle, whiteSpace: "nowrap" }}>
                      {parentLabel ? (
                        onFocusSession && r.parent_session_id ? (
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              onFocusSession(r.parent_session_id!);
                            }}
                            style={{
                              fontSize: 11,
                              padding: "1px 6px",
                              borderRadius: 4,
                              border: "1px solid var(--cc-border)",
                              background: "var(--cc-bg2)",
                              color: "var(--cc-fg)",
                              cursor: "pointer",
                            }}
                          >
                            {parentLabel}
                          </button>
                        ) : (
                          <span style={{ fontSize: 11, color: "var(--cc-dim)" }}>{parentLabel}</span>
                        )
                      ) : null}
                    </td>
                    <td style={{ ...cellStyle, color: "var(--cc-fg)", maxWidth: 320, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }} title={r.description || undefined}>
                      {r.description}
                    </td>
                    <td style={{ ...cellStyle, whiteSpace: "nowrap" }}>
                      <span
                        style={{
                          fontSize: 10,
                          fontWeight: 500,
                          padding: "2px 6px",
                          borderRadius: 999,
                          color: st.color,
                          background: `color-mix(in srgb, ${st.color} 14%, transparent)`,
                        }}
                      >
                        {st.label}
                      </span>
                    </td>
                    <td style={{ ...cellStyle, color: "var(--cc-dim)", whiteSpace: "nowrap", fontSize: 11 }}>
                      {dMs !== null ? formatElapsed(dMs) : "—"}
                    </td>
                    <td style={{ ...cellStyle, color: "var(--cc-muted)", whiteSpace: "nowrap", fontSize: 11 }}>
                      {r.model}
                    </td>
                    <td style={{ ...cellStyle, color: "var(--cc-dim)", whiteSpace: "nowrap", fontSize: 11 }}>
                      {r.cost_usd != null ? `$${r.cost_usd.toFixed(2)}` : ""}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>

        {runs.length === 0 && !error && (
          <div style={{ color: "var(--cc-muted)", padding: 14, fontSize: 12 }}>No runs recorded.</div>
        )}

        {open && (
          <div
            data-testid="runlog-details"
            style={{
              borderTop: "1px solid var(--cc-border)",
              background: "var(--cc-bg2)",
              padding: 12,
              display: "flex",
              flexDirection: "column",
              gap: 8,
            }}
          >
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
              <div style={{ display: "flex", flexWrap: "wrap", gap: 12, fontSize: 11, color: "var(--cc-dim)" }}>
                <span>Folder: {open.cwd || "—"}</span>
                <span>Duration: {openDuration !== null ? formatElapsed(openDuration) : "—"}</span>
                <span>Model: {open.model || "—"}</span>
              </div>
              <button
                type="button"
                data-testid="runlog-close"
                onClick={() => setOpen(null)}
                style={{
                  display: "inline-flex",
                  alignItems: "center",
                  gap: 4,
                  padding: "3px 8px",
                  borderRadius: 5,
                  border: "1px solid var(--cc-border)",
                  background: "var(--cc-elev)",
                  color: "var(--cc-fg)",
                  fontSize: 11,
                  cursor: "pointer",
                }}
              >
                <X size={12} />
                Close
              </button>
            </div>
            <div data-testid="runlog-transcript" style={{ fontSize: 11, color: "var(--cc-dim)" }}>
              Transcript: {open.transcript_path || "not recorded"}
            </div>
            <pre
              data-testid="runlog-result"
              style={{
                whiteSpace: "pre-wrap",
                margin: 0,
                padding: 10,
                borderRadius: 6,
                background: "var(--cc-surface)",
                border: "1px solid var(--cc-line)",
                color: "var(--cc-fg)",
                fontSize: 12,
              }}
            >
              {open.result_preview || "(no result recorded)"}
            </pre>
          </div>
        )}
      </section>
    </div>
  );
}
