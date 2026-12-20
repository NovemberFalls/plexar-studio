/* eslint-disable react-refresh/only-export-components -- middleEllipsize is a
   pure string helper for this header's path label and is exported only so the
   test suite can pin its behaviour; splitting it into its own module would
   scatter one 6-line function away from its single call site. */
/**
 * SettingsView — the Settings section frame (nav + page header + content pane).
 *
 * Fills the whole content area to the right of the Rail, exactly like FleetView
 * and LocalBrokerView do (`flex: 1`), so App.jsx renders it in place of the
 * Workspace panes + Inspector.
 *
 * Settings is INTENT: this frame owns the single useSettings() instance and
 * hands `get` / `setField` / `isDirty` down to whichever content page is
 * mounted. Four sections have real pages: `providers`, `tokens`, `reporting`
 * (spend guardrails) and `pricing` (read-only). Every other section renders an
 * honest "Not built yet" panel that names what will live there and where the
 * setting lives TODAY. Nothing here fakes a control.
 *
 * `pricing` takes no draft props on purpose — it owns no editable state, and
 * handing it `setField` would imply an editor that has no endpoint behind it.
 */
import { useState, type ComponentType } from "react";
import { FolderOpen } from "lucide-react";
import useSettings from "../../hooks/useSettings.ts";
import SettingsNav, {
  SETTINGS_SECTION_LABELS,
  DEFAULT_SETTINGS_SECTION,
  type SettingsPageProps,
} from "./SettingsNav.tsx";
import ProvidersSettings from "./ProvidersSettings.tsx";
import TokensSettings from "./TokensSettings.tsx";
import SpendGuardrails from "./SpendGuardrails.tsx";
import PricingSettings from "./PricingSettings.tsx";
import ClaudeCliSettings from "./ClaudeCliSettings.tsx";
import KeysSettings from "./KeysSettings.tsx";
import HarnessConfigSettings from "./HarnessConfigSettings.tsx";
import CliHealthCard from "./CliHealthCard.tsx";
import LaunchProfiles from "../LaunchProfiles.tsx";
import SessionDefaultsSettings from "./SessionDefaultsSettings.tsx";
import TerminalSettings from "./TerminalSettings.tsx";
import ThemeSettings from "./ThemeSettings.tsx";
import KeybindingsSettings from "./KeybindingsSettings.tsx";
import UpdatesSettings from "./UpdatesSettings.tsx";
import DiagnosticsSettings from "./DiagnosticsSettings.tsx";
import RemoteSettings from "./RemoteSettings.tsx";
import DictationSettings from "./DictationSettings.tsx";

/**
 * section id -> page component. `providers` is handled separately because it
 * carries a test seam for a missing module; everything else resolves here.
 *
 * A section id present in SettingsNav but ABSENT from this table falls through
 * to NotBuiltPanel, which is the honest default: it names what will live there
 * and where the setting lives today. `layout` is the only such id left, and
 * deliberately so -- pane count and sidebar width are already set by direct
 * manipulation and persist, so a page duplicating them would create a second
 * source of truth for values the shell already owns.
 */
const CliHealthPage = () => <CliHealthCard />;
const LaunchProfilesPage = () => <LaunchProfiles />;

const PAGES: Record<string, ComponentType<SettingsPageProps> | null> = {
  "claude-cli": ClaudeCliSettings,
  keys: KeysSettings,
  "harness-config": HarnessConfigSettings,
  "cli-health": CliHealthPage,
  "launch-profiles": LaunchProfilesPage,
  "session-defaults": SessionDefaultsSettings,
  layout: null, // deliberately unbuilt -- see above
  terminal: TerminalSettings,
  theme: ThemeSettings,
  tokens: TokensSettings,
  reporting: SpendGuardrails,
  pricing: PricingSettings,
  keybindings: KeybindingsSettings,
  dictation: DictationSettings,
  updates: UpdatesSettings,
  diagnostics: DiagnosticsSettings,
  remote: RemoteSettings,
};

