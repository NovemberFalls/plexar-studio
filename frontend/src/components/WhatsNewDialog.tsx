/// <reference types="vite/client" />
/* eslint-disable react-refresh/only-export-components -- the parser and the
   open-once helper are pure and unit-tested directly next to the component. */
/**
 * WhatsNewDialog — shows the CHANGELOG.md entry for the running version.
 *
 * The changelog is injected at build time (`define`), so the dialog always
 * describes exactly the build that is running. The parser understands only the
 * Keep a Changelog shape this repo uses: `## [x.y.z] - date`, a lead paragraph,
 * `### Section` headings, `- ` bullets with indented continuation lines, and
 * **bold**. Everything is rendered as React nodes (no HTML injection).
 */
import { useCallback, useEffect, useRef, Fragment, type ReactNode } from "react";
import { X } from "lucide-react";
// Injected at build time from the repo's CHANGELOG.md (vite.config.ts / vitest.config.ts `define`).
const changelog: string = import.meta.env?.VITE_CHANGELOG || "";

export const WHATS_NEW_KEY = "cockpit-whats-new-seen";
const ONBOARDING_KEY = "cockpit-onboarding-suppressed";

export interface ChangelogEntry {
  version: string;
  date: string;
  lead: string[];
  sections: { title: string; items: string[] }[];
}

/** Parse every `## [version] - date` entry. Lines may be CRLF. */
export function parseChangelog(src: string): ChangelogEntry[] {
  const entries: ChangelogEntry[] = [];
  let entry: ChangelogEntry | null = null;
  let section: ChangelogEntry["sections"][number] | null = null;
  let para: string[] = [];
  const flush = () => {
    if (entry && !section && para.length) entry.lead.push(para.join(" "));
    para = [];
  };
  for (const raw of src.split(/\r?\n/)) {
    const head = /^## \[([^\]]+)\](?:\s*-\s*(.*))?$/.exec(raw);
    if (head) {
      flush();
      entry = { version: head[1], date: (head[2] || "").trim(), lead: [], sections: [] };
      entries.push(entry);
      section = null;
      continue;
    }
    if (!entry) continue;
    const sec = /^### (.+?)\s*$/.exec(raw);
    if (sec) {
      flush();
      section = { title: sec[1], items: [] };
      entry.sections.push(section);
      continue;
    }
    if (!raw.trim()) { flush(); continue; }
    if (section) {
      if (raw.startsWith("- ")) section.items.push(raw.slice(2).trim());
      else if (section.items.length) section.items[section.items.length - 1] += " " + raw.trim();
    } else {
      para.push(raw.trim());
    }
  }
  flush();
  return entries;
}

/** The entry for `version`, else the first entry, else null. */
export function pickEntry(entries: ChangelogEntry[], version?: string | null): ChangelogEntry | null {
  return entries.find((e) => e.version === version) ?? entries[0] ?? null;
}

/** Render **bold** as <strong>; everything else stays plain text. */
function inline(text: string): ReactNode {
  return text.split(/\*\*(.+?)\*\*/g).map((part, i) =>
    i % 2 ? <strong key={i} style={{ color: "var(--cc-fg)" }}>{part}</strong> : <Fragment key={i}>{part}</Fragment>,
  );
}

const read = (k: string): string | null => {
  try { return localStorage.getItem(k); } catch { return null; }
};
const write = (k: string, v: string) => {
  try { localStorage.setItem(k, v); } catch { /* non-fatal */ }
};

export const markWhatsNewSeen = (version: string) => write(WHATS_NEW_KEY, version);

/**
 * Should the dialog open on launch? Open only on an upgrade: a different
 * version already recorded, or no record but onboarding already completed
 * (an install that predates this key). A fresh install (no record, onboarding
 * not done) just records the version, so it never stacks on OnboardingModal.
 */
