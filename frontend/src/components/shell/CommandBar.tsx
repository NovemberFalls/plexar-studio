import { useState } from "react";
import type { ReactNode } from "react";
import { Search } from "lucide-react";
import UsageLimitsPill from "../UsageLimitsPill";
import type { UsageLimitsSession } from "../UsageLimitsPill";

// Presentational-only command bar for the Workspace shell. All click handlers
// (palette open, defaults popover open) are owned by the caller (App.jsx);
// this component just renders the 44px bar per the redesign handoff.
//
// Exception: the usage pill's popover open/closed is local view state, not app
// state — nothing outside this bar reacts to it, so threading it through
// App.jsx would be ceremony. The pill belongs HERE rather than in TopBar
// because TopBar only renders inside the DEFAULTS dropdown; anything placed
// there is invisible until the user opens that popover, which defeats the
// point of an at-a-glance quota readout.

function PaletteTrigger({ onOpenPalette }: { onOpenPalette?: () => void }) {
  return (
    <button
      type="button"
      className="hover-bg-elevated"
      onClick={onOpenPalette}
      title="Search sessions, run a command… (Ctrl K)"
      aria-label="Open command palette"
      aria-keyshortcuts="Control+K"
      style={{
        width: 320,
        height: 28,
        borderRadius: 8,
        background: "var(--cc-surface)",
        border: "1px solid var(--cc-border)",
        display: "flex",
        alignItems: "center",
        gap: 8,
        padding: "0 8px",
        cursor: "pointer",
        color: "var(--cc-dim)",
        fontFamily: "inherit",
      }}
    >
      <Search size={12} style={{ flexShrink: 0 }} />
      <span
        style={{
          flex: 1,
          textAlign: "left",
          fontSize: 11,
          color: "var(--cc-muted)",
          overflow: "hidden",
          textOverflow: "ellipsis",
          whiteSpace: "nowrap",
        }}
      >
        Search sessions, run a command…
      </span>
      <span
        style={{
          flexShrink: 0,
          fontSize: 10,
          borderRadius: 4,
          background: "var(--cc-elev)",
          color: "var(--cc-muted)",
          padding: "2px 4px",
          fontWeight: 500,
        }}
      >
        Ctrl K
      </span>
    </button>
  );
}

interface CommandBarProps {
  title?: ReactNode;
  workspaceName?: ReactNode;
  onOpenPalette?: () => void;
  controls?: ReactNode;
  usageSession?: UsageLimitsSession | null;
}

