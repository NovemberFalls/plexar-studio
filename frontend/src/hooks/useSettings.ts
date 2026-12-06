/**
 * useSettings — the single data hook behind the Settings section.
 *
 * Settings are INTENT, not live state: we fetch once on mount and never poll.
 * Local edits are recorded as a draft plus a Set of dirty dotted paths; save()
 * builds a MINIMAL nested patch from exactly those paths (the backend
 * deep-merges), so two people editing different sections never clobber each
 * other's fields and we never PUT a stale copy of the whole blob.
 *
 * Backend contract (pinned):
 *   GET  /api/settings         -> { path, settings }
 *   PUT  /api/settings         -> body = partial nested patch
 *                                 200 { path, settings }  (new EFFECTIVE settings)
 *                                 400 { error }
 *   POST /api/settings/reveal  -> always 200 { ok, path, error? }
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { SettingsResponse, SettingsTree } from "../types/api";

/** Any object node of the settings tree while it is being walked by dotted path. */
type Node = Record<string, unknown>;

/**
 * Leaves the backend REPLACES wholesale instead of deep-merging.
 *
 * These are free-form maps (arbitrary user-chosen keys), so a per-leaf merge
 * would make DELETION impossible — you could never remove a token override or
 * unbind a key. The backend is right to replace them; the consequence is that a
 * narrow patch like {appearance:{token_overrides:{"--cc-bg":"..."}}} would wipe
 * every other override the user had saved. buildPatch therefore promotes any
 * dirty path at or beneath one of these prefixes to the WHOLE dict from `draft`.
 *
 * This lives in the hook, not the pages, so no future page can get it wrong.
 *
 * CAVEAT for system.keybindings: its KEYS themselves contain dots
 * ("pane.next"), so a dotted leaf path like "system.keybindings.pane.next" is
 * ambiguous with a nested {pane:{next}} and CANNOT be addressed per-leaf. Such
 * a path is a safe no-op (never a partial write). Edit that dict with a single
 * whole-dict call instead — setField("system.keybindings", nextMap) — which is
 * safe precisely because the backend replaces the key wholesale.
 */
export const WHOLE_DICT_PATHS: string[] = [
  "appearance.token_overrides",
  "appearance.user_palettes",
  "system.keybindings",
];

/** The whole-dict prefix governing `dottedPath`, or null if none does. */
export function wholeDictPrefixFor(dottedPath: unknown): string | null {
  if (typeof dottedPath !== "string") return null;
  for (const prefix of WHOLE_DICT_PATHS) {
    if (dottedPath === prefix || dottedPath.startsWith(`${prefix}.`)) return prefix;
  }
  return null;
}

/** Split "providers.lmstudio.base_url" -> ["providers","lmstudio","base_url"]. */
function splitPath(dottedPath: unknown): string[] {
  if (typeof dottedPath !== "string" || dottedPath.length === 0) return [];
  return dottedPath.split(".");
}

/** Read a dotted path out of a nested object; `fallback` when any hop is missing. */
export function getIn<T = unknown>(obj: unknown, dottedPath: unknown, fallback: T | undefined = undefined): T {
  const parts = splitPath(dottedPath);
  if (parts.length === 0) return fallback as T;
  let cur: unknown = obj;
  for (const part of parts) {
    if (cur === null || cur === undefined || typeof cur !== "object") return fallback as T;
    if (!(part in cur)) return fallback as T;
    cur = (cur as Node)[part];
  }
  return (cur === undefined ? fallback : cur) as T;
}

/** Immutably set a dotted path, cloning only the touched spine. */
export function setIn(obj: SettingsTree | null | undefined, dottedPath: string, value: unknown): SettingsTree {
  const parts = splitPath(dottedPath);
  if (parts.length === 0) return obj as SettingsTree;
  const root: Node = { ...(obj && typeof obj === "object" ? obj : {}) };
  let cur: Node = root;
  for (let i = 0; i < parts.length - 1; i += 1) {
    const key = parts[i];
    const next = cur[key];
    cur[key] = next && typeof next === "object" && !Array.isArray(next) ? { ...(next as Node) } : {};
    cur = cur[key] as Node;
  }
  cur[parts[parts.length - 1]] = value;
  return root as SettingsTree;
}

