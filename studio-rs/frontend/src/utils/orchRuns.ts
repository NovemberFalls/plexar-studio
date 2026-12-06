/**
 * Pure helpers for the Orchestrators list and the run dock. A "run" is one row of
 * `GET /api/framework/orch-runs` (open runs only); a "session" is a Studio session
 * whose `terminalId` the framework recorded as `orchestrator_session_id`.
 */

export interface OrchWorker { status?: string | null; [extra: string]: unknown }
export interface OrchRun {
  run_id?: string;
  orchestrator_session_id?: string | null;
  updated_at?: string | null;
  started_at?: string | null;
  workers?: OrchWorker[];
  [extra: string]: unknown;
}
export interface OrchestratorRow<S> { run: OrchRun; session: S | null }

const STAGE_LABELS: Record<string, string> = {
  prompt: "Prompt",
  build: "Build",
  workers: "Workers",
  gate: "Gate",
  validate: "Validate",
  final: "Final",
  ship: "Ship",
};

/** Known stages get a label; anything else renders verbatim, never a neighbour's. */
export function stageLabel(stage: unknown): string {
  if (typeof stage !== "string" || !stage) return "";
  return Object.prototype.hasOwnProperty.call(STAGE_LABELS, stage) ? STAGE_LABELS[stage] : stage;
}

function stamp(run: OrchRun | null | undefined): number {
  const t = Date.parse(run?.updated_at || run?.started_at || "");
  return Number.isFinite(t) ? t : 0;
}

/** One row per open run, newest update first: `{ run, session | null }`. */
export function orchestratorRows<S extends { terminalId?: string | null }>(runs: unknown, sessions: S[] | null | undefined): OrchestratorRow<S>[] {
  const list: OrchRun[] = Array.isArray(runs) ? (runs as OrchRun[]) : [];
  const all: S[] = Array.isArray(sessions) ? sessions : [];
  return list
    .filter((run) => run && run.run_id)
    .map((run) => ({
      run,
      session: run.orchestrator_session_id
        ? all.find((s) => s.terminalId === run.orchestrator_session_id) || null
        : null,
    }))
    .sort((a, b) => stamp(b.run) - stamp(a.run));
}

/** The open run a terminal orchestrates, or null. */
export function runForSession(runs: unknown, terminalId: string | null | undefined): OrchRun | null {
  if (!terminalId || !Array.isArray(runs)) return null;
  return (runs as OrchRun[]).find((r) => r.orchestrator_session_id === terminalId) || null;
}

/** Folder name of a run's cwd, for a run with no Studio session. */
export function cwdFolderName(cwd: unknown): string {
  if (typeof cwd !== "string") return "";
  const parts = cwd.split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : cwd;
}

// The framework's worker statuses are WAITING | DISPATCHED | REPORTED | DONE |
// FAILED | BLOCKED | LADDER_EXHAUSTED. Only DISPATCHED is out working.
const ACTIVE_WORKER = new Set<string>(["DISPATCHED"]);

/** Workers still running (not yet reported). */
export function runningWorkerCount(run: OrchRun | null | undefined): number {
  const ws = Array.isArray(run?.workers) ? run.workers : [];
  return ws.filter((w) => ACTIVE_WORKER.has(String(w?.status || "").toUpperCase())).length;
}

/**
 * The one place the dock's frame URL is built, so an embed parameter can be added
 * later. The framework serves /embed for framing; /app refuses it, so there is no
 * fallback to /app.
 */
export function embedUrl(base: unknown, runId: string): string {
  return `${String(base || "").replace(/\/+$/, "")}/embed?run=${encodeURIComponent(runId)}`;
}

/** The embed that follows one session: its newest open run, and later ones as they start. */
export function embedSessionUrl(base: unknown, sessionId: string): string {
  return `${String(base || "").replace(/\/+$/, "")}/embed?session=${encodeURIComponent(sessionId)}`;
}

/** Origin of the framework base, or null when it is not a URL. */
export function originOf(base: string): string | null {
  try {
    return new URL(base).origin;
  } catch {
    return null;
  }
}

/* Run dock width. The floor is the narrowest the framework's embed is laid out for;
   the ceiling leaves the terminal grid a quarter of the row at least. */
export const DOCK_MIN_WIDTH = 360;
export const DOCK_MAX_FRACTION = 0.75;
export const DOCK_WIDTH_KEY = "cockpit-run-dock-width";

/** A dragged width held between the floor and the ceiling for a row this wide. */
export function clampDockWidth(px: number, rowWidth: number): number {
  const ceiling = rowWidth > 0 ? Math.max(DOCK_MIN_WIDTH, Math.floor(rowWidth * DOCK_MAX_FRACTION)) : Infinity;
  const wanted = Number.isFinite(px) ? Math.round(px) : DOCK_MIN_WIDTH;
  return Math.min(ceiling, Math.max(DOCK_MIN_WIDTH, wanted));
}
