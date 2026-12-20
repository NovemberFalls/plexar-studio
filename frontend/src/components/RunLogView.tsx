/** Persistent agent run log: searchable table of finished runs, row details, retention days. */
import { useCallback, useEffect, useState } from "react";

interface Run {
  id: string;
  kind: string;
  parent_title?: string | null;
  parent_session_id?: string | null;
  cwd?: string | null;
  description?: string | null;
  model?: string | null;
  started?: string | null;
  ended?: string | null;
  status?: string | null;
  result_preview?: string | null;
  transcript_path?: string | null;
  cost_usd?: number | null;
}

const cell = { padding: "4px 8px", textAlign: "left" as const, borderBottom: "1px solid var(--cc-border)" };

export default function RunLogView() {
  const [runs, setRuns] = useState<Run[]>([]);
  const [q, setQ] = useState("");
  const [open, setOpen] = useState<Run | null>(null);
  const [days, setDays] = useState("90");
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    try {
      const r = await fetch(`/api/runlog?q=${encodeURIComponent(q)}`);
      setRuns(((await r.json()) as { runs?: Run[] }).runs ?? []);
      setError("");
    } catch {
      setError("Could not load the run log");
    }
  }, [q]);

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

  return (
    <div data-testid="runlog-view" style={{ padding: 12, color: "var(--cc-text)", fontSize: 13 }}>
      <div style={{ display: "flex", gap: 8, alignItems: "center", marginBottom: 8 }}>
        <input data-testid="runlog-search" placeholder="Search runs" value={q} onChange={(e) => setQ(e.target.value)} style={{ flex: 1 }} />
        <label>
          Keep days{" "}
          <input data-testid="runlog-retention" type="number" min={0} value={days} onChange={(e) => setDays(e.target.value)} onBlur={saveDays} style={{ width: 60 }} />
        </label>
      </div>
      {error && <div role="alert" style={{ color: "var(--cc-error)" }}>{error}</div>}
      <table style={{ width: "100%", borderCollapse: "collapse" }}>
        <thead>
          <tr>{["Time", "Kind", "Parent", "Description", "Status", "Model", "Cost"].map((h) => <th key={h} style={cell}>{h}</th>)}</tr>
        </thead>
        <tbody>
          {runs.map((r) => (
            <tr key={r.id} data-testid="runlog-row" onClick={() => setOpen(r)} style={{ cursor: "pointer" }}>
              <td style={cell}>{r.ended ? new Date(r.ended).toLocaleString() : ""}</td>
              <td style={cell}>{r.kind}</td>
              <td style={cell}>{r.parent_title || r.parent_session_id}</td>
              <td style={cell}>{r.description}</td>
              <td style={cell}>{r.status}</td>
              <td style={cell}>{r.model}</td>
              <td style={cell}>{r.cost_usd != null ? `$${r.cost_usd.toFixed(2)}` : ""}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {runs.length === 0 && !error && <div style={{ opacity: 0.7, padding: 8 }}>No runs recorded.</div>}
      {open && (
        <div data-testid="runlog-details" style={{ marginTop: 12, borderTop: "1px solid var(--cc-border)", paddingTop: 8 }}>
          <button data-testid="runlog-close" onClick={() => setOpen(null)}>Close</button>
          <div>Folder: {open.cwd}</div>
          <div data-testid="runlog-transcript">Transcript: {open.transcript_path || "not recorded"}</div>
          <pre data-testid="runlog-result" style={{ whiteSpace: "pre-wrap" }}>{open.result_preview || "(no result recorded)"}</pre>
        </div>
      )}
    </div>
  );
}
