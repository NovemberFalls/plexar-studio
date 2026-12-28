export type AgentRole =
  | "lead"
  | "research"
  | "code"
  | "test"
  | "plan"
  | "design"
  | "art"
  | "audio"
  | "docs"
  | "data"
  | "game"
  | "ops";

export type AgentMood =
  | "waiting"
  | "long_tool"
  | "working"
  | "thinking"
  | "celebrating"
  | "error"
  | "idle";

export type LiveCardId = "agents" | "steps" | "pictures" | "roadmap";

export interface RunLogEntry {
  id: string;
  kind: string;
  parent_title?: string | null;
  parent_session_id?: string | null;
  cwd?: string | null;
  description?: string | null;
  model?: string | null;
  started?: string | null;
  ended?: string | null;
  status?: string | null;
  result_preview?: string | null;
  transcript_path?: string | null;
  cost_usd?: number | null;
  ts?: string | number | null;
}

export type HistoricalMedians = Record<string, number>;

export interface EtaEstimate {
  remainingMs: number | null;
  progressPct: number | null;
  label: string;
}

export interface RoleMeta {
  role: AgentRole;
  label: string;
  color: string;
  bg: string;
}

export const LINGER_MS = 8000;
export const LONG_TOOL_MS = 20000;
export const CHIME_STORAGE_KEY = "cockpit-live-chime";
export const LIVE_CARD_ORDER_KEY = "cockpit-live-card-order";
export const DEFAULT_CARD_ORDER: LiveCardId[] = ["agents", "steps", "pictures", "roadmap"];

const ROLE_DEFS: Record<AgentRole, { label: string; color: string }> = {
  lead: { label: "Lead", color: "var(--cc-accent)" },
  research: { label: "Research", color: "var(--cc-thinking)" },
  code: { label: "Code", color: "var(--cc-working)" },
  test: { label: "Test", color: "var(--cc-ok)" },
  plan: { label: "Plan", color: "var(--cc-macro)" },
  design: { label: "Design", color: "var(--cc-a-image)" },
  art: { label: "Art", color: "var(--cc-fn)" },
  audio: { label: "Audio", color: "var(--cc-type)" },
  docs: { label: "Docs", color: "var(--cc-a-code)" },
  data: { label: "Data", color: "var(--cc-num)" },
  game: { label: "Game", color: "var(--cc-idle)" },
  ops: { label: "Ops", color: "var(--cc-waiting)" },
};

const EXACT_AGENT_ROLES: Record<string, AgentRole> = {
  explore: "research",
  "web-fetch": "research",
  "claude-code-guide": "research",
  plan: "plan",
  "statusline-setup": "ops",
  lead: "lead",
};

const ROLE_KEYWORDS: Array<[AgentRole, RegExp]> = [
  ["game", /\b(game|unity|unreal|godot|shader|gameplay|level|physics|npc)\b/i],
  ["art", /\b(art|mesh|model|blender|texture|sprite|sculpt|rig|armour|armor|weapon|3d|render)\b/i],
  ["audio", /\b(audio|sound|sfx|music|voice|foley|mix|mixer|wav|mp3|earshot|chime)\b/i],
  ["design", /\b(design|ui|ux|css|layout|figma|style|theme|typography|mockup|wireframe)\b/i],
  ["test", /\b(test|tests|testing|vitest|jest|pytest|qa|verify|spec|assert|check|audit|lint|clippy)\b/i],
  ["plan", /\b(plan|planning|architect|architecture|roadmap|rfc|brief|outline|backlog|strategy)\b/i],
  ["data", /\b(data|sql|schema|migration|dataset|csv|query|database|db|analytics|json)\b/i],
  ["docs", /\b(doc|docs|readme|wiki|changelog|guide|markdown|manual|documentation|notes)\b/i],
  ["ops", /\b(ops|deploy|ci|cd|docker|infra|release|monitor|pipeline|server|shell|git|statusline)\b/i],
  ["research", /\b(research|explore|search|find|survey|investigate|fetch|web|read|inspect|browse)\b/i],
  ["code", /\b(code|implement|fix|refactor|patch|edit|write|bug|feature|build|compile)\b/i],
];

function roleMeta(role: AgentRole): RoleMeta {
  const { label, color } = ROLE_DEFS[role];
  return { role, label, color, bg: `color-mix(in srgb, ${color} 14%, transparent)` };
}

export function classifyAgentRole(input: {
  agentType?: string | null;
  description?: string | null;
  model?: string | null;
  harness?: string | null;
}): RoleMeta {
  const rawType = (input.agentType ?? "").trim().toLowerCase();
  if (rawType && Object.prototype.hasOwnProperty.call(EXACT_AGENT_ROLES, rawType)) {
    return roleMeta(EXACT_AGENT_ROLES[rawType]);
  }
  const haystack = `${input.description ?? ""} ${rawType}`.trim();
  if (haystack) {
    for (const [role, re] of ROLE_KEYWORDS) {
      if (re.test(haystack)) return roleMeta(role);
    }
  }
  return roleMeta(rawType ? "code" : "lead");
}

