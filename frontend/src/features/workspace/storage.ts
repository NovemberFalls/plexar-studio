import { getModelHarness } from "../../modelCatalog";
import { dedupeLocations } from "./layoutGrid";
import { LOCATIONS_KEY, SESSIONS_KEY, type SavedLocation, type Session, type TauriWindow } from "./types";

export function lsLoad<T = unknown[]>(key: string, fallback: T = [] as unknown as T): T {
  try { return JSON.parse(localStorage.getItem(key) || JSON.stringify(fallback)); }
  catch (_) { return fallback; }
}

export function lsSave(key: string, value: unknown): void {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch (_) {}
}

export function loadSavedLocations(): SavedLocation[] {
  const raw = lsLoad<(string | SavedLocation)[]>(LOCATIONS_KEY);
  return dedupeLocations(raw.map((item) =>
    typeof item === "string" ? { path: item, bypassPermissions: false } : item
  ));
}

export function loadSavedSessions(): Session[] {
  return lsLoad<Session[]>(SESSIONS_KEY).map((s) => ({ ...s, harness: s.harness || getModelHarness(s.model) }));
}

export function saveSessions(sessions: Session[], activeIds: (string | number | null | undefined)[] = []): void {
  const slotOf = new Map<string | number, number>();
  activeIds.forEach((id, idx) => { if (id != null && !slotOf.has(id)) slotOf.set(id, idx); });
  const toSave = sessions
    .filter((s) => s.status !== "history")
    .map(({ name, model, workdir, terminalId, harness, codex_session_id,
      claude_session_id, antigravity_session_id, permissionMode, effort, fast, bypassPermissions, backendName, parentTerminalId, fromPhone, id,
      machine, machineLabel, remoteId }) => {
      const slot = slotOf.get(id);
      return {
        inGrid: slot != null,
        ...(slot != null ? { gridSlot: slot } : {}),
        name, model, workdir, terminalId, harness, codex_session_id,
        claude_session_id, antigravity_session_id, permissionMode, effort, fast, bypassPermissions, backendName, parentTerminalId, fromPhone,
        machine, machineLabel, remoteId,
      };
    });
  lsSave(SESSIONS_KEY, toSave);
}

export function notifyActivityChange(name: string, terminalId: string, prevState: string | undefined, currState: string | undefined): void {
  if (!prevState || !currState || document.hasFocus()) return;
  let title: string, body: string;
  if (currState === "waiting" && prevState !== "waiting") { title = "Action Required"; body = `${name} is waiting for you`; }
  else if (currState === "idle" && prevState === "busy") { title = "Task Complete"; body = `${name} has finished`; }
  else return;
  if ((window as TauriWindow).__TAURI_INTERNALS__) {
    void (async () => {
      try {
        const n = await import("@tauri-apps/plugin-notification");
        if (await n.isPermissionGranted() || (await n.requestPermission()) === "granted") n.sendNotification({ title, body });
        const { getCurrentWindow, UserAttentionType } = await import("@tauri-apps/api/window");
        await getCurrentWindow().requestUserAttention(UserAttentionType.Informational);
      } catch (e) { console.warn("desktop notification failed", e); }
    })();
  } else if ("Notification" in window && Notification.permission === "granted") {
    new Notification(title, { body, tag: `cockpit-${terminalId}` });
  }
}