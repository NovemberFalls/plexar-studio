import type { LucideIcon } from "lucide-react";
import { Pencil, Brain, CircleHelp, CircleCheck, CircleX, Loader, Clock } from "lucide-react";

interface StateIconEntry {
  icon: LucideIcon;
  color: string;
  className: string;
}

const stateIconMap: Record<string, StateIconEntry> = {
  busy: { icon: Pencil, color: "var(--accent)", className: "state-icon-busy" },
  thinking: { icon: Brain, color: "var(--accent)", className: "state-icon-busy" },
  waiting: { icon: CircleHelp, color: "var(--yellow)", className: "" },
  idle: { icon: CircleCheck, color: "var(--green)", className: "" },
  running: { icon: CircleCheck, color: "var(--green)", className: "" },
  history: { icon: Clock, color: "var(--text-muted)", className: "" },
  error: { icon: CircleX, color: "var(--red)", className: "" },
  starting: { icon: Loader, color: "var(--text-muted)", className: "state-icon-spin" },
};

interface StateIconProps {
  state?: string | null;
  size?: number;
  color?: string;
}

export default function StateIcon({ state, size = 12, color }: StateIconProps) {
  const entry = (state ? stateIconMap[state] : undefined) ?? stateIconMap.idle;
  const Icon = entry.icon;
  return (
    <Icon
      size={size}
      style={{ color: color || entry.color, flexShrink: 0 }}
      className={entry.className}
    />
  );
}
