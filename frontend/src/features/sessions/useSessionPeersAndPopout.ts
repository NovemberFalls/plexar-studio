import { useCallback, useEffect, useRef, useState } from "react";
import type { Dispatch, ReactNode, RefObject, SetStateAction } from "react";
import type { ToastAction, ToastType } from "../../components/Toast";
import type { PeersState } from "../../hooks/usePeers";
import type { PeerEntry, RemoteSessionRow, SessionRecord } from "../../types/api";
import { pullFamily, spliceFamilyAfter } from "../../utils/paneLayout";
import { dropUnpairedPeerSessions, followPeerLabels, peerSessionRecord, peersApi, reconcilePeerSessions } from "../../utils/peers";
import { toRecords, type Session, type TauriWindow } from "../workspace/types";

export interface UseSessionPeersAndPopoutArgs {
  sessions: Session[]; setSessions: Dispatch<SetStateAction<Session[]>>; sessionsRef: RefObject<Session[]>;
  setActiveIds: Dispatch<SetStateAction<(string | number | null)[]>>;
  removeSession: (localId: string | number) => Promise<unknown>;
  selectSession: (id: string | number) => void;
  allocLocalId: () => number; layout: number; scrollMode: boolean;
  peers: PeerEntry[]; peerLive: PeersState["live"]; peersLoaded: boolean;
  toast: (message: ReactNode, type?: ToastType, duration?: number, action?: ToastAction | null) => unknown;
}

export interface FamilyPullState {
  parentId: string | number; parentName: string; workerIds: (string | number)[]; anchor: number;
}

export function useSessionPeersAndPopout({ sessions, setSessions, sessionsRef, setActiveIds, removeSession, selectSession, allocLocalId, layout, scrollMode, peers, peerLive, peersLoaded, toast }: UseSessionPeersAndPopoutArgs) {
  const [poppedOutIds, setPoppedOutIds] = useState<Set<string | null>>(new Set());
  const [familyPull, setFamilyPull] = useState<FamilyPullState | null>(null);

  const peersRef = useRef(peers);
  const peerLiveRef = useRef(peerLive);
  useEffect(() => { peersRef.current = peers; peerLiveRef.current = peerLive; }, [peers, peerLive]);

  useEffect(() => {
    const bc = new BroadcastChannel("cockpit-popout");
    bc.onmessage = (event) => {
      if (event.data?.type === "CLOSED") {
        setPoppedOutIds((prev) => {
          const next = new Set(prev);
          next.delete(event.data.terminalId);
          return next;
        });
      }
    };
    return () => bc.close();
  }, []);

  const handlePopout = useCallback(async (session: Session) => {
    const terminalId = session.terminalId;
    if (!terminalId) return;
    const url = `/?popout=${encodeURIComponent(terminalId)}&name=${encodeURIComponent(session.name)}&model=${encodeURIComponent(session.model as string)}`;

    setPoppedOutIds((prev) => new Set([...prev, terminalId]));

    if ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__) {
      try {
        const { WebviewWindow } = await import("@tauri-apps/api/webviewWindow");
        const label = `popout-${terminalId.replace(/[^a-zA-Z0-9-]/g, "-")}`;
        const webview = new WebviewWindow(label, {
          url,
          title: `${session.name} — Plexar Studio`,
          width: 900,
          height: 700,
          minWidth: 600,
          minHeight: 400,
          center: true,
          dragDropEnabled: false,
        });
        webview.once("tauri://error", () => {
          setPoppedOutIds((prev) => { const next = new Set(prev); next.delete(terminalId); return next; });
        });
      } catch {
        window.open(url, `popout-${terminalId}`, "width=900,height=700,menubar=no,toolbar=no,location=no");
      }
    } else {
      window.open(url, `popout-${terminalId}`, "width=900,height=700,menubar=no,toolbar=no,location=no");
    }
  }, []);

  const popOutSession = useCallback((sessionId: string | number) => {
    const s = sessions.find((x) => x.id === sessionId);
    if (s) handlePopout(s);
  }, [sessions, handlePopout]);

  const reclaimPopout = useCallback(async (terminalId: string | null) => {
    if (!terminalId) return;
    const bc = new BroadcastChannel("cockpit-popout");
    bc.postMessage({ type: "RECLAIM", terminalId });
    bc.close();
    setPoppedOutIds((prev) => { const next = new Set(prev); next.delete(terminalId); return next; });
    if ((window as TauriWindow).__TAURI_INTERNALS__ || (window as TauriWindow).__TAURI__) {
      try {
        const { WebviewWindow } = await import("@tauri-apps/api/webviewWindow");
        const label = `popout-${terminalId.replace(/[^a-zA-Z0-9-]/g, "-")}`;
        const w = await WebviewWindow.getByLabel(label);
        await w?.close();
      } catch {
        // fall back: BroadcastChannel RECLAIM already posted above
      }
    }
  }, []);

  const adoptPeerSession = useCallback((peerId: string, remote: RemoteSessionRow) => {
    const existing = sessionsRef.current.find((s) => s.machine === peerId && s.remoteId === remote.id);
    if (existing) return existing.id;
    const peer = (peersRef.current.find((p) => p.id === peerId) || { id: peerId }) as PeerEntry;
    const id = allocLocalId();
    const record = peerSessionRecord(peer, remote, id as unknown as string) as unknown as Session;
    sessionsRef.current = [...sessionsRef.current, record];
    setSessions((prev) => [...prev, record]);
    return id;
  }, [allocLocalId, sessionsRef, setSessions]);

  const openPeerSession = useCallback((peerId: string, remote: RemoteSessionRow) => {
    selectSession(adoptPeerSession(peerId, remote));
  }, [adoptPeerSession, selectSession]);

  const endPeerSession = useCallback(async (peerId: string, remote: RemoteSessionRow) => {
    const rec = sessionsRef.current.find((s) => s.machine === peerId && s.remoteId === remote.id);
    if (rec) await removeSession(rec.id);
    const r = await peersApi.endSession(peerId, remote.id);
    if (!r.ok && r.status !== 404) {
      const peer = peersRef.current.find((p) => p.id === peerId);
      toast(`Could not end "${remote.name || remote.id}" on ${peer?.label || peerId}: ${r.error}`, "error");
    }
  }, [sessionsRef, removeSession, toast]);

  useEffect(() => {
    setSessions((prev) => {
      let next: SessionRecord[] = peersLoaded ? dropUnpairedPeerSessions(toRecords(prev), peers.map((p) => p.id)) : toRecords(prev);
      if (peersLoaded) next = followPeerLabels(next, peers);
      for (const [id, l] of Object.entries(peerLive)) {
        if (Array.isArray(l.sessions) && l.status && !l.status.reason) next = reconcilePeerSessions(next, id, l.sessions);
      }
      return next as unknown as Session[];
    });
  }, [peerLive, peers, peersLoaded, setSessions]);

  const confirmFamilyPull = useCallback(() => {
    const fp = familyPull;
    setFamilyPull(null);
    if (!fp) return;
    setActiveIds((prev) => (
      scrollMode
        ? spliceFamilyAfter(prev as (string | null)[], fp.workerIds as (string | null)[], fp.parentId as string)
        : pullFamily(prev as (string | null)[], fp.workerIds as (string | null)[], fp.anchor, layout)
    ));
  }, [familyPull, layout, scrollMode, setActiveIds]);

  return {
    poppedOutIds, handlePopout, popOutSession, reclaimPopout, peersRef, peerLiveRef,
    adoptPeerSession, openPeerSession, endPeerSession, familyPull, setFamilyPull, confirmFamilyPull,
  };
}