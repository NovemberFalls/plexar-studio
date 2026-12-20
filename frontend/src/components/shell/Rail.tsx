import type { LucideIcon } from "lucide-react";
import { LayoutGrid, FolderOpen, List, Cpu, ChartColumn, MessageSquare, ListChecks, Settings, Bell, History } from "lucide-react";
import { LogoMark } from "../ActivityRail";

// This list is RAIL ITEMS, and ONE of them is not a destination: PROJECTS
// toggles the drawer (see isActive below) rather than replacing the content
// area. Everything else, CHAT and TASKS included, is a real section.
const SECTIONS: { id: string; label: string; icon: LucideIcon }[] = [
  { id: "work", label: "Work", icon: LayoutGrid },
  { id: "projects", label: "Projects", icon: FolderOpen },
  { id: "chat", label: "Chat", icon: MessageSquare },
  { id: "tasks", label: "Tasks", icon: ListChecks },
  { id: "attention", label: "Needs you", icon: Bell },
  { id: "fleet", label: "Fleet", icon: List },
  { id: "engine", label: "Engine", icon: Cpu },
  { id: "runlog", label: "Run log", icon: History },
  { id: "reports", label: "Reports", icon: ChartColumn },
];

/** `pressure` was removed 2026-08-03 with the spill policy that defined it --
 *  it meant "predicted wait has reached the spill trigger", and there is no
 *  trigger any more. The map is left as the ONLY list of states this dot can
 *  show, so an unknown status renders no dot rather than a stale colour. */
const ENGINE_STATUS_COLOR: Record<string, string> = {
  serving: "var(--cc-ok)",
  down: "var(--cc-error)",
};

/** Single rail item: 56px wide, icon above a 10px/500 label.
 *  `badge` (B10) is the TASKS pending-approvals count — rendered in the same
 *  top-right spot as `statusDot`, styled the same way (small, glowing,
 *  currentColor), just carrying a number instead of a bare dot. Omitted
 *  (hidden) rather than shown as 0, same honesty rule as `statusDot`. */
interface RailItemProps {
  id: string;
  label: string;
  icon: LucideIcon;
  active: boolean;
  onClick?: (id: string) => void;
  statusDot?: string | null;
  badge?: number | null;
}

function RailItem({ id, label, icon: Icon, active, onClick, statusDot, badge }: RailItemProps) {
  return (
    <button
      onClick={() => onClick?.(id)}
      title={label}
      aria-label={label.toUpperCase()}
      aria-current={active ? "page" : undefined}
      className="hover-bg-elevated"
      style={{
        position: "relative",
        display: "flex",
        flexDirection: "column",
        alignItems: "center",
        justifyContent: "center",
        gap: 4,
        width: 56,
        padding: "8px 0",
        borderRadius: 8,
        cursor: "pointer",
        fontFamily: "inherit",
        background: active
          ? "color-mix(in srgb, var(--cc-accent) 14%, transparent)"
          : "transparent",
        border: active
          ? "1px solid color-mix(in srgb, var(--cc-accent) 32%, transparent)"
          : "1px solid transparent",
        color: active ? "var(--cc-accent)" : "var(--cc-muted)",
      }}
    >
      <Icon size={16} strokeWidth={1.5} />
      <span style={{ fontSize: 10, fontWeight: 500, whiteSpace: "nowrap" }}>{label}</span>
      {statusDot && (
        <span
          aria-hidden="true"
          style={{
            position: "absolute",
            top: 4,
            right: 8,
            width: 6,
            height: 6,
            borderRadius: 999,
            background: statusDot,
          }}
        />
      )}
      {badge != null && (
        <span
          aria-label={`${badge} pending approval${badge === 1 ? "" : "s"}`}
          style={{
            position: "absolute",
            top: 2,
            right: 4,
            minWidth: 12,
            height: 12,
            padding: "0 3px",
            borderRadius: 999,
            background: "var(--cc-error)",
            color: "var(--cc-bg)",
            fontSize: 10,
            fontWeight: 600,
            lineHeight: "12px",
            textAlign: "center",
          }}
        >
          {badge}
        </span>
      )}
    </button>
  );
}

/**
 * 64px vertical shell rail: logo, primary section nav, settings pinned to
 * the bottom, and a user avatar. Presentational only — all state and
 * navigation live in the parent (App.jsx).
 */
interface RailProps {
  activeSection?: string;
  onSelectSection?: (id: string) => void;
  engineStatus?: string | null;
  tasksBadge?: number | null;
  attentionBadge?: number | null;
  user?: { name?: string | null } | null;
  projectsDrawerOpen?: boolean;
}

export default function Rail({ activeSection, onSelectSection, engineStatus, tasksBadge = null, attentionBadge = null, user, projectsDrawerOpen = false }: RailProps) {
  const initial = user?.name ? user.name.trim().charAt(0).toUpperCase() || "?" : "?";
  // PROJECTS is a DRAWER toggle, not a destination — it overlays Workspace
  // rather than replacing the content area, so `activeSection` never becomes
  // "projects". Its lit state tracks the drawer instead, which is why it cannot
  // just fall out of the activeSection comparison below. Two items can therefore
  // be lit at once (e.g. WORK + PROJECTS), and that is correct: you are in
  // Workspace with the tree open.
  const isActive = (id: string) => (id === "projects" ? Boolean(projectsDrawerOpen) : activeSection === id);

  return (
    <div
      style={{
        width: 64,
        flexShrink: 0,
        background: "var(--cc-bg2)",
        borderRight: "1px solid var(--cc-border)",
        padding: "8px 0",
        display: "flex",
        flexDirection: "column",
        alignItems: "center",
        gap: 8,
      }}
    >
      <div style={{ display: "flex", flexShrink: 0 }}>
        <LogoMark size={28} />
      </div>

      <div style={{ display: "flex", flexDirection: "column", alignItems: "center", gap: 4 }}>
        {SECTIONS.map((s) => (
          <RailItem
            key={s.id}
            id={s.id}
            label={s.label}
            icon={s.icon}
            active={isActive(s.id)}
            onClick={onSelectSection}
            statusDot={s.id === "engine" && engineStatus ? ENGINE_STATUS_COLOR[engineStatus] : null}
            badge={s.id === "tasks" ? tasksBadge : s.id === "attention" ? attentionBadge : null}
          />
        ))}
      </div>

      <div style={{ flex: 1 }} />

      <RailItem
        id="settings"
        label="Settings"
        icon={Settings}
        active={activeSection === "settings"}
        onClick={onSelectSection}
      />

      <div
        title={user?.name || "No user"}
        aria-label={user?.name ? `Signed in as ${user.name}` : "No user signed in"}
        style={{
          width: 26,
          height: 26,
          borderRadius: 999,
          background: "var(--cc-elev)",
          border: "1px solid var(--cc-border)",
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
          fontSize: 11,
          fontWeight: 600,
          color: "var(--cc-fg)",
          flexShrink: 0,
        }}
      >
        {initial}
      </div>
    </div>
  );
}