/** Page title + one-line description per section id (11px description line). */
const PAGE_META: Record<string, { title: string; description: string }> = {
  providers: {
    title: "Providers & Endpoints",
    description: "Every model endpoint Plexar Studio can reach, its scope, and its health.",
  },
  "claude-cli": {
    title: "Claude CLI",
    description: "How Plexar Studio invokes the claude harness for every session it spawns.",
  },
  keys: {
    title: "Keys & secrets",
    description: "API keys and tokens. Values stay server-side; the browser only sees whether one is set.",
  },
  "harness-config": {
    title: "Harness setup",
    description: "MCP servers and permissions for each harness, kept in sync.",
  },
  "cli-health": {
    title: "CLI health",
    description: "Which harness CLIs are installed, their versions, and one-click updates.",
  },
  "launch-profiles": {
    title: "Launch profiles",
    description: "Saved harness, model and permission combos for the New Session dialog.",
  },
  "session-defaults": {
    title: "Defaults & models",
    description: "The model, effort, and fast-mode a brand-new session starts with.",
  },
  layout: {
    title: "Layout & panes",
    description: "Pane grid, sidebar width, and which shell panels open by default.",
  },
  terminal: {
    title: "Terminal",
    description: "Font, scrollback, renderer, and key handling inside each terminal pane.",
  },
  theme: {
    title: "Theme & glow",
    description: "Palette and the activity glow intensity.",
  },
  tokens: {
    title: "Design tokens",
    description: "The raw --cc-* values every surface in Plexar Studio is built from.",
  },
  reporting: {
    title: "Reporting & retention",
    description: "How long usage history is kept and what gets recorded.",
  },
  pricing: {
    title: "Pricing table",
    description: "Per-model input/output rates used to turn tokens into dollars.",
  },
  keybindings: {
    title: "Keybindings",
    description: "Shortcuts for the palette, pane focus, and session actions.",
  },
  dictation: {
    title: "Dictation",
    description: "Speak into a terminal. Transcribed on this computer with a Whisper model you choose.",
  },
  updates: {
    title: "Updates",
    description: "Update channel and whether Plexar Studio checks GitHub Releases on launch.",
  },
  diagnostics: {
    title: "Diagnostics & logs",
    description: "Log level, log location, and the bundles you attach to a bug report.",
  },
  remote: {
    title: "Remote",
    description: "Let a phone or another computer reach this machine, and manage the devices that can.",
  },
};

/**
 * What each unbuilt page will hold, and where that setting lives TODAY.
 * `today: null` means it genuinely has no home yet — say so rather than invent one.
 */
const NOT_BUILT: Record<string, { will: string; today: string }> = {
  layout: {
    will: "Default pane count, lane strip visibility, inspector-open-by-default, and sidebar width.",
    today: "adjusted directly in the shell and remembered in browser storage — which is why this page may never need to exist. A second source of truth for values you already set by dragging is worse than none.",
  },
  /* Every other section is BUILT. Their entries were REMOVED rather than left
     here as unreachable copy, and two of them had gone factually wrong:
       - `claude-cli` claimed the path was "hard-coded in pty_manager.py — not
         user-configurable". False: pty_manager has always honoured a
         CLAUDE_CLI_PATH override and searched known install locations. The path
         was simply never exposed. GET /api/cli exposes it now.
       - `diagnostics` claimed logs lived in "log files under the Plexar Studio data
         directory". Also false: logging_config had NO FileHandler at all, so
         nothing was ever written to disk. It does now, bounded and rotated.
     A "not built yet" panel that misdescribes the current state is worse than a
     blank one, because it sends the reader somewhere that does not exist. */
};

/** Middle-ellipsize a long path so both the start and the filename stay legible. */
export function middleEllipsize(text: unknown, max = 46): string {
  const s = typeof text === "string" ? text : "";
  if (s.length <= max) return s;
  const keep = max - 1;
  const head = Math.ceil(keep / 2);
  const tail = Math.floor(keep / 2);
  return `${s.slice(0, head)}…${s.slice(s.length - tail)}`;
}

function NotBuiltPanel({ sectionId }: { sectionId: string }) {
  const meta = NOT_BUILT[sectionId];
  // PAGE_META sits BETWEEN the nav label and the bare id, and it was missing.
  // `SETTINGS_SECTION_LABELS` only knows ids the nav LISTS, so a deep-link-only
  // section fell straight through to its raw id -- the panel read "layout is
  // not built yet" while the breadcrumb two inches above it read "Layout &
  // panes". That was latent until 2026-08-04: `permissions` was the nav-listed
  // case everyone saw, and deleting it left the unlisted one as the ONLY
  // reachable NotBuiltPanel. Fixed here rather than left as fallout of that
  // deletion.
  const label = SETTINGS_SECTION_LABELS[sectionId] || PAGE_META[sectionId]?.title || sectionId;
  return (
    <div
      className="cc-card"
      style={{
        borderRadius: 12,
        border: "1px dashed var(--cc-border)",
        background: "color-mix(in srgb, var(--cc-surface) 40%, transparent)",
        padding: 16,
        maxWidth: 620,
      }}
      data-testid="not-built-panel"
    >
      <div style={{ fontSize: 13, fontWeight: 500, color: "var(--cc-fg)", marginBottom: 8 }}>
        {label} is not built yet
      </div>
      <p style={{ fontSize: 11, lineHeight: 1.6, color: "var(--cc-dim)", margin: 0 }}>
        {meta?.will || "This page has not been designed yet."}
      </p>
      <p style={{ fontSize: 11, lineHeight: 1.6, color: "var(--cc-muted)", margin: "8px 0 0" }}>
        {meta?.today
          ? `Today this lives in ${meta.today}`
          : "There is no existing place to change this yet."}
      </p>
    </div>
  );
}

