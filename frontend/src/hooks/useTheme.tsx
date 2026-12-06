/* eslint-disable react-refresh/only-export-components */
import { createContext, useContext, useState, useEffect, useCallback, useRef } from "react";
import type { ReactNode } from "react";
import {
  getTheme, getSavedTheme, saveTheme, applyThemeToDOM, listThemes,
  getSavedAccent, saveAccent, getSavedGlowEnabled, saveGlowEnabled,
  getSavedGlowStrength, saveGlowStrength, DEFAULT_THEME_ID,
  OVERRIDABLE_TOKENS, TOKEN_GROUPS,
  getSavedTokenOverrides, saveTokenOverrides,
  getSavedUserPalettes, saveUserPalettes,
  sanitizeOverrides, sanitizePalettes,
  TOKEN_OVERRIDES_KEY, USER_PALETTES_KEY,
  THEME_KEY, ACCENT_KEY, GLOW_KEY, GLOW_SIZE_KEY,
} from "../themes/themeData";
import type { Theme, TokenOverrides, UserPalettes } from "../themes/themeData";

export interface PersistResult { ok: boolean; error?: string; changed?: boolean }

export interface BackgroundConfig {
  enabled: boolean;
  dim: number;
  blur: number;
  paneOpacity: number;
  speed: number;
}

export interface TokenGroup { id: string; label: string; note: string; tokens: string[] }

export interface ThemeContextValue {
  themeId: string;
  theme: Theme;
  switchTheme: (id: string) => void;
  themes: { id: string; label: string; group: string }[];
  accent: string | null;
  setAccent: (value: string | null) => void;
  glowEnabled: boolean;
  setGlowEnabled: (value: boolean) => void;
  glowStrength: number;
  setGlowStrength: (value: number) => void;
  tokenOverrides: TokenOverrides;
  backgroundConfig: BackgroundConfig;
  setBackgroundConfig: (patch: Partial<BackgroundConfig>) => void;
  backgroundImageSet: boolean;
  setBackgroundImageSet: (value: boolean) => void;
  backgroundActive: boolean;
  backgroundPaneOpacity: number;
  overrideCount: number;
  setTokenOverride: (name: string, value: string) => void;
  clearTokenOverride: (name: string) => Promise<PersistResult>;
  resetTokenOverrides: () => Promise<PersistResult>;
  persistTokenOverrides: (map: unknown) => Promise<PersistResult>;
  userPalettes: UserPalettes;
  savePalette: (name: string) => void;
  applyPalette: (name: string) => void;
  deletePalette: (name: string) => void;
  adoptServerTheme: (payload: { tokenOverrides?: unknown; userPalettes?: unknown } | null | undefined) => void;
  tokenGroups: TokenGroup[];
  overridableTokens: string[];
}

const ThemeContext = createContext<ThemeContextValue | null>(null);

/**
 * Trailing-edge delay for publishing a token override to React state.
 * A color <input> fires per pointer-move; terminals rebuild their whole xterm
 * palette (and force a Canvas re-rasterize) whenever the `tokenOverrides`
 * object identity changes, so with 8 open panes an un-coalesced drag is a
 * rendering-jank generator. The custom property is still written on every
 * event, so the drag stays visually live.
 */
export const TOKEN_COMMIT_MS = 120;

/**
 * Broadcast after this hook writes settings behind the Settings section's back,
 * so `useSettings` can refetch instead of holding a copy it does not know is
 * stale. Listened for in hooks/useSettings.js.
 */
export const SETTINGS_CHANGED_EVENT = "cockpit:settings-changed";

