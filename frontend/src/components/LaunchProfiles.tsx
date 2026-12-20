/**
 * LaunchProfiles: list editor for saved launch profiles (create / rename / delete).
 * A profile names what the New session dialog picks. mcp_servers is informational.
 */
import { useCallback, useEffect, useState } from "react";
import type { CSSProperties } from "react";
import { PERMISSION_MODES, EFFORT_OPTIONS } from "../sessionVocabulary";

export interface LaunchProfile {
  id: string;
  name: string;
  harness: string;
  provider?: string;
  model?: string;
  effort?: string;
  permission?: string;
  bypass?: boolean;
  working_dir?: string;
  mcp_servers?: string[];
}

// eslint-disable-next-line react-refresh/only-export-components -- a pure helper shared with tests and the dialog
export const slugify = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 64);

/** PUT one profile; resolves to an error message, or "" on success. */
// eslint-disable-next-line react-refresh/only-export-components -- a pure helper shared with tests and the dialog
export async function saveProfile(p: LaunchProfile): Promise<string> {
  try {
    const res = await fetch(`/api/profiles/${encodeURIComponent(p.id)}`, {
      method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify(p),
    });
    if (res.ok) return "";
    return String(((await res.json().catch(() => ({}))) as { error?: string }).error ?? "save failed");
  } catch { return "save failed"; }
}

const BTN: CSSProperties = { fontSize: 11, padding: "3px 8px", borderRadius: 6, border: "1px solid var(--cc-border)", background: "transparent", color: "var(--cc-fg)", cursor: "pointer" };
const INPUT: CSSProperties = { fontSize: 12, background: "var(--cc-bg)", color: "var(--cc-fg)", border: "1px solid var(--cc-border)", borderRadius: 6, padding: "4px 6px" };

async function getJson(url: string): Promise<Record<string, unknown>> {
  try {
    const res = await fetch(url);
    return res.ok ? ((await res.json()) as Record<string, unknown>) : {};
  } catch { return {}; }
}

const empty = { name: "", harness: "", model: "", effort: "", permission: "default", bypass: false, working_dir: "", mcp: [] as string[] };

