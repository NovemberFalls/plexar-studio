/**
 * NeedsYouPanel: one queue of everything waiting on the user across all panes
 * (GET /api/attention, polled every 3 s). Grouped by session; each group has a
 * "Go to session" button, and agent-approval items answer through the existing
 * /api/agent-approvals/{id} route.
 *
 * props: { onFocusSession(sessionId) }
 */
import { useCallback, useEffect, useState } from "react";

export interface AttentionItem {
  id: string;
  kind: "approval" | "question" | "trust_prompt" | "mail";
  session_id: string;
  session_title: string;
  machine: string;
  summary: string;
  since: string;
  action_hint: string;
  approval_id?: string;
}

interface Props {
  onFocusSession: (sessionId: string) => void;
}

const BTN = { padding: "4px 10px", fontSize: 12, borderRadius: 8, cursor: "pointer", border: "1px solid var(--cc-border)", color: "var(--cc-text)" };

export default function NeedsYouPanel({ onFocusSession }: Props) {
  const [items, setItems] = useState<AttentionItem[]>([]);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const res = await fetch("/api/attention");
      if (!res.ok) throw new Error(String(res.status));
      setItems(((await res.json()) as { items: AttentionItem[] }).items || []);
      setError(null);
    } catch {
      setError("Studio did not answer.");
    }
  }, []);

  useEffect(() => {
    load();
    const t = setInterval(load, 3000);
    return () => clearInterval(t);
  }, [load]);

  const answer = async (approvalId: string, approve: boolean) => {
    try {
      const res = await fetch(`/api/agent-approvals/${encodeURIComponent(approvalId)}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ approve }),
      });
      if (!res.ok) setError(`Studio answered ${res.status}`);
    } catch {
      setError("Studio did not answer; try again.");
    }
    load();
  };

  // Items arrive newest first; a group sits where its newest item is.
  const groups: { id: string; title: string; items: AttentionItem[] }[] = [];
  for (const it of items) {
    let g = groups.find((x) => x.id === it.session_id);
    if (!g) groups.push((g = { id: it.session_id, title: it.session_title, items: [] }));
    g.items.push(it);
  }

  return (
    <div data-testid="needs-you-panel" style={{ padding: 12, color: "var(--cc-text)", fontSize: 13 }}>
      <div style={{ fontWeight: 600, marginBottom: 8 }}>Needs you ({items.length})</div>
      {error && <div data-testid="needs-you-error" style={{ color: "var(--cc-danger, #e5484d)", marginBottom: 8 }}>{error}</div>}
      {!items.length && !error && <div style={{ opacity: 0.7 }}>Nothing is waiting on you.</div>}
      {groups.map((g) => (
        <div key={g.id} data-testid={`needs-you-group-${g.id}`} style={{ marginBottom: 12 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", marginBottom: 4 }}>
            <span style={{ fontWeight: 600 }}>{g.title}</span>
            <button data-testid={`needs-you-go-${g.id}`} style={BTN} onClick={() => onFocusSession(g.id)}>Go to session</button>
          </div>
          {g.items.map((it) => (
            <div key={it.id} data-testid={`needs-you-item-${it.id}`} style={{ padding: "4px 0", borderTop: "1px solid var(--cc-border)" }}>
              <div>{it.summary}</div>
              <div style={{ opacity: 0.6, fontSize: 11 }}>{it.kind.replace("_", " ")} · {it.machine} · {it.action_hint}</div>
              {it.approval_id && (
                <div style={{ display: "flex", gap: 6, marginTop: 4 }}>
                  <button data-testid={`needs-you-approve-${it.id}`} style={BTN} onClick={() => answer(it.approval_id as string, true)}>Approve</button>
                  <button data-testid={`needs-you-deny-${it.id}`} style={BTN} onClick={() => answer(it.approval_id as string, false)}>Deny</button>
                </div>
              )}
            </div>
          ))}
        </div>
      ))}
    </div>
  );
}
