import React, { useEffect, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent, PointerEvent as ReactPointerEvent } from "react";
import { X } from "lucide-react";
import {
  embedUrl, embedSessionUrl, originOf, stageLabel,
  clampDockWidth, DOCK_MIN_WIDTH, DOCK_MAX_FRACTION, DOCK_WIDTH_KEY,
} from "../utils/orchRuns";
import type { OrchRun } from "../utils/orchRuns";

interface RunDockProps {
  base: string | null | undefined;
  runId?: string | null;
  run?: OrchRun | null;
  sessionId?: string | null;
  sessionName?: string | null;
  onClose: () => void;
}

/**
 * The framework's live picture of one run, docked on the right of the sessions
 * grid. The frame's src is built from `base` and the run at first load ONLY: a
 * later run change is a postMessage (the frame re-points itself), never a reload.
 * Messages from the frame are trusted only from base's origin AND this frame's own
 * window, and every field is rendered as text through stageLabel.
 *
 * Two modes. With `runId` it shows that run. Without one it FOLLOWS `sessionId`
 * (the focused pane): the frame shows that session's newest open run and picks up
 * the next one when it starts, which is what the top bar toggle opens when no run
 * was picked from the Orchestrators list.
 */
export default function RunDock({ base, runId, run, sessionId = null, sessionName = null, onClose }: RunDockProps) {
  const frameRef = useRef<HTMLIFrameElement | null>(null);
  const origin = originOf(base ?? "");
  const [readyN, setReadyN] = useState(0);
  const [embedStage, setEmbedStage] = useState<{ run: string; stage: string } | null>(null);

  // Frame URL: fixed at the run shown when `base` last changed, so a run change
  // never alters src (the postMessage below carries it).
  const [ready, setReady] = useState(false);
  const [frame, setFrame] = useState<{ base: RunDockProps["base"]; run: string | null | undefined; session: string | null }>({ base, run: runId, session: sessionId });
  if (frame.base !== base) {
    setFrame({ base, run: runId, session: sessionId });
    setReady(false);
  }
  const hasTarget = Boolean(frame.run || frame.session);
  const src = !base || !hasTarget ? null
    : frame.run ? embedUrl(base, frame.run) : embedSessionUrl(base, frame.session ?? "");
  // The frame only exists once there is something to show; adopt the first target.
  if (!hasTarget && (runId || sessionId)) setFrame({ base, run: runId, session: sessionId });

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      if (!origin || event.origin !== origin) return;
      const win = frameRef.current?.contentWindow;
      if (!win || event.source !== win) return;
      const data = event.data;
      if (!data || typeof data !== "object") return;
      if (data.type === "plexar-embed-ready") {
        setReady(true);
        setReadyN((n) => n + 1);
      } else if (data.type === "plexar-embed-stage") {
        setEmbedStage({ run: String(data.run ?? ""), stage: typeof data.stage === "string" ? data.stage : "" });
      }
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [origin]);

  useEffect(() => {
    if (!ready || !origin) return;
    const win = frameRef.current?.contentWindow;
    if (!win) return;
    if (runId) win.postMessage({ type: "plexar-run", run: runId }, origin);
    else if (sessionId) win.postMessage({ type: "plexar-session", session: sessionId }, origin);
  }, [ready, readyN, runId, sessionId, origin]);

  // Keep the last open reading so a run that closes still names its task and stage.
  const [last, setLast] = useState<OrchRun | null | undefined>(run);
  if (run && last !== run) setLast(run);
  const shown = run || (last?.run_id === runId ? last : null);
  const following = !runId;
  const closed = !following && !run;
  const stage = following
    ? (embedStage?.stage || null)
    : (embedStage && embedStage.run === runId && embedStage.stage ? embedStage.stage : shown?.stage);

  // Width: the default 42% until the user drags the left edge, then their pixel
  // width, remembered. Owner QA, 2.1.62: "I cannot resize it".
  const dockRef = useRef<HTMLElement | null>(null);
  const [width, setWidth] = useState<number | null>(() => {
    try {
      const stored = Number(localStorage.getItem(DOCK_WIDTH_KEY));
      return Number.isFinite(stored) && stored >= DOCK_MIN_WIDTH ? stored : null;
    } catch { return null; }
  });
  const [dragging, setDragging] = useState(false);
  const rowWidth = () => dockRef.current?.parentElement?.getBoundingClientRect().width || 0;
  const applyWidth = (px: number) => {
    const next = clampDockWidth(px, rowWidth());
    setWidth(next);
    try { localStorage.setItem(DOCK_WIDTH_KEY, String(next)); } catch { /* unpersisted */ }
  };
  const resetWidth = () => {
    setWidth(null);
    try { localStorage.removeItem(DOCK_WIDTH_KEY); } catch { /* unpersisted */ }
  };
  const onDragStart = (e: ReactPointerEvent<HTMLDivElement>) => {
    e.preventDefault();
    // Capture keeps the moves coming to the handle even while the pointer is
    // over the frame, which would otherwise swallow them.
    // It can refuse (no such active pointer); the drag still works while the
    // pointer stays on the handle, and the frame is switched off below anyway.
    try { e.currentTarget.setPointerCapture?.(e.pointerId); } catch { /* uncaptured drag */ }
    setDragging(true);
  };
  const onDragMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging || !dockRef.current) return;
    applyWidth(dockRef.current.getBoundingClientRect().right - e.clientX);
  };
  const onDragEnd = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging) return;
    try { e.currentTarget.releasePointerCapture?.(e.pointerId); } catch { /* was not captured */ }
    setDragging(false);
  };
  const onHandleKey = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.preventDefault();
    const current = dockRef.current?.getBoundingClientRect().width || DOCK_MIN_WIDTH;
    applyWidth(current + (e.key === "ArrowLeft" ? 24 : -24));
  };

  return (
    <aside
      ref={dockRef}
      data-testid="run-dock"
      className="flex flex-col flex-shrink-0 min-h-0"
      style={{
        position: "relative",
        width: width === null ? "42%" : width,
        minWidth: DOCK_MIN_WIDTH,
        maxWidth: `${DOCK_MAX_FRACTION * 100}%`,
        borderLeft: "1px solid var(--border-color)",
        background: "var(--cc-bg)",
      }}
    >
      <div
        data-testid="run-dock-resizer"
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize run view"
        tabIndex={0}
        title="Drag to resize. Double-click to reset."
        onPointerDown={onDragStart}
        onPointerMove={onDragMove}
        onPointerUp={onDragEnd}
        onPointerCancel={onDragEnd}
        onDoubleClick={resetWidth}
        onKeyDown={onHandleKey}
        style={{
          position: "absolute",
          left: -4,
          top: 0,
          bottom: 0,
          width: 9,
          zIndex: 2,
          cursor: "col-resize",
          touchAction: "none",
          background: dragging ? "var(--cc-accent)" : "transparent",
          opacity: dragging ? 0.5 : 1,
        }}
      />
      <div
        className="flex items-center gap-2 flex-shrink-0"
        style={{ height: 30, padding: "0 8px", borderBottom: "1px solid var(--cc-line)" }}
      >
        <span className="truncate flex-1 min-w-0" style={{ fontSize: 12, color: "var(--cc-fg)" }} title={String(shown?.task || "")}>
          {/* The frame shows the live task line itself; repeating it here read as a
              duplicate. Without a frame this header is the only place it appears. */}
          {src ? "Orchestration run" : (String(shown?.task || "") || runId)}
        </span>
        <span style={{ fontSize: 10, color: "var(--cc-accent)" }}>
          {following
            ? (sessionId ? `${sessionName || "This session"}${stage ? ` · ${stageLabel(stage)}` : ""}` : "")
            : closed ? `Run closed${stage ? ` at ${stageLabel(stage)}` : ""}` : stageLabel(stage)}
        </span>
        <button
          type="button"
          onClick={onClose}
          title="Close run dock"
          aria-label="Close run dock"
          className="p-0.5 rounded hover-bg-surface"
          style={{ color: "var(--cc-muted)" }}
        >
          <X size={14} />
        </button>
      </div>
      {src ? (
        <div className="flex-1 min-h-0 w-full" style={{ position: "relative", background: "var(--cc-bg)" }}>
          {/* The frame is the framework's own page and paints white until it has
              loaded (or when it fails to). Keep it invisible until then so the dock
              never flashes an unthemed panel inside the themed UI. */}
          {!ready && (
            <div
              data-testid="run-dock-loading"
              className="flex items-center justify-center"
              style={{ position: "absolute", inset: 0, fontSize: 12, color: "var(--cc-muted)", background: "var(--cc-bg)" }}
            >
              Loading the run view…
            </div>
          )}
          <iframe
            ref={frameRef}
            title="Orchestration run"
            src={src}
            sandbox="allow-scripts allow-same-origin"
            onLoad={() => setReady(true)}
            className="w-full h-full"
            style={{
              border: "none",
              background: "var(--cc-bg)",
              colorScheme: "dark",
              opacity: ready ? 1 : 0,
              pointerEvents: dragging ? "none" : "auto",
            }}
          />
        </div>
      ) : (
        <div className="flex-1 flex items-center justify-center" data-testid="run-dock-empty" style={{ fontSize: 12, color: "var(--cc-muted)", background: "var(--cc-bg)" }}>
          {base ? "Focus a session to see its orchestration run." : "Plexar-Framework is not reachable."}
        </div>
      )}
    </aside>
  );
}
