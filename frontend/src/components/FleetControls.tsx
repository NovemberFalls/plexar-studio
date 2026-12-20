import { useCallback, useEffect, useState } from "react";

interface FleetSession { id: string; name: string; harness: string; state: string }
interface Fleet { live: number; busy: number; idle: number; waiting: number; sessions: FleetSession[] }

const btn = {
  background: "var(--cc-surface, transparent)", color: "var(--cc-text)", border: "1px solid var(--cc-border)",
  borderRadius: 4, padding: "2px 8px", fontSize: 12, cursor: "pointer",
} as const;

/** Fleet bar: live/busy/idle/waiting counts, interrupt every busy pane, end all behind a listed confirm. */
export default function FleetControls({ pollMs = 5000 }: { pollMs?: number }) {
  const [fleet, setFleet] = useState<Fleet | null>(null);
  const [confirming, setConfirming] = useState(false);
  const [error, setError] = useState("");

  const refresh = useCallback(async () => {
    try {
      const r = await fetch("/api/fleet");
      if (r.ok) setFleet(await r.json());
    } catch { /* next poll retries */ }
  }, []);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- fetch on mount; the state set is the fetched result
    refresh();
    const t = setInterval(refresh, pollMs);
    return () => clearInterval(t);
  }, [refresh, pollMs]);

  const send = async (path: string, body: object) => {
    setError("");
    try {
      const r = await fetch(path, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
      if (!r.ok) setError(`Failed (${r.status})`);
    } catch { setError("Request failed"); }
    await refresh();
  };

  const endAll = async () => {
    setConfirming(false);
    await send("/api/fleet/end", { scope: "all", confirm: true });
  };

  if (!fleet) return null;
  return (
    <div data-testid="fleet-controls" style={{ display: "flex", flexDirection: "column", gap: 6, padding: 6, fontSize: 12, color: "var(--cc-text)" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
        <span data-testid="fleet-counts">{fleet.live} live · {fleet.busy} busy · {fleet.idle} idle · {fleet.waiting} waiting</span>
        <button data-testid="fleet-interrupt" style={btn} disabled={fleet.busy === 0}
          onClick={() => send("/api/fleet/interrupt", { scope: "busy" })}>Interrupt busy</button>
        <button data-testid="fleet-end" style={btn} disabled={fleet.live === 0} onClick={() => setConfirming(true)}>End all…</button>
      </div>
      {confirming && (
        <div data-testid="fleet-confirm" role="alertdialog" style={{ border: "1px solid var(--cc-border)", borderRadius: 4, padding: 6 }}>
          <div>End {fleet.sessions.length} sessions?</div>
          <ul style={{ margin: "4px 0", paddingLeft: 16 }}>
            {fleet.sessions.map((s) => <li key={s.id}>{s.name || s.id} ({s.harness}, {s.state})</li>)}
          </ul>
          <button data-testid="fleet-end-confirm" style={btn} onClick={endAll}>End {fleet.sessions.length} sessions</button>{" "}
          <button data-testid="fleet-end-cancel" style={btn} onClick={() => setConfirming(false)}>Cancel</button>
        </div>
      )}
      {error && <div data-testid="fleet-error" style={{ color: "var(--cc-danger, #e55)" }}>{error}</div>}
    </div>
  );
}