/** Honest fallback for the one section whose page is mid-flight. */
function ProvidersUnavailablePanel() {
  return (
    <div
      className="cc-card"
      style={{
        borderRadius: 12,
        border: "1px dashed var(--cc-border)",
        background: "color-mix(in srgb, var(--cc-surface) 40%, transparent)",
        padding: 16,
        maxWidth: 620,
      }}
    >
      <div style={{ fontSize: 13, fontWeight: 500, color: "var(--cc-fg)", marginBottom: 8 }}>
        Providers page is not loaded
      </div>
      <p style={{ fontSize: 11, lineHeight: 1.6, color: "var(--cc-muted)", margin: 0 }}>
        components/settings/ProvidersSettings.jsx is missing from this build. Endpoint
        configuration currently lives in the Engine view&rsquo;s connection card.
      </p>
    </div>
  );
}

export interface SettingsViewProps {
  section: string;
  onSelectSection?: (id: string) => void;
  onTestAll?: () => void;
  onImportExport?: () => void;
  providersPage?: ComponentType<SettingsPageProps> | null;
}

export default function SettingsView({
  section,
  onSelectSection,
  onTestAll,
  onImportExport,
  // Test seam only — App.jsx never passes this; the real page binds statically above.
  providersPage: ProvidersPage = ProvidersSettings,
}: SettingsViewProps) {
  const [query, setQuery] = useState("");
  const {
    path,
    loading,
    error,
    saving,
    dirty,
    isDirty,
    get,
    setField,
    deleteField,
    save,
    revert,
    reveal,
  } = useSettings();

  const current = PAGE_META[section] ? section : DEFAULT_SETTINGS_SECTION;
  const meta = PAGE_META[current];

  return (
    <div
      style={{
        flex: 1,
        minWidth: 0,
        display: "flex",
        flexDirection: "column",
        background: "var(--cc-bg)",
        overflow: "hidden",
      }}
    >
      {/* ---- 44px header: breadcrumb · search · storage path · Reveal ---- */}
      <div
        style={{
          height: 44,
          flexShrink: 0,
          display: "flex",
          alignItems: "center",
          gap: 12,
          padding: "0 16px",
          borderBottom: "1px solid var(--cc-border)",
        }}
      >
        <div style={{ display: "flex", alignItems: "baseline", gap: 6, minWidth: 0 }}>
          <span style={{ fontSize: 13, fontWeight: 500, color: "var(--cc-dim)" }}>Settings</span>
          <span style={{ fontSize: 13, color: "var(--cc-muted)" }}>/</span>
          <span
            style={{
              fontSize: 12,
              color: "var(--cc-dim)",
              whiteSpace: "nowrap",
              overflow: "hidden",
              textOverflow: "ellipsis",
            }}
          >
            {meta.title}
          </span>
        </div>

        <input
          type="text"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="Search settings…"
          aria-label="Search settings"
          style={{
            width: 200,
            height: 28,
            borderRadius: 8,
            padding: "0 8px",
            fontFamily: "inherit",
            fontSize: 11,
            background: "var(--cc-surface)",
            border: "1px solid var(--cc-border)",
            color: "var(--cc-fg)",
          }}
        />

        <div style={{ flex: 1 }} />

        <span
          title={path || ""}
          style={{ fontSize: 10, color: "var(--cc-dim)", whiteSpace: "nowrap" }}
        >
          {loading ? "loading…" : middleEllipsize(path || "no settings file")}
        </span>
        <button
          type="button"
          onClick={() => reveal()}
          title="Reveal settings.json in your file manager"
          aria-label="Reveal settings file"
          className="hover-bg-elevated"
          style={{
            flexShrink: 0,
            height: 28,
            display: "flex",
            alignItems: "center",
            gap: 4,
            padding: "0 8px",
            borderRadius: 8,
            background: "var(--cc-surface)",
            border: "1px solid var(--cc-border)",
            color: "var(--cc-dim)",
            fontFamily: "inherit",
            fontSize: 11,
            fontWeight: 500,
            cursor: "pointer",
          }}
        >
          <FolderOpen size={11} />
          Reveal
        </button>
      </div>

      {/* ---- body: nav | content ---- */}
      <div style={{ flex: 1, minHeight: 0, display: "flex" }}>
        <SettingsNav
          section={current}
          onSelectSection={onSelectSection}
          query={query}
          onImportExport={onImportExport}
        />

        <div
          style={{
            flex: 1,
            minWidth: 0,
            display: "flex",
            flexDirection: "column",
            gap: 16,
            padding: "20px 24px",
            overflowY: "auto",
          }}
        >
          {/* page header */}
          <div>
            <div style={{ display: "flex", alignItems: "flex-start", gap: 12 }}>
              <div style={{ flex: 1, minWidth: 0 }}>
                <h2
                  style={{
                    fontSize: 16,
                    fontWeight: 600,
                    color: "var(--cc-fg)",
                    margin: 0,
                  }}
                >
                  {meta.title}
                </h2>
                <p style={{ fontSize: 11, color: "var(--cc-muted)", margin: "4px 0 0", lineHeight: 1.5 }}>
                  {meta.description}
                </p>
              </div>

              <div style={{ display: "flex", alignItems: "center", gap: 8, flexShrink: 0 }}>
                {onTestAll && (
                  <button
                    type="button"
                    onClick={onTestAll}
                    title="Test every configured endpoint"
                    className="hover-bg-elevated"
                    style={{
                      height: 28,
                      padding: "0 12px",
                      borderRadius: 8,
                      background: "var(--cc-surface)",
                      border: "1px solid var(--cc-border)",
                      color: "var(--cc-fg)",
                      fontFamily: "inherit",
                      fontSize: 11,
                      fontWeight: 500,
                      cursor: "pointer",
                    }}
                  >
                    Test all
                  </button>
                )}
                {/* Escape hatch: dirtying fields across two sections and then
                    changing your mind otherwise has no exit but a reload.
                    Deliberately quiet so Save stays the primary action. */}
                {dirty && (
                  <button
                    type="button"
                    onClick={revert}
                    disabled={saving}
                    title="Discard all unsaved changes"
                    className="hover-bg-elevated"
                    style={{
                      height: 28,
                      padding: "0 12px",
                      borderRadius: 8,
                      background: "var(--cc-surface)",
                      border: "1px solid var(--cc-border)",
                      color: "var(--cc-dim)",
                      fontFamily: "inherit",
                      fontSize: 11,
                      fontWeight: 500,
                      cursor: saving ? "not-allowed" : "pointer",
                      opacity: saving ? 0.6 : 1,
                    }}
                  >
                    Discard
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => save()}
                  disabled={!dirty || saving}
                  title={dirty ? "Save changed settings" : "No unsaved changes"}
                  style={{
                    height: 28,
                    padding: "0 12px",
                    borderRadius: 8,
                    background: dirty && !saving ? "var(--cc-accent)" : "var(--cc-surface)",
                    border: `1px solid ${dirty && !saving ? "var(--cc-accent)" : "var(--cc-border)"}`,
                    color: dirty && !saving ? "var(--cc-bg)" : "var(--cc-muted)",
                    fontFamily: "inherit",
                    fontSize: 11,
                    fontWeight: 500,
                    cursor: dirty && !saving ? "pointer" : "not-allowed",
                    opacity: dirty ? 1 : 0.6,
                  }}
                >
                  {saving ? "Saving…" : "Save changes"}
                </button>
              </div>
            </div>

            {error && (
              <div
                role="alert"
                style={{ fontSize: 11, color: "var(--cc-error)", marginTop: 8, lineHeight: 1.5 }}
              >
                {error}
              </div>
            )}
          </div>

          {/* page content — resolved from PAGES, not a ternary chain. Ten pages
              deep, a chain is unreadable, and it was also the single line every
              parallel page author had to edit, which made it a collision point. */}
          {(() => {
            if (current === "providers") {
              return ProvidersPage ? (
                <ProvidersPage get={get} setField={setField} isDirty={isDirty} />
              ) : (
                <ProvidersUnavailablePanel />
              );
            }
            const Page = PAGES[current];
            if (!Page) return <NotBuiltPanel sectionId={current} />;
            // Every page takes the same draft props; the ones that own no draft
            // state (Pricing, Claude CLI, Keys, Updates, Diagnostics) simply do
            // not destructure them. Passing uniformly keeps this table flat.
            return (
              <Page
                get={get}
                setField={setField}
                isDirty={isDirty}
                deleteField={deleteField}
              />
            );
          })()}
        </div>
      </div>
    </div>
  );
}
