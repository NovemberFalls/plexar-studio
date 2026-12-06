/* eslint-disable react-refresh/only-export-components -- resolveBucket/normalizeBucketPath
 * are pure helpers the test suite exercises directly; splitting them into a
 * separate module for fast-refresh's sake would be pure ceremony here. */
/**
 * TasksView — the Plexar-Framework's own TASKS page (`{base}/app`) filling
 * Studio's content area, in a Tauri child webview exactly like Chat.
 *
 * Mechanics are a COPY of ChatView.jsx (webview creation, geometry
 * observers, overlay-hiding, close-on-unmount, tauri://error fallback) with
 * one addition ChatView does not have: **B7 — probe first.** The framework
 * has no keep-alive of its own visible to Studio, and a blank webview over a
 * process that never started reads as a Studio bug rather than "start the
 * daemon". `GET /api/framework/summary` is Studio's OWN backend route (see
 * server.py) proxying the framework's `/api/summary` + `/api/daemon` — the
 * framework sends no CORS headers, so a `fetch` straight at `:8430` from this
 * origin could not even read the response. **This view therefore never
 * fetches `:8430` directly, on purpose** (HANDOFF-studio-framework-pilot.md
 * §3.3).
 *
 * B9 — the deep link: the active Location's folder is matched against the
 * summary's `buckets[*].cwd` (normalised separators, case-insensitive,
 * longest-prefix wins) so `{base}/app?bucket=<name>` opens on the right
 * repo. No match opens `/app` with no bucket.
 */

import { useCallback, useEffect, useRef, useState } from "react";
import type { Webview } from "@tauri-apps/api/webview";
import { ListChecks, ExternalLink } from "lucide-react";

export const TASKS_WEBVIEW_LABEL = "plexar-tasks-embedded";

/* ── Load-time (2.1.48) ─────────────────────────────────────────────────────
 * Opening TASKS used to cost: one probe round trip, THEN a brand-new WebView2
 * (a fresh renderer process), THEN the framework page's own cold load including
 * a render-blocking Google Fonts stylesheet -- on EVERY visit, because leaving
 * the view closed the webview. Measured 2026-09-30: Studio's probe answers in
 * ~10-45 ms and every framework API in <7 ms, so the wait was all webview.
 *
 *   1. The probe is cached module-wide and PREFETCHED at app start
 *      (prefetchFrameworkProbe, called from App), so the first visit does not
 *      wait for it and later visits never do. A stale answer (>30 s) is
 *      refreshed in the background, never blocking the render.
 *   2. The webview is KEPT ALIVE across view switches: leaving TASKS hides it,
 *      coming back re-shows the same renderer with its page already loaded.
 *      This deliberately replaces B6's "close, never hide" -- the cost is one
 *      idle renderer while Studio runs; it is still closed when the URL changes
 *      (bucket switch) and when the window unloads, so it is never orphaned.
 */
const PROBE_FRESH_MS = 30_000;
export interface FrameworkBucketInfo {
  cwd?: string | null;
  [extra: string]: unknown;
}
export type FrameworkBuckets = Record<string, FrameworkBucketInfo>;
export interface FrameworkProbe {
  up: boolean;
  base: string | null;
  reason?: string;
  buckets?: FrameworkBuckets;
  orch?: boolean;
}
interface ProbeCache {
  value: FrameworkProbe | null;
  at: number;
  inflight: Promise<FrameworkProbe> | null;
}
interface LiveView {
  view: Webview | null;
  url: string | null;
}
let probeCache: ProbeCache = { value: null, at: 0, inflight: null };
let live: LiveView = { view: null, url: null };

async function runProbe(): Promise<FrameworkProbe> {
  try {
    const res = await fetch("/api/framework/summary");
    const data = await res.json().catch(() => null);
    if (!res.ok || !data || data.up !== true) {
      return { up: false, base: data?.base || null, reason: data?.reason || "unreachable" };
    }
    // `orch` is true for a framework that serves the orch run view, whose /app
    // takes ?session= and ?run=. An older framework is never sent either.
    return { up: true, base: data.base, buckets: data.buckets || {}, orch: data.orch === true };
  } catch {
    return { up: false, base: null, reason: "unreachable" };
  }
}

/** Start (or join) a probe; resolves to the fresh answer and updates the cache. */
export function prefetchFrameworkProbe() {
  if (!probeCache.inflight) {
    probeCache.inflight = runProbe().then((value) => {
      probeCache = { value, at: Date.now(), inflight: null };
      return value;
    });
  }
  return probeCache.inflight;
}

/** Test seam: forget the cached probe and any live webview handle. */
export function _resetTasksCache() {
  probeCache = { value: null, at: 0, inflight: null };
  live = { view: null, url: null };
}

function closeLive() {
  const v = live.view;
  live = { view: null, url: null };
  if (v) { try { v.close(); } catch { /* window already tearing down */ } }
}