export default function CommandBar({
  title,
  workspaceName,
  onOpenPalette,
  // The session controls (model, permission mode, effort, fast, engine, key,
  // avatar, panel toggles) rendered inline. Previously these lived in a TopBar
  // that only appeared as a DROP-DOWN under a "DEFAULTS" pill -- so the bar
  // showed `claude-opus-5[1m] bypassPermissions low` as dead text while the
  // controls that set them were hidden one click away. One bar, one copy of
  // each control.
  controls,
  usageSession = null,
}: CommandBarProps) {
  const [limitsOpen, setLimitsOpen] = useState(false);

  return (
    <div
      style={{
        height: 46,
        flexShrink: 0,
        padding: "0 12px 0 16px",
        display: "flex",
        alignItems: "center",
        background: "var(--cc-bg)",
        borderBottom: "1px solid var(--cc-border)",
      }}
    >
      <div style={{ flex: 1, display: "flex", alignItems: "center", gap: 8, minWidth: 0 }}>
        <span
          style={{
            fontSize: 13,
            fontWeight: 500,
            color: "var(--cc-dim)",
            whiteSpace: "nowrap",
            overflow: "hidden",
            textOverflow: "ellipsis",
          }}
        >
          {title}
        </span>
        {workspaceName && (
          <span
            style={{
              fontSize: 11,
              color: "var(--cc-muted)",
              whiteSpace: "nowrap",
              overflow: "hidden",
              textOverflow: "ellipsis",
            }}
          >
            {workspaceName}
          </span>
        )}
        <div style={{ flex: 1 }} />
        <UsageLimitsPill
          session={usageSession}
          open={limitsOpen}
          onToggle={() => setLimitsOpen((v) => !v)}
          onClose={() => setLimitsOpen(false)}
        />
        {/* TopBar portals its view/machine controls here; session controls stay right. */}
        <div id="commandbar-leading" style={{ display: "flex", alignItems: "center", marginRight: 8 }} />
      </div>

      <PaletteTrigger onOpenPalette={onOpenPalette} />

      <div style={{ flex: 1, display: "flex", alignItems: "center", justifyContent: "flex-end", gap: 8, marginLeft: 8 }}>
        {controls}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Command palette (Ctrl K). The caller owns the command list; this component
// owns only the query, the highlighted row and keyboard handling. Running a
// command always closes the palette.

export interface PaletteCommand {
  id: string;
  label: string;
  hint?: string;
  run: () => void;
}

interface CommandPaletteProps {
  open: boolean;
  commands: PaletteCommand[];
  onClose: () => void;
}

// eslint-disable-next-line react-refresh/only-export-components -- a pure helper exported for its unit test
export function filterCommands(commands: PaletteCommand[], query: string): PaletteCommand[] {
  const q = query.trim().toLowerCase();
  if (!q) return commands;
  return commands.filter((c) => `${c.label} ${c.hint ?? ""}`.toLowerCase().includes(q));
}

export function CommandPalette({ open, commands, onClose }: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  if (!open) return null;
  const shown = filterCommands(commands, query);
  const idx = Math.min(active, Math.max(shown.length - 1, 0));
  const runAt = (i: number) => {
    const cmd = shown[i];
    if (!cmd) return;
    setQuery("");
    setActive(0);
    onClose();
    cmd.run();
  };
  const close = () => { setQuery(""); setActive(0); onClose(); };
  return (
    <div
      role="presentation"
      onMouseDown={(e) => { if (e.target === e.currentTarget) close(); }}
      style={{
        position: "fixed", inset: 0, zIndex: 1000, background: "rgba(0,0,0,0.4)",
        display: "flex", justifyContent: "center", alignItems: "flex-start", paddingTop: 80,
      }}
    >
      <div
        role="dialog"
        aria-label="Command palette"
        style={{
          width: 520, maxWidth: "calc(100vw - 32px)", background: "var(--cc-surface)",
          border: "1px solid var(--cc-border)", borderRadius: 10, overflow: "hidden",
        }}
      >
        <input
          autoFocus
          aria-label="Search commands"
          placeholder="Search sessions, run a command…"
          value={query}
          onChange={(e) => { setQuery(e.target.value); setActive(0); }}
          onKeyDown={(e) => {
            if (e.key === "Escape") { e.preventDefault(); close(); }
            else if (e.key === "ArrowDown") { e.preventDefault(); setActive(Math.min(idx + 1, shown.length - 1)); }
            else if (e.key === "ArrowUp") { e.preventDefault(); setActive(Math.max(idx - 1, 0)); }
            else if (e.key === "Enter") { e.preventDefault(); runAt(idx); }
          }}
          style={{
            width: "100%", padding: "10px 12px", background: "var(--cc-bg)", color: "var(--cc-fg)",
            border: "none", borderBottom: "1px solid var(--cc-border)", outline: "none",
            fontFamily: "inherit", fontSize: 12,
          }}
        />
        <div role="listbox" style={{ maxHeight: 360, overflowY: "auto" }}>
          {shown.length === 0 && (
            <div style={{ padding: "8px 12px", fontSize: 11, color: "var(--cc-muted)" }}>No matches</div>
          )}
          {shown.map((c, i) => (
            <div
              key={c.id}
              role="option"
              aria-selected={i === idx}
              onMouseEnter={() => setActive(i)}
              onClick={() => runAt(i)}
              style={{
                padding: "8px 12px", fontSize: 12, cursor: "pointer", display: "flex", gap: 8,
                background: i === idx ? "var(--cc-elev)" : "transparent", color: "var(--cc-fg)",
              }}
            >
              <span style={{ flex: 1 }}>{c.label}</span>
              {c.hint && <span style={{ fontSize: 10, color: "var(--cc-muted)" }}>{c.hint}</span>}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
