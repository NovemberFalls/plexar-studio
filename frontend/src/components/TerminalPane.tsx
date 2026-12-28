import { useEffect, useRef, useCallback, useState, forwardRef, useImperativeHandle } from "react";
import type { ReactNode } from "react";
import type { ITheme } from "@xterm/xterm";
import type { Theme } from "../themes/themeData";
import type { SessionRecord } from "../types/api";
import type { WorkflowSummaryRow } from "./WorkflowsPanel";
import type { ToastType } from "./Toast";
import type { Dims } from "../utils/terminalFit";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { CanvasAddon } from "@xterm/addon-canvas";
import { SearchAddon } from "@xterm/addon-search";
import { X, Minus, GripVertical, GitFork, Search, Link2, ExternalLink, Workflow, OctagonX, EllipsisVertical, Star, Monitor } from "lucide-react";
import { useTheme } from "../hooks/useTheme";
import StateIcon from "./StateIcon";
import WorkflowsPanel from "./WorkflowsPanel";
import CodexUsageBadge from "./CodexUsageBadge";
import CodexTranscript from "./CodexTranscript";
import { createTerminalClipboard } from "../utils/terminalClipboard";
import PaneActionsMenu from "./PaneActionsMenu";
import { useModelCatalog, getModelHarness, harnessModelServedName } from "../modelCatalog";
import { createReplayCursor, replayQuery, consumeReplayFrame, createReplayHold, preserveCodexScrollback, attachCodexHistoryScroll } from "../utils/terminalReplay";
import { isContainerMeasurable, dimsChanged, debounce } from "../utils/terminalFit";
import { getPlatformInfo, getPlatformInfoSync, PLATFORM_INFO_PENDING, buildWindowsPtyOption } from "../utils/platformInfo";
import { buildXtermTheme, withAlpha } from "../utils/xtermTheme";
import { diagnoseSocketFailure, WS_REFUSED, REFUSED_MESSAGE } from "../wsDiagnose";
import { isPeerSession, sessionSocketPath, PEER_UNAVAILABLE } from "../utils/peers";
import "@xterm/xterm/css/xterm.css";

/**
 * xterm theme for a pane. With the app background showing, the canvas
 * BACKGROUND is fully transparent and text colours stay fully opaque: the pane
 * container behind it already paints --cc-term at the user's panel opacity, and
 * that must be the ONLY tinted layer. Owner QA, 2.1.59: the canvas, xterm's
 * scrollable element and the container each carried the same translucent
 * colour, and xterm's own stylesheet paints `.xterm-viewport` solid #000, so
 * the panes stayed black whatever the slider said. The `term-see-through`
 * class on the container (index.css) clears xterm's own backgrounds.
 */
interface PaneThemeInputs {
  theme: Theme;
  accent: string | null;
  tokenOverrides: Record<string, unknown> | null;
  backgroundActive?: boolean;
  backgroundPaneOpacity?: number;
}

function buildPaneXtermTheme({ theme, accent, tokenOverrides, backgroundActive }: PaneThemeInputs): ITheme {
  const base = buildXtermTheme(theme, { accent, tokenOverrides });
  if (!backgroundActive) return base;
  const themeRec = theme as unknown as Record<string, string | undefined> | null | undefined;
  const solid = ((tokenOverrides && tokenOverrides["--cc-term"]) as string | undefined) || themeRec?.term || themeRec?.bg;
  if (!solid) return base;
  return {
    ...base,
    background: withAlpha(solid, 0, typeof document !== "undefined" ? document : undefined),
    cursorAccent: solid,
  };
}

/** Live usage summary for one session (the part the header reads). */
export interface PaneUsage {
  total_tokens?: number;
  est_cost_usd?: number;
  effort?: string | null;
  tokensPerSec?: number;
  [extra: string]: unknown;
}

export interface PaneWorkflowSummary {
  count: number;
  inProgressCount: number;
  items: WorkflowSummaryRow[];
}

export interface TerminalPaneHandle {
  focus: () => void;
  paste: (text: string) => void;
  interrupt: () => boolean;
}

export interface TerminalPaneProps {
  session: SessionRecord;
  onClose?: () => void;
  onHide?: () => void;
  paneIndex: number;
  onSwap?: (fromIndex: number, toIndex: number) => void;
  onDragSourceChange?: (paneIndex: number | null) => void;
  onMakeFeatured?: () => void;
  terminalZoom?: number;
  toast?: (message: ReactNode, type?: ToastType) => void;
  onFork?: () => void;
  onOpenBridge?: () => void;
  onPopout?: (session: SessionRecord) => void;
  workflowSummary?: PaneWorkflowSummary | null;
  onRenameSession?: (newName: string, syncClaude: boolean) => Promise<void>;
  usage?: PaneUsage | null;
  taskDone?: boolean;
}

