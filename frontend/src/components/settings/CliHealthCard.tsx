/**
 * CliHealthCard — install, version and sign-in health per harness CLI.
 * Reads GET /api/cli-health; Update is an explicit, confirmed POST (inline confirm,
 * no native dialog) that shows the exit code and the tail of the output.
 */
import { useCallback, useEffect, useState } from "react";
import type { CSSProperties } from "react";

interface CliEntry {
  harness: string;
  installed: boolean;
  path: string | null;
  version: string | null;
  latest: string | null;
  signed_in: boolean | null;
  update_command: string | null;
}

interface UpdateResult {
  exit_code?: number;
  output?: string;
  error?: string;
}

const CARD: CSSProperties = {
  borderRadius: 12,
  background: "var(--cc-surface)",
  border: "1px solid var(--cc-border)",
  padding: 16,
};
const CELL: CSSProperties = { padding: "6px 8px", fontSize: 11, textAlign: "left" };
const BTN: CSSProperties = {
  height: 28,
  padding: "0 10px",
  borderRadius: 8,
  fontSize: 11,
  color: "var(--cc-fg)",
  background: "var(--cc-elev)",
  border: "1px solid var(--cc-border)",
};

function dotColor(e: CliEntry): string {
  if (!e.installed) return "var(--cc-danger, #e5484d)";
  if (e.latest && e.version && e.latest !== e.version) return "var(--cc-warn, #e5a000)";
  return "var(--cc-ok, #30a46c)";
}

export default function CliHealthCard() {
  const [rows, setRows] = useState<CliEntry[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [result, setResult] = useState<Record<string, UpdateResult>>({});

  const load = useCallback(async () => {
    try {
      const res = await fetch("/api/cli-health");
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      setRows((await res.json()).harnesses as CliEntry[]);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const update = async (harness: string) => {
    setConfirming(null);
    setBusy(harness);
    try {
      const res = await fetch(`/api/cli-health/${harness}/update`, { method: "POST" });
      const body = (await res.json()) as UpdateResult;
      setResult((r) => ({ ...r, [harness]: body }));
    } catch (e) {
      setResult((r) => ({ ...r, [harness]: { error: e instanceof Error ? e.message : String(e) } }));
    }
    setBusy(null);
    void load();
  };

  return (
    <section style={CARD} data-testid="cli-health-card">
      <div style={{ fontSize: 12, fontWeight: 600, color: "var(--cc-fg)", marginBottom: 8 }}>Agent CLIs</div>
      {error && (
        <div role="alert" style={{ fontSize: 11, color: "var(--cc-danger, #e5484d)" }} data-testid="cli-health-error">
          Could not read CLI health: {error}
        </div>
      )}
      <table style={{ width: "100%", borderCollapse: "collapse", color: "var(--cc-fg)" }}>
        <thead>
          <tr style={{ color: "var(--cc-muted)" }}>
            <th style={CELL}>CLI</th>
            <th style={CELL}>Version</th>
            <th style={CELL}>Latest</th>
            <th style={CELL}>Signed in</th>
            <th style={CELL} />
          </tr>
        </thead>
        <tbody>
          {(rows ?? []).map((e) => (
            <tr key={e.harness} data-testid={`cli-row-${e.harness}`}>
              <td style={CELL} title={e.path ?? "not installed"}>
                <span
                  data-testid={`cli-dot-${e.harness}`}
                  style={{ display: "inline-block", width: 8, height: 8, borderRadius: 4, marginRight: 6, background: dotColor(e) }}
                />
                {e.harness}
              </td>
              <td style={CELL}>{e.installed ? (e.version ?? "unknown") : "not installed"}</td>
              <td style={CELL}>{e.latest ?? "-"}</td>
              <td style={CELL}>{e.signed_in === null ? "-" : e.signed_in ? "yes" : "no"}</td>
              <td style={CELL}>
                {e.update_command && e.installed && (confirming === e.harness ? (
                  <>
                    <button type="button" style={BTN} data-testid={`cli-confirm-${e.harness}`} onClick={() => void update(e.harness)}>
                      Run: {e.update_command}
                    </button>{" "}
                    <button type="button" style={BTN} onClick={() => setConfirming(null)}>Cancel</button>
                  </>
                ) : (
                  <button
                    type="button"
                    style={BTN}
                    disabled={busy !== null}
                    data-testid={`cli-update-${e.harness}`}
                    onClick={() => setConfirming(e.harness)}
                  >
                    {busy === e.harness ? "Updating..." : "Update"}
                  </button>
                ))}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {Object.entries(result).map(([h, r]) => (
        <pre
          key={h}
          data-testid={`cli-result-${h}`}
          style={{ marginTop: 8, fontSize: 10, maxHeight: 120, overflow: "auto", color: "var(--cc-muted)", fontFamily: "var(--font-mono, monospace)" }}
        >
          {r.error ?? `${h} exit ${r.exit_code}\n${r.output ?? ""}`}
        </pre>
      ))}
    </section>
  );
}