/**
 * Persist the override map to settings.json.
 *
 * WHY THIS EXISTS — the bug it fixes: clearing an override used to write React
 * state and the localStorage mirror ONLY. But ThemeProvider's mount-time
 * /api/settings read treats a present `appearance.token_overrides` as
 * authoritative and overwrites the mirror. So "Clear token override" appeared to
 * work, and then the override came BACK on the next launch — a remedy that
 * silently un-did itself, which is the exact class of behavior we are removing.
 *
 * WHOLE MAP, ALWAYS. `appearance.token_overrides` is a WHOLE_DICT_PATH (see
 * useSettings.js): the backend REPLACES that key rather than deep-merging,
 * because a free-form map has to allow deletion. A narrow patch would silently
 * destroy every sibling override. `{}` is meaningful ("clear them all") and is
 * NOT the same as omitting the key.
 *
 * Resolves {ok: true} or {ok: false, error} — never throws, and never reports
 * success it did not get. A swallowed failure here would reproduce the original
 * bug in a new place.
 */
export async function persistTokenOverrides(map: unknown): Promise<PersistResult> {
  const clean = sanitizeOverrides(map);
  try {
    const res = await fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ appearance: { token_overrides: clean } }),
    });
    if (!res.ok) {
      const data = (await res.json().catch(() => ({}))) as { error?: string };
      return { ok: false, error: data?.error || "The settings service rejected the change." };
    }
    window.dispatchEvent(
      new CustomEvent(SETTINGS_CHANGED_EVENT, { detail: { section: "appearance" } })
    );
    return { ok: true };
  } catch {
    return { ok: false, error: "Could not reach the settings service." };
  }
}

/** Parses a `storage` event payload. Returns undefined when unusable. */
function parseMirrorPayload<T>(raw: string | null, sanitize: (v: unknown) => T): T | Record<string, never> | undefined {
  if (raw === null) return {};        // key removed => a real "clear them all"
  try {
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return undefined;
    return sanitize(parsed);
  } catch {
    return undefined;                 // corrupt: another build, or a bad write
  }
}

const DEFAULT_BACKGROUND: Readonly<BackgroundConfig> = Object.freeze({ enabled: false, dim: 0.55, blur: 0, paneOpacity: 0.85, speed: 1 });

