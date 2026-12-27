import { useEffect, useRef, useState } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";

interface TauriWindow extends Window {
  __TAURI_INTERNALS__?: unknown;
  __TAURI__?: unknown;
}

const DEFAULT_CHAT_URL = "https://chat.plexar.tech";

export interface UseTauriUpdaterParams {
  toast: (message: string, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
  chatUrlFallback?: string;
}

export function useTauriUpdater({ toast, chatUrlFallback = DEFAULT_CHAT_URL }: UseTauriUpdaterParams): { chatUrl: string } {
  const [chatUrl, setChatUrl] = useState(chatUrlFallback);
  const toastRef = useRef(toast);

  useEffect(() => {
    toastRef.current = toast;
  }, [toast]);

  useEffect(() => {
    let cancelled = false;
    let tauriPoll: ReturnType<typeof setInterval> | null = null;

    const waitForTauri = () => new Promise<boolean>((resolve) => {
      const isTauri = () => !!(
        typeof window !== "undefined" && ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__)
      );
      if (isTauri()) return resolve(true);
      let attempts = 0;
      tauriPoll = setInterval(() => {
        attempts++;
        if (cancelled) { if (tauriPoll) clearInterval(tauriPoll); resolve(false); return; }
        if (isTauri()) { if (tauriPoll) clearInterval(tauriPoll); resolve(true); }
        else if (attempts >= 20) { if (tauriPoll) clearInterval(tauriPoll); resolve(false); }
      }, 100);
    });

    (async () => {
      const hasTauri = await waitForTauri();
      console.log("[updater] IPC bridge:", hasTauri ? "available" : "not found (browser mode)");
      if (!hasTauri || cancelled) return;
      try {
        console.log("[updater] Checking for updates...");
        const { check } = await import("@tauri-apps/plugin-updater");
        const update = await check();
        console.log("[updater] Result:", update ? `v${update.version} available` : "up to date");
        if (cancelled || !update) return;
        toastRef.current(
          `Update available: v${update.version}`,
          "info",
          0,
          {
            label: "Install & Restart",
            onClick: async () => {
              try {
                toastRef.current("Downloading update...", "info", 0);
                try { await fetch("/api/shutdown?reason=update", { method: "POST" }); } catch (_) {}
                for (let i = 0; i < 40; i++) {
                  await new Promise((r) => setTimeout(r, 250));
                  try { await fetch("/api/version", { cache: "no-store" }); } catch (_) { break; }
                }
                await update.downloadAndInstall();
                const { relaunch } = await import("@tauri-apps/plugin-process");
                await relaunch();
              } catch (err) {
                toastRef.current(`Update failed: ${err instanceof Error ? err.message : String(err)}`, "error");
              }
            },
          }
        );
      } catch (err) {
        console.error("[updater] check failed:", err);
      }
    })();

    return () => { cancelled = true; if (tauriPoll) clearInterval(tauriPoll); };
  }, []);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const res = await fetch("/api/settings");
        if (!res.ok) return;
        const data = await res.json();
        const configured = data?.settings?.chat?.url;
        if (cancelled || typeof configured !== "string" || !configured.trim()) return;
        const trimmed = configured.trim();
        if (!/^https?:\/\//i.test(trimmed)) {
          toastRef.current(`Plexar Chat address must start with http:// or https:// — got "${trimmed}"`, "error");
          return;
        }
        setChatUrl(trimmed);
      } catch {
        /* keep the default */
      }
    })();
    return () => { cancelled = true; };
  }, []);

  return { chatUrl };
}