if (typeof window !== "undefined") {
  window.addEventListener("beforeunload", closeLive);
}

/** `.fixed.inset-0` is this codebase's overlay idiom — see ChatView.jsx. */
function anyOverlayOpen() {
  return document.querySelector(".fixed.inset-0") !== null;
}

/** Normalise a filesystem path the same way on both sides of a comparison:
 *  backslashes to forward slashes, no trailing slash, lowercase. Pinned by
 *  HANDOFF-studio-framework-pilot.md §3.2 B9. */
export function normalizeBucketPath(p: unknown) {
  if (typeof p !== "string" || !p) return "";
  let s = p.replace(/\\/g, "/").toLowerCase();
  while (s.length > 1 && s.endsWith("/")) s = s.slice(0, -1);
  return s;
}

/** Which framework bucket (if any) the active Location's folder belongs to:
 *  equal to the bucket's cwd, or nested inside it. Longest cwd wins ties. */
export function resolveBucket(activeLocationFolder: string | null | undefined, buckets: FrameworkBuckets | null | undefined) {
  const folder = normalizeBucketPath(activeLocationFolder);
  if (!folder || !buckets || typeof buckets !== "object") return null;
  let best: string | null = null;
  let bestLen = -1;
  for (const [name, info] of Object.entries(buckets)) {
    const cwd = normalizeBucketPath(info?.cwd);
    if (!cwd) continue;
    const matches = folder === cwd || folder.startsWith(`${cwd}/`);
    if (matches && cwd.length > bestLen) {
      best = name;
      bestLen = cwd.length;
    }
  }
  return best;
}

/** The page TASKS opens. A run named by a toast wins; otherwise the bucket match
 *  (older framework) and, on an orch framework, the focused pane's session id so
 *  the page opens on that pane's runs. Null while the framework is not up. */
export function buildTasksUrl(
  probe: FrameworkProbe | null | undefined,
  { bucket = null, sessionId = null, runId = null }: { bucket?: string | null; sessionId?: string | null; runId?: string | null } = {},
) {
  if (!probe?.up || !probe.base) return null;
  const params = new URLSearchParams();
  if (probe.orch && runId) {
    params.set("run", runId);
  } else {
    if (bucket) params.set("bucket", bucket);
    if (probe.orch && sessionId) params.set("session", sessionId);
  }
  const qs = params.toString();
  return `${probe.base}/app${qs ? `?${qs}` : ""}`;
}

export interface TasksViewProps {
  activeLocationFolder?: string | null;
  forcedBucket?: string | null;
  sessionId?: string | null;
  runId?: string | null;
  onError?: (message: string) => void;
}