const WAITING_RE = /\b(waiting|approval|needs_approval|needs-approval|needs_you|needs-you|blocked|prompt)\b/i;
const ERROR_RE = /\b(error|failed|fail|crash|crashed|ladder_exhausted)\b/i;
const DONE_RE = /\b(done|completed|complete|reported|success|succeeded)\b/i;
const THINKING_RE = /\b(thinking)\b/i;
const WORKING_RE = /\b(busy|working|running|active|dispatched|in_progress|streaming)\b/i;

export function deriveAgentMood(input: {
  status?: string | null;
  activityState?: string | null;
  startedAtMs?: number | null;
  endedAtMs?: number | null;
  nowMs?: number;
}): AgentMood {
  const nowMs = input.nowMs ?? Date.now();
  const state = `${input.activityState ?? ""} ${input.status ?? ""}`.trim();
  if (!state) return "idle";
  if (WAITING_RE.test(state)) return "waiting";
  if (ERROR_RE.test(state)) return "error";
  if (DONE_RE.test(state)) {
    if (input.endedAtMs != null && Number.isFinite(input.endedAtMs) && nowMs - input.endedAtMs < LINGER_MS) {
      return "celebrating";
    }
    return "idle";
  }
  if (THINKING_RE.test(state)) return "thinking";
  if (WORKING_RE.test(state)) {
    if (input.startedAtMs != null && Number.isFinite(input.startedAtMs) && nowMs - input.startedAtMs >= LONG_TOOL_MS) {
      return "long_tool";
    }
    return "working";
  }
  return "idle";
}

