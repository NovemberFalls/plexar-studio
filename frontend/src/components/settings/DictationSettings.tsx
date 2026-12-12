/**
 * DictationSettings -- Settings > System > Dictation.
 *
 * Dictation is local only: speech is transcribed on this computer by a Whisper
 * model the user downloads here. The choices (on/off, model, device, language,
 * vocabulary) go through the shell's draft + `Save changes` like every other
 * page. Downloads are different: they are immediate actions on the server, not
 * intent, so they never touch the draft.
 *
 * GET /api/dictation/status is read on mount and polled every second ONLY while
 * some target is downloading or verifying. A settings page is not a dashboard;
 * the timer exists for as long as a progress bar does, and is cleared on unmount.
 *
 * The server's `note`, `error` and `gpu.error` strings are rendered verbatim.
 * Paraphrasing them would drop the specifics that say what to do next.
 *
 * Props (same contract as every other Settings page):
 *   get(dottedPath, fallback) -> current DRAFT value
 *   setField(dottedPath, value) -> record an unsaved edit
 *   isDirty(dottedPath) -> bool, prefix-aware
 */

import { useCallback, useEffect, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import type useSettings from "../../hooks/useSettings";

type SettingsApi = ReturnType<typeof useSettings>;

/** One download target (a model, or the GPU runtime). */
interface TargetEntry {
  id?: string;
  label?: string;
  note?: string;
  size_bytes?: number;
  state?: string;
  done_bytes?: number;
  total_bytes?: number;
  error?: string | null;
}

/** A model row always carries its id. */
interface ModelTarget extends TargetEntry {
  id: string;
}

/** GET /api/dictation/status (see contract other-routes.md). */
interface DictationStatus {
  engine?: { available?: boolean; error?: string | null };
  models?: ModelTarget[];
  gpu?: { detected?: boolean | null; error?: string | null; runtime?: TargetEntry; supported?: boolean; devices?: { index: number; name: string }[] };
  last?: { audio_seconds?: number; seconds?: number; device?: string | null } | null;
  [extra: string]: unknown;
}

const ACCENT_FG = "#0f1216";
const DIRTY = "var(--cc-waiting)";
const tint = (token: string, pct: number) => `color-mix(in srgb, ${token} ${pct}%, transparent)`;

const PATHS = {
  enabled: "dictation.enabled",
  model: "dictation.model",
  device: "dictation.device",
  language: "dictation.language",
  vocabulary: "dictation.vocabulary",
};

const VOCAB_MAX = 500;
const POLL_MS = 1000;

const LANGUAGES = [
  { key: "en", label: "English" },
  { key: "", label: "Detect automatically" },
  { key: "es", label: "Spanish" },
  { key: "fr", label: "French" },
  { key: "de", label: "German" },
  { key: "it", label: "Italian" },
  { key: "pt", label: "Portuguese" },
  { key: "nl", label: "Dutch" },
  { key: "pl", label: "Polish" },
  { key: "ru", label: "Russian" },
  { key: "tr", label: "Turkish" },
  { key: "uk", label: "Ukrainian" },
  { key: "hi", label: "Hindi" },
  { key: "ja", label: "Japanese" },
  { key: "ko", label: "Korean" },
  { key: "zh", label: "Chinese" },
];

const CARD: CSSProperties = {
  borderRadius: 12,
  background: "var(--cc-surface)",
  border: "1px solid var(--cc-border)",
  padding: 16,
};

const COLUMN: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: 16,
  flex: "1 1 520px",
  maxWidth: 900,
  minWidth: 0,
};

const BTN: CSSProperties = {
  height: 24,
  padding: "0 10px",
  borderRadius: 7,
  background: "var(--cc-elev)",
  border: "1px solid var(--cc-border)",
  color: "var(--cc-fg)",
  fontFamily: "inherit",
  fontSize: 10,
  fontWeight: 700,
  cursor: "pointer",
  flexShrink: 0,
};

