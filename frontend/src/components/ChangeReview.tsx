import { useCallback, useEffect, useState } from "react";

interface ReviewFile { path: string; added: number; removed: number; uncommitted?: boolean; untracked?: boolean }
interface Review { branch: string; base: string; linked: boolean; dirty: boolean; files: ReviewFile[] }

const box = { border: "1px solid var(--cc-border)", borderRadius: 6, background: "var(--cc-surface)", color: "var(--cc-text)" } as const;
const btn = { padding: "4px 10px", borderRadius: 4, border: "1px solid var(--cc-border)", background: "transparent", color: "var(--cc-text)", cursor: "pointer", fontSize: 12 } as const;

async function call(url: string, body?: unknown): Promise<{ ok: boolean; data: any }> {
  const res = await fetch(url, body === undefined ? undefined : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
  return { ok: res.ok, data: await res.json().catch(() => ({})) };
}

export default function ChangeReview({ sessionId, onDone }: { sessionId: string; onDone?: () => void }) {
  const [review, setReview] = useState<Review | null>(null);
  const [error, setError] = useState("");
  const [picked, setPicked] = useState("");
  const [diff, setDiff] = useState<{ diff: string; truncated: boolean } | null>(null);
  const [strategy, setStrategy] = useState<"merge" | "squash">("merge");
  const [message, setMessage] = useState("");
  const [confirming, setConfirming] = useState(false);
  const [deleteBranch, setDeleteBranch] = useState(false);
  const [notice, setNotice] = useState("");
  const base = `/api/review/${encodeURIComponent(sessionId)}`;

  const load = useCallback(async () => {
    const r = await call(base);
    if (r.ok) { setReview(r.data); setError(""); } else { setReview(null); setError(r.data.error ?? "could not load the review"); }
  }, [base]);
  // eslint-disable-next-line react-hooks/set-state-in-effect -- fetch on mount; the state set is the fetched result
  useEffect(() => { void load(); }, [load]);

  const open = async (path: string) => {
    setPicked(path);
    const r = await call(`${base}/diff?path=${encodeURIComponent(path)}`);
    setDiff(r.ok ? r.data : { diff: r.data.error ?? "could not load the diff", truncated: false });
  };

  const act = async (kind: "accept" | "reject") => {
    const r = await call(`${base}/${kind}`, kind === "accept" ? { strategy, message, confirm: true } : { confirm: true, delete_branch: deleteBranch });
    if (!r.ok) { setError(r.data.error ?? `${kind} failed`); return; }
    setError("");
    setConfirming(false);
    setNotice(kind === "accept" ? `Merged ${review?.branch} into ${review?.base}.` : `Removed the worktree${r.data.branch_deleted ? " and the branch" : ""}.`);
    if (kind === "accept") await load(); else setReview(null);
    onDone?.();
  };

  if (!review) return <div style={{ ...box, padding: 12 }} data-testid="change-review">{error ? <span role="alert" data-testid="review-error">{error}</span> : notice || "Loading..."}</div>;

  return (
    <div style={{ ...box, padding: 12, display: "flex", flexDirection: "column", gap: 8 }} data-testid="change-review">
      <div style={{ fontSize: 12, color: "var(--cc-muted)" }}>
        {review.branch} {review.base && <>into {review.base}</>} · {review.files.length} file{review.files.length === 1 ? "" : "s"}{review.dirty && " · uncommitted changes"}
      </div>
      <ul style={{ listStyle: "none", margin: 0, padding: 0, maxHeight: 160, overflow: "auto" }} data-testid="review-files">
        {review.files.map((f) => (
          <li key={f.path}>
            <button style={{ ...btn, border: "none", width: "100%", textAlign: "left", fontWeight: f.path === picked ? 600 : 400 }} onClick={() => void open(f.path)} data-testid={`review-file-${f.path}`}>
              {f.path} <span style={{ color: "var(--cc-idle, green)" }}>+{f.added}</span> <span style={{ color: "var(--cc-error, red)" }}>-{f.removed}</span>
            </button>
          </li>
        ))}
      </ul>
      {diff && (
        <>
          <pre style={{ margin: 0, maxHeight: 280, overflow: "auto", fontSize: 11, padding: 8, background: "var(--cc-bg)", borderRadius: 4 }} data-testid="review-diff">{diff.diff}</pre>
          {diff.truncated && <div style={{ fontSize: 11, color: "var(--cc-muted)" }}>Diff truncated at 1 MiB.</div>}
        </>
      )}
      {error && <div role="alert" data-testid="review-error" style={{ color: "var(--cc-error, red)", fontSize: 12 }}>{error}</div>}
      {notice && <div style={{ fontSize: 12 }}>{notice}</div>}
      {review.linked && (
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
          <select value={strategy} onChange={(e) => setStrategy(e.target.value as "merge" | "squash")} data-testid="review-strategy" style={btn}>
            <option value="merge">Merge commit</option>
            <option value="squash">Squash</option>
          </select>
          <input value={message} onChange={(e) => setMessage(e.target.value)} placeholder="Commit message" data-testid="review-message" style={{ ...btn, flex: 1, minWidth: 120 }} />
          <button style={btn} onClick={() => void act("accept")} data-testid="review-accept">Accept</button>
          {!confirming ? (
            <button style={btn} onClick={() => setConfirming(true)} data-testid="review-reject">Reject</button>
          ) : (
            <>
              <label style={{ fontSize: 12 }}><input type="checkbox" checked={deleteBranch} onChange={(e) => setDeleteBranch(e.target.checked)} data-testid="review-delete-branch" /> Delete the branch too</label>
              <button style={{ ...btn, color: "var(--cc-error, red)" }} onClick={() => void act("reject")} data-testid="review-reject-confirm">Confirm reject</button>
              <button style={btn} onClick={() => setConfirming(false)}>Cancel</button>
            </>
          )}
        </div>
      )}
    </div>
  );
}