export default function TasksView({ activeLocationFolder = null, forcedBucket = null,
  sessionId = null, runId = null, onError }: TasksViewProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<Webview | null>(null);
  const [isTauri] = useState(
    () => typeof window !== "undefined" && Boolean((window as unknown as { __TAURI_INTERNALS__?: unknown; __TAURI__?: unknown }).__TAURI_INTERNALS__ || (window as unknown as { __TAURI__?: unknown }).__TAURI__),
  );
  const [failed, setFailed] = useState<string | null>(null);
  // null while in flight, then {up:true, base, buckets} or {up:false, base, reason}.
  const [probe, setProbe] = useState<FrameworkProbe | null>(() => probeCache.value);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  // B7: probe THROUGH Studio's own backend before ever creating a webview.
  // A cached answer renders immediately; a stale or missing one is refreshed.
  useEffect(() => {
    let cancelled = false;
    if (!probeCache.value || Date.now() - probeCache.at > PROBE_FRESH_MS) {
      prefetchFrameworkProbe().then((value) => { if (!cancelled) setProbe(value); });
    }
    return () => { cancelled = true; };
  }, []);

  const bucket = probe?.up
    ? (forcedBucket && Object.prototype.hasOwnProperty.call(probe.buckets || {}, forcedBucket)
        ? forcedBucket
        : resolveBucket(activeLocationFolder, probe.buckets))
    : null;
  const url = buildTasksUrl(probe, { bucket, sessionId, runId });

  /** Push the measured rect of our placeholder onto the webview. Identical
   *  to ChatView.jsx's `sync` — see there for why the DOM node is the single
   *  source of truth for geometry. */
  const sync = useCallback(async () => {
    const view = viewRef.current;
    const host = hostRef.current;
    if (!view || !host) return;
    const r = host.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) {
      try { await view.hide(); } catch { /* the window may be closing */ }
      return;
    }
    try {
      const { LogicalPosition, LogicalSize } = await import("@tauri-apps/api/dpi");
      await view.setPosition(new LogicalPosition(Math.round(r.left), Math.round(r.top)));
      await view.setSize(new LogicalSize(Math.round(r.width), Math.round(r.height)));
      if (anyOverlayOpen()) await view.hide();
      else await view.show();
    } catch {
      /* a teardown race; the next sync fixes it */
    }
  }, []);

  useEffect(() => {
    if (!isTauri || !url) return undefined;
    let cancelled = false;
    let view: Webview | null = null;

    // Same page already loaded in a hidden renderer: re-show it, no reload.
    if (live.view && live.url === url) {
      viewRef.current = live.view;
      sync();
      return () => {
        cancelled = true;
        const v = viewRef.current;
        viewRef.current = null;
        if (v) { try { v.hide(); } catch { /* window tearing down */ } }
      };
    }
    closeLive();

    (async () => {
      try {
        const [{ Webview }, { getCurrentWindow }] = await Promise.all([
          import("@tauri-apps/api/webview"),
          import("@tauri-apps/api/window"),
        ]);
        if (cancelled) return;
        const host = hostRef.current;
        const r = host ? host.getBoundingClientRect() : { left: 0, top: 0, width: 800, height: 600 };
        view = new Webview(getCurrentWindow(), TASKS_WEBVIEW_LABEL, {
          url,
          x: Math.round(r.left),
          y: Math.round(r.top),
          width: Math.max(1, Math.round(r.width)),
          height: Math.max(1, Math.round(r.height)),
        });
        view.once<unknown>("tauri://error", (e) => {
          const msg = typeof e?.payload === "string" ? e.payload : "the window manager refused it";
          setFailed(msg);
          onErrorRef.current?.(msg);
        });
        if (cancelled) { try { view.close(); } catch { /* already gone */ } return; }
        viewRef.current = view;
        live = { view, url };
        sync();
      } catch (err) {
        if (!cancelled) { const m = err instanceof Error ? err.message : String(err); setFailed(m); onErrorRef.current?.(m); }
      }
    })();

    return () => {
      cancelled = true;
      const v = viewRef.current || view;
      viewRef.current = null;
      // HIDE, keeping the loaded page for the next visit (see the load-time note
      // at the top). A view whose creation never finished is not kept.
      if (v && live.view === v) { try { v.hide(); } catch { /* window tearing down */ } }
      else if (v) { try { v.close(); } catch { /* window already tearing down */ } }
    };
  }, [isTauri, url, sync]);

  // Geometry and overlay tracking — identical to ChatView.jsx.
  useEffect(() => {
    if (!isTauri) return undefined;
    const host = hostRef.current;
    const ro = new ResizeObserver(() => sync());
    if (host) ro.observe(host);
    const mo = new MutationObserver(() => sync());
    mo.observe(document.body, { childList: true, subtree: true, attributes: true,
                                attributeFilter: ["class", "style"] });
    window.addEventListener("resize", sync);
    return () => {
      ro.disconnect();
      mo.disconnect();
      window.removeEventListener("resize", sync);
    };
  }, [isTauri, sync]);

  const notRunning = probe != null && probe.up === false;
  const showFallback = !isTauri || failed || notRunning;

  return (
    <div
      ref={hostRef}
      data-testid="tasks-view"
      style={{ flex: 1, minWidth: 0, minHeight: 0, background: "var(--cc-bg)", position: "relative" }}
    >
      {showFallback && (
        <div
          style={{
            position: "absolute", inset: 0, display: "flex", flexDirection: "column",
            alignItems: "center", justifyContent: "center", gap: 10, padding: 24,
            textAlign: "center", color: "var(--cc-muted)",
          }}
        >
          <ListChecks size={28} style={{ opacity: 0.5 }} />
          <div style={{ fontSize: 13, color: "var(--cc-fg)" }}>
            {failed
              ? "Plexar Tasks could not be opened here"
              : !isTauri
                ? "Plexar Tasks opens in the desktop app"
                : "Plexar-Framework isn't running."}
          </div>
          <div style={{ fontSize: 11, lineHeight: 1.6, maxWidth: 460 }}>
            {failed
              ? failed
              : !isTauri
                ? "Tasks is embedded with a native webview, which the browser dev server has no " +
                  "equivalent for."
                : notRunning
                  ? "Start it with `plexar up`."
                  : "Checking Plexar-Framework…"}
          </div>
          <div
            data-testid="tasks-framework-callout"
            style={{ fontSize: 11, lineHeight: 1.6, maxWidth: 460, marginTop: 6, padding: "8px 12px",
                     border: "1px solid var(--cc-border)", borderRadius: 8 }}
          >
            Tasks is a window onto Plexar Framework, our task framework. It is still being
            built and isn't public yet. We'll open-source it when it's ready.
          </div>
          {notRunning && probe?.base && (
            <a
              href={`${probe.base}/app`}
              target="_blank"
              rel="noreferrer"
              style={{ fontSize: 11, color: "var(--cc-accent)", display: "inline-flex",
                       alignItems: "center", gap: 5 }}
            >
              <ExternalLink size={12} /> Open in browser
            </a>
          )}
        </div>
      )}
    </div>
  );
}