/** Immutably DELETE a dotted path, cloning only the touched spine. No-op if absent. */
export function deleteIn(obj: SettingsTree | null | undefined, dottedPath: string): SettingsTree {
  const parts = splitPath(dottedPath);
  if (parts.length === 0) return obj as SettingsTree;
  if (!obj || typeof obj !== "object") return obj as unknown as SettingsTree;
  const root: Node = { ...obj };
  let cur: Node = root;
  for (let i = 0; i < parts.length - 1; i += 1) {
    const key = parts[i];
    const next = cur[key];
    if (!next || typeof next !== "object" || Array.isArray(next)) return obj; // nothing to delete
    cur[key] = { ...(next as Node) };
    cur = cur[key] as Node;
  }
  delete cur[parts[parts.length - 1]];
  return root as SettingsTree;
}

/**
 * Build the MINIMAL nested patch for the dirty paths.
 *
 * Ordinary paths are emitted as narrow leaves (the backend deep-merges them).
 * Paths governed by WHOLE_DICT_PATHS are promoted to their whole dict, and
 * multiple dirty leaves under the same prefix collapse into ONE entry — the
 * backend replaces that key outright, so it must receive the complete map
 * (including untouched siblings, and excluding anything the user deleted).
 */
export function buildPatch(draft: SettingsTree | null | undefined, dirtyPaths: Iterable<string>): SettingsTree {
  let patch: SettingsTree = {};
  const wholeDictPrefixes = new Set<string>();

  for (const p of dirtyPaths) {
    const prefix = wholeDictPrefixFor(p);
    if (prefix) {
      wholeDictPrefixes.add(prefix);
      continue;
    }
    patch = setIn(patch, p, getIn(draft, p, null));
  }

  for (const prefix of wholeDictPrefixes) {
    // Fallback {} matters: if the user deleted every entry, the correct patch is
    // an empty map (clear them all), not a missing key (leave them alone).
    patch = setIn(patch, prefix, getIn(draft, prefix, {}));
  }
  return patch;
}