const TerminalPane = forwardRef<TerminalPaneHandle, TerminalPaneProps>(function TerminalPane({
  session,       // { id, name, terminalId, model, status, activityState }
  onClose,       // () => void -- ENDS the session (kills the terminal; Undo toast follows)
  onHide,        // () => void | undefined -- takes the pane off the grid, session keeps running
  paneIndex,     // number — position in the grid
  onSwap,        // (fromIndex, toIndex) => void
  onDragSourceChange, // (paneIndex | null) => void — notify parent of drag start/end
  onMakeFeatured,  // () => void | undefined — promote this pane into the featured cell (3/5/7 layouts only; undefined when already featured or the layout has no featured cell)
  terminalZoom = 13, // terminal font size (zoom level)
  toast,           // (msg, type) => void — optional toast notification
  onFork,          // () => void — fork session (new session, same workdir)
  onOpenBridge,    // () => void — open the bridge modal pre-selected to this pane
  onPopout,        // (session) => void — open terminal in separate window
  workflowSummary, // { count: number, inProgressCount: number, items: array } | null — recent workflows
  onRenameSession, // (newName: string, syncClaude: boolean) => Promise<void> — PATCH rename, owned by App.jsx (updates sidebar name)
  usage,           // { total_tokens, est_cost_usd, effort, tokensPerSec } | null | undefined — live usage summary for this session
  taskDone = false, // boolean — a Plexar-Framework task named this pane's session_id in a done/failed/abandoned event; App.jsx clears it on focus
}, ref) {
  const termRef = useRef<HTMLDivElement | null>(null);       // DOM ref
  const xtermRef = useRef<Terminal | null>(null);      // Terminal instance
  const fitRef = useRef<FitAddon | null>(null);        // FitAddon instance
  const canvasAddonRef = useRef<CanvasAddon | null>(null); // CanvasAddon instance (for explicit pre-dispose)
  const wsRef = useRef<WebSocket | null>(null);         // WebSocket
  const connectedTerminalIdRef = useRef<string | null>(null);
  const replayCursorRef = useRef(createReplayCursor());
  const [historyWarning, setHistoryWarning] = useState<string | null>(null);
  const [showTranscript, setShowTranscript] = useState<boolean | string>(false);
  const [transcriptStatusHost, setTranscriptStatusHost] = useState<HTMLDivElement | null>(null);
  const transcriptOpenRef = useRef(false);
  transcriptOpenRef.current = Boolean(showTranscript);
  const codexRef = useRef(false);
  codexRef.current = session.harness === "codex" || getModelHarness(session.model) === "codex";
  const terminalIdRef = useRef(session.terminalId);
  terminalIdRef.current = session.terminalId;
  // A session on another machine (Studio peer) attaches through /ws/peer and has
  // no LOCAL terminal id, so nothing keyed on one (upload, rename, transcript,
  // the actions menu's /api/terminals routes) may run for it.
  const isPeer = isPeerSession(session);
  const peerRef = useRef(isPeer);
  peerRef.current = isPeer;
  const socketPath = sessionSocketPath(session);
  const socketPathRef = useRef(socketPath);
  socketPathRef.current = socketPath;
  const resizeObserver = useRef<ResizeObserver | null>(null);
  const lastSentDimsRef = useRef<Dims | null>(null); // { cols, rows } last successfully sent to the backend — dedupes redundant resize sends
  // One PTY can be shown by several panes (this machine's and a peer's). Every
  // xterm must carry the PTY's cols/rows, so when the server announces a size
  // another pane set, this pane FOLLOWS it: layout fits stop until the user acts
  // on this pane (click, focus, key), which claims the size back.
  const followerRef = useRef(false);
  const claimedDimsRef = useRef<Dims | null>(null); // the size THIS pane last asked for
  const [foreignSize, setForeignSize] = useState(false);
  const reconnectTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const reconnectAttempts = useRef(0);
  // Sticky: once the server has told us this origin is not allowed, reconnecting
  // cannot fix it. Without this the pane retries forever under a message claiming
  // the backend is down — a false statement about the machine's state.
  const originRefused = useRef(false);
  const pendingDataRef = useRef("");  // Batched WS data for xterm
  const writeRafRef = useRef<number | null>(null);   // rAF handle for batched writes
  // Hides the pane while a full history replay is buffered, then shows it already
  // at the bottom (see createReplayHold). Built lazily; it only reads refs.
  const replayHoldRef = useRef<ReturnType<typeof createReplayHold> | null>(null);
  if (!replayHoldRef.current) {
    replayHoldRef.current = createReplayHold({
      hide: () => { if (termRef.current) termRef.current.style.visibility = "hidden"; },
      show: () => { if (termRef.current) termRef.current.style.visibility = ""; },
      takePending: () => {
        const data = pendingDataRef.current;
        pendingDataRef.current = "";
        return data;
      },
      write: (data, done) => {
        if (xtermRef.current) xtermRef.current.write(data, done); else done();
      },
      scrollToBottom: () => { xtermRef.current?.scrollToBottom(); },
    });
  }
  const searchRef = useRef<SearchAddon | null>(null);       // SearchAddon instance
  const [searchVisible, setSearchVisible] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [workflowsOpen, setWorkflowsOpen] = useState(false);
  const [actionsMenuOpen, setActionsMenuOpen] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [renameValue, setRenameValue] = useState("");
  const [renameSyncClaude, setRenameSyncClaude] = useState(true);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const renameInputRef = useRef<HTMLInputElement | null>(null);
  const actionsMenuBtnRef = useRef<HTMLButtonElement | null>(null);
  const { theme, accent, tokenOverrides, backgroundActive = false, backgroundPaneOpacity = 1 } = useTheme();

  // Latest theme inputs, readable from the mount-only terminal-construction
  // effect without adding them to its dep list.
  const xtermThemeInputsRef = useRef<PaneThemeInputs>({ theme, accent, tokenOverrides });
  xtermThemeInputsRef.current = { theme, accent, tokenOverrides, backgroundActive, backgroundPaneOpacity };

  // Long OpenRouter slugs (e.g. "deepseek/deepseek-v4-pro") would overflow the
  // pill in the header — display the friendly label when the id is known,
  // falling back to the raw string (covers unrecognized/future model ids).
  const { models: modelList } = useModelCatalog();
  const modelLabel = modelList.find((m) => m.id === session.model)?.label || harnessModelServedName(session.model);

  // Compact number formatter for header usage stats: 1.2M / 45.3k / 812
  const fmtTokens = useCallback((n: number | null | undefined) => {
    if (n == null || Number.isNaN(n)) return "0";
    if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
    if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
    return `${n}`;
  }, []);

  // Expose focus() to parent via ref
  useImperativeHandle(ref, () => ({
    focus: () => xtermRef.current?.focus(),
    /** Insert text as a paste (bracketed when the program asked for it), so
     *  dictation works for a paired machine's pane too. Never submits. */
    paste: (text: string) => { xtermRef.current?.paste(text); },
    /** Send ESC to the PTY — what the Inspector's "Interrupt" button and the
     *  Esc shortcut both do. Goes over the SAME wsRef the keyboard uses, so it
     *  is serialized by the backend's per-session write lock like any keystroke.
     *  No-ops when the socket is not open rather than throwing. */
    interrupt: () => {
      // Same ESC over the same socket for a peer pane; /ws/peer forwards it as input.
      if (wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send("\x1b");
        return true;
      }
      return false;
    },
  }));

  const searchNext = useCallback(() => {
    if (searchRef.current && searchQuery) {
      searchRef.current.findNext(searchQuery, { regex: false, caseSensitive: false });
    }
  }, [searchQuery]);

  const searchPrev = useCallback(() => {
    if (searchRef.current && searchQuery) {
      searchRef.current.findPrevious(searchQuery, { regex: false, caseSensitive: false });
    }
  }, [searchQuery]);

  // Safe fit: guard against zero-dimension containers and send resize to PTY.
  // Skips (rather than fits) while the pane is hidden/zero-sized — the caller
  // is expected to re-invoke once the pane becomes visible/sized again (the
  // debounced ResizeObserver below does this naturally, since a hidden->visible
  // transition is itself a resize; the visibilitychange listener is a second
  // safety net for tab/window backgrounding, where no DOM resize occurs).
  const safeFit = useCallback(() => {
    const el = termRef.current;
    const fit = fitRef.current;
    const term = xtermRef.current;
    if (!isContainerMeasurable(el) || !fit || !term) return;
    // A follower keeps the foreign size: no layout-driven fit or send.
    if (followerRef.current) return;
    try {
      fit.fit();
      const next = { cols: term.cols, rows: term.rows };
      const ws = wsRef.current;
      // Dedupe: only notify the backend when cols/rows actually changed since
      // the last successful send. lastSentDimsRef is only updated on a
      // successful send, so a fit() that runs while the WS is briefly closed
      // (e.g. mid-reconnect) still looks "changed" once the WS reopens.
      if (ws?.readyState === WebSocket.OPEN && dimsChanged(lastSentDimsRef.current, next)) {
        ws.send(JSON.stringify({
          type: "resize",
          cols: next.cols,
          rows: next.rows,
        }));
        lastSentDimsRef.current = next;
        claimedDimsRef.current = next;
      }
    } catch {
      // fit() can throw if terminal is disposed during resize
    }
  }, []);

  // The server reports the PTY's size. Equal to ours (incl. the echo of our own
  // send): nothing. Different: adopt it without echoing it back. term.resize
  // does not change the container box, so the ResizeObserver cannot re-fire.
  const followForeignSize = useCallback((cols: number, rows: number) => {
    const term = xtermRef.current;
    if (!term) return;
    if (term.cols === cols && term.rows === rows) return;
    try {
      term.resize(cols, rows);
    } catch {
      return; // disposed mid-frame
    }
    lastSentDimsRef.current = { cols, rows };
    // The late echo of our own claim, after an older foreign size slipped in
    // ahead of it: the size is ours again, so this pane is not a follower.
    const mine = claimedDimsRef.current;
    if (mine && mine.cols === cols && mine.rows === rows) {
      followerRef.current = false;
      setForeignSize(false);
      return;
    }
    followerRef.current = true;
    setForeignSize(true);
  }, []);

  // The user acted on this pane: stop following, fit, and send our own size.
  const claimSize = useCallback(() => {
    if (!followerRef.current) return;
    followerRef.current = false;
    setForeignSize(false);
    safeFit();
  }, [safeFit]);
  const claimSizeRef = useRef(claimSize);
  claimSizeRef.current = claimSize;

  // Ref so connectWs can schedule itself recursively without a stale closure.
  // The ref is assigned immediately after the useCallback declaration below.
  const connectWsRef = useRef<((path: string) => void) | null>(null);

  // Connect terminal to PTY via WebSocket. `path` is /ws/terminal/{id} for a
  // local session or /ws/peer/{peer}/{session} for one on another machine; both
  // speak the same frames and take the same replay query.
  const connectWs = useCallback((path: string) => {
    if (!xtermRef.current) return;
    if (originRefused.current) return;

    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const useBinary = path.startsWith("/ws/terminal/");
    const ws = new WebSocket(`${proto}//${location.host}${path}${replayQuery(replayCursorRef.current, { binary: useBinary })}`);
    ws.binaryType = "arraybuffer";
    wsRef.current = ws;
    connectedTerminalIdRef.current = path;

    ws.onopen = () => {
      if (wsRef.current !== ws) return;
      reconnectAttempts.current = 0;
      // Fit on connect to send initial dimensions
      safeFit();
    };

    ws.onmessage = (evt) => {
      if (wsRef.current !== ws) return;
      // Handle heartbeat pings from server
      if (typeof evt.data === "string" && evt.data.startsWith('{"type":"ping"}')) {
        try { ws.send('{"type":"pong"}'); } catch {}
        return;
      }
      // The backend could not apply our last resize (e.g. ConPTY briefly
      // unavailable). Clear the dedupe cache so the NEXT safeFit() re-sends
      // the current dims instead of assuming the backend already has them —
      // without this, a failed resize is silently recorded as "sent" and the
      // PTY size can diverge from xterm's size permanently. Self-healing;
      // no user-facing toast needed.
      if (typeof evt.data === "string" && evt.data.startsWith('{"type":"resize_failed"}')) {
        lastSentDimsRef.current = null;
        return;
      }
      // Batch writes: accumulate data and flush once per animation frame.
      // During heavy output, this reduces hundreds of xterm.write() calls
      // per second down to ~60 (one per frame), preventing UI freezes.
      const enqueue = (data: string) => { pendingDataRef.current += data; };
      if (!consumeReplayFrame(evt.data, replayCursorRef.current, {
        enqueue,
        warning: setHistoryWarning,
        reset: () => {
          if (writeRafRef.current !== null) cancelAnimationFrame(writeRafRef.current);
          writeRafRef.current = null;
          pendingDataRef.current = "";
          xtermRef.current?.write("\x1bc");
        },
        begin: ({ full }) => { if (full) replayHoldRef.current?.begin(); },
        end: () => replayHoldRef.current?.release(),
        resize: followForeignSize,
      })) { if (typeof evt.data === "string") enqueue(evt.data); }
      // A held replay is written once, on release, not frame by frame.
      if (replayHoldRef.current?.active) return;
      if (!writeRafRef.current) {
        writeRafRef.current = requestAnimationFrame(() => {
          if (replayHoldRef.current?.active) { writeRafRef.current = null; return; }
          if (xtermRef.current && pendingDataRef.current) {
            xtermRef.current.write(pendingDataRef.current);
          }
          pendingDataRef.current = "";
          writeRafRef.current = null;
        });
      }
    };

    ws.onclose = (evt) => {
      if (wsRef.current !== ws) return;
      // A socket that dies mid-replay must not leave the pane hidden.
      replayHoldRef.current?.release();
      // Don't reconnect if intentionally closed or terminal not found on server
      if (evt.code === 1000 || evt.code === 4004) {
        if (evt.code === 4004 && xtermRef.current) {
          xtermRef.current.write(
            "\r\n\x1b[31m[Terminal no longer exists on server]\x1b[0m\r\n"
          );
        }
        return;
      }

      // A refused origin arrives as 1006, indistinguishable here from a dead
      // backend — the server's 4403 never survives the failed handshake. Ask.
      diagnoseSocketFailure().then((verdict) => {
        if (wsRef.current !== ws) return;
        if (verdict !== WS_REFUSED) return;
        originRefused.current = true;
        if (reconnectTimer.current) clearTimeout(reconnectTimer.current);
        xtermRef.current?.write(REFUSED_MESSAGE);
      });

      // Auto-reconnect: fast backoff (1s/2s/4s), then slow poll (10s) indefinitely
      const attempt = reconnectAttempts.current;
      const delay = attempt < 3
        ? Math.min(1000 * Math.pow(2, attempt), 4000)  // 1s, 2s, 4s
        : 10000;  // Then every 10s while waiting for backend recovery
      reconnectAttempts.current++;
      if (xtermRef.current) {
        if (attempt < 3) {
          xtermRef.current.write(
            `\r\n\x1b[33m[Reconnecting in ${delay / 1000}s...]\x1b[0m\r\n`
          );
        } else if (attempt === 3) {
          xtermRef.current.write(
            "\r\n\x1b[33m[Backend down — waiting for recovery...]\x1b[0m\r\n"
          );
        }
        // After attempt 3, reconnect silently every 10s
      }
      // Use the ref to avoid a stale closure on connectWs itself
      reconnectTimer.current = setTimeout(() => connectWsRef.current?.(path), delay);
    };

    ws.onerror = () => {
      // onclose will handle reconnection
    };
  }, [safeFit, followForeignSize]);

  // Keep ref in sync so the recursive setTimeout always calls the latest version
  connectWsRef.current = connectWs;

  // Initialize xterm.js
  useEffect(() => {
    const hostEl = termRef.current;
    if (!hostEl) return;

    // windowsPty MUST be present at Terminal construction time — xterm reads
    // it to configure buffer/reflow behavior and it cannot be set
    // meaningfully afterwards. That means construction has to wait for the
    // (cached, app-lifetime) platform-info fetch to resolve. getPlatformInfo()
    // already times out and falls back to null on any failure, so this never
    // hangs terminal creation indefinitely — worst case we wait
    // FETCH_TIMEOUT_MS and then construct without the option, identical to
    // today's behavior.
    let cancelled = false;
    let cleanup = () => {};

    const buildTerminal = (windowsPty: ReturnType<typeof buildWindowsPtyOption>) => {
      const term = new Terminal({
        cursorBlink: true,
        cursorStyle: "bar",
        fontSize: terminalZoom,
        fontFamily: "'JetBrains Mono', 'Fira Code', 'Cascadia Code', 'SF Mono', monospace",
        lineHeight: 1.3,
        // Built from the ref so a theme/accent/override change that lands while
        // the async platform-info fetch is in flight is not missed.
        theme: buildPaneXtermTheme(xtermThemeInputsRef.current),
        allowTransparency: Boolean(xtermThemeInputsRef.current.backgroundActive),
        scrollback: codexRef.current ? 50000 : 10000,
        convertEol: true,
        ...(windowsPty ? { windowsPty } : {}),
      });

      preserveCodexScrollback(term, () => codexRef.current);
      const fitAddon = new FitAddon();
      const webLinksAddon = new WebLinksAddon((_event, uri) => {
        fetch("/api/open-url", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ url: uri }),
        })
          .then((r) => { if (!r.ok) throw new Error(String(r.status)); })
          .catch(() => window.open(uri, "_blank"));
      });

      term.loadAddon(fitAddon);
      term.loadAddon(webLinksAddon);
      term.open(hostEl);
      term.textarea?.setAttribute("aria-label", `Terminal input, ${session.name}`);

      // Canvas renderer — no GPU texture atlas, so it is immune to the
      // multi-context glyph-atlas desync that corrupted WebGL output across
      // many panes. DOM renderer is the implicit final fallback.
      //
      // Guard: CanvasAddon.activate() reads core.linkifier to build LinkRenderLayer.
      // linkifier is undefined until late in open() AND becomes undefined again on
      // dispose (MutableDisposable clears its value). Meanwhile term.element is set
      // earlier (line ~417) and is NOT cleared the same way — so there is a window
      // where element is truthy but linkifier is undefined. CanvasAddon does not
      // guard for that, producing the "Cannot read properties of undefined (reading
      // 'onShowLinkUnderline')" crash that surfaces on popout re-mount timing.
      // Checking linkifier here (right after open()) is safe: open() sets it before
      // returning, so Canvas still loads in the normal case.
      try {
        const core = (term as unknown as { _core?: { linkifier?: unknown } })._core; // private but stable; same accessor CanvasAddon uses internally
        if (core && core.linkifier) {
          const canvas = new CanvasAddon();
          term.loadAddon(canvas);
          canvasAddonRef.current = canvas;
        }
        // else: xterm's default DOM renderer (created during open()) stays active — correct, safe fallback.
      } catch {
        // DOM renderer remains active.
      }

      const searchAddon = new SearchAddon();
      term.loadAddon(searchAddon);
      searchRef.current = searchAddon;

      xtermRef.current = term;
      fitRef.current = fitAddon;

      // Capture-phase paste handler — runs BEFORE xterm's own paste listener on
      // the textarea. stopPropagation() prevents xterm from also handling it,
      // eliminating the double-paste race. terminal.paste(text) uses xterm's
      // own bracketed-paste-mode-aware path, so onData fires exactly once with
      // correctly framed data.
      const clipboardPaste = createTerminalClipboard({
        // An image is uploaded to THIS computer, so its path means nothing to a
        // peer's CLI: refuse it there. Text paste is unaffected.
        ...(peerRef.current
          ? { upload: () => Promise.reject(new Error(PEER_UNAVAILABLE)), readPaths: () => Promise.reject(new Error(PEER_UNAVAILABLE)) }
          : {}),
        captureTarget: () => wsRef.current?.readyState === WebSocket.OPEN
          ? { term, socket: wsRef.current, terminalId: terminalIdRef.current } : null,
        isCurrent: (target) => !cancelled && xtermRef.current === target.term
          && wsRef.current === target.socket && (target.socket as WebSocket).readyState === WebSocket.OPEN
          && terminalIdRef.current === target.terminalId,
        notify: (message, kind) => toast?.(message, kind),
      });
      const pasteHandler = clipboardPaste.paste;
      const termEl = hostEl;
      const historyScroll = attachCodexHistoryScroll(term, termEl, {
        enabled: () => codexRef.current && !peerRef.current && !transcriptOpenRef.current,
        onHistory: () => setShowTranscript("scroll"),
      });
      termEl.addEventListener("paste", pasteHandler, { capture: true });

      // Alt+V paste handler — mirrors the Ctrl+V paste handler above but reads from
      // navigator.clipboard.read() since there is no DOM paste event for Alt+V.
      // Claude Code uses Alt+V as its native image-paste shortcut; ConPTY cannot
      // access the system clipboard, so we must intercept here and upload the image
      // before injecting the path into the PTY.
      const handleAltVPaste = () => clipboardPaste.paste();

      // Fit once mounted (double-rAF to ensure layout is settled)
      requestAnimationFrame(() => requestAnimationFrame(() => safeFit()));

      // Ctrl+C / Ctrl+V handling: copy when text is selected, interrupt only when not.
      // Prevents accidental SIGINT when the user just wants to copy, and avoids
      // session lockups caused by sending \x03 to an unresponsive process.
      term.attachCustomKeyEventHandler((ev) => {
        if (ev.type !== "keydown") return true;
        // Typing claims the PTY size; the key itself proceeds untouched.
        claimSizeRef.current();

        // Ctrl+Shift+Space is dictation, handled globally in App.jsx; the
        // terminal must not also receive it.
        if (ev.ctrlKey && ev.shiftKey && ev.code === "Space") return false;

        // Grid page, pane focus and 2-pane layout belong to App.tsx. xterm would
        // swallow them and send control codes instead (Ctrl+3 is Esc).
        if (ev.ctrlKey && !ev.altKey && (ev.shiftKey
          ? ["PageUp", "PageDown", "@"].includes(ev.key)
          : /^[1-8]$/.test(ev.key))) return false;

        // Ctrl+Shift+F: toggle terminal search
        if ((ev.ctrlKey || ev.metaKey) && ev.shiftKey && ev.key === "F") {
          setSearchVisible((v) => {
            if (!v) setTimeout(() => searchInputRef.current?.focus(), 0);
            else searchRef.current?.clearDecorations();
            return !v;
          });
          return false;
        }

        // Ctrl+C: copy if selection exists, otherwise let terminal send \x03
        if ((ev.ctrlKey || ev.metaKey) && ev.key === "c" && !ev.shiftKey) {
          if (term.hasSelection()) {
            navigator.clipboard.writeText(term.getSelection()).catch(() => {});
            return false; // Don't send \x03
          }
          return true; // No selection — send interrupt
        }

        // Ctrl+Shift+C: always copy (terminal convention)
        if ((ev.ctrlKey || ev.metaKey) && ev.shiftKey && ev.key === "C") {
          if (term.hasSelection()) {
            navigator.clipboard.writeText(term.getSelection()).catch(() => {});
          }
          return false;
        }

        // Ctrl+V / Ctrl+Shift+V: prevent xterm from sending raw \x16. The actual
        // paste is handled by a capture-phase 'paste' DOM listener on termRef
        // (registered earlier in this effect) — that gives us synchronous access
        // to clipboardData, blocks xterm's own paste listener via stopPropagation,
        // and uses xterm.paste() for correct bracketed-paste-mode handling.
        if ((ev.ctrlKey || ev.metaKey) && (ev.key === "v" || ev.key === "V")) {
          if (ev.shiftKey) { ev.preventDefault(); handleAltVPaste(); }
          return false;
        }

        // Alt+V: intercept Claude Code's native image-paste shortcut. The PTY
        // process cannot access the system clipboard, so we read it here via the
        // Clipboard API and upload any image to the backend before injecting the
        // path — matching exactly what the Ctrl+V capture-phase handler does.
        if (ev.altKey && (ev.key === "v" || ev.key === "V") && !ev.ctrlKey && !ev.metaKey) {
          ev.preventDefault();
          handleAltVPaste(); // async — fire-and-forget from sync handler
          return false;
        }

        return true; // All other keys handled normally
      });

      // Terminal input -> WebSocket
      term.onData((data) => {
        if (wsRef.current?.readyState === WebSocket.OPEN) {
          wsRef.current.send(data);
        }
      });

      // Resize observer with debounce. Catches window resize, sidebar toggle,
      // pane count/layout changes, and popout-reclaim remount — anything that
      // changes the container's actual box size. It does NOT catch zoom
      // (font-size change with an unchanged box size), which is refit
      // explicitly by the terminalZoom effect below.
      const debouncedFit = debounce(safeFit, 150);
      resizeObserver.current = new ResizeObserver(debouncedFit);
      resizeObserver.current.observe(hostEl);

      // Safety net for tab/window backgrounding: no DOM resize occurs while a
      // pane is merely occluded (minimized window, backgrounded browser tab),
      // so the ResizeObserver above never fires. Re-measure once the document
      // is visible again in case the OS/monitor geometry changed while hidden.
      const handleVisibilityChange = () => {
        if (!document.hidden) safeFit();
      };
      document.addEventListener("visibilitychange", handleVisibilityChange);

      // Clicking or focusing the terminal claims the PTY size for this pane.
      const handleClaim = () => claimSizeRef.current();
      termEl.addEventListener("mousedown", handleClaim, { capture: true });
      termEl.addEventListener("focusin", handleClaim);

      // Connect to PTY if there is something to attach to
      if (socketPathRef.current) {
        connectWs(socketPathRef.current);
      }

      cleanup = () => {
        clipboardPaste.dispose();
        historyScroll.dispose();
        termEl.removeEventListener("paste", pasteHandler, { capture: true });
        document.removeEventListener("visibilitychange", handleVisibilityChange);
        termEl.removeEventListener("mousedown", handleClaim, { capture: true });
        termEl.removeEventListener("focusin", handleClaim);
        debouncedFit.cancel();
        if (reconnectTimer.current) clearTimeout(reconnectTimer.current);
        if (writeRafRef.current !== null) cancelAnimationFrame(writeRafRef.current);
        replayHoldRef.current?.cancel();
        resizeObserver.current?.disconnect();
        const socket = wsRef.current;
        wsRef.current = null;
        connectedTerminalIdRef.current = null;
        socket?.close();
        // Dispose CanvasAddon explicitly BEFORE term.dispose() so its internal
        // renderer-recreation runs while the linkifier is still alive. If we let
        // term.dispose() drive it, xterm tears down the linkifier MutableDisposable
        // first, leaving it undefined when CanvasAddon's dispose handler calls
        // _createRenderer() → DomRenderer constructor → linkifier.onShowLinkUnderline
        // → TypeError. Disposing here prevents that path.
        try { canvasAddonRef.current?.dispose(); } catch { /* renderer-recreation race on teardown */ }
        canvasAddonRef.current = null;
        // Safety net: even if some other xterm teardown path throws (e.g. a future
        // xterm release changes dispose order), it must NOT escape to the React
        // ErrorBoundary and blank the main window. The terminal and WS are already
        // being torn down — swallowing teardown errors is safe here.
        try {
          term.dispose();
        } catch { /* teardown race; safe to ignore */ }
        xtermRef.current = null;
        fitRef.current = null;
        searchRef.current = null;
        pendingDataRef.current = "";
        writeRafRef.current = null;
      };
    };

    // Ensure the (app-lifetime, single-fetch) cache is populated — cheap/idempotent
    // if another pane already triggered it. Most panes are NOT the first one
    // mounted, so the fast path below (synchronous, no gate at all) is the
    // common case in practice; only the very first TerminalPane/PopoutTerminal
    // of the session pays the async-wait cost.
    getPlatformInfo();
    const cachedPlatformInfo = getPlatformInfoSync();
    if (cachedPlatformInfo !== PLATFORM_INFO_PENDING) {
      buildTerminal(buildWindowsPtyOption(cachedPlatformInfo));
    } else {
      (async () => {
        const platformInfo = await getPlatformInfo();
        if (cancelled || !termRef.current) return;
        buildTerminal(buildWindowsPtyOption(platformInfo));
      })();
    }

    return () => {
      cancelled = true;
      cleanup();
    };
  // eslint-disable-next-line react-hooks/exhaustive-deps -- intentional: this effect runs once on mount only; theme/zoom/session changes are handled by dedicated effects below
  }, []); // Only run once on mount

  useEffect(() => {
    xtermRef.current?.textarea?.setAttribute("aria-label", `Terminal input, ${session.name}`);
  }, [session.name]);

  // Update theme when the theme, the accent, or any per-token override changes
  // — Canvas re-rasterizes automatically. The override map must be in the deps:
  // the ANSI palette is derived from the `--cc-*` tokens, so an override that
  // is not observed here would never reach the terminal.
  useEffect(() => {
    if (xtermRef.current) {
      // The canvas renderer follows allowTransparency live (TextRenderLayer
      // listens for the option change), so the terminal is never remounted.
      // Set it BEFORE the theme so the new background paints with the right mode.
      xtermRef.current.options.allowTransparency = backgroundActive;
      xtermRef.current.options.theme = buildPaneXtermTheme({
        theme, accent, tokenOverrides, backgroundActive, backgroundPaneOpacity,
      });
    }
  }, [theme, accent, tokenOverrides, backgroundActive, backgroundPaneOpacity]);

  // Update font size when zoom changes — font size changes cols/rows WITHOUT
  // changing the container's box size, so the ResizeObserver above can never
  // catch it; this is the only path that refits after a zoom change.
  // Double-rAF (mirrors the initial-mount fit below): a single frame is not
  // always enough for the browser to settle the font-size-driven layout
  // before FitAddon reads DOM measurements. The trailing delayed fit is a
  // safety net for slower reflows, matching the paneIndex "wait for CSS to
  // settle" pattern below.
  useEffect(() => {
    if (!xtermRef.current) return;
    xtermRef.current.options.fontSize = terminalZoom;
    let cancelled = false;
    requestAnimationFrame(() => requestAnimationFrame(() => { if (!cancelled) safeFit(); }));
    const fallback = setTimeout(() => { if (!cancelled) safeFit(); }, 120);
    return () => { cancelled = true; clearTimeout(fallback); };
  }, [terminalZoom, safeFit]);

  // Connect/reconnect when the socket target changes
  useEffect(() => {
    if (socketPath && xtermRef.current && connectedTerminalIdRef.current !== socketPath) {
      // The mount effect already connects when platform info is cached. Only a
      // genuinely different PTY should replace that socket and erase its buffer.
      // Close old connection and cancel pending reconnects
      if (reconnectTimer.current) clearTimeout(reconnectTimer.current);
      reconnectAttempts.current = 0;
      const socket = wsRef.current;
      wsRef.current = null;
      socket?.close();
      if (writeRafRef.current !== null) cancelAnimationFrame(writeRafRef.current);
      replayHoldRef.current?.cancel();
      pendingDataRef.current = "";
      writeRafRef.current = null;
      replayCursorRef.current = createReplayCursor();
      setHistoryWarning(null);
      // Queue a full reset after any old data already submitted to xterm's
      // async parser; clear() retains the cursor line and cannot order writes.
      xtermRef.current.write("\x1bc");
      xtermRef.current.options.scrollback = codexRef.current ? 50000 : 10000;
      // A different terminalId is a different backend PTY that has no
      // knowledge of the size we last reported to the previous one — forget
      // the dedupe cache so the post-connect safeFit() always sends fresh
      // dims even if they happen to match the old terminal's last-known size.
      lastSentDimsRef.current = null;
      // A different PTY is a first connection: it claims the size as before.
      followerRef.current = false;
      claimedDimsRef.current = null;
      setForeignSize(false);
      connectWs(socketPath);
    }
  }, [socketPath, connectWs]);

  // Refit when pane position changes (layout switch causes external size change)
  useEffect(() => {
    // Double-delayed fit: first wait for CSS grid to settle, then fit
    const timer1 = setTimeout(safeFit, 50);
    const timer2 = setTimeout(safeFit, 200);
    return () => { clearTimeout(timer1); clearTimeout(timer2); };
  }, [paneIndex, safeFit]);

  // File drop handler — only intercept actual file drops; let pane-swap drags bubble
  const handleDrop = useCallback(async (e: React.DragEvent<HTMLElement>) => {
    const files = Array.from(e.dataTransfer?.files || []);
    if (!files.length) return; // Not a file drop — let it propagate for pane reordering

    e.preventDefault();
    e.stopPropagation();

    if (peerRef.current) {
      toast?.(`File drop: ${PEER_UNAVAILABLE}`, "info");
      return;
    }

    const formData = new FormData();
    files.forEach((f) => formData.append("files", f));

    try {
      const res = await fetch("/api/upload", { method: "POST", body: formData });
      const data = await res.json();
      // The server reports per-file rejections as `errors` (an array), never
      // `error` — a file can be refused while its siblings in the same drop
      // succeed. Checking only the singular key meant a wholly-rejected drop
      // fell through every branch below and reported NOTHING: no path pasted,
      // no toast, indistinguishable from a drop that never registered.
      if (data.errors?.length) {
        toast?.(`Upload failed: ${data.errors[0]}`, "error");
        if (!data.paths?.length) return;
      }
      if (data.paths?.length && wsRef.current?.readyState === WebSocket.OPEN) {
        // Paste file paths into the terminal (quote paths with spaces)
        const pathStr = data.paths
          .map((p: string) => (p.includes(" ") ? `"${p}"` : p))
          .join(" ");
        xtermRef.current?.paste(pathStr);
        toast?.(`Dropped ${data.paths.length} file${data.paths.length > 1 ? "s" : ""}`, "success");
      } else if (!wsRef.current || wsRef.current.readyState !== WebSocket.OPEN) {
        toast?.("Session not connected — cannot drop files", "error");
      }
    } catch (err) {
      toast?.(`Upload failed: ${err instanceof Error ? err.message : String(err)}`, "error");
    }
  }, [toast]);

  const handleDragOver = useCallback((e: React.DragEvent<HTMLElement>) => {
    // Only intercept file drags — pane-swap drags must bubble to the parent wrapper
    if (!e.dataTransfer?.types?.includes("Files")) return;
    e.preventDefault();
    e.stopPropagation();
  }, []);

  // Interrupt (ESC) the busy generation — never gated on server side, so no
  // 409 handling needed here (unlike the /command endpoint used by PaneActionsMenu).
  const handleInterrupt = useCallback(async () => {
    if (isPeer) {
      if (wsRef.current?.readyState === WebSocket.OPEN) wsRef.current.send("\x1b");
      else toast?.("Session is not connected — nothing to interrupt", "error");
      return;
    }
    if (!session.terminalId) return;
    try {
      const res = await fetch(`/api/terminals/${session.terminalId}/interrupt`, { method: "POST" });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        toast?.(data.error || "Interrupt failed", "error");
      }
    } catch (err) {
      toast?.(`Interrupt failed: ${err instanceof Error ? err.message : String(err)}`, "error");
    }
  }, [session.terminalId, toast, isPeer]);

  // Rename: enter inline-edit mode. Triggered by double-click on the pane
  // header name or by the "Rename…" row in PaneActionsMenu.
  // renameCommittedRef guards against a double-fire: unmounting the focused
  // <input> (React removing it from the DOM after Enter/Escape) synchronously
  // fires a native 'blur' event, which would otherwise re-invoke commitRename
  // via onBlur with the same stale value and send a duplicate PATCH.
  const renameCommittedRef = useRef(false);

  const effectiveHarness = session.harness || "claude-code";
  const supportsCliRename = effectiveHarness === "claude-code" || effectiveHarness === "antigravity";

  const startRename = useCallback(() => {
    if (isPeer) return;
    renameCommittedRef.current = false;
    setRenameValue(session.name);
    setRenameSyncClaude(supportsCliRename);
    setRenaming(true);
  }, [session.name, supportsCliRename, isPeer]);

  const cancelRename = useCallback(() => {
    renameCommittedRef.current = true;
    setRenaming(false);
  }, []);

  const commitRename = useCallback(async () => {
    if (renameCommittedRef.current) return;
    renameCommittedRef.current = true;
    const trimmed = renameValue.trim();
    setRenaming(false);
    if (!trimmed || trimmed === session.name) return;
    await onRenameSession?.(trimmed, supportsCliRename ? renameSyncClaude : false);
  }, [renameValue, renameSyncClaude, supportsCliRename, session.name, onRenameSession]);

  const activityState = session.activityState || (session.status === "running" ? "idle" : session.status);
  const isBusy = activityState === "busy";
  // Map the app's fine-grained activity states onto the shared glow-state
  // vocabulary (working|thinking|waiting|idle|error) consumed by the
  // [data-glowable][data-state] CSS contract (SPEC-FACELIFT §A/§D).
  // A shell pane (agent shell worker) has no agent state Studio can read: the tracker
  // only knows Claude/Codex/Harness TUI cues, so its "busy" would be a guess. It shows
  // a neutral SHELL badge and no glow instead of a WORKING it cannot back up.
  const isShell = session.harness === "shell";
  const dataState = isShell ? "idle" :
    activityState === "busy" ? "working"
    : activityState === "thinking" ? "thinking"
    : activityState === "waiting" ? "waiting"
    : activityState === "error" ? "error"
    : "idle"; // idle, running, starting, history
  const stateWord = isShell ? "SHELL" : dataState.toUpperCase();

  return (
    <div
      className="flex flex-col h-full min-w-0"
      style={{ transition: "box-shadow 0.3s ease" }}
    >
      {/* Pane header */}
      <div
        className="pane-head flex items-center justify-between px-3 flex-shrink-0"
        style={{
          height: codexRef.current ? "auto" : 38,
          minHeight: 38,
          flexWrap: codexRef.current ? "wrap" : "nowrap",
          rowGap: 6,
          paddingTop: codexRef.current ? 6 : undefined,
          paddingBottom: codexRef.current ? 6 : undefined,
          borderBottom: "1px solid var(--cc-line, var(--border-color))",
          cursor: onSwap ? "grab" : "default",
        }}
        draggable={onSwap != null && !renaming}
        onDragStart={(e) => {
          if (paneIndex == null) return;
          e.dataTransfer.effectAllowed = "move";
          e.dataTransfer.setData("text/plain", `pane:${paneIndex}`);
          // Use a minimal drag image so the browser ghost doesn't obscure the drop overlay
          const ghost = document.createElement("div");
          ghost.textContent = session.name;
          ghost.style.cssText = `
            position: fixed; top: -100px;
            padding: 4px 12px; border-radius: 6px; font-size: 11px; font-weight: 600;
            background: var(--bg-elevated); color: var(--accent);
            border: 1px solid var(--accent); white-space: nowrap;
          `;
          document.body.appendChild(ghost);
          e.dataTransfer.setDragImage(ghost, ghost.offsetWidth / 2, ghost.offsetHeight / 2);
          requestAnimationFrame(() => document.body.removeChild(ghost));
          onDragSourceChange?.(paneIndex);
        }}
        onDragEnd={() => {
          onDragSourceChange?.(null);
        }}
      >
        <div className="pane-head-left flex items-center gap-2 min-w-0">
          {onSwap && (
            <GripVertical
              size={12}
              className="ph-t3 flex-shrink-0 cursor-grab"
              style={{ color: "var(--text-muted)" }}
            />
          )}
          <span className="cc-chip flex-shrink-0" data-state={dataState} title={stateWord}>
            <StateIcon state={activityState} size={10} color={`var(--cc-${dataState})`} />
            <span className="ph-t2">{stateWord}</span>
          </span>
          {taskDone && (
            <span
              title="A Plexar-Framework task finished for this session"
              aria-label="Task finished"
              style={{
                width: 6,
                height: 6,
                borderRadius: 999,
                flexShrink: 0,
                background: "var(--cc-ok, #51cf66)",
                boxShadow: "0 0 6px var(--cc-ok, #51cf66)",
              }}
            />
          )}
          {renaming ? (
            <div className="flex items-center gap-1.5 min-w-0" onMouseDown={(e) => e.stopPropagation()}>
              <input
                ref={renameInputRef}
                autoFocus
                type="text"
                value={renameValue}
                onChange={(e) => setRenameValue(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") commitRename();
                  if (e.key === "Escape") cancelRename();
                }}
                onBlur={commitRename}
                aria-label="Session name"
                className="text-xs font-medium px-1 py-0.5 rounded min-w-0"
                style={{
                  color: "var(--text-primary)",
                  backgroundColor: "var(--bg-surface)",
                  border: "1px solid var(--accent)",
                  outline: "none",
                  width: 120,
                }}
              />
              {supportsCliRename && (
                <label
                  className="flex items-center gap-1 text-[9px] flex-shrink-0"
                  style={{ color: "var(--text-muted)" }}
                  title="Also send /rename inside the CLI session"
                >
                  <input
                    type="checkbox"
                    checked={renameSyncClaude}
                    onChange={(e) => setRenameSyncClaude(e.target.checked)}
                    onMouseDown={(e) => e.stopPropagation()}
                    aria-label={effectiveHarness === "antigravity" ? "Also rename in Antigravity session" : "Also rename in Claude session"}
                  />
                  sync
                </label>
              )}
            </div>
          ) : (
            <span
              className="truncate min-w-0"
              style={{ color: "var(--cc-fg, var(--text-primary))", fontSize: 13, fontWeight: 700 }}
              onDoubleClick={startRename}
              title={!isPeer ? `${session.name} (double-click to rename)` : `${session.name} (rename: ${PEER_UNAVAILABLE})`}
            >
              {session.name}
            </span>
          )}
          {isPeer && (
            <span
              data-testid="pane-machine"
              className="ph-t2 flex items-center gap-1 text-[10px] px-1.5 py-0.5 rounded flex-shrink-0"
              style={{ color: "var(--cc-accent)", border: "1px solid var(--cc-border, var(--border-color))" }}
              title={`Running on ${session.machineLabel || session.machine}`}
            >
              <Monitor size={10} aria-hidden="true" />
              {session.machineLabel || session.machine}
            </span>
          )}
          <span
            className="ph-t2 text-[10px] px-1.5 py-0.5 rounded flex-shrink-0"
            style={{
              color: "var(--cc-muted, var(--text-muted))",
              border: "1px solid var(--cc-border, var(--border-color))",
            }}
          >
            {modelLabel}
          </span>
          {(usage?.effort || session.effort) && <span className="ph-t2 text-[10px] px-1.5 py-0.5 rounded-full flex-shrink-0" title="Thinking effort" style={{ color: "var(--cc-muted, var(--text-muted))", backgroundColor: "var(--bg-surface)" }}>
            {(usage?.effort || session.effort) === "xhigh" ? "xHigh" : (usage?.effort || session.effort)}
          </span>}
          {session.bypassPermissions && !isShell && (
            <span
              className="ph-bypass text-[9px] font-bold px-1.5 py-0.5 rounded flex-shrink-0"
              style={{
                color: "var(--cc-waiting, var(--yellow))",
                backgroundColor: "color-mix(in srgb, var(--cc-waiting, var(--yellow)) 12%, transparent)",
              }}
              title="Bypass permissions is armed for this session"
            >
              <span className="ph-bypass-word">BYPASS</span>
            </span>
          )}
        </div>
        <div className="flex items-center gap-2 flex-shrink-0" style={codexRef.current ? { flexWrap: "wrap", maxWidth: "100%" } : undefined}>
          {codexRef.current && !isPeer && <button type="button" onClick={() => setShowTranscript(true)} title="Read saved Codex messages" style={{ fontSize: 10 }}>Conversation history</button>}
          {codexRef.current && <CodexUsageBadge usage={usage} />}
          {!codexRef.current && usage && (
            <div className="pane-usage-stats ph-t1 flex items-center gap-2 min-w-0 flex-shrink overflow-hidden">
              <span
                className="text-[10px] truncate"
                style={{ color: "var(--cc-muted, var(--text-muted))" }}
                title={
                  typeof usage.est_cost_usd === "number"
                    ? "Total tokens this session · estimated API-equivalent cost (what these tokens would cost at pay-as-you-go API rates — not your subscription bill)"
                    : "Total tokens this session"
                }
              >
                {"⏶"}{fmtTokens(usage.total_tokens)}
                {typeof usage.est_cost_usd === "number" && ` · $${usage.est_cost_usd.toFixed(2)}`}
              </span>
              {(usage.tokensPerSec ?? 0) > 0 && (
                <span
                  className="text-[10px] font-semibold flex-shrink-0"
                  style={{ color: "var(--cc-fn, var(--accent))" }}
                  title="Output tokens per second"
                >
                  {usage.tokensPerSec}t/s
                </span>
              )}
            </div>
          )}
          {!codexRef.current && session.context_percent != null && (
            <span
              className="ph-t3 flex items-center gap-0.5 flex-shrink-0"
              title={`Context used: ${Math.round(session.context_percent)}%`}
            >
              <svg width="17" height="17" viewBox="0 0 20 20" aria-hidden="true">
                <circle cx="10" cy="10" r="7" fill="none" stroke="var(--cc-border, rgba(255,255,255,.1))" strokeWidth="2.5" />
                <circle
                  cx="10" cy="10" r="7" fill="none"
                  stroke={
                    session.context_percent > 75
                      ? "var(--cc-error, var(--red))"
                      : session.context_percent > 50
                        ? "var(--cc-waiting, var(--yellow))"
                        : "var(--cc-idle, var(--green))"
                  }
                  strokeWidth="2.5"
                  strokeLinecap="round"
                  strokeDasharray="44"
                  strokeDashoffset={44 - (44 * Math.min(100, Math.max(0, session.context_percent))) / 100}
                  transform="rotate(-90 10 10)"
                />
              </svg>
              <span className="ph-t2 text-[10px]" style={{ color: "var(--cc-dim, var(--text-muted))" }}>
                {Math.round(session.context_percent)}%
              </span>
            </span>
          )}
          {isBusy && (
            <button
              type="button"
              onClick={handleInterrupt}
              className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated"
              style={{ color: "var(--red)" }}
              data-tooltip="Interrupt"
              aria-label={`Interrupt session ${session.name}`}
              title="Interrupt (Esc)"
            >
              <OctagonX size={13} />
            </button>
          )}
          {onPopout && (
            <button
              type="button"
              onClick={() => onPopout(session)}
              className="ph-t1 icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
              style={{ color: "var(--text-muted)" }}
              data-tooltip="Pop out"
              aria-label={`Open ${session.name} in separate window`}
            >
              <ExternalLink size={13} />
            </button>
          )}
          {onFork && (
            <button
              type="button"
              onClick={onFork}
              className="ph-t1 icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
              style={{ color: "var(--text-muted)" }}
              data-tooltip="Fork"
              aria-label={`Fork session ${session.name} (new session, same workdir)`}
            >
              <GitFork size={13} />
            </button>
          )}
          {workflowSummary && workflowSummary.count > 0 && (
            <div className="ph-t2 relative">
              <button
                type="button"
                onClick={() => setWorkflowsOpen((o) => !o)}
                className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
                style={{ color: "var(--text-muted)", position: "relative" }}
                data-tooltip="Workflows"
                aria-label={
                  workflowSummary.inProgressCount > 0
                    ? `${workflowSummary.inProgressCount} workflow(s) in progress`
                    : `${workflowSummary.count} recent workflow(s)`
                }
                title={
                  workflowSummary.inProgressCount > 0
                    ? `${workflowSummary.inProgressCount} workflow(s) in progress`
                    : `${workflowSummary.count} recent workflow(s)`
                }
              >
                <Workflow size={13} />
                {workflowSummary.inProgressCount > 0 && (
                  <span
                    style={{
                      position: "absolute",
                      top: -2,
                      right: -2,
                      minWidth: 10,
                      height: 10,
                      borderRadius: "50%",
                      backgroundColor: "var(--accent)",
                      fontSize: 8,
                      fontWeight: 700,
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "center",
                      color: "var(--bg-base)",
                      lineHeight: 1,
                      pointerEvents: "none",
                    }}
                    aria-hidden="true"
                  >
                    {workflowSummary.inProgressCount}
                  </span>
                )}
              </button>
              {workflowsOpen && (
                <WorkflowsPanel
                  workflows={workflowSummary?.items || []}
                  onClose={() => setWorkflowsOpen(false)}
                />
              )}
            </div>
          )}
          {onOpenBridge && (
            <button
              type="button"
              onClick={onOpenBridge}
              className="ph-t1 icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
              style={{ color: "var(--text-muted)" }}
              data-tooltip="Bridge"
              aria-label={`Bridge ${session.name} to another session`}
            >
              <Link2 size={13} />
            </button>
          )}
          {isPeer ? (
            // The actions menu drives /api/terminals/{id} routes, which a session
            // on another machine has none of; Make featured is the one grid act kept.
            onMakeFeatured && (
              <button
                type="button"
                onClick={onMakeFeatured}
                className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
                style={{ color: "var(--text-muted)" }}
                data-tooltip="Make featured"
                aria-label={`Make ${session.name} featured`}
              >
                <Star size={13} />
              </button>
            )
          ) : (
          <div className="relative">
            <button
              ref={actionsMenuBtnRef}
              type="button"
              onClick={() => setActionsMenuOpen((o) => !o)}
              className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-secondary"
              style={{ color: "var(--text-muted)" }}
              data-tooltip="More actions"
              aria-label={`More actions for ${session.name}`}
              aria-haspopup="menu"
              aria-expanded={actionsMenuOpen}
            >
              <EllipsisVertical size={13} />
            </button>
            {actionsMenuOpen && (
              <PaneActionsMenu
                session={session}
                busy={isBusy}
                toast={toast}
                onClose={() => {
                  setActionsMenuOpen(false);
                  actionsMenuBtnRef.current?.focus();
                }}
                onStartRename={startRename}
                onMakeFeatured={onMakeFeatured}
              />
            )}
          </div>
          )}
          {onHide && (
            <button
              type="button"
              onClick={onHide}
              className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated"
              style={{ color: "var(--text-muted)" }}
              data-tooltip="Hide (keeps running)"
              aria-label={`Hide pane ${session.name}, keep session running`}
            >
              <Minus size={13} />
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            className="icon-tooltip p-0.5 rounded transition-colors hover-bg-elevated hover-color-red"
            style={{ color: "var(--text-muted)" }}
            data-tooltip="End session"
            aria-label={`Close session ${session.name}`}
          >
            <X size={13} />
          </button>
        </div>
      </div>

      <div ref={setTranscriptStatusHost} style={{ flexShrink: 0 }} />

      {/* Search bar */}
      {searchVisible && (
        <div
          className="flex items-center gap-1 px-2 h-8 flex-shrink-0"
          style={{
            borderBottom: "1px solid var(--border-color)",
            backgroundColor: "var(--bg-surface)",
          }}
        >
          <Search size={12} style={{ color: "var(--text-muted)", flexShrink: 0 }} />
          <input
            ref={searchInputRef}
            className="flex-1 text-xs px-1.5 py-0.5 rounded"
            style={{
              backgroundColor: "var(--bg-elevated)",
              color: "var(--text-primary)",
              border: "1px solid var(--border-color)",
              outline: "none",
              minWidth: 0,
            }}
            placeholder="Search terminal..."
            value={searchQuery}
            onChange={(e) => {
              setSearchQuery(e.target.value);
              if (e.target.value) {
                searchRef.current?.findNext(e.target.value, { regex: false, caseSensitive: false });
              } else {
                searchRef.current?.clearDecorations();
              }
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                if (e.shiftKey) searchPrev();
                else searchNext();
              }
              if (e.key === "Escape") {
                setSearchVisible(false);
                setSearchQuery("");
                searchRef.current?.clearDecorations();
                xtermRef.current?.focus();
              }
            }}
          />
          <button
            onClick={searchPrev}
            className="text-[10px] px-1.5 py-0.5 rounded hover-bg-elevated"
            style={{ color: "var(--text-muted)" }}
            title="Previous (Shift+Enter)"
          >
            ↑
          </button>
          <button
            onClick={searchNext}
            className="text-[10px] px-1.5 py-0.5 rounded hover-bg-elevated"
            style={{ color: "var(--text-muted)" }}
            title="Next (Enter)"
          >
            ↓
          </button>
          <button
            onClick={() => {
              setSearchVisible(false);
              setSearchQuery("");
              searchRef.current?.clearDecorations();
              xtermRef.current?.focus();
            }}
            className="text-[10px] px-1 py-0.5 rounded hover-bg-elevated"
            style={{ color: "var(--text-muted)" }}
            aria-label="Close terminal search"
          >
            ✕
          </button>
        </div>
      )}

      {/* Terminal area. Padding lives here, on termRef's PARENT, not on
          termRef itself: FitAddon.proposeDimensions() subtracts padding read
          from term.element (xterm's own generated .xterm div, which has zero
          padding) but measures available width/height from term.element's
          parentElement. Padding placed directly on termRef (term.element's
          parent) would inflate FitAddon's computed cols/rows by the padding
          size, since it is included in the measured box but never
          subtracted — a small but constant resize-accuracy bug. */}
      {historyWarning && <div role="status" style={{ flexShrink: 0, padding: "4px 8px", fontSize: 11, color: "var(--cc-waiting)" }}>{historyWarning}</div>}
      <div
        className={backgroundActive ? "flex-1 min-h-0 term-see-through" : "flex-1 min-h-0"}
        style={{
          position: "relative",
          padding: "4px 8px",
          backgroundColor: "var(--cc-term, " + theme.bg + ")",
        }}
        onDrop={handleDrop}
        onDragOver={handleDragOver}
      >
        <div ref={termRef} className="w-full h-full" />
        {foreignSize && (
          <button
            type="button"
            data-testid="pane-foreign-size"
            onClick={() => { claimSize(); xtermRef.current?.focus(); }}
            style={{
              position: "absolute", right: 12, bottom: 8, zIndex: 5,
              padding: "2px 8px", fontSize: 11, borderRadius: 4, cursor: "pointer",
              color: "var(--cc-muted)", background: "var(--cc-surface)",
              border: "1px solid var(--cc-border)", opacity: 0.85,
            }}
          >
            Sized for another screen. Click to fit here.
          </button>
        )}
        {codexRef.current && !isPeer && session.terminalId && showTranscript && <CodexTranscript key={session.terminalId} terminalId={session.terminalId} statusHost={transcriptStatusHost} presentation={showTranscript === "scroll" ? "scroll" : "dialog"} onClose={() => { setShowTranscript(false); xtermRef.current?.focus(); }} />}
      </div>
    </div>
  );
});

export default TerminalPane;