export function formatElapsed(ms: number): string {
  const safe = Number.isFinite(ms) && ms > 0 ? ms : 0;
  const totalSec = Math.floor(safe / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  if (totalSec < 3600) {
    const m = Math.floor(totalSec / 60);
    const s = totalSec % 60;
    return `${m}m ${String(s).padStart(2, "0")}s`;
  }
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  return `${h}h ${String(m).padStart(2, "0")}m`;
}

function median(values: number[]): number {
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

const MIN_VALID_RUN_MS = 1000;
const MAX_VALID_RUN_MS = 4 * 3600 * 1000;

export function computeHistoricalMedians(runs: readonly RunLogEntry[]): HistoricalMedians {
  const buckets = new Map<string, number[]>();
  const push = (key: string, d: number) => {
    let arr = buckets.get(key);
    if (!arr) {
      arr = [];
      buckets.set(key, arr);
    }
    arr.push(d);
  };
  for (const run of runs) {
    if (!run || !run.started || !run.ended || !run.kind) continue;
    const startMs = Date.parse(run.started);
    const endMs = Date.parse(run.ended);
    const d = endMs - startMs;
    if (!Number.isFinite(d) || d < MIN_VALID_RUN_MS || d > MAX_VALID_RUN_MS) continue;
    const { role } = classifyAgentRole({
      agentType: run.kind,
      description: run.description,
      model: run.model,
    });
    push(run.kind, d);
    push(`${run.kind}:${role}`, d);
  }
  const out: HistoricalMedians = {};
  for (const [k, vals] of buckets.entries()) {
    out[k] = median(vals);
  }
  return out;
}

export function estimateAgentEta(input: {
  kind?: string;
  role: AgentRole;
  elapsedMs: number;
  doneSteps?: number;
  totalSteps?: number;
  medians?: HistoricalMedians;
}): EtaEstimate {
  const elapsedMs = Number.isFinite(input.elapsedMs) && input.elapsedMs > 0 ? input.elapsedMs : 0;
  const doneSteps = input.doneSteps ?? 0;
  const totalSteps = input.totalSteps ?? 0;
  const hasChecklist = totalSteps > 0 && doneSteps > 0;
  const share = hasChecklist ? Math.min(1, doneSteps / totalSteps) : 0;

  if (totalSteps > 0 && doneSteps >= totalSteps) {
    return { remainingMs: 0, progressPct: 100, label: "almost done" };
  }

  const paceTotal = hasChecklist && elapsedMs > 0 && share >= 0.2 ? elapsedMs / share : null;
  const medianMs =
    input.medians && input.kind
      ? (input.medians[`${input.kind}:${input.role}`] ?? input.medians[input.kind] ?? null)
      : null;

  let total: number | null = null;
  if (paceTotal != null && medianMs != null) {
    total = share * paceTotal + (1 - share) * medianMs;
  } else if (paceTotal != null) {
    total = paceTotal;
  } else if (medianMs != null) {
    total = medianMs;
  }

  if (total == null) {
    return {
      remainingMs: null,
      progressPct: hasChecklist ? Math.round(share * 100) : null,
      label: "estimating…",
    };
  }

  const remainingMs = total - elapsedMs;
  const rawPct = hasChecklist ? share * 100 : (elapsedMs / total) * 100;
  const progressPct = Math.min(95, Math.max(0, Math.round(rawPct)));

  let label: string;
  if (remainingMs <= 0) {
    label = "longer than usual";
  } else if (remainingMs < 10_000) {
    label = "almost done";
  } else if (remainingMs < 90_000) {
    label = `≈ ${Math.round(remainingMs / 10_000) * 10} s left`;
  } else if (remainingMs < 5_400_000) {
    label = `≈ ${Math.round(remainingMs / 60_000)} min left`;
  } else {
    label = `≈ ${Math.round(remainingMs / 3_600_000)} h left`;
  }

  return { remainingMs, progressPct, label };
}

export function isChimeEnabled(): boolean {
  try {
    const raw = window.localStorage.getItem(CHIME_STORAGE_KEY);
    if (raw === null) return true;
    return raw !== "0" && raw !== "false";
  } catch {
    return true;
  }
}

export function setChimeEnabled(enabled: boolean): void {
  try {
    window.localStorage.setItem(CHIME_STORAGE_KEY, enabled ? "1" : "0");
  } catch {
    // ignore storage errors
  }
}

export function playStatusChime(kind: "done" | "waiting"): void {
  try {
    if (typeof window === "undefined") return;
    const w = window as unknown as {
      AudioContext?: typeof AudioContext;
      webkitAudioContext?: typeof AudioContext;
    };
    const Ctor = w.AudioContext || w.webkitAudioContext;
    if (!Ctor) return;
    const ctx = new Ctor();
    const now = ctx.currentTime;
    const notes: Array<[number, number, number]> =
      kind === "done"
        ? [
            [523.25, 0, 0.14], // C5
            [783.99, 0.11, 0.22], // G5
          ]
        : [
            [440, 0, 0.12], // A4
            [659.25, 0.14, 0.12], // E5
            [440, 0.32, 0.12], // A4
            [659.25, 0.46, 0.18], // E5
          ];

    for (const [freq, offset, dur] of notes) {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq, now + offset);
      gain.gain.setValueAtTime(0.0001, now + offset);
      gain.gain.exponentialRampToValueAtTime(0.055, now + offset + 0.015);
      gain.gain.exponentialRampToValueAtTime(0.0001, now + offset + dur);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start(now + offset);
      osc.stop(now + offset + dur + 0.02);
    }
    window.setTimeout(() => {
      try {
        void ctx.close();
      } catch {
        // ignore close failure
      }
    }, 900);
  } catch {
    // safe no-op when audio is blocked or unavailable
  }
}

const VALID_CARD_IDS = new Set<LiveCardId>(DEFAULT_CARD_ORDER);

function normalizeCardOrder(raw: unknown): LiveCardId[] {
  const out: LiveCardId[] = [];
  if (Array.isArray(raw)) {
    for (const item of raw) {
      if (typeof item === "string" && VALID_CARD_IDS.has(item as LiveCardId)) {
        const id = item as LiveCardId;
        if (!out.includes(id)) out.push(id);
      }
    }
  }
  for (const id of DEFAULT_CARD_ORDER) {
    if (!out.includes(id)) out.push(id);
  }
  return out;
}

export function loadCardOrder(): LiveCardId[] {
  try {
    const raw = window.localStorage.getItem(LIVE_CARD_ORDER_KEY);
    if (!raw) return [...DEFAULT_CARD_ORDER];
    return normalizeCardOrder(JSON.parse(raw));
  } catch {
    return [...DEFAULT_CARD_ORDER];
  }
}

export function saveCardOrder(order: LiveCardId[]): void {
  try {
    window.localStorage.setItem(LIVE_CARD_ORDER_KEY, JSON.stringify(normalizeCardOrder(order)));
  } catch {
    // ignore storage errors
  }
}

export function moveCardOrder(order: readonly LiveCardId[], id: LiveCardId, dir: -1 | 1): LiveCardId[] {
  const next = [...order];
  const idx = next.indexOf(id);
  if (idx === -1) return next;
  const target = idx + dir;
  if (target < 0 || target >= next.length) return next;
  const tmp = next[target];
  next[target] = next[idx];
  next[idx] = tmp;
  return next;
}

export function resetCardOrder(): LiveCardId[] {
  const fresh = [...DEFAULT_CARD_ORDER];
  saveCardOrder(fresh);
  return fresh;
}