export default function useSettings() {
  const [path, setPath] = useState<string | null>(null);
  const [settings, setSettings] = useState<SettingsTree | null>(null);
  const [draft, setDraft] = useState<SettingsTree | null>(null);
  const [dirtyPaths, setDirtyPaths] = useState<Set<string>>(() => new Set<string>());
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const load = useCallback(async () => {
    try {
      const res = await fetch("/api/settings");
      const data = (await res.json().catch(() => ({}))) as Partial<SettingsResponse> & { error?: string };
      if (!mounted.current) return;
      if (!res.ok) {
        setError(data?.error || "Could not load settings");
      } else {
        setPath(data?.path ?? null);
        setSettings(data?.settings ?? {});
        setDraft(data?.settings ?? {});
        setError(null);
      }
    } catch {
      if (mounted.current) setError("Could not load settings");
    } finally {
      if (mounted.current) setLoading(false);
    }
  }, []);

  // Fetch once. Settings are intent — there is nothing to poll for.
  useEffect(() => {
    load();
  }, [load]);

  const get = useCallback(
    <T = unknown>(dottedPath: string, fallback: T | undefined = undefined): T => getIn<T>(draft, dottedPath, fallback),
    [draft]
  );

  const setField = useCallback((dottedPath: string, value: unknown) => {
    if (typeof dottedPath !== "string" || dottedPath.length === 0) return;
    setDraft((prev) => setIn(prev || {}, dottedPath, value));
    setDirtyPaths((prev) => {
      const next = new Set(prev);
      next.add(dottedPath);
      return next;
    });
  }, []);

  /**
   * Remove a key entirely (rather than setting it to null). Only truly
   * expressible for paths under WHOLE_DICT_PATHS, because those are replaced
   * wholesale; elsewhere the backend deep-merges, so the best a patch can say
   * is `null` — which is what buildPatch will emit for a deleted ordinary leaf.
   */
  const deleteField = useCallback((dottedPath: string) => {
    if (typeof dottedPath !== "string" || dottedPath.length === 0) return;
    setDraft((prev) => deleteIn(prev || {}, dottedPath));
    setDirtyPaths((prev) => {
      const next = new Set(prev);
      next.add(dottedPath);
      return next;
    });
  }, []);

  /**
   * True when `dottedPath` itself is dirty OR any leaf beneath it is, so a page
   * can highlight a whole group (e.g. isDirty("appearance.token_overrides")).
   */
  const isDirty = useCallback(
    (dottedPath: string): boolean => {
      if (typeof dottedPath !== "string" || dottedPath.length === 0) return false;
      if (dirtyPaths.has(dottedPath)) return true;
      const childPrefix = `${dottedPath}.`;
      for (const p of dirtyPaths) {
        if (p.startsWith(childPrefix)) return true;
      }
      return false;
    },
    [dirtyPaths]
  );

  const revert = useCallback(() => {
    setDraft(settings);
    setDirtyPaths(new Set());
    setError(null);
  }, [settings]);

  const save = useCallback(async () => {
    if (dirtyPaths.size === 0) return false;
    setSaving(true);
    const patch = buildPatch(draft, dirtyPaths);
    try {
      const res = await fetch("/api/settings", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      const data = (await res.json().catch(() => ({}))) as Partial<SettingsResponse> & { error?: string };
      if (!res.ok) {
        // Keep the draft so the user does not lose their edits.
        if (mounted.current) setError(data?.error || "Could not save settings");
        return false;
      }
      if (mounted.current) {
        setPath(data?.path ?? null);
        setSettings(data?.settings ?? {});
        setDraft(data?.settings ?? {});
        setDirtyPaths(new Set());
        setError(null);
      }
      return true;
    } catch {
      if (mounted.current) setError("Could not save settings");
      return false;
    } finally {
      if (mounted.current) setSaving(false);
    }
  }, [draft, dirtyPaths]);

  const reveal = useCallback(async (): Promise<{ ok?: boolean; error?: string }> => {
    try {
      const res = await fetch("/api/settings/reveal", { method: "POST" });
      const data = (await res.json().catch(() => ({}))) as { ok?: boolean; error?: string };
      if (!data?.ok && mounted.current) {
        setError(data?.error || "Could not reveal the settings file");
      }
      return data;
    } catch {
      if (mounted.current) setError("Could not reveal the settings file");
      return { ok: false };
    }
  }, []);

  const dirty = dirtyPaths.size > 0;

  /**
   * Another surface (the rail's theme popover, via useTheme's
   * persistTokenOverrides) can write settings.json without going through this
   * hook. Without this listener our `settings` copy silently goes stale and the
   * next `Save changes` would resurrect the very override the user just cleared.
   *
   * PRECEDENCE, and it is not negotiable: refetch ONLY when the draft is clean.
   * If the user has unsaved edits, we leave their draft strictly alone — their
   * pending work must never be clobbered by a background refetch. Saving is an
   * explicit act and it wins; a background sync is not allowed to overrule it.
   * The cost of skipping is a stale copy the user's own Save will overwrite
   * anyway, which is the correct trade.
   *
   * `dirtyRef` keeps the listener identity stable so we do not resubscribe on
   * every keystroke, while still reading the CURRENT dirty state at event time.
   */
  const dirtyRef = useRef(dirty);
  useEffect(() => {
    dirtyRef.current = dirty;
  }, [dirty]);

  useEffect(() => {
    const onSettingsChanged = () => {
      if (dirtyRef.current) return;   // the user's unsaved draft is authoritative
      load();
    };
    window.addEventListener("cockpit:settings-changed", onSettingsChanged);
    return () => window.removeEventListener("cockpit:settings-changed", onSettingsChanged);
  }, [load]);

  return useMemo(
    () => ({
      path,
      settings,
      draft,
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
    }),
    [
      path,
      settings,
      draft,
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
    ]
  );
}
