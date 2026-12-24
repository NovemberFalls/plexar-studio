import { fmtCount, fmtCost } from "../reports/format";
import { Minus, Plus, FlipHorizontal2, ChevronLeft, ChevronRight } from "lucide-react";

function fmt(value: string | number | null | undefined, suffix = ""): string {
  return value === null || value === undefined ? "—" : `${value}${suffix}`;
}

function LayoutCell({ n, active, onClick }: { n: number; active: boolean; onClick?: (n: number) => void }) {
  return (
    <button
      onClick={() => onClick?.(n)}
      title={`${n} pane${n > 1 ? "s" : ""}`}
      aria-label={`${n} pane${n > 1 ? "s" : ""}`}
      aria-pressed={active}
      className="hover-bg-elevated"
      style={{
        width: 24,
        height: 24,
        borderRadius: 4,
        fontSize: 10,
        fontWeight: 500,
        fontFamily: "inherit",
        cursor: "pointer",
        border: "none",
        lineHeight: "24px",
        padding: 0,
        color: active ? "var(--cc-bg)" : "var(--cc-dim, var(--text-secondary))",
        background: active ? "var(--cc-accent, var(--accent))" : "transparent",
      }}
    >
      {n}
    </button>
  );
}

export interface SystemStats {
  cpu?: number | null;
  ramUsed?: number | null;
  ramTotal?: number | null;
  gpu?: number | null;
  vramUsed?: number | null;
  vramTotal?: number | null;
}

interface StatusStripProps {
  connected?: boolean;
  brokerLabel?: string | null;
  cliVersion?: string | number | null;
  appVersion?: string | number | null;
  systemStats?: SystemStats | null;
  bridgeCount?: number;
  todayTokens?: number | string | null;
  todayCost?: number | null;
  zoom?: number | null;
  onZoomIn?: () => void;
  onZoomOut?: () => void;
  layout?: number;
  onLayoutChange?: (n: number) => void;
  page?: number;
  pageCount?: number;
  onPageChange?: (page: number) => void;
  onFlip?: () => void;
}

export default function StatusStrip({
  connected,
  brokerLabel,
  cliVersion,
  appVersion,
  systemStats,
  bridgeCount = 0,
  todayTokens,
  todayCost,
  zoom,
  onZoomIn,
  onZoomOut,
  layout,
  onLayoutChange,
  page = 0,
  pageCount = 1,
  onPageChange,
  onFlip,
}: StatusStripProps) {
  const cpu = systemStats?.cpu ?? null;
  const ramUsed = systemStats?.ramUsed ?? null;
  const ramTotal = systemStats?.ramTotal ?? null;
  const gpu = systemStats?.gpu ?? null;
  const vramUsed = systemStats?.vramUsed ?? null;
  const vramTotal = systemStats?.vramTotal ?? null;

  const ramLabel = ramUsed !== null && ramTotal !== null ? `${ramUsed}/${ramTotal}GB` : "—";
  const gpuLabel = gpu === null || gpu === undefined ? "—" : `${gpu}%${vramUsed !== null && vramTotal !== null ? ` (${vramUsed}/${vramTotal}GB)` : ""}`;

  return (
    <footer
      className="flex items-center justify-between flex-shrink-0"
      style={{
        height: 26,
        padding: "0 12px",
        fontSize: 10,
        color: "var(--cc-muted)",
        background: "var(--cc-bg2)",
        borderTop: "1px solid var(--cc-border)",
      }}
    >
      {/* Left cluster */}
      <div className="flex items-center" style={{ gap: 8 }}>
        <span className="flex items-center" style={{ gap: 4 }}>
          <span
            style={{
              width: 6,
              height: 6,
              borderRadius: 999,
              background: connected ? "var(--cc-ok, var(--green))" : "var(--cc-muted)",
            }}
          />
          <span>
            {brokerLabel || "Broker"} · CLI {fmt(cliVersion)} · v{fmt(appVersion)}
          </span>
        </span>
        <span>CPU {fmt(cpu, "%")}</span>
        <span>RAM {ramLabel}</span>
        <span>GPU {gpuLabel}</span>
        {bridgeCount > 0 && (
          <span style={{ color: "var(--cc-error)" }}>
            {bridgeCount} bridge active
          </span>
        )}
      </div>

      {/* Right cluster */}
      <div className="flex items-center" style={{ gap: 8 }}>
        <span>
          {fmtCount(todayTokens, "—")} tok today · {fmtCost(todayCost, "—")}
        </span>

        {/* Zoom stepper */}
        <div className="flex items-center" style={{ gap: 2 }}>
          <button
            onClick={onZoomOut}
            title="Zoom out"
            aria-label="Zoom out"
            className="hit-24 hover-bg-elevated"
            style={{ padding: 2, color: "var(--cc-muted)", border: "none", background: "transparent" }}
          >
            <Minus size={12} />
          </button>
          {/* px, NOT % — `zoom` is the terminal FONT SIZE (App's terminalZoom),
              which is why the zoom toast renders the same value as "<n>px". */}
          <span style={{ minWidth: 28, textAlign: "center" }}>{fmt(zoom, "px")}</span>
          <button
            onClick={onZoomIn}
            title="Zoom in"
            aria-label="Zoom in"
            className="hit-24 hover-bg-elevated"
            style={{ padding: 2, color: "var(--cc-muted)", border: "none", background: "transparent" }}
          >
            <Plus size={12} />
          </button>
        </div>

        {/* Grid pager: only when the placed sessions overflow one page. */}
        {pageCount > 1 && (
          <div className="flex items-center" style={{ gap: 2 }}>
            <button
              onClick={() => onPageChange?.(page - 1)}
              disabled={page <= 0}
              title="Previous page (Ctrl+Shift+PageUp)"
              aria-keyshortcuts="Control+Shift+PageUp"
              aria-label="Previous page"
              className="hit-24 hover-bg-elevated"
              style={{ padding: 2, color: "var(--cc-muted)", border: "none", background: "transparent", opacity: page <= 0 ? 0.35 : 1 }}
            >
              <ChevronLeft size={12} />
            </button>
            <span style={{ minWidth: 28, textAlign: "center" }}>{page + 1} / {pageCount}</span>
            <button
              onClick={() => onPageChange?.(page + 1)}
              disabled={page >= pageCount - 1}
              title="Next page (Ctrl+Shift+PageDown)"
              aria-keyshortcuts="Control+Shift+PageDown"
              aria-label="Next page"
              className="hit-24 hover-bg-elevated"
              style={{ padding: 2, color: "var(--cc-muted)", border: "none", background: "transparent", opacity: page >= pageCount - 1 ? 0.35 : 1 }}
            >
              <ChevronRight size={12} />
            </button>
          </div>
        )}

        {/* Layout switcher */}
        <div className="flex items-center" style={{ gap: 2 }}>
          {Array.from({ length: 8 }).map((_, i) => {
            const n = i + 1;
            return (
              <LayoutCell key={n} n={n} active={layout === n} onClick={onLayoutChange} />
            );
          })}
        </div>

        <button
          onClick={onFlip}
          title="Flip featured pane"
          aria-label="Flip featured pane"
          className="hit-24 hover-bg-elevated"
          style={{ padding: 2, color: "var(--cc-muted)", border: "none", background: "transparent" }}
        >
          <FlipHorizontal2 size={12} />
        </button>
      </div>
    </footer>
  );
}
