// @ts-nocheck
import { Loader2, Mic } from "lucide-react";
import { useDictationState } from "../hooks/useDictation";

// Each bar's share of the live level, so the meter reads as a waveform rather
// than five identical columns.
const BAR_WEIGHTS = [0.55, 0.85, 1, 0.8, 0.5];
const BAR_MIN = 4;
const BAR_MAX = 22;

function clock(ms) {
  const total = Math.floor(ms / 1000);
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, "0")}`;
}

/**
 * The "Studio is listening" indicator: a pill at the bottom centre of the window
 * for as long as a recording or its transcription is in progress. The TopBar
 * button alone was too small to notice (owner, 2026-11-25). The bars follow the
 * microphone, so a muted or wrong microphone is visible as a flat meter.
 *
 * Words do not appear while speaking: the audio is transcribed once, on stop.
 * Earlier clips may still be transcribing while a new one is recorded; the pill
 * then says how many, so text arriving in another session is not a surprise.
 * pointer-events are off so it never takes a click meant for a terminal.
 */
export default function DictationOverlay() {
  const { status, elapsedMs, level, targetName, pending } = useDictationState();
  if (status === "idle") return null;
  const recording = status === "recording";
  const accent = recording ? "var(--cc-error, #ff5f6d)" : "var(--cc-accent, var(--accent, #7aa2f7))";
  return (
    <div
      data-testid="dictation-overlay"
      data-state={status}
      role="status"
      aria-live="polite"
      style={{
        position: "fixed",
        left: "50%",
        bottom: 44,
        transform: "translateX(-50%)",
        zIndex: 9998,
        pointerEvents: "none",
        display: "flex",
        alignItems: "center",
        gap: 12,
        padding: "10px 18px",
        borderRadius: 999,
        backgroundColor: "var(--bg-elevated, #1a1a2e)",
        border: `1px solid ${accent}`,
        boxShadow: `0 0 18px ${recording ? "rgba(255, 95, 109, 0.35)" : "rgba(0, 0, 0, 0.4)"}`,
        color: "var(--text-primary, #e0e0e0)",
        fontSize: 13,
        whiteSpace: "nowrap",
      }}
    >
      {recording ? (
        <Mic size={16} style={{ color: accent, animation: "state-pulse 1.2s ease-in-out infinite" }} />
      ) : (
        <Loader2 size={16} style={{ color: accent, animation: "state-spin 1s linear infinite" }} />
      )}
      <span style={{ fontWeight: 600 }}>{recording ? "Listening" : "Transcribing…"}</span>
      {recording && (
        <span
          data-testid="dictation-meter"
          data-level={level.toFixed(2)}
          aria-hidden="true"
          style={{ display: "flex", alignItems: "center", gap: 3, height: BAR_MAX }}
        >
          {BAR_WEIGHTS.map((w, i) => (
            <span
              key={i}
              style={{
                width: 3,
                height: Math.round(BAR_MIN + (BAR_MAX - BAR_MIN) * Math.min(1, level * w)),
                borderRadius: 2,
                backgroundColor: accent,
                transition: "height 90ms linear",
              }}
            />
          ))}
        </span>
      )}
      {recording && <span data-testid="dictation-overlay-clock">{clock(elapsedMs)}</span>}
      {targetName && (
        <span data-testid="dictation-overlay-target" style={{ color: "var(--cc-text-dim, var(--text-secondary, #9aa))" }}>
          into {targetName}
        </span>
      )}
      {!recording && pending > 1 && (
        <span data-testid="dictation-overlay-more" style={{ color: "var(--cc-text-dim, var(--text-secondary, #9aa))" }}>
          and {pending - 1} more
        </span>
      )}
      {recording && pending > 0 && (
        <span data-testid="dictation-overlay-pending" style={{ display: "flex", alignItems: "center", gap: 5 }}>
          <Loader2 size={13} style={{ animation: "state-spin 1s linear infinite" }} />
          {pending} transcribing
        </span>
      )}
      {recording && (
        <span style={{ color: "var(--cc-text-dim, var(--text-secondary, #9aa))", fontSize: 11 }}>
          Ctrl+Shift+Space to finish · Esc to cancel
        </span>
      )}
    </div>
  );
}
