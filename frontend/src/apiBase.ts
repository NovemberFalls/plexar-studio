// API base resolution for Plexar Studio Rust.
//
// The Python Studio's window was a thin webview over the sidecar's own HTTP
// server (frontendDist = http://localhost:8420), which is why every launch
// briefly showed WebView2's "could not be reached" page. The Rust app EMBEDDS
// the frontend in the Tauri bundle instead, so the page is served from the
// Tauri origin (https://tauri.localhost on Windows, tauri://localhost
// elsewhere) and relative "/api/..." calls would hit the webview's asset
// protocol, not the sidecar.
//
// installApiBase() rewrites ONLY sidecar-owned relative paths (fetch,
// WebSocket, and EventSource) to the sidecar's loopback address when the page is not served by
// the sidecar itself. When the page IS served by the sidecar (the browser
// fallback UI at http://127.0.0.1:8520) or by the Vite dev server (which
// proxies), nothing is rewritten and behaviour is identical to the Python app.

export const SIDECAR_PORT = 8520;
export const SIDECAR_HTTP = `http://127.0.0.1:${SIDECAR_PORT}`;
export const SIDECAR_WS = `ws://127.0.0.1:${SIDECAR_PORT}`;

const SIDECAR_PREFIXES = ["/api/", "/ws/", "/remote/", "/.well-known/", "/shim/", "/v1/", "/docs", "/openapi.json"];

/** True when the page was loaded from the embedded Tauri bundle. */
export function servedFromTauriBundle(loc: Location = window.location): boolean {
  return loc.protocol === "tauri:" || loc.hostname === "tauri.localhost";
}

function isSidecarPath(path: string): boolean {
  return SIDECAR_PREFIXES.some((p) => path === p.replace(/\/$/, "") || path.startsWith(p));
}

/** Map a URL the page wants to reach onto the sidecar, or return it unchanged. */
export function resolveSidecarUrl(raw: string, loc: Location = window.location): string {
  if (!servedFromTauriBundle(loc)) return raw;
  if (raw.startsWith("/") && !raw.startsWith("//") && isSidecarPath(raw)) {
    return SIDECAR_HTTP + raw;
  }
  // Absolute URLs built from location.host (e.g. TerminalPane's WebSocket)
  // point at the bundle's host; move them to the sidecar.
  try {
    const u = new URL(raw);
    if (u.host === loc.host && isSidecarPath(u.pathname)) {
      const base = u.protocol === "ws:" || u.protocol === "wss:" ? SIDECAR_WS : SIDECAR_HTTP;
      return base + u.pathname + u.search + u.hash;
    }
  } catch {
    // Not an absolute URL; leave it alone.
  }
  return raw;
}

let installed = false;

export function installApiBase(): void {
  if (installed || typeof window === "undefined" || !servedFromTauriBundle()) return;
  installed = true;

  const nativeFetch = window.fetch.bind(window);
  window.fetch = (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    if (typeof input === "string") return nativeFetch(resolveSidecarUrl(input), init);
    if (input instanceof URL) return nativeFetch(resolveSidecarUrl(input.toString()), init);
    return nativeFetch(input, init);
  };

  const NativeWebSocket = window.WebSocket;
  class SidecarWebSocket extends NativeWebSocket {
    constructor(url: string | URL, protocols?: string | string[]) {
      super(resolveSidecarUrl(url.toString()), protocols);
    }
  }
  window.WebSocket = SidecarWebSocket as typeof WebSocket;

  if (typeof window.EventSource === "function") {
    const NativeEventSource = window.EventSource;
    class SidecarEventSource extends NativeEventSource {
      constructor(url: string | URL, eventSourceInitDict?: EventSourceInit) {
        super(resolveSidecarUrl(url.toString()), eventSourceInitDict);
      }
    }
    window.EventSource = SidecarEventSource as typeof EventSource;
  }
}

export function _resetApiBaseForTests(): void {
  installed = false;
}
