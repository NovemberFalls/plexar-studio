import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { computeEndEvents, computePauseEvents, formatEndEventToast, buildBusyTerminalIds, isTerminalState, MAILBOX_KIND } from "../../utils/bridgeEvents";
import type { BridgeRecord } from "../../utils/bridgeEvents";
import type { MailboxInfo } from "../../components/MailboxOverlay";
import type { ToastType } from "../../components/Toast";

const errMessage = (e: unknown): string => (e instanceof Error ? e.message : String(e));

export interface BridgeTargetSession { id: string | number; name: string; terminalId: string | null }

export interface MailboxRecord extends BridgeRecord {
  participants?: { terminal_id?: string | null; handle?: string; role?: string; name?: string }[];
  rounds_used?: number;
  max_rounds?: number;
}

export interface UseMailboxBridgesParams {
  backendReady: boolean;
  sessions: ReadonlyArray<BridgeTargetSession>;
  toast: (message: string, type?: ToastType) => unknown;
}

export function useMailboxBridges({ backendReady, sessions, toast }: UseMailboxBridgesParams) {
  const [bridgeModal, setBridgeModal] = useState<{ open: boolean; fromSessionId: string | number | null }>({ open: false, fromSessionId: null });
  const [mailboxes, setMailboxes] = useState<MailboxRecord[]>([]);
  const prevMailboxStatesRef = useRef<Map<string, BridgeRecord>>(new Map());
  const seenMailboxIdsRef = useRef<Set<string>>(new Set());
  const pausedMailboxIdsRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    if (!backendReady) return;
    const fetchMailboxes = async () => {
      try {
        const res = await fetch("/api/bridge/mb");
        if (!res.ok) return;
        const data = await res.json();
        const list: MailboxRecord[] = data.bridges || [];
        setMailboxes(list);

        computePauseEvents(list, pausedMailboxIdsRef.current).forEach((rec) => {
          toast(
            `Bridge paused at its round cap (${rec.rounds_used}/${rec.max_rounds}) — grant more rounds or end it`,
            "warning",
          );
        });

        const events = computeEndEvents(MAILBOX_KIND, list, prevMailboxStatesRef.current, seenMailboxIdsRef.current);
        events.forEach((evt) => {
          const { message, type } = formatEndEventToast(evt);
          toast(message, type);
        });
      } catch (_) {
        // soft-fail — stale bridge state is not critical
      }
    };
    fetchMailboxes();
    const id = setInterval(fetchMailboxes, 3000);
    return () => clearInterval(id);
  }, [backendReady, toast]);

  const handleOpenBridge = useCallback((sessionId: string | number) => {
    setBridgeModal({ open: true, fromSessionId: sessionId });
  }, []);

  const handleCloseBridge = useCallback(() => {
    setBridgeModal({ open: false, fromSessionId: null });
  }, []);

  const fetchLatestAssistant = useCallback(async (terminalId: string | number): Promise<string | null> => {
    try {
      const res = await fetch(`/api/terminals/${terminalId}/latest-assistant`);
      if (!res.ok) return null;
      const data = await res.json();
      return data.text || null;
    } catch (_) {
      return null;
    }
  }, []);

  const handleSendManual = useCallback(async ({ to, text, prefix }: { to: string | number; text: string; prefix?: string }) => {
    const fromSession = sessions.find((s) => s.id === bridgeModal.fromSessionId);
    const toSession = sessions.find((s) => s.id === to);
    if (!fromSession?.terminalId || !toSession?.terminalId) {
      toast("Session not running", "error");
      return;
    }
    try {
      const res = await fetch("/api/bridge/manual", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          from_terminal_id: fromSession.terminalId,
          to_terminal_id: toSession.terminalId,
          message: text,
          prefix,
        }),
      });
      const data = await res.json();
      if (data.ok) toast(`Bridged to "${toSession.name}"`, "success");
      else toast(`Bridge failed: ${data.error || "unknown"}`, "error");
    } catch (err) {
      toast(`Bridge failed: ${errMessage(err)}`, "error");
    }
    handleCloseBridge();
  }, [sessions, bridgeModal.fromSessionId, toast, handleCloseBridge]);

  const handleStartMailbox = useCallback(async ({ leadId, workerIds, topic, maxRounds }: { leadId: string | number; workerIds: (string | number)[]; topic: string; maxRounds?: number }) => {
    const leadSession = sessions.find((s) => s.id === leadId);
    const workerSessions = workerIds.map((id) => sessions.find((s) => s.id === id)).filter((s): s is BridgeTargetSession => !!s);
    if (!leadSession?.terminalId || workerSessions.length !== workerIds.length
        || workerSessions.some((s) => !s.terminalId)) {
      const msg = "One or more selected sessions are not running";
      toast(msg, "error");
      return { ok: false, error: msg };
    }
    try {
      const res = await fetch("/api/bridge/mailbox", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          lead_id: leadSession.terminalId,
          worker_ids: workerSessions.map((s) => s.terminalId),
          topic,
          max_rounds: maxRounds,
        }),
      });
      const data = await res.json();
      if (data.ok) {
        toast(`Bridge started — ${workerSessions.length + 1} sessions linked`, "info");
        handleCloseBridge();
      } else {
        toast(data.error || "Failed to start bridge", "error");
      }
      return data;
    } catch (err) {
      toast(`Failed to start bridge: ${errMessage(err)}`, "error");
      return { ok: false, error: errMessage(err) };
    }
  }, [sessions, toast, handleCloseBridge]);

  const handleExtendMailbox = useCallback(async (mailboxId: string, additional: number) => {
    try {
      const res = await fetch(`/api/bridge/mb/${mailboxId}/extend`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ additional }),
      });
      const data = await res.json();
      if (!data.ok) {
        toast(data.error || "Could not grant more rounds", "error");
        return;
      }
      toast(`Granted ${additional} more round${additional === 1 ? "" : "s"} — bridge resumed`, "info");
      setMailboxes((prev) =>
        prev.map((m) => (m.mailbox_id === mailboxId ? { ...m, ...data } : m)),
      );
    } catch (err) {
      toast(`Could not grant more rounds: ${errMessage(err)}`, "error");
    }
  }, [toast]);

  const handleEndMailbox = useCallback(async (mailboxId: string) => {
    try {
      await fetch(`/api/bridge/mb/${mailboxId}`, { method: "DELETE" });
      toast("Bridge ended", "info");
      setMailboxes((prev) => prev.filter((m) => m.mailbox_id !== mailboxId));
    } catch (err) {
      toast(`Failed to end bridge: ${errMessage(err)}`, "error");
    }
  }, [toast]);

  const getMailboxForTerminal = useCallback((terminalId: string | null | undefined): MailboxInfo | null => {
    if (!terminalId) return null;
    for (const mbx of mailboxes) {
      if (!mbx?.state || isTerminalState(mbx.state)) continue;
      const me = (mbx.participants || []).find((p) => p.terminal_id === terminalId);
      if (!me) continue;
      return {
        mailbox_id: mbx.mailbox_id ?? "",
        state: mbx.state,
        handle: me.handle ?? "",
        isLead: me.role === "lead",
        rounds_used: mbx.rounds_used ?? 0,
        max_rounds: mbx.max_rounds ?? 0,
      };
    }
    return null;
  }, [mailboxes]);

  const busyTerminalIds = useMemo(
    () => buildBusyTerminalIds(mailboxes),
    [mailboxes],
  );

  return {
    bridgeModal,
    mailboxes,
    handleOpenBridge,
    handleCloseBridge,
    fetchLatestAssistant,
    handleSendManual,
    handleStartMailbox,
    handleExtendMailbox,
    handleEndMailbox,
    getMailboxForTerminal,
    busyTerminalIds,
  };
}