export function shouldOpenWhatsNew(version: string | null | undefined): boolean {
  if (!version) return false;
  const seen = read(WHATS_NEW_KEY);
  if (seen === version) return false;
  if (seen === null && read(ONBOARDING_KEY) !== "true") {
    markWhatsNewSeen(version);
    return false;
  }
  return true;
}

interface Props {
  onClose: () => void;
  /** Override the bundled changelog (tests). */
  source?: string;
  /** Override the running version (tests). */
  version?: string | null;
}

export default function WhatsNewDialog({ onClose, source = changelog, version = import.meta.env?.VITE_APP_VERSION }: Props) {
  const entry = pickEntry(parseChangelog(source), version);
  const shown = entry?.version ?? version ?? "";
  const ref = useRef<HTMLDivElement>(null);

  const close = useCallback(() => {
    if (shown) markWhatsNewSeen(shown);
    onClose();
  }, [shown, onClose]);

  useEffect(() => {
    const prev = document.activeElement as HTMLElement | null;
    ref.current?.focus();
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") close(); };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      prev?.focus?.();
    };
  }, [close]);

  return (
    <div className="cc-modal-backdrop fixed inset-0 z-50 flex items-center justify-center" onClick={close}>
      <div
        ref={ref}
        role="dialog"
        aria-modal="true"
        aria-labelledby="whats-new-title"
        tabIndex={-1}
        className="cc-modal cc-card"
        data-testid="whats-new-dialog"
        style={{
          width: 560,
          maxWidth: "92vw",
          borderRadius: 16,
          overflow: "hidden",
          outline: "none",
          boxShadow: "0 40px 120px rgba(0,0,0,.6), 0 0 0 1px color-mix(in srgb, var(--cc-accent) 22%, transparent)",
        }}
        onClick={(e) => e.stopPropagation()}
      >
        <div style={{ padding: "18px 22px 12px", borderBottom: "1px solid var(--cc-line)", position: "relative" }}>
          <button
            type="button"
            onClick={close}
            aria-label="Close"
            style={{ position: "absolute", top: 12, right: 12, color: "var(--cc-muted)", background: "transparent", border: 0, cursor: "pointer" }}
          >
            <X size={16} aria-hidden="true" />
          </button>
          <h2 id="whats-new-title" style={{ fontSize: 17, fontWeight: 800, color: "var(--cc-fg)", margin: 0 }}>
            What&apos;s new in Plexar Studio {shown}
          </h2>
          {entry?.date && <div style={{ fontSize: 11, color: "var(--cc-muted)", marginTop: 2 }}>{entry.date}</div>}
        </div>

        <div style={{ maxHeight: "70vh", overflowY: "auto", padding: "14px 22px", fontSize: 12, lineHeight: 1.6, color: "var(--cc-dim)" }}>
          {!entry && <p>No release notes are bundled with this build.</p>}
          {entry?.lead.map((p, i) => <p key={i} style={{ margin: "0 0 10px" }}>{inline(p)}</p>)}
          {entry?.sections.map((s) => (
            <section key={s.title} style={{ marginTop: 14 }}>
              <h3 style={{ fontSize: 10, fontWeight: 800, textTransform: "uppercase", letterSpacing: ".08em", color: "var(--cc-accent)", margin: "0 0 6px" }}>
                {s.title}
              </h3>
              <ul style={{ margin: 0, paddingLeft: 18, listStyle: "disc" }}>
                {s.items.map((it, i) => <li key={i} style={{ marginBottom: 6 }}>{inline(it)}</li>)}
              </ul>
            </section>
          ))}
        </div>

        <div style={{ padding: "10px 22px 16px", display: "flex", justifyContent: "flex-end", borderTop: "1px solid var(--cc-line)" }}>
          <button
            type="button"
            onClick={close}
            style={{ height: 30, padding: "0 16px", fontSize: 12, fontWeight: 700, borderRadius: 8, background: "var(--cc-accent)", color: "#0f1216", border: 0, cursor: "pointer" }}
          >
            Got it
          </button>
        </div>
      </div>
    </div>
  );
}
