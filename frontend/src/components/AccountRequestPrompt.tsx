/**
 * AccountRequestPrompt: mounted once in App. Polls the sidecar's Plexar account
 * requests (every 10 s) and, wherever the user is, shows "<name> wants to
 * connect" (Accept / Reject) and then the code to compare (Codes match /
 * Cancel). Renders nothing when the account is off or nothing is waiting.
 */
import { useCallback, useEffect, useState } from "react";

const POLL_MS = 10000;

interface Req {
  request_id: string;
  name: string;
  state: string;
  code: string;
}

async function post(id: string, body: Record<string, boolean>) {
  await fetch(`/api/account/requests/${id}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
}

const BTN = { height: 28, padding: "0 12px", fontSize: 12, fontWeight: 600, borderRadius: 7, cursor: "pointer" } as const;

export default function AccountRequestPrompt() {
  const [reqs, setReqs] = useState<Req[]>([]);

  const refresh = useCallback(async () => {
    try {
      const acc = await (await fetch("/api/account")).json();
      if (acc?.status !== "online" && acc?.status !== "offline") return setReqs([]);
      const r = await (await fetch("/api/account/requests")).json();
      const inc = (r.incoming || []).map((x: { request_id: string; from_name: string; state: string; code: string }) => ({ request_id: x.request_id, name: x.from_name, state: x.state || "pending", code: x.code }));
      const out = (r.outgoing || []).map((x: { request_id: string; to_name: string; state: string; code: string }) => ({ request_id: x.request_id, name: x.to_name, state: x.state, code: x.code }));
      // Outgoing "pending" is the other machine's prompt; "confirmed" is already ours.
      setReqs([...inc.filter((x: Req) => x.state !== "confirmed"), ...out.filter((x: Req) => x.state === "accepted")]);
    } catch {
      /* sidecar unreachable: keep what we show, try again next tick */
    }
  }, []);

  useEffect(() => {
    refresh();
    const id = setInterval(refresh, POLL_MS);
    return () => clearInterval(id);
  }, [refresh]);

  const answer = async (id: string, body: Record<string, boolean>) => {
    setReqs((p) => p.filter((r) => r.request_id !== id));
    try {
      await post(id, body);
    } finally {
      refresh();
    }
  };

  const r = reqs[0];
  if (!r) return null;
  const pending = r.state === "pending";
  return (
    <div
      role="alertdialog"
      aria-labelledby="account-prompt-title"
      data-testid="account-prompt"
      style={{
        position: "fixed", bottom: 40, left: 16, zIndex: 9999, maxWidth: 360, padding: "12px 16px", borderRadius: 10,
        background: "var(--cc-surface)", border: "1px solid var(--cc-border)", color: "var(--cc-fg)", boxShadow: "0 4px 12px rgba(0,0,0,0.3)",
      }}
    >
      <div id="account-prompt-title" style={{ fontSize: 13, fontWeight: 700 }}>
        {pending ? `${r.name} wants to connect` : `Check the code with ${r.name}`}
      </div>
      {!pending && (
        <div data-testid="account-prompt-code" style={{ fontSize: 26, letterSpacing: 4, fontWeight: 700, margin: "8px 0" }}>
          {r.code || "…"}
        </div>
      )}
      <p style={{ margin: "6px 0 10px", fontSize: 11, color: "var(--cc-dim)", lineHeight: 1.5 }}>
        {pending ? "Each machine will be able to control the other. You will compare a code next." : "Click Codes match only if the other screen shows the same code."}
      </p>
      <div style={{ display: "flex", gap: 8 }}>
        {pending ? (
          <>
            <button type="button" style={{ ...BTN, background: "var(--cc-accent)", color: "#0f1216", border: "none" }} onClick={() => answer(r.request_id, { accept: true })}>Accept</button>
            <button type="button" style={{ ...BTN, background: "var(--cc-elev)", color: "var(--cc-fg)", border: "1px solid var(--cc-border)" }} onClick={() => answer(r.request_id, { accept: false })}>Reject</button>
          </>
        ) : (
          <>
            <button type="button" disabled={!r.code} style={{ ...BTN, background: "var(--cc-accent)", color: "#0f1216", border: "none", opacity: r.code ? 1 : 0.5 }} onClick={() => answer(r.request_id, { confirm: true })}>Codes match</button>
            <button type="button" style={{ ...BTN, background: "var(--cc-elev)", color: "var(--cc-fg)", border: "1px solid var(--cc-border)" }} onClick={() => answer(r.request_id, { confirm: false })}>Cancel</button>
          </>
        )}
      </div>
    </div>
  );
}