export function ThemeProvider({ children }: { children?: ReactNode }) {
  const [themeId, setThemeId] = useState(() => getSavedTheme() || DEFAULT_THEME_ID);
  const [accent, setAccentState] = useState(() => getSavedAccent());
  const [glowEnabled, setGlowEnabledState] = useState(() => getSavedGlowEnabled());
  const [glowStrength, setGlowStrengthState] = useState(() => getSavedGlowStrength());
  // localStorage is a paint-on-boot MIRROR, read synchronously so there is no
  // flash of un-overridden theme. settings.json stays the source of truth and
  // is adopted over the mirror by the one-shot fetch below.
  const [tokenOverrides, setTokenOverridesState] = useState(() => getSavedTokenOverrides());
  const [userPalettes, setUserPalettesState] = useState(() => getSavedUserPalettes());

  // App background image. Off by default and only ever fed by AppBackground
  // (mounted once in App), so a popout document, which never mounts it, keeps
  // solid surfaces. `active` needs BOTH the setting and an image on disk.
  const [backgroundConfig, setBackgroundConfigState] = useState(DEFAULT_BACKGROUND);
  const [backgroundImageSet, setBackgroundImageSet] = useState(false);
  const setBackgroundConfig = useCallback((patch: Partial<BackgroundConfig>) => {
    if (!patch || typeof patch !== "object") return;
    setBackgroundConfigState((prev: BackgroundConfig) => {
      const next = { ...prev, ...patch };
      return next.enabled === prev.enabled && next.dim === prev.dim
        && next.blur === prev.blur && next.paneOpacity === prev.paneOpacity
        && next.speed === prev.speed ? prev : next;
    });
  }, []);
  const backgroundActive = Boolean(backgroundConfig.enabled && backgroundImageSet);
  const backgroundPaneOpacity = backgroundConfig.paneOpacity;

  const theme = (getTheme(themeId) || getTheme(DEFAULT_THEME_ID)) as Theme;

  useEffect(() => {
    applyThemeToDOM(theme, {
      accent, glowEnabled, glowStrength, tokenOverrides,
      background: { active: backgroundActive, paneOpacity: backgroundPaneOpacity },
    });
    saveTheme(themeId);
  }, [themeId, theme, accent, glowEnabled, glowStrength, tokenOverrides,
    backgroundActive, backgroundPaneOpacity]);

  const switchTheme = useCallback((id: string) => {
    if (getTheme(id)) setThemeId(id);
  }, []);

  const setAccent = useCallback((value: string | null) => {
    setAccentState(value);
    saveAccent(value);
  }, []);

  const setGlowEnabled = useCallback((value: boolean) => {
    setGlowEnabledState(value);
    saveGlowEnabled(value);
  }, []);

  const setGlowStrength = useCallback((value: number) => {
    setGlowStrengthState(value);
    saveGlowStrength(value);
  }, []);

  // `pendingRef` is the authoritative in-flight override map. Every mutation
  // goes through it, so a burst of distinct tokens accumulates instead of
  // racing stale React state, and the trailing commit always publishes the
  // final value rather than an intermediate one.
  const pendingRef = useRef(tokenOverrides);
  const commitTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  // Latest paint inputs, so the immediate paint during a drag never reads a
  // stale closure and never has to be a dependency of the setters.
  const paintRef = useRef({ theme, accent, glowEnabled, glowStrength, backgroundActive, backgroundPaneOpacity });
  useEffect(() => {
    paintRef.current = { theme, accent, glowEnabled, glowStrength, backgroundActive, backgroundPaneOpacity };
  }, [theme, accent, glowEnabled, glowStrength, backgroundActive, backgroundPaneOpacity]);

  const cancelPendingCommit = useCallback(() => {
    if (commitTimerRef.current !== null) {
      clearTimeout(commitTimerRef.current);
      commitTimerRef.current = null;
    }
  }, []);

  /** Publishes pendingRef to consumers + the mirror. */
  const publishOverrides = useCallback(() => {
    cancelPendingCommit();
    const map = pendingRef.current;
    setTokenOverridesState(map);
    saveTokenOverrides(map);
  }, [cancelPendingCommit]);

  /** Immediate, identity-free paint. applyThemeToDOM stays the single writer. */
  const paintOverrides = useCallback((map: TokenOverrides) => {
    const { theme: t, accent: a, glowEnabled: ge, glowStrength: gs, backgroundActive: ba, backgroundPaneOpacity: bo } = paintRef.current;
    applyThemeToDOM(t, {
      accent: a, glowEnabled: ge, glowStrength: gs, tokenOverrides: map,
      background: { active: ba, paneOpacity: bo },
    });
  }, []);

  const commitOverrides = useCallback((next: unknown) => {
    cancelPendingCommit();
    const clean = sanitizeOverrides(next);
    pendingRef.current = clean;
    setTokenOverridesState(clean);
    saveTokenOverrides(clean);
  }, [cancelPendingCommit]);

  const commitPalettes = useCallback((next: unknown) => {
    const clean = sanitizePalettes(next);
    setUserPalettesState(clean);
    saveUserPalettes(clean);
  }, []);

  const setTokenOverride = useCallback((name: string, value: string) => {
    if (!OVERRIDABLE_TOKENS.includes(name) || typeof value !== "string") return;
    const next = { ...pendingRef.current, [name]: value };
    pendingRef.current = next;
    paintOverrides(next);              // live feedback, no consumer churn
    cancelPendingCommit();
    commitTimerRef.current = setTimeout(publishOverrides, TOKEN_COMMIT_MS);
  }, [paintOverrides, cancelPendingCommit, publishOverrides]);

  /**
   * DISCRETE actions persist to the server; the live drag (setTokenOverride)
   * deliberately does not. A drag is a provisional edit that the tokens page
   * routes through the Settings draft and its explicit `Save changes`;
   * persisting per pointer-move would spam the endpoint and fight that draft.
   * A clear is a decision, and it has to outlive the process — see
   * persistTokenOverrides' header for the bug this closes.
   *
   * Both resolve {ok, error?} so the caller can SHOW a failure. The local clear
   * stands either way (the picker is usable again in this window immediately);
   * what a failed PUT costs is durability, and the UI says so rather than
   * implying the override is gone for good.
   */
  const clearTokenOverride = useCallback((name: string): Promise<PersistResult> => {
    if (!(name in pendingRef.current)) return Promise.resolve({ ok: true, changed: false });
    const next = { ...pendingRef.current };
    delete next[name];
    commitOverrides(next);             // discrete action: publish at once
    return persistTokenOverrides(next);
  }, [commitOverrides]);

  const resetTokenOverrides = useCallback((): Promise<PersistResult> => {
    commitOverrides({});
    return persistTokenOverrides({});  // {} means "clear them all", not "leave alone"
  }, [commitOverrides]);

  // A drag that is still mid-flight when the window closes must not be lost.
  useEffect(() => () => {
    if (commitTimerRef.current !== null) {
      clearTimeout(commitTimerRef.current);
      commitTimerRef.current = null;
      saveTokenOverrides(pendingRef.current);
    }
  }, []);

  const savePalette = useCallback((name: string) => {
    const key = typeof name === "string" ? name.trim() : "";
    if (!key) return;
    setUserPalettesState((prev) => {
      // pendingRef, not state: a palette saved while a color drag is still
      // settling must capture the value the user is actually looking at.
      const next = { ...prev, [key]: { base: themeId, overrides: { ...pendingRef.current } } };
      saveUserPalettes(next);
      return next;
    });
  }, [themeId]);

  const applyPalette = useCallback((name: string) => {
    const entry = userPalettes[name];
    if (!entry) return;
    if (getTheme(entry.base)) setThemeId(entry.base);
    commitOverrides(entry.overrides);
  }, [userPalettes, commitOverrides]);

  const deletePalette = useCallback((name: string) => {
    setUserPalettesState((prev) => {
      if (!(name in prev)) return prev;
      const next = { ...prev };
      delete next[name];
      saveUserPalettes(next);
      return next;
    });
  }, []);

  /**
   * Reconciles from settings.json. A present key — even an empty object —
   * is authoritative ("no overrides"); an absent key leaves the mirror alone.
   */
  const adoptServerTheme = useCallback((payload: { tokenOverrides?: unknown; userPalettes?: unknown } | null | undefined) => {
    if (!payload || typeof payload !== "object") return;
    if (payload.tokenOverrides !== undefined) commitOverrides(payload.tokenOverrides);
    if (payload.userPalettes !== undefined) commitPalettes(payload.userPalettes);
  }, [commitOverrides, commitPalettes]);

  // One best-effort read of the server's intent on mount. Any failure leaves
  // the mirror painted and reports nothing — a down settings endpoint must
  // never leave the app unstyled.
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const res = await fetch("/api/settings");
        if (!res.ok) return;
        const data = (await res.json()) as { settings?: { appearance?: { token_overrides?: unknown; user_palettes?: unknown } } };
        const appearance = data?.settings?.appearance;
        if (cancelled || !appearance || typeof appearance !== "object") return;
        adoptServerTheme({
          tokenOverrides: appearance.token_overrides,
          userPalettes: appearance.user_palettes,
        });
      } catch { /* mirror stands */ }
    })();
    return () => { cancelled = true; };
  }, [adoptServerTheme]);

  /**
   * A popout terminal is a SEPARATE DOCUMENT with its own ThemeProvider. It
   * hydrates from the mirror at mount, but without this listener it would keep
   * the palette it booted with until it is closed and reopened — two windows
   * side by side in different colors. `storage` fires only in OTHER documents,
   * never the one that wrote, so adopting here cannot loop; and localStorage
   * does not fire an event when the written value is unchanged, so the
   * write-back inside these state paths cannot ping-pong either.
   *
   * Payloads are untrusted (another window may be running a different build),
   * so they go through exactly the same sanitizers as a mount-time read.
   */
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (!e || !e.key) return;       // e.key === null means "storage cleared"
      switch (e.key) {
        case TOKEN_OVERRIDES_KEY: {
          const next = parseMirrorPayload(e.newValue, sanitizeOverrides);
          if (next !== undefined) commitOverrides(next);
          break;
        }
        case USER_PALETTES_KEY: {
          const next = parseMirrorPayload(e.newValue, sanitizePalettes);
          if (next !== undefined) commitPalettes(next);
          break;
        }
        case THEME_KEY:
          if (e.newValue !== null && getTheme(e.newValue)) setThemeId(e.newValue);
          break;
        case ACCENT_KEY:
          setAccentState(e.newValue || null);
          break;
        case GLOW_KEY:
          if (e.newValue === "on" || e.newValue === "off") {
            setGlowEnabledState(e.newValue === "on");
          }
          break;
        case GLOW_SIZE_KEY: {
          const n = parseInt(e.newValue as string, 10);
          if (Number.isFinite(n)) setGlowStrengthState(n);
          break;
        }
        default:
          break;                      // not ours
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [commitOverrides, commitPalettes]);

  return (
    <ThemeContext.Provider
      value={{
        themeId, theme, switchTheme, themes: listThemes(),
        accent, setAccent, glowEnabled, setGlowEnabled, glowStrength, setGlowStrength,
        tokenOverrides,
        backgroundConfig, setBackgroundConfig, backgroundImageSet, setBackgroundImageSet,
        backgroundActive, backgroundPaneOpacity,
        overrideCount: Object.keys(tokenOverrides).length,
        setTokenOverride, clearTokenOverride, resetTokenOverrides,
        persistTokenOverrides,
        userPalettes, savePalette, applyPalette, deletePalette,
        adoptServerTheme,
        tokenGroups: TOKEN_GROUPS,
        overridableTokens: OVERRIDABLE_TOKENS,
      }}
    >
      {children}
    </ThemeContext.Provider>
  );
}

