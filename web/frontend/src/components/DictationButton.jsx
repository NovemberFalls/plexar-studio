import { Mic, Loader2 } from "lucide-react";
import { useDictationState } from "../hooks/useDictation";

/**
 * TopBar microphone. Three visual states: idle, recording (pulsing error colour
 * plus elapsed seconds) and transcribing (spinner, not clickable). The host
 * decides whether to render it at all (dictation off or engine missing).
 */
export default function DictationButton({ onToggle }) {
  const { status, elapsedMs } = useDictationState();
  const recording = status === "recording";
  const busy = status === "transcribing";
  const seconds = Math.floor(elapsedMs / 1000);
  return (
    <button
      type="button"
      data-testid="dictation-toggle"
      data-state={status}
      aria-pressed={recording}
      aria-label={recording ? "Stop dictation" : "Start dictation"}
      title={
        recording ? "Stop and transcribe (Esc cancels)"
          : busy ? "Transcribing…"
            : "Dictate into the focused terminal (Ctrl+Shift+Space)"
      }
      disabled={busy}
      onClick={() => { if (!busy) onToggle?.(); }}
      className="flex items-center hover-bg-surface"
      style={{
        gap: 5,
        padding: "4px 8px",
        borderRadius: 6,
        border: "1px solid var(--cc-border, var(--border-color))",
        background: "transparent",
        color: recording ? "var(--cc-error)" : "var(--cc-text-dim, var(--text-secondary))",
        cursor: busy ? "default" : "pointer",
        fontSize: 11,
        animation: recording ? "state-pulse 1.2s ease-in-out infinite" : "none",
      }}
    >
      {busy ? (
        <Loader2 size={14} data-testid="dictation-spinner" style={{ animation: "state-spin 1s linear infinite" }} />
      ) : (
        <Mic size={14} />
      )}
      {recording && <span data-testid="dictation-elapsed">{seconds}s</span>}
    </button>
  );
}
