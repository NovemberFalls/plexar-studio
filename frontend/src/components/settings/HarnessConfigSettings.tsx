/**
 * HarnessConfigSettings: one editor for harness setup across Claude Code and Codex
 * (MCP servers, Claude permissions, read-only skills). Env values arrive masked;
 * saving a masked value keeps the stored one.
 */
import { useCallback, useEffect, useState } from "react";
import type { CSSProperties } from "react";

type Harness = "claude" | "codex";
interface Server { command?: string; args?: string[]; env?: Record<string, string>; url?: string }
interface Skill { name: string; description: string }
interface Perms { allow?: string[]; deny?: string[]; ask?: string[] }
interface Config {
  claude: { mcp_servers: Record<string, Server>; permissions: Perms; hooks: Record<string, unknown>; skills: Skill[] };
  codex: { mcp_servers: Record<string, Server>; skills: Skill[] };
}

const CARD: CSSProperties = { borderRadius: 12, background: "var(--cc-surface)", border: "1px solid var(--cc-border)", padding: 16, marginBottom: 12 };
const MONO = "var(--font-mono, monospace)";
const BTN: CSSProperties = { fontSize: 11, padding: "3px 8px", borderRadius: 6, border: "1px solid var(--cc-border)", background: "transparent", color: "var(--cc-text)", cursor: "pointer" };
const INPUT: CSSProperties = { width: "100%", fontFamily: MONO, fontSize: 12, background: "var(--cc-bg)", color: "var(--cc-text)", border: "1px solid var(--cc-border)", borderRadius: 6, padding: 6 };