export default function LaunchProfiles() {
  const [profiles, setProfiles] = useState<LaunchProfile[]>([]);
  const [harnesses, setHarnesses] = useState<{ id: string; label: string }[]>([]);
  const [mcpNames, setMcpNames] = useState<string[]>([]);
  const [draft, setDraft] = useState(empty);
  const [renaming, setRenaming] = useState<{ id: string; name: string } | null>(null);
  const [msg, setMsg] = useState("");

  const load = useCallback(async () => {
    const d = await getJson("/api/profiles");
    setProfiles(Array.isArray(d.profiles) ? (d.profiles as LaunchProfile[]) : []);
  }, []);
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- fetch on mount; the state set is the fetched result
    void load();
    void getJson("/api/harnesses").then((d) => {
      const hs = Array.isArray(d.harnesses) ? (d.harnesses as { id: string; label: string }[]) : [];
      setHarnesses(hs);
      setDraft((x) => (x.harness || !hs.length ? x : { ...x, harness: hs[0].id }));
    });
    void getJson("/api/harness-config").then((d) => {
      const names = new Set<string>();
      for (const h of ["claude", "codex"]) Object.keys(((d[h] as { mcp_servers?: object } | undefined)?.mcp_servers) ?? {}).forEach((n) => names.add(n));
      setMcpNames([...names]);
    });
  }, [load]);

  const run = async (err: Promise<string>, after?: () => void) => {
    const e = await err;
    setMsg(e);
    if (!e) { after?.(); await load(); }
  };

  const create = () => run(saveProfile({
    id: slugify(draft.name), name: draft.name.trim(), harness: draft.harness, model: draft.model, effort: draft.effort,
    permission: draft.permission, bypass: draft.bypass,
    ...(draft.working_dir.trim() ? { working_dir: draft.working_dir.trim() } : {}),
    ...(draft.mcp.length ? { mcp_servers: draft.mcp } : {}),
  }), () => setDraft({ ...empty, harness: draft.harness }));

  const remove = (id: string) => run(
    fetch(`/api/profiles/${encodeURIComponent(id)}`, { method: "DELETE" }).then((r) => (r.ok ? "" : "delete failed"), () => "delete failed"),
  );

  const rename = () => {
    const p = profiles.find((x) => x.id === renaming?.id);
    if (!p || !renaming?.name.trim()) return;
    return run(saveProfile({ ...p, name: renaming.name.trim() }), () => setRenaming(null));
  };

  return (
    <div data-testid="launch-profiles">
      {msg && <div role="status" data-testid="profiles-msg" style={{ fontSize: 11, color: "var(--cc-error)", marginBottom: 8 }}>{msg}</div>}
      {profiles.map((p) => (
        <div key={p.id} data-testid={`profile-row-${p.id}`} style={{ display: "flex", gap: 8, alignItems: "center", padding: "6px 0", fontSize: 12 }}>
          {renaming?.id === p.id ? (
            <>
              <input data-testid="profile-rename-input" style={INPUT} value={renaming.name} onChange={(e) => setRenaming({ id: p.id, name: e.target.value })} />
              <button style={BTN} data-testid="profile-rename-save" onClick={() => void rename()}>Save</button>
              <button style={BTN} onClick={() => setRenaming(null)}>Cancel</button>
            </>
          ) : (
            <>
              <strong style={{ minWidth: 120 }}>{p.name}</strong>
              <span style={{ flex: 1, color: "var(--cc-muted)", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                {[p.harness, p.model, p.effort, p.bypass ? "bypass" : p.permission, p.working_dir, p.mcp_servers?.length ? `mcp: ${p.mcp_servers.join(", ")}` : ""].filter(Boolean).join(" · ")}
              </span>
              <button style={BTN} data-testid={`profile-rename-${p.id}`} onClick={() => setRenaming({ id: p.id, name: p.name })}>Rename</button>
              <button style={BTN} data-testid={`profile-delete-${p.id}`} onClick={() => void remove(p.id)}>Delete</button>
            </>
          )}
        </div>
      ))}
      {!profiles.length && <div style={{ fontSize: 12, color: "var(--cc-muted)" }}>No profiles yet.</div>}

      <div style={{ display: "grid", gap: 6, marginTop: 12, maxWidth: 420 }}>
        <input data-testid="profile-name" style={INPUT} placeholder="Profile name" value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
        <select data-testid="profile-harness" style={INPUT} value={draft.harness} onChange={(e) => setDraft({ ...draft, harness: e.target.value })}>
          {harnesses.map((h) => <option key={h.id} value={h.id}>{h.label}</option>)}
        </select>
        <input data-testid="profile-model" style={INPUT} placeholder="Model" value={draft.model} onChange={(e) => setDraft({ ...draft, model: e.target.value })} />
        <select data-testid="profile-effort" style={INPUT} value={draft.effort} onChange={(e) => setDraft({ ...draft, effort: e.target.value })}>
          <option value="">Effort: default</option>
          {EFFORT_OPTIONS.map((o) => <option key={o.id} value={o.id}>{o.label}</option>)}
        </select>
        <select data-testid="profile-permission" style={INPUT} value={draft.permission} onChange={(e) => setDraft({ ...draft, permission: e.target.value })}>
          {PERMISSION_MODES.map((o) => <option key={o.id} value={o.id}>{o.label}</option>)}
        </select>
        <label style={{ fontSize: 12 }}>
          <input type="checkbox" data-testid="profile-bypass" checked={draft.bypass} onChange={(e) => setDraft({ ...draft, bypass: e.target.checked })} /> Bypass permissions
        </label>
        <input data-testid="profile-workdir" style={INPUT} placeholder="Working directory (optional)" value={draft.working_dir} onChange={(e) => setDraft({ ...draft, working_dir: e.target.value })} />
        {mcpNames.length > 0 && (
          <div style={{ fontSize: 12 }}>
            <span style={{ color: "var(--cc-muted)" }}>MCP servers (informational)</span>
            {mcpNames.map((n) => (
              <label key={n} style={{ display: "block" }}>
                <input type="checkbox" data-testid={`profile-mcp-${n}`} checked={draft.mcp.includes(n)}
                  onChange={(e) => setDraft({ ...draft, mcp: e.target.checked ? [...draft.mcp, n] : draft.mcp.filter((x) => x !== n) })} /> {n}
              </label>
            ))}
          </div>
        )}
        <button style={BTN} data-testid="profile-create" disabled={!slugify(draft.name) || !draft.harness} onClick={() => void create()}>Create profile</button>
      </div>
    </div>
  );
}