export function useTheme(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (!ctx) throw new Error("useTheme must be used within ThemeProvider");
  return ctx;
}

/**
 * Non-throwing variant for components that must render even without a
 * ThemeProvider ancestor (e.g. HexGrid inside ErrorBoundary's fallback).
 * Returns the real context when available; falls back to the default theme
 * so purely decorative components stay functional without crashing.
 */
export function useThemeSafe(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (ctx) return ctx;
  const defaultTheme = getTheme(DEFAULT_THEME_ID) as Theme;
  return {
    themeId: DEFAULT_THEME_ID,
    theme: defaultTheme,
    switchTheme: () => {},
    themes: listThemes(),
    accent: null,
    setAccent: () => {},
    glowEnabled: true,
    setGlowEnabled: () => {},
    glowStrength: 30,
    setGlowStrength: () => {},
    tokenOverrides: {},
    backgroundConfig: DEFAULT_BACKGROUND,
    setBackgroundConfig: () => {},
    backgroundImageSet: false,
    setBackgroundImageSet: () => {},
    backgroundActive: false,
    backgroundPaneOpacity: 1,
    overrideCount: 0,
    setTokenOverride: () => {},
    clearTokenOverride: () => Promise.resolve({ ok: true, changed: false }),
    resetTokenOverrides: () => Promise.resolve({ ok: true }),
    persistTokenOverrides: () => Promise.resolve({ ok: true }),
    userPalettes: {},
    savePalette: () => {},
    applyPalette: () => {},
    deletePalette: () => {},
    adoptServerTheme: () => {},
    tokenGroups: TOKEN_GROUPS,
    overridableTokens: OVERRIDABLE_TOKENS,
  };
}