async function call(method: string, url: string, body?: unknown): Promise<{ ok: boolean; data: Record<string, unknown> }> {
  const res = await fetch(url, { method, headers: { "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
  const data = (await res.json().catch(() => ({}))) as Record<string, unknown>;
  return { ok: res.ok, data };
}

const lines = (t: string) => t.split("\n").map((l) => l.trim()).filter(Boolean);
const envText = (e?: Record<string, string>) => Object.entries(e ?? {}).map(([k, v]) => `${k}=${v}`).join("\n");
const parseEnv = (t: string) => Object.fromEntries(lines(t).map((l) => { const i = l.indexOf("="); return i < 0 ? [l, ""] : [l.slice(0, i), l.slice(i + 1)]; }));

const SECRET_FLAG = /(token|key|secret|passw|auth|bearer|cred)/i;
const HIDE_KEY = "plexar.harnessConfig.hideTokens";

/** Hide what looks like a credential in a command line or URL: values after a secret-named
 * flag, `--flag=value` forms, URL query values and long opaque strings. Display only. */
// eslint-disable-next-line react-refresh/only-export-components -- a pure helper shared with tests and the dialog
export function maskSecrets(parts: string[]): string {
  return parts
    .map((a, i) => {
      const prev = i > 0 ? parts[i - 1] : "";
      if (prev.startsWith("-") && !prev.includes("=") && SECRET_FLAG.test(prev) && !a.startsWith("-")) return "•••";
      const eq = a.match(/^(-{1,2}[^=]+=)(.+)$/);
      if (eq && SECRET_FLAG.test(eq[1])) return `${eq[1]}•••`;
      if (/^[a-z]+:\/\//i.test(a)) return a.replace(/([?&][^=&#]+=)[^&#]*/g, "$1•••").replace(/\/\/[^/@]+@/, "//•••@");
      if (/^[A-Za-z0-9_-]{24,}$/.test(a) && /\d/.test(a) && /[A-Za-z]/.test(a)) return "•••";
      return a;
    })
    .join(" ");
}

interface EditorProps { initial: { name: string; server: Server }; hide: boolean; onSave: (name: string, s: Server) => void; onCancel: () => void }

function ServerEditor({ initial, hide, onSave, onCancel }: EditorProps) {
  const [name, setName] = useState(initial.name);
  const [command, setCommand] = useState(initial.server.command ?? "");
  const [args, setArgs] = useState((initial.server.args ?? []).join("\n"));
  const [env, setEnv] = useState(envText(initial.server.env));
  const save = () => {
    const s: Server = { command: command.trim() };
    if (lines(args).length) s.args = lines(args);
    if (lines(env).length) s.env = parseEnv(env);
    onSave(name.trim(), s);
  };
  return (
    <div style={{ display: "grid", gap: 6, marginTop: 8 }}>
      <input data-testid="mcp-name" style={INPUT} placeholder="name" value={name} disabled={!!initial.name} onChange={(e) => setName(e.target.value)} />
      <input data-testid="mcp-command" style={INPUT} placeholder="command" value={command} onChange={(e) => setCommand(e.target.value)} />
      <textarea data-testid="mcp-args" style={hide ? { ...INPUT, WebkitTextSecurity: "disc" } as CSSProperties : INPUT} rows={2} placeholder="args, one per line" value={args} onChange={(e) => setArgs(e.target.value)} />
      <textarea data-testid="mcp-env" style={hide ? { ...INPUT, WebkitTextSecurity: "disc" } as CSSProperties : INPUT} rows={2} placeholder="KEY=value, one per line" value={env} onChange={(e) => setEnv(e.target.value)} />
      <div style={{ display: "flex", gap: 6 }}>
        <button style={BTN} data-testid="mcp-save" disabled={!name.trim() || !command.trim()} onClick={save}>Save</button>
        <button style={BTN} data-testid="mcp-cancel" onClick={onCancel}>Cancel</button>
      </div>
    </div>
  );
}

export default function HarnessConfigSettings() {
  const [cfg, setCfg] = useState<Config | null>(null);
  const [tab, setTab] = useState<Harness>("claude");
  const [edit, setEdit] = useState<{ name: string; server: Server } | null>(null);
  const [msg, setMsg] = useState("");
  const [hide, setHide] = useState(() => localStorage.getItem(HIDE_KEY) !== "0");
  const toggleHide = (v: boolean) => { setHide(v); localStorage.setItem(HIDE_KEY, v ? "1" : "0"); };
  const [perms, setPerms] = useState<Record<string, string>>({});

  const load = useCallback(async () => {
    const { ok, data } = await call("GET", "/api/harness-config");
    if (!ok) return setMsg(String(data.error ?? "load failed"));
    const c = data as unknown as Config;
    setCfg(c);
    const p = c.claude.permissions ?? {};
    setPerms({ allow: (p.allow ?? []).join("\n"), deny: (p.deny ?? []).join("\n"), ask: (p.ask ?? []).join("\n") });
  }, []);
  // eslint-disable-next-line react-hooks/set-state-in-effect -- fetch on mount; the state set is the fetched result
  useEffect(() => { void load(); }, [load]);

  const act = async (r: Promise<{ ok: boolean; data: Record<string, unknown> }>, done?: (d: Record<string, unknown>) => string) => {
    const { ok, data } = await r;
    setMsg(ok ? (done ? done(data) : "Saved") : String(data.error ?? "failed"));
    if (ok) { setEdit(null); await load(); }
  };

  if (!cfg) return <div data-testid="harness-config" style={{ color: "var(--cc-muted)" }}>{msg || "Loading..."}</div>;
  const servers = cfg[tab].mcp_servers;
  const other: Harness = tab === "claude" ? "codex" : "claude";
  const skills = cfg[tab].skills;

  return (
    <div data-testid="harness-config">
      <div style={{ display: "flex", gap: 6, marginBottom: 12 }}>
        {(["claude", "codex"] as const).map((h) => (
          <button key={h} data-testid={`tab-${h}`} aria-pressed={tab === h} style={{ ...BTN, fontWeight: tab === h ? 700 : 400 }} onClick={() => { setTab(h); setEdit(null); }}>
            {h === "claude" ? "Claude" : "Codex"}
          </button>
        ))}
      </div>
      {msg && <div role="status" data-testid="harness-config-msg" style={{ fontSize: 11, color: "var(--cc-muted)", marginBottom: 8 }}>{msg}</div>}

      <div style={CARD}>
        <div style={{ display: "flex", justifyContent: "space-between" }}>
          <strong>MCP servers</strong>
          <label style={{ fontSize: 11, marginLeft: "auto", marginRight: 8, display: "flex", gap: 4, alignItems: "center" }}>
            <input type="checkbox" data-testid="mcp-hide-tokens" checked={hide} onChange={(e) => toggleHide(e.target.checked)} />
            Hide tokens
          </label>
          <button style={BTN} data-testid="mcp-add" onClick={() => setEdit({ name: "", server: {} })}>Add</button>
        </div>
        {Object.keys(servers).length === 0 && <div data-testid="mcp-empty" style={{ fontSize: 12, color: "var(--cc-muted)", padding: "6px 0" }}>No MCP servers in {tab === "codex" ? "~/.codex/config.toml" : "~/.claude.json"}.</div>}
        {Object.entries(servers).map(([name, s]) => (
          <div key={name} data-testid={`mcp-row-${name}`} style={{ display: "flex", gap: 8, alignItems: "center", padding: "6px 0", fontSize: 12 }}>
            <span style={{ fontFamily: MONO, minWidth: 120 }}>{name}</span>
            <span style={{ flex: 1, color: "var(--cc-muted)", fontFamily: MONO, overflow: "hidden", textOverflow: "ellipsis" }}>{(() => { const parts = s.url ? [s.url] : [s.command ?? "", ...(s.args ?? [])]; return hide ? maskSecrets(parts) : parts.join(" "); })()}</span>
            <button style={BTN} data-testid={`mcp-edit-${name}`} onClick={() => setEdit({ name, server: s })}>Edit</button>
            <button style={BTN} data-testid={`mcp-copy-${name}`} onClick={() => void act(call("POST", "/api/harness-config/mcp/sync", { from: tab, to: other, names: [name] }), (d) => {
              const sk = (d.skipped as { reason: string }[] | undefined) ?? [];
              return sk.length ? `Not copied: ${sk[0].reason}` : `Copied to ${other}`;
            })}>Copy to {other === "codex" ? "Codex" : "Claude"}</button>
            <button style={BTN} data-testid={`mcp-delete-${name}`} onClick={() => void act(call("DELETE", "/api/harness-config/mcp", { harness: tab, name }), () => "Deleted")}>Delete</button>
          </div>
        ))}
        {!Object.keys(servers).length && <div style={{ fontSize: 12, color: "var(--cc-muted)" }}>None configured.</div>}
        {edit && <ServerEditor initial={edit} hide={hide} onCancel={() => setEdit(null)} onSave={(name, server) => void act(call("PUT", "/api/harness-config/mcp", { harness: tab, name, server }))} />}
      </div>

      {tab === "claude" && (
        <div style={CARD}>
          <strong>Permissions</strong>
          {(["allow", "deny", "ask"] as const).map((k) => (
            <label key={k} style={{ display: "block", marginTop: 8, fontSize: 11, color: "var(--cc-muted)" }}>
              {k}
              <textarea data-testid={`perm-${k}`} style={INPUT} rows={3} value={perms[k] ?? ""} onChange={(e) => setPerms({ ...perms, [k]: e.target.value })} />
            </label>
          ))}
          <button style={{ ...BTN, marginTop: 8 }} data-testid="perm-save" onClick={() => void act(call("PUT", "/api/harness-config/permissions", { allow: lines(perms.allow), deny: lines(perms.deny), ask: lines(perms.ask) }))}>Save permissions</button>
        </div>
      )}

      <div style={CARD}>
        <strong>Skills</strong>
        {skills.length === 0 && <div data-testid="skills-empty" style={{ fontSize: 12, color: "var(--cc-muted)", padding: "6px 0" }}>No skills in {tab === "codex" ? "~/.codex/skills" : "~/.claude/skills"}.</div>}
        {skills.map((s) => (
          <div key={s.name} style={{ fontSize: 12, padding: "4px 0" }}><span style={{ fontFamily: MONO }}>{s.name}</span> <span style={{ color: "var(--cc-muted)" }}>{s.description}</span></div>
        ))}
        {!skills.length && <div style={{ fontSize: 12, color: "var(--cc-muted)" }}>No skills found.</div>}
      </div>
    </div>
  );
}