/** MB / GB with one decimal. */
function formatBytes(n: unknown): string {
  const v = Number(n);
  if (!Number.isFinite(v) || v < 0) return "0.0 MB";
  const mb = v / (1024 * 1024);
  if (mb >= 1024) return `${(mb / 1024).toFixed(1)} GB`;
  return `${mb.toFixed(1)} MB`;
}

function isActive(state: string | undefined): boolean {
  return state === "downloading" || state === "verifying";
}

function SectionHeader({ label, note }: { label: string; note?: string }) {
  return (
    <div style={{ marginBottom: 10 }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
        <span style={{ fontSize: 12, fontWeight: 700, color: "var(--cc-fg)" }}>{label}</span>
        <span style={{ flex: 1, height: 1, background: "var(--cc-line)" }} aria-hidden="true" />
      </div>
      {note && (
        <div style={{ fontSize: 11, color: "var(--cc-muted)", marginTop: 4, lineHeight: 1.5 }}>
          {note}
        </div>
      )}
    </div>
  );
}

function Switch({ on, onChange, label, testId, disabled }: { on: boolean; onChange: (next: boolean) => void; label: string; testId?: string; disabled?: boolean }) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={Boolean(on)}
      aria-disabled={disabled || undefined}
      aria-label={label}
      data-testid={testId}
      title={label}
      onClick={() => {
        if (!disabled) onChange(!on);
      }}
      style={{
        width: 30,
        height: 16,
        borderRadius: 999,
        flexShrink: 0,
        position: "relative",
        border: "1px solid var(--cc-border)",
        background: on ? "var(--cc-accent)" : "var(--cc-elev)",
        cursor: disabled ? "not-allowed" : "pointer",
        opacity: disabled ? 0.45 : 1,
      }}
    >
      <span
        aria-hidden="true"
        style={{
          position: "absolute",
          top: 1,
          left: on ? 15 : 1,
          width: 12,
          height: 12,
          borderRadius: 999,
          background: on ? ACCENT_FG : "var(--cc-muted)",
          transition: "left .15s ease",
        }}
      />
    </button>
  );
}

function Notice({ token = "var(--cc-muted)", children, testId }: { token?: string; children?: ReactNode; testId?: string }) {
  return (
    <div
      data-testid={testId}
      role="note"
      style={{
        padding: "8px 10px",
        borderRadius: 9,
        fontSize: 11,
        lineHeight: 1.5,
        color: token,
        background: tint(token, 8),
        border: `1px solid ${tint(token, 35)}`,
      }}
    >
      {children}
    </div>
  );
}

/**
 * The state machine shared by a model row and the GPU runtime row:
 * absent -> Download, downloading/verifying -> progress + Cancel,
 * ready -> Downloaded + Delete (inline confirm), error -> message + Retry.
 */
interface TargetControlsProps {
  id: string;
  entry: TargetEntry | undefined;
  sizeBytes: number | undefined;
  confirming: boolean;
  onConfirm: (on: boolean) => void;
  onAction: (action: string) => void | Promise<void>;
}

function TargetControls({ id, entry, sizeBytes, confirming, onConfirm, onAction }: TargetControlsProps) {
  const state = entry?.state;
  const done = Number(entry?.done_bytes) || 0;
  const total = Number(entry?.total_bytes) || Number(sizeBytes) || 0;
  const pct = total > 0 ? Math.min(100, Math.floor((done / total) * 100)) : 0;

  if (state === "unsupported") {
    return (
      <span data-testid={`${id}-unsupported`} style={{ fontSize: 11, color: "var(--cc-muted)" }}>
        Not available on this system
      </span>
    );
  }

  if (isActive(state)) {
    return (
      <div data-testid={`${id}-progress`} style={{ display: "flex", alignItems: "center", gap: 8, flex: 1, minWidth: 160 }}>
        <div style={{ flex: 1, minWidth: 0 }}>
          <div
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={pct}
            style={{ height: 6, borderRadius: 4, background: "var(--cc-elev)", overflow: "hidden" }}
          >
            <div style={{ width: `${pct}%`, height: "100%", background: "var(--cc-accent)" }} />
          </div>
          <div style={{ fontSize: 10, color: "var(--cc-dim)", marginTop: 3 }}>
            {state === "verifying" ? "Verifying" : `${pct}%`} · {formatBytes(done)} of {formatBytes(total)}
          </div>
        </div>
        <button
          type="button"
          data-testid={`${id}-cancel`}
          className="hover-bg-surface"
          style={BTN}
          onClick={() => onAction("cancel")}
        >
          Cancel
        </button>
      </div>
    );
  }

  if (state === "ready") {
    return (
      <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
        <span data-testid={`${id}-ready`} style={{ fontSize: 11, color: "var(--cc-ok)" }}>
          Downloaded
        </span>
        {confirming ? (
          <>
            <span style={{ fontSize: 11, color: "var(--cc-fg)" }}>Delete?</span>
            <button type="button" data-testid={`${id}-delete-yes`} className="hover-bg-surface" style={BTN} onClick={() => onAction("delete")}>
              Yes
            </button>
            <button type="button" data-testid={`${id}-delete-no`} className="hover-bg-surface" style={BTN} onClick={() => onConfirm(false)}>
              No
            </button>
          </>
        ) : (
          <button type="button" data-testid={`${id}-delete`} className="hover-bg-surface" style={BTN} onClick={() => onConfirm(true)}>
            Delete
          </button>
        )}
      </div>
    );
  }

  if (state === "error") {
    return (
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap", flex: 1, minWidth: 160 }}>
        <span data-testid={`${id}-error`} role="alert" style={{ fontSize: 11, color: "var(--cc-error)", lineHeight: 1.5, flex: 1, minWidth: 0 }}>
          {entry?.error || "The download failed."}
        </span>
        <button type="button" data-testid={`${id}-retry`} className="hover-bg-surface" style={BTN} onClick={() => onAction("download")}>
          Retry
        </button>
      </div>
    );
  }

  // absent, or a state we do not know: offer the download rather than nothing.
  return (
    <button type="button" data-testid={`${id}-download`} className="hover-bg-surface" style={BTN} onClick={() => onAction("download")}>
      Download ({formatBytes(sizeBytes)})
    </button>
  );
}

interface DictationSettingsProps {
  get: SettingsApi["get"];
  setField: SettingsApi["setField"];
  isDirty?: SettingsApi["isDirty"];
}

export default function DictationSettings({ get, setField, isDirty }: DictationSettingsProps) {
  // undefined = not read yet, null = unavailable
  const [status, setStatus] = useState<DictationStatus | null | undefined>(undefined);
  const [confirmKey, setConfirmKey] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const alive = useRef(true);

  const load = useCallback(async () => {
    try {
      const res = await fetch("/api/dictation/status");
      if (!res.ok) {
        if (alive.current) setStatus(null);
        return;
      }
      const data: unknown = await res.json();
      if (alive.current) setStatus(data && typeof data === "object" ? (data as DictationStatus) : null);
    } catch {
      // Best-effort read; the page says the status is unavailable.
      if (alive.current) setStatus(null);
    }
  }, []);

  useEffect(() => {
    alive.current = true;
    // The read is awaited inside an async body, as SpendGuardrails does, so no
    // state is set synchronously in the effect.
    (async () => {
      await load();
    })();
    return () => {
      alive.current = false;
    };
  }, [load]);

  const models: ModelTarget[] = Array.isArray(status?.models) ? status.models : [];
  const runtime = status?.gpu?.runtime;
  const polling = models.some((m) => isActive(m.state)) || isActive(runtime?.state);

  // Poll only while a download is active. The cleanup clears the timer on
  // unmount and on the render where the last download finishes.
  useEffect(() => {
    if (!polling) return undefined;
    const timer = setInterval(load, POLL_MS);
    return () => clearInterval(timer);
  }, [polling, load]);

  const act = async (base: string, method: string) => {
    setActionError(null);
    setConfirmKey(null);
    try {
      const res = await fetch(base, { method });
      if (!res.ok) {
        let msg = `Request failed (${res.status}).`;
        try {
          const body = (await res.json()) as { error?: unknown } | null;
          if (body && typeof body.error === "string") msg = body.error;
        } catch {
          // keep the generic message
        }
        if (alive.current) setActionError(msg);
      }
    } catch (e) {
      if (alive.current) setActionError((e instanceof Error ? e.message : "") || "The request did not reach the server.");
    }
    await load();
  };

  const modelAction = (id: string) => (action: string) => {
    const base = `/api/dictation/models/${encodeURIComponent(id)}`;
    if (action === "delete") return act(base, "DELETE");
    return act(`${base}/${action}`, "POST");
  };
  const gpuAction = (action: string) => {
    const base = "/api/dictation/gpu-runtime";
    if (action === "delete") return act(base, "DELETE");
    return act(`${base}/${action}`, "POST");
  };

  const enabled = get<boolean>(PATHS.enabled, true) !== false;
  const selectedModel = get(PATHS.model, "large-v3-turbo");
  const device = get(PATHS.device, "auto");
  const language = get(PATHS.language, "en");
  const vocabulary = String(get(PATHS.vocabulary, "") ?? "");

  const selectedEntry = models.find((m) => m.id === selectedModel);
  const selectedReady = selectedEntry?.state === "ready";
  const engineMissing = status?.engine && status.engine.available === false;

  const detected = status?.gpu?.detected;
  // A control that cannot be honoured is a lie: a build without GPU support runs
  // every setting on the processor, so the GPU choice is shown unselectable with
  // the reason rather than silently ignored.
  const gpuSupported = status?.gpu?.supported !== false;
  // One row per card the driver reports, so a two-card machine is not left guessing
  // which one "GPU" meant. "Auto" still picks for you.
  const cards = status?.gpu?.devices ?? [];
  const deviceOptions = [
    { key: "auto", label: "Auto" },
    ...(cards.length > 1
      ? cards.map((c) => ({ key: `gpu:${c.index}`, label: c.name }))
      : [{ key: "gpu", label: cards[0]?.name ?? "GPU" }]),
    { key: "cpu", label: "CPU" },
  ];
  // A device saved while another card was present must stay visible, not vanish.
  const known = deviceOptions.some((d) => d.key === device);
  const gpuLine = !gpuSupported
    ? "This build runs dictation on the processor; it has no GPU support."
    : detected === true
      ? "An NVIDIA GPU was detected."
      : detected === false
        ? "No NVIDIA GPU was detected."
        : "GPU not checked yet.";
  const last = status?.last;

  const fieldStyle = (path: string): CSSProperties => ({
    height: 26,
    padding: "0 8px",
    fontSize: 11,
    fontFamily: "inherit",
    borderRadius: 7,
    background: "var(--cc-elev)",
    border: `1px solid ${isDirty?.(path) ? DIRTY : "var(--cc-border)"}`,
    color: "var(--cc-fg)",
  });

  return (
    <div
      data-testid="dictation-settings"
      style={{ display: "flex", flexWrap: "wrap", alignItems: "flex-start", gap: 16, minWidth: 0 }}
    >
      <div style={COLUMN}>
        {/* ── on / off ─────────────────────────────────── */}
        <div style={CARD} data-testid="card-dictation-enable">
          <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
            <span style={{ fontSize: 13, fontWeight: 700, color: "var(--cc-fg)" }}>Dictation</span>
            {isDirty?.(PATHS.enabled) && (
              <span style={{ fontSize: 9, fontWeight: 800, letterSpacing: ".08em", color: DIRTY }}>UNSAVED</span>
            )}
            <span style={{ marginLeft: "auto" }} />
            <Switch
              on={enabled}
              onChange={(next) => setField(PATHS.enabled, next)}
              label="Dictation enabled"
              testId="dictation-enabled"
              disabled={Boolean(engineMissing)}
            />
          </div>
          {engineMissing ? (
            <div style={{ marginTop: 8 }}>
              <Notice token="var(--cc-error)" testId="dictation-engine-unavailable">
                {status?.engine?.error || "The speech engine is not available in this build."}
              </Notice>
            </div>
          ) : (
            <div style={{ fontSize: 11, color: "var(--cc-dim)", marginTop: 8, lineHeight: 1.5 }}>
              Speech is transcribed on this computer. Audio is not saved or sent anywhere. Press
              Ctrl+Shift+Space to start and stop dictating.
            </div>
          )}
        </div>

        {status === null && (
          <Notice testId="dictation-status-unavailable">
            Dictation status is unavailable: the server did not answer. The settings above still
            save; downloads cannot be shown until it does.
          </Notice>
        )}

        {engineMissing ? null : (
          <>
            {/* ── model ───────────────────────────────── */}
            <div style={CARD} data-testid="card-dictation-model">
              <SectionHeader
                label="Model"
                note="Bigger models are more accurate and slower. Each is downloaded once and kept on this computer."
              />
              {status === undefined && (
                <div style={{ fontSize: 11, color: "var(--cc-muted)" }}>Reading model status…</div>
              )}
              <div role="radiogroup" aria-label="Dictation model" style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                {models.map((m) => {
                  const rowId = `dictation-model-${m.id}`;
                  const checked = m.id === selectedModel;
                  return (
                    <div
                      key={m.id}
                      data-testid={rowId}
                      style={{
                        display: "flex",
                        alignItems: "center",
                        gap: 10,
                        flexWrap: "wrap",
                        padding: 10,
                        borderRadius: 9,
                        background: "var(--cc-bg2)",
                        border: `1px solid ${checked ? "var(--cc-accent)" : "var(--cc-line)"}`,
                      }}
                    >
                      <input
                        type="radio"
                        name="dictation-model"
                        checked={checked}
                        onChange={() => setField(PATHS.model, m.id)}
                        aria-label={`Use ${m.label}`}
                        data-testid={`${rowId}-radio`}
                        style={{ accentColor: "var(--cc-accent)", cursor: "pointer" }}
                      />
                      <div style={{ flex: "1 1 220px", minWidth: 0 }}>
                        <div style={{ display: "flex", gap: 8, alignItems: "baseline" }}>
                          <span style={{ fontSize: 12, fontWeight: 700, color: "var(--cc-fg)" }}>{m.label}</span>
                          <span style={{ fontSize: 10, color: "var(--cc-muted)" }}>{formatBytes(m.size_bytes)}</span>
                        </div>
                        <div style={{ fontSize: 11, color: "var(--cc-muted)", lineHeight: 1.5 }}>{m.note}</div>
                      </div>
                      <TargetControls
                        id={rowId}
                        entry={m}
                        sizeBytes={m.size_bytes}
                        confirming={confirmKey === m.id}
                        onConfirm={(on) => setConfirmKey(on ? m.id : null)}
                        onAction={modelAction(m.id)}
                      />
                    </div>
                  );
                })}
              </div>
              {status && !selectedReady && (
                <div
                  data-testid="dictation-model-missing"
                  style={{ fontSize: 11, color: "var(--cc-waiting)", marginTop: 10, lineHeight: 1.5 }}
                >
                  The selected model is not downloaded, so dictation will not work until it is.
                </div>
              )}
              {actionError && (
                <div data-testid="dictation-action-error" role="alert" style={{ fontSize: 11, color: "var(--cc-error)", marginTop: 8 }}>
                  {actionError}
                </div>
              )}
            </div>

            {/* ── speed ───────────────────────────────── */}
            <div style={CARD} data-testid="card-dictation-speed">
              <SectionHeader label="Speed" note="Where the model runs. A GPU makes the larger models feel instant." />
              <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                <label htmlFor="dictation-device" style={{ fontSize: 11, color: "var(--cc-dim)" }}>
                  Device
                </label>
                <select
                  id="dictation-device"
                  value={device}
                  onChange={(e) => setField(PATHS.device, e.target.value)}
                  data-testid="dictation-device"
                  style={fieldStyle(PATHS.device)}
                >
                  {deviceOptions.map((d) => {
                    const isGpu = d.key === "gpu" || d.key.startsWith("gpu:");
                    return (
                      <option key={d.key} value={d.key} disabled={isGpu && !gpuSupported}>
                        {isGpu && !gpuSupported ? `${d.label} (not in this build)` : d.label}
                      </option>
                    );
                  })}
                  {!known && device ? <option value={device}>{device} (not available now)</option> : null}
                </select>
                <span data-testid="dictation-gpu-line" style={{ fontSize: 11, color: "var(--cc-muted)" }}>
                  {gpuLine}
                </span>
              </div>

              {runtime && gpuSupported && (
                <div
                  data-testid="dictation-gpu-runtime"
                  style={{
                    display: "flex",
                    alignItems: "center",
                    gap: 10,
                    flexWrap: "wrap",
                    marginTop: 12,
                    padding: 10,
                    borderRadius: 9,
                    background: "var(--cc-bg2)",
                    border: "1px solid var(--cc-line)",
                  }}
                >
                  <div style={{ flex: "1 1 220px", minWidth: 0 }}>
                    <div style={{ display: "flex", gap: 8, alignItems: "baseline" }}>
                      <span style={{ fontSize: 12, fontWeight: 700, color: "var(--cc-fg)" }}>GPU runtime</span>
                      <span style={{ fontSize: 10, color: "var(--cc-muted)" }}>{formatBytes(runtime.size_bytes)}</span>
                    </div>
                    <div style={{ fontSize: 11, color: "var(--cc-muted)", lineHeight: 1.5 }}>
                      NVIDIA libraries Studio needs to use the GPU
                    </div>
                  </div>
                  <TargetControls
                    id="dictation-gpu-runtime"
                    entry={runtime}
                    sizeBytes={runtime.size_bytes}
                    confirming={confirmKey === "gpu-runtime"}
                    onConfirm={(on) => setConfirmKey(on ? "gpu-runtime" : null)}
                    onAction={gpuAction}
                  />
                </div>
              )}

              {status?.gpu?.error && (
                <div data-testid="dictation-gpu-error" role="alert" style={{ fontSize: 11, color: "var(--cc-error)", marginTop: 8, lineHeight: 1.5 }}>
                  {status.gpu.error}
                </div>
              )}

              {last && (
                <div data-testid="dictation-last" style={{ fontSize: 11, color: "var(--cc-dim)", marginTop: 10 }}>
                  Last dictation: {Number(last.audio_seconds).toFixed(1)} s of speech in{" "}
                  {Number(last.seconds).toFixed(1)} s on {String(last.device).toUpperCase()}
                </div>
              )}
            </div>

            {/* ── language and vocabulary ─────────────── */}
            <div style={CARD} data-testid="card-dictation-language">
              <SectionHeader label="Language and vocabulary" />
              <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                <label htmlFor="dictation-language" style={{ fontSize: 11, color: "var(--cc-dim)" }}>
                  Language
                </label>
                <select
                  id="dictation-language"
                  value={language}
                  onChange={(e) => setField(PATHS.language, e.target.value)}
                  data-testid="dictation-language"
                  style={fieldStyle(PATHS.language)}
                >
                  {LANGUAGES.map((l) => (
                    <option key={l.key || "auto"} value={l.key}>
                      {l.label}
                    </option>
                  ))}
                </select>
              </div>
              <label htmlFor="dictation-vocabulary" style={{ display: "block", fontSize: 11, color: "var(--cc-dim)", marginTop: 12 }}>
                Vocabulary
              </label>
              <textarea
                id="dictation-vocabulary"
                value={vocabulary}
                maxLength={VOCAB_MAX}
                rows={3}
                onChange={(e) => setField(PATHS.vocabulary, e.target.value.slice(0, VOCAB_MAX))}
                data-testid="dictation-vocabulary"
                style={{ ...fieldStyle(PATHS.vocabulary), width: "100%", height: "auto", padding: 8, marginTop: 4, resize: "vertical", boxSizing: "border-box" }}
              />
              <div style={{ fontSize: 10, color: "var(--cc-muted)", marginTop: 4, lineHeight: 1.5 }}>
                Names, commands and project words listed here are recognised more reliably.{" "}
                {vocabulary.length}/{VOCAB_MAX}
              </div>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
