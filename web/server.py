"""FastAPI web server for Plexar Studio -- PTY-bridged interactive terminals."""

from __future__ import annotations

import asyncio
import datetime
import json
import logging
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time as _time
import urllib.request as _urllib_request
import urllib.error  # module scope: the /models handler distinguishes a REFUSAL from unreachable
import uuid
import webbrowser
from contextlib import asynccontextmanager
from pathlib import Path

from dotenv import load_dotenv
from fastapi import FastAPI, File, UploadFile, WebSocket, WebSocketDisconnect
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import FileResponse, HTMLResponse, JSONResponse
from starlette.requests import Request
from starlette.responses import Response, StreamingResponse

# uvicorn's websockets implementation raises this when the peer is already
# gone; guarded because it is uvicorn's dependency, not ours directly, and
# pty_to_ws's existing except clause predates this need. Falls back to a
# plain tuple (still covers the WebSocketDisconnect/RuntimeError family) if
# the import ever fails.
try:
    from websockets.exceptions import ConnectionClosed as _ConnectionClosed
    _WS_SEND_CLOSED_EXC = (WebSocketDisconnect, RuntimeError, ConnectionError, _ConnectionClosed)
except ImportError:  # pragma: no cover -- websockets ships with uvicorn[standard]
    _WS_SEND_CLOSED_EXC = (WebSocketDisconnect, RuntimeError, ConnectionError)

load_dotenv()

import app_paths  # noqa: E402 -- the ONE place the data directory is resolved; see the six literals it replaced
import logging_config  # noqa: E402 -- deliberately imported after load_dotenv() so logging is configured before any other cockpit module is imported
logging_config.setup()
logger = logging.getLogger("cockpit.server")

import pty_manager as pty_manager_module  # noqa: E402 -- module handle for resolve_claude_cli(); see /api/cli
from pty_manager import ClaudeCliNotFound, CodexCliNotFound, PlexarHarnessCliNotFound, pty_manager  # noqa: E402 -- must follow load_dotenv(): reads MAX_SESSIONS/IDLE_TIMEOUT from os.environ at module scope
import bridge_manager as bridge_manager_module  # noqa: E402 -- module handle for _RELAY_DIR; the startup temp sweep must exclude it by path identity
from bridge_manager import bridge_manager, cleanup_relay_dir  # noqa: E402 -- grouped with pty_manager import for consistent post-setup() init order
from mailbox_bridge import mailbox_manager, cleanup_mailbox_root, read_mailbox  # noqa: E402 -- V4 bridge; imports bridge_manager, so it must follow that line
import mailbox_bridge  # noqa: E402 -- module handle for _MAILBOX_ROOT; same reason as bridge_manager_module, and must follow the line above
# _wait_for_idle_simple / _paste_and_submit are underscore-prefixed (bridge_manager treats
# them as internal helpers), but they are exactly the typing-quiet + idle gate
# and bracketed-paste injection mechanics the CLI-actions routes below need
# (PATCH rename sync, POST command). Reusing them here avoids re-implementing
# proven injection machinery — see bridge_manager.py's V1 manual relay for the
# same pattern.
from bridge_manager import _wait_for_idle_simple, _paste_and_submit  # noqa: E402 -- _paste_and_submit, never _wrap: the submit CR must be a separate write or the TUI eats it as pasted content
import anthropic_usage  # noqa: E402 -- grouped with the other local-module imports above
import framework_client  # noqa: E402 -- grouped with the other local-module imports above
from harness_manager import harness_manager  # noqa: E402 -- Plexar Harness key/status/model catalog
import harness_manager as harness_manager_module  # noqa: E402
import plexar_client  # noqa: E402 -- grouped with the other local-module imports above
import settings_store  # noqa: E402 -- grouped with the other local-module imports above for consistency; has no load_dotenv() ordering dependency of its own
from usage_tracker import usage_tracker  # noqa: E402 -- grouped with the other local-module imports above
import pricing_store as pricing_store_module  # noqa: E402 -- grouped with the other local-module imports above
from pricing_store import pricing_store  # noqa: E402
import spend_guard  # noqa: E402 -- reads settings_store/usage_tracker lazily; the sole spend-decision module
import origin_guard  # noqa: E402 -- grouped with the other local-module imports above; the browser-origin guard wired as middleware below
import temp_sweep  # noqa: E402 -- grouped with the other local-module imports above; startup sweep of stale scratch dirs
import window_watchdog  # noqa: E402 -- replaces a hung desktop window; sessions untouched
import context_window  # noqa: E402 -- pure resolver; fed the local /models payload below so local sessions get a real context ring

START_TIME = _time.time()


# NOTE on definition order: `lifespan` must exist before the `FastAPI(...)`
# call below since it is passed in as a constructor argument. Its BODY,
# however, references module-level names defined further down this file
# (PID_FILE, UPLOAD_DIR) — that is safe because Python resolves names inside
# a function body lazily, at call time, not at definition time. uvicorn only
# invokes this context manager after the entire module has finished
# importing (from main()), by which point every module-level name below is
# already bound.
@asynccontextmanager
async def lifespan(app: FastAPI):
    """Startup/shutdown lifecycle, replacing the deprecated
    ``@app.on_event("startup"/"shutdown")`` decorators.
    """
    # ---- Startup ----
    # 1. Clean up orphaned processes from previous crashes
    pty_manager.cleanup_orphans()

    # 2. PID file for crash detection
    try:
        import psutil
        if PID_FILE.exists():
            old_pid = int(PID_FILE.read_text().strip())
            if psutil.pid_exists(old_pid):
                logger.warning("Another Plexar Studio instance may be running (PID %d)", old_pid)
            else:
                logger.info("Previous instance (PID %d) crashed — cleaned up", old_pid)
    except Exception:
        logger.debug("Crash-detection PID check failed — continuing startup", exc_info=True)
    PID_FILE.write_text(str(os.getpid()))

    # 2b. Sweep stale scratch directories left by processes that never reached
    # the graceful-shutdown path. Startup is the only moment reached however
    # the last process died; see temp_sweep's docstring. Run here, AFTER this
    # process's own three directories exist, so they are excluded by resolved
    # path identity rather than by luck of ordering. Best-effort: the sweep
    # never raises on its own, and the wrapper guarantees startup cannot fail
    # because of it (same stance as the pricing poller and managed vLLM).
    try:
        temp_sweep.sweep_stale(
            ours=(UPLOAD_DIR, bridge_manager_module._RELAY_DIR, mailbox_bridge._MAILBOX_ROOT),
        )
    except Exception:
        logger.warning("Startup temp sweep failed — continuing", exc_info=True)

    # 3. Start idle session cleanup loop (tracked for graceful shutdown)
    async def idle_cleanup_loop():
        loop = asyncio.get_event_loop()
        try:
            while True:
                await asyncio.sleep(60)
                # Run in executor: cleanup_idle_sessions uses time.sleep(0.1)
                # for the two-pass CPU check — keeps the event loop unblocked.
                await loop.run_in_executor(None, pty_manager.cleanup_idle_sessions)
        except asyncio.CancelledError:
            pass
    app.state.idle_cleanup_task = asyncio.create_task(idle_cleanup_loop())

    # 3b. Start background usage-ingestion loop: every 5s, ingest each running
    # session's JSONL into the persistent usage SQLite store (survives JSONL
    # deletion). sqlite3 is synchronous, so ingestion runs in the default
    # executor to avoid blocking the event loop.
    async def usage_ingest_loop():
        loop = asyncio.get_event_loop()
        try:
            while True:
                await asyncio.sleep(5)
                for session in list(pty_manager.sessions.values()):
                    if not session.alive:
                        continue
                    try:
                        if session.harness == "codex":
                            await loop.run_in_executor(None, pty_manager.refresh_codex_usage, session, usage_tracker)
                            continue
                        jsonl_path = await loop.run_in_executor(
                            None, pty_manager._get_jsonl_path, session)
                        if not jsonl_path:
                            continue
                        await loop.run_in_executor(
                            None, usage_tracker.ingest_jsonl, session.id, jsonl_path,
                            session.working_dir,
                        )
                    except Exception:
                        logger.error(
                            "Usage ingestion failed for session %s", session.id, exc_info=True
                        )
        except asyncio.CancelledError:
            pass
    app.state.usage_ingest_task = asyncio.create_task(usage_ingest_loop())

    # 4. Start background state ticker — calls tick() on every live session
    # every ~1s so SessionStateTracker.state is authoritative independent of
    # frontend polling.  The bridge idle gate depends on this for correctness.
    pty_manager.start_state_ticker()

    # 5. Apply any browser-configured local provider endpoints. Defensive — a
    # bad config file must never block startup. (There is no managed lane
    # broker to start any more; it was removed in T11.)
    try:
        apply_persisted_endpoints()
    except Exception:
        logger.error("Applying persisted provider endpoints failed", exc_info=True)

    try:
        apply_persisted_vllm_models_dir()
    except Exception:
        logger.error("Applying persisted vLLM models dir failed", exc_info=True)

    # Managed vLLM: opt-in coexisting local provider, same best-effort posture.
    try:
        await start_managed_vllm()
    except Exception:
        logger.error("Managed vLLM startup failed", exc_info=True)

    # Studio-managed Cloudflare connector: same best-effort posture as managed
    # vLLM. `remote_tunnel` is imported near the bottom of this module (with the
    # rest of the remote wiring); this body runs long after import.
    # The sweep runs FIRST and unconditionally — including when autostart is
    # off. An orphan left by an unclean exit must not outlive the intent that
    # started it, and only a connector proven ours is ever touched (R-185).
    try:
        await asyncio.to_thread(remote_tunnel.sweep_orphan)
    except Exception:
        logger.warning("Connector orphan sweep failed — continuing", exc_info=True)
    try:
        await asyncio.to_thread(remote_tunnel.autostart_if_configured)
    except Exception:
        logger.error("Cloudflare connector autostart failed", exc_info=True)

    # vLLM metrics sampler: persists vLLM's reset-prone counters to a crude
    # on-disk dataset so lifetime usage survives container restarts. Best-effort.
    app.state.vllm_sampler_task = asyncio.create_task(_vllm_sampler_loop())

    # Fleet history sampler: snapshots ALL providers to a local JSONL time-series
    # so the in-app History view is derived from Plexar Studio alone (no Prometheus).
    app.state.fleet_history_task = asyncio.create_task(_fleet_history_loop())

    # Tell the Plexar-Framework what each pane is called, so its run views show
    # names instead of bare session ids. Best-effort and silent when it is absent.
    app.state.framework_names_task = asyncio.create_task(_framework_names_loop())

    # Daily model-price refresh. Prices are only ever APPENDED (pricing_store),
    # so a refresh updates what NEW events cost and can never re-price history.
    # Best-effort, same posture as managed vLLM: never blocks startup,
    # cancelled cleanly on shutdown.
    app.state.pricing_refresh_task = asyncio.create_task(_pricing_refresh_loop())

    # A deadlocked desktop window is ended and relaunched from here, the process
    # that stays healthy. See window_watchdog's docstring for the 2026-10-26 hang.
    if window_watchdog.enabled():
        app.state.window_watchdog_task = asyncio.create_task(
            window_watchdog.run(app_paths.data_path("logs", "dumps")))

    # The local-network listener for Studio Remote (remote_lan.py): a second
    # port serving only the device-token routes. Off unless remote.lan.enabled.
    # Best-effort: a port that cannot be bound is a reported state, not a
    # startup failure.
    remote_lan.listener.configure(
        app, settings_store.read_settings,
        ws_ping_interval=_WS_PING_INTERVAL_S, ws_ping_timeout=_WS_PING_TIMEOUT_S,
    )
    await remote_lan.listener.reconcile()

    logger.info("Startup complete (PID %d)", os.getpid())

    yield

    try:
        await remote_lan.listener.stop()
    except Exception:
        logger.error("Stopping the local-network listener failed", exc_info=True)

    window_task = getattr(app.state, "window_watchdog_task", None)
    if window_task:
        window_task.cancel()
        try:
            await window_task
        except asyncio.CancelledError:
            pass

    # ---- Shutdown ----
    # Cancel idle cleanup loop
    cleanup_task = getattr(app.state, "idle_cleanup_task", None)
    if cleanup_task:
        cleanup_task.cancel()
        try:
            await cleanup_task
        except asyncio.CancelledError:
            pass

    # Cancel usage ingestion loop
    usage_task = getattr(app.state, "usage_ingest_task", None)
    if usage_task:
        usage_task.cancel()
        try:
            await usage_task
        except asyncio.CancelledError:
            pass
    usage_tracker.close()

    # Cancel the vLLM metrics sampler
    vllm_sampler = getattr(app.state, "vllm_sampler_task", None)
    if vllm_sampler:
        vllm_sampler.cancel()
        try:
            await vllm_sampler
        except asyncio.CancelledError:
            pass

    pricing_task = getattr(app.state, "pricing_refresh_task", None)
    if pricing_task:
        pricing_task.cancel()
        try:
            await pricing_task
        except asyncio.CancelledError:
            pass

    names_task = getattr(app.state, "framework_names_task", None)
    if names_task:
        names_task.cancel()
        try:
            await names_task
        except asyncio.CancelledError:
            pass

    fleet_task = getattr(app.state, "fleet_history_task", None)
    if fleet_task:
        fleet_task.cancel()
        try:
            await fleet_task
        except asyncio.CancelledError:
            pass

    # Stop the background state ticker
    await pty_manager.stop_state_ticker()

    await stop_managed_vllm()

    try:
        await harness_manager.stop_all()
    except Exception:
        logger.error("Stopping Plexar Harness runtimes failed", exc_info=True)

    try:
        await asyncio.to_thread(remote_tunnel.shutdown)
    except Exception:
        logger.error("Stopping the Cloudflare connector failed", exc_info=True)

    logger.info("Shutdown: terminating %d session(s)...", len(pty_manager.sessions))
    pty_manager.shutdown()
    logger.info("Shutdown: cleaning upload dir...")
    shutil.rmtree(UPLOAD_DIR, ignore_errors=True)
    logger.info("Shutdown: cleaning relay dir...")
    cleanup_relay_dir()
    logger.info("Shutdown: cleaning mailbox dirs...")
    cleanup_mailbox_root()
    PID_FILE.unlink(missing_ok=True)
    logger.info("Shutdown complete")


_API_DESCRIPTION = """The HTTP API behind Plexar Studio, a multi-session manager for Claude Code, Codex and
Plexar Harness terminals. The desktop app is a thin window over this same server, so
anything the UI does can be scripted here.

**Security.** The server listens on `127.0.0.1` and most routes have **no authentication**:
the browser-origin guard refuses cross-origin and DNS-rebinding requests, nothing more.
Do not expose it to a network. Two surfaces do authenticate: `/api/agent/*` requires the
calling pane's own `X-Plexar-Session-Token` (set in every pane as `PLEXAR_STUDIO_TOKEN`) and
only ever acts on that pane's own workers; phones use `/remote/v1/*`, which requires a paired
device's bearer token and is off unless `remote.enabled` is set.

**Agent workers.** An agent running in a Studio pane can spawn, prompt, watch and close
visible worker panes (Claude Code, Codex, Plexar Harness or a shell) through `/api/agent/*`,
or with the bundled CLI: `python "$PLEXAR_STUDIO_CLI" --help`. Claude Code's own in-process
agents (its Agent tool) are listed read-only at `GET /api/subagents`.

Try it: `GET /api/terminals` lists sessions, `POST /api/terminals` starts one, and
`WS /ws/terminal/{id}` streams a terminal (its handshake needs this server's Origin).
"""

# Tag every route by its path so /docs groups 120+ routes into sections,
# without repeating a tags= argument on each decorator.
_API_TAGS = [
    ("/api/terminals", "Terminals", "Create, list, drive and close sessions."),
    ("/api/history", "History", "Past conversations on disk."),
    ("/api/bridge", "Bridges", "Sessions that talk to each other (mailbox and manual relay)."),
    ("/api/harness", "Plexar Harness", "Models and sign-in state for Plexar Harness panes."),
    ("/api/framework", "Plexar Framework (preview)",
     "Read-only view of the Plexar Framework task queue. The framework is not public yet."),
    ("/api/agent", "Agent workers",
     "For agents inside a pane: spawn, prompt, wait on, read, send keys to and close the "
     "pane's OWN worker panes. Requires X-Plexar-Session-Token (the pane's PLEXAR_STUDIO_TOKEN); "
     "another session's workers answer 404. Depth 1, at most 8 workers per pane."),
    ("/api/subagents", "Claude agents (read-only)",
     "Claude Code's in-process Agent-tool subagents per session, read from its transcripts. "
     "Observe only. One agent's latest text: GET /api/terminals/{id}/subagents/{agent_id}."),
    ("/api/local", "Local providers", "LM Studio, vLLM and Plexar model endpoints."),
    ("/api/usage", "Usage and cost", "Token, tool-call and cost reports."),
    ("/api/pricing", "Usage and cost", ""),
    ("/api/settings", "Settings", "settings.json and secret keys (keys are never returned)."),
    ("/api/remote", "Remote (desktop admin)", "Pairing, devices and the tunnel, from the desktop."),
    ("/remote/v1", "Remote (phone)", "The Plexar Mobile surface. Bearer-token only."),
    ("/shim", "Provider shims", "Wire translation used by spawned CLIs; not for direct use."),
]
_API_TAG_META = {}
for _prefix, _name, _desc in _API_TAGS:
    if _desc:
        _API_TAG_META.setdefault(_name, _desc)

app = FastAPI(
    title="Plexar Studio API",
    description=_API_DESCRIPTION,
    version="dev",  # replaced with the real app version in _tag_api_routes()
    lifespan=lifespan,
    openapi_tags=[{"name": n, "description": d} for n, d in _API_TAG_META.items()]
    + [{"name": "System", "description": "Version, health, platform and everything else."}],
)

# CORS: allow Tauri webview origins + Vite dev server
app.add_middleware(
    CORSMiddleware,
    allow_origins=[
        "tauri://localhost",
        "https://tauri.localhost",
        "http://localhost:5174",
    ],
    allow_credentials=True,
    allow_methods=["GET", "POST", "PATCH", "DELETE", "OPTIONS"],
    allow_headers=["Content-Type", "Authorization"],
)


# Browser-origin guard. CORS above is NOT authentication and never was — it stops
# a foreign page READING a reply, not a foreign page CAUSING the side effect, and
# it stops neither under DNS rebinding. See origin_guard.py for the two clauses
# and why an Origin==Host equality check is insufficient here.
@app.middleware("http")
async def _origin_guard_middleware(request: Request, call_next):
    # The exemptions, asked through ONE predicate so a second list cannot drift:
    # `/remote/v1/*` (reached by a phone through a tunnel, which presents a
    # public Host and no Origin — its boundary is the device token instead) and
    # `GET /.well-known/plexar` (the unauthenticated product handshake, which
    # carries no secret and has no side effect). See origin_guard's docstring.
    # `/api/remote/*` (desktop-only admin) is NOT exempt.
    if origin_guard.is_origin_exempt(request.url.path):
        return await call_next(request)
    reason = origin_guard.check_http(
        request.headers.get("host", ""),
        request.headers.get("origin"),
    )
    if reason:
        logger.warning(
            "Refused %s %s — %s", request.method, request.url.path, reason
        )
        return JSONResponse(
            {"error": "forbidden", "reason": reason},
            status_code=403,
        )
    return await call_next(request)

# Anthropic -> OpenAI translation shim, mounted at /shim/vllm so the `claude`
# CLI can drive a local vLLM server via ANTHROPIC_BASE_URL=http://127.0.0.1:<port>/shim/vllm.
# In-process (no extra sidecar process); see web/vllm_shim.py.
import vllm_shim  # noqa: E402 -- grouped with other post-app-creation setup

app.include_router(vllm_shim.router)

# LM Studio tagging proxy, mounted at /shim/lmstudio -- same session-scoped
# base URL strategy as /shim/vllm above, but a byte-verbatim passthrough
# (the broker already speaks Anthropic /v1/messages) that ADDS
# that attributes each call via its SESSION-SCOPED URL (the X-Lane-Class /
# X-Client-Id / X-Agent-Id headers went with the lane broker in T11).
# See web/lmstudio_proxy.py.
import lmstudio_proxy  # noqa: E402 -- grouped with other post-app-creation setup

app.include_router(lmstudio_proxy.router)

# Detect PyInstaller bundle for static file path
if getattr(sys, "_MEIPASS", None):
    FRONTEND_DIST = Path(sys._MEIPASS) / "frontend_dist"
else:
    FRONTEND_DIST = Path(__file__).parent / "frontend" / "dist"

# Session-scoped temp directory for file uploads
UPLOAD_DIR = Path(tempfile.mkdtemp(prefix="cockpit_uploads_"))
# Stamp the ownership marker so a LATER process's startup sweep can prove this
# directory is still owned by a live sidecar rather than guessing from its age.
# The sidecar outlives its window on purpose, and these files are the user's.
temp_sweep.mark_owner(UPLOAD_DIR)

MAX_FILE_SIZE = 50 * 1024 * 1024  # 50MB
#: The upload dir is a CACHE, not a store with a ceiling. This is the size at
#: which the OLDEST entries are evicted to make room -- not a point past which
#: uploads are refused. It used to be the latter, and that was a one-way
#: ratchet: nothing in the app ever called DELETE /api/upload, so a long-lived
#: session (which is the usage Studio is designed for) accumulated screenshots
#: until EVERY subsequent paste failed, including a 200KB one, because the
#: check is on the directory total rather than the file. Only a restart cleared
#: it, since UPLOAD_DIR is an mkdtemp recreated per process. Files here are
#: scratch paths handed to a `claude` session; the oldest belong to
#: conversations that ended hours ago, so dropping them costs nothing that
#: refusing the user's next paste does not cost more.
MAX_UPLOAD_DIR_SIZE = 200 * 1024 * 1024  # 200MB total
_upload_dir_size = 0  # Running total of bytes in UPLOAD_DIR
# Lock serialises the quota-check-then-write sequence in upload_files().
# Without this, concurrent async requests can both read a stale _upload_dir_size,
# both pass the quota check, and together exceed MAX_UPLOAD_DIR_SIZE.
_upload_lock = asyncio.Lock()

# PID file for crash detection. PORT-SCOPED for the same reason as
# PtyManager._PID_TRACK_FILE: one fixed path shared by every instance turns a
# per-instance record into a cross-instance channel. Here the damage is milder —
# a second server overwrites the first's PID, so the crash-detection warning
# afterwards reports the wrong process — but the fix is the same and they must
# agree, or one file says "instance on 8421" while the other says "instance".
PID_FILE = Path(__file__).parent / f".cockpit-{os.getenv('PORT', '8420')}.pid"

ALLOWED_EXTENSIONS = {
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg",
    ".txt", ".md", ".csv", ".json", ".xml", ".yaml", ".yml",
    ".py", ".js", ".ts", ".tsx", ".jsx", ".rs", ".go", ".java",
    ".c", ".cpp", ".h", ".hpp", ".cs", ".rb", ".php", ".sh",
    ".bash", ".zsh", ".sql", ".html", ".css", ".scss", ".toml",
    ".ini", ".cfg", ".env", ".lua", ".kt", ".swift", ".r",
    ".pdf",
}


# ── Health Check ──────────────────────────────────────────


@app.get("/health")
async def health():
    """Health check endpoint for monitoring."""
    return JSONResponse({
        "status": "ok",
        "sessions": len(pty_manager.sessions),
        "uptime_seconds": int(_time.time() - START_TIME),
    })


# ── Model catalog (live from Anthropic /v1/models) ───────
#
# The model picker must reflect what the account can ACTUALLY run, not a
# hardcoded list that drifts every time Anthropic ships a model (Opus 5 caught
# us out). We read the session's Claude Code OAuth token from the credentials
# file and ask Anthropic's /v1/models directly. The token NEVER leaves the
# server — only {id, display_name} pairs reach the browser. On any failure
# (offline, token expired/rotated) we serve the last good cache, then a static
# fallback, so the picker is never empty.
_MODELS_CACHE: dict = {"data": None, "ts": 0.0}
_MODELS_TTL = 600.0  # 10 min — models change on the order of weeks
_CREDENTIALS_PATH = Path.home() / ".claude" / ".credentials.json"
_ANTHROPIC_MODELS_URL = "https://api.anthropic.com/v1/models?limit=100"

# Last resort only — mirrors the frontend FALLBACK_MODEL_GROUPS. Never reached
# while the credentials file + network are healthy.
_FALLBACK_MODELS = [
    {"id": "claude-opus-5", "display_name": "Claude Opus 5"},
    {"id": "claude-sonnet-5", "display_name": "Claude Sonnet 5"},
    {"id": "claude-fable-5", "display_name": "Claude Fable 5"},
    {"id": "claude-opus-4-8", "display_name": "Claude Opus 4.8"},
    {"id": "claude-haiku-4-5-20251001", "display_name": "Claude Haiku 4.5"},
]


def _read_oauth_token() -> str | None:
    """Read the Claude Code OAuth access token from the credentials file.

    Returns None if the file is missing/unreadable or has no token — callers
    then serve the cache/fallback. The token is a secret: never logged, never
    returned to the browser. Kept a free function so tests can monkeypatch it.
    """
    try:
        data = json.loads(_CREDENTIALS_PATH.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    tok = data.get("claudeAiOauth", {}).get("accessToken")
    return tok if isinstance(tok, str) and tok else None


def _fetch_models_blocking() -> list[dict] | None:
    """GET Anthropic /v1/models with the OAuth bearer, newest-first.

    Blocking (urllib) — run via ``asyncio.to_thread`` so it never blocks the
    loop, matching the broker-proxy helpers. Returns [{id, display_name}] or
    None on any transport/auth/parse failure (caller serves cache/fallback).
    """
    import urllib.error
    import urllib.request

    token = _read_oauth_token()
    if not token:
        return None
    req = urllib.request.Request(
        _ANTHROPIC_MODELS_URL,
        headers={
            "authorization": f"Bearer {token}",
            "anthropic-version": "2023-06-01",
            "Accept": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, OSError, ValueError):
        return None
    out = []
    for m in payload.get("data", []):
        mid = m.get("id")
        if isinstance(mid, str) and mid.startswith("claude-"):
            out.append({"id": mid, "display_name": m.get("display_name") or mid})
    return out or None


@app.get("/api/models")
async def get_models():
    """Live Anthropic model catalog for the picker.

    ``source``: "live" (fresh or within-TTL cache), "stale" (old cache after a
    failed refresh), or "fallback" (static list — nothing else available).
    """
    now = _time.monotonic()
    cached = _MODELS_CACHE["data"]
    if cached and now - _MODELS_CACHE["ts"] < _MODELS_TTL:
        return {"models": cached, "source": "live"}
    live = await asyncio.to_thread(_fetch_models_blocking)
    if live:
        _MODELS_CACHE["data"] = live
        _MODELS_CACHE["ts"] = now
        return {"models": live, "source": "live"}
    if cached:
        return {"models": cached, "source": "stale"}
    return {"models": _FALLBACK_MODELS, "source": "fallback"}


# ── Routes ───────────────────────────────────────────────


@app.get("/")
async def index():
    # Serve React frontend dist if available (production build)
    if FRONTEND_DIST.is_dir() and (FRONTEND_DIST / "index.html").exists():
        # Never cache index.html — it references versioned asset hashes that change
        # on every build.  If WebView2 (or a browser) caches this, users see stale
        # JS/CSS after an update because the old index.html still points to the old
        # hashed asset filenames.
        return FileResponse(
            FRONTEND_DIST / "index.html",
            headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
        )
    return HTMLResponse("Frontend not built. Run: cd web/frontend && npm run build", 404)


@app.get("/api/me")
async def me():
    """Always authenticated in local mode."""
    return {"authenticated": True, "mode": "local", "email": "local@localhost", "name": "Local User"}


# ── File Upload ──────────────────────────────────────────


def _evict_for_locked(needed: int) -> int:
    """Delete oldest uploads until `needed` more bytes fit. Returns count freed.

    CALLER MUST HOLD `_upload_lock`. It does not take the lock itself because
    its only caller is already inside the quota-check-and-write critical
    section, and re-entering an asyncio.Lock deadlocks. Oldest-first by mtime,
    the same order `clear_upload_dir` uses.

    Deletion is confined to UPLOAD_DIR by construction -- it iterates that dir
    and unlinks nothing it did not find there. A file that vanished underneath
    us (or that Windows has open) is skipped rather than raising: eviction is
    best-effort, and failing an upload because a stale temp file could not be
    removed reintroduces the refusal this exists to prevent.
    """
    global _upload_dir_size
    if _upload_dir_size + needed <= MAX_UPLOAD_DIR_SIZE:
        return 0

    try:
        entries = sorted(
            (f for f in UPLOAD_DIR.iterdir() if f.is_file()),
            key=lambda p: p.stat().st_mtime,
        )
    except OSError:
        logger.warning("Upload eviction: could not list %s", UPLOAD_DIR, exc_info=True)
        return 0

    freed = 0
    for f in entries:
        if _upload_dir_size + needed <= MAX_UPLOAD_DIR_SIZE:
            break
        try:
            size = f.stat().st_size
            f.unlink()
        except OSError:
            logger.debug("Upload eviction: could not delete %s", f, exc_info=True)
            continue
        _upload_dir_size = max(0, _upload_dir_size - size)
        freed += 1

    if freed:
        logger.info(
            "Upload cache: evicted %d oldest file(s) to fit %d bytes (now %d/%d)",
            freed, needed, _upload_dir_size, MAX_UPLOAD_DIR_SIZE,
        )
    return freed


async def _save_one_upload(filename: str, content: bytes) -> tuple[str | None, str | None]:
    """Validate and store ONE upload. Returns (saved_path, error) -- exactly one
    of the two is set.

    This is the WHOLE body of the per-file loop POST /api/upload used to inline,
    extracted so the phone's /remote/v1/.../upload cannot drift from it. The
    quota accounting (`_upload_dir_size`, `_upload_lock`, `_evict_for_locked`)
    is unchanged and still the one place it happens.
    """
    global _upload_dir_size

    ext = Path(filename or "").suffix.lower()
    if ext not in ALLOWED_EXTENSIONS:
        return None, f"Rejected '{filename}': unsupported file type '{ext}'"

    file_size = len(content)
    if file_size > MAX_FILE_SIZE:
        return None, f"Rejected '{filename}': exceeds 50MB limit"

    # Security: strip directory components from the user-supplied filename.
    # The name comes from the multipart Content-Disposition header and is fully
    # attacker-controlled.  A value like "../../etc/cron.d/evil" would cause
    # pathlib to resolve the destination outside UPLOAD_DIR.  Path.name returns
    # only the final component ("evil"), neutralising the traversal.  The
    # `or "upload"` fallback handles the edge case where the filename is *only*
    # directory separators (e.g. "../../"), which yields an empty string.
    stripped_name = Path(filename or "").name or "upload"

    # Lock the quota-check-and-write as an atomic unit.  Without this,
    # two concurrent requests could both read the same _upload_dir_size,
    # both pass the check, and together exceed the 200MB limit.
    async with _upload_lock:
        # Make room rather than refuse -- see MAX_UPLOAD_DIR_SIZE.
        _evict_for_locked(file_size)
        if _upload_dir_size + file_size > MAX_UPLOAD_DIR_SIZE:
            # Only reachable if eviction could not free enough, which means
            # the dir is full of files we failed to delete. Say that, rather
            # than "full": the remedy is different.
            return None, (
                f"Rejected '{filename}': upload cache is full and could not "
                f"be cleared. Restart Plexar Studio to reset it."
            )

        safe_name = f"{uuid.uuid4().hex[:8]}_{stripped_name}"
        dest = UPLOAD_DIR / safe_name
        dest.write_bytes(content)
        _upload_dir_size += file_size

    return str(dest), None


async def _remote_save_upload(filename: str, content: bytes) -> str:
    """`RemoteBackend.save_upload`: the same rules, as a path-or-raise.

    A thin adapter over `_save_one_upload`, NOT a second implementation -- the
    gateway's contract wants a path back, and a rejection is a ValueError the
    route turns into one line of its `errors` list.
    """
    path, error = await _save_one_upload(filename, content)
    if error:
        raise ValueError(error)
    return path or ""


@app.post("/api/upload")
async def upload_files(request: Request, files: list[UploadFile] = File(...)):
    """Accept multipart file uploads, save to temp dir, return paths."""
    saved_paths: list[str] = []
    errors: list[str] = []
    # An INDEPENDENT clock for the paste path. The browser reports one elapsed
    # time for the whole upload; if the client says 20 s and this line says the
    # request was handled in 0.3 s, the time went to queueing or transport and
    # not to this server. Logged once per request, at INFO, with the byte count.
    started = _time.monotonic()
    total_bytes = 0

    for upload in files:
        content = await upload.read()
        total_bytes += len(content)
        saved, error = await _save_one_upload(upload.filename or "", content)
        if error:
            errors.append(error)
            continue
        if saved:
            saved_paths.append(saved)

    logger.info(
        "Upload handled: %d file(s), %d bytes, %d saved, %d rejected, %.3fs server-side",
        len(files), total_bytes, len(saved_paths), len(errors), _time.monotonic() - started,
    )

    result: dict = {"paths": saved_paths}
    if errors:
        result["errors"] = errors
    return JSONResponse(result)


#: What may be served BACK over HTTP for a thumbnail. Deliberately a subset of
#: ALLOWED_EXTENSIONS — see get_uploaded_file. No SVG: it carries script.
_PREVIEWABLE_EXTENSIONS = {".png", ".jpg", ".jpeg", ".gif", ".webp"}


@app.get("/api/upload/{name}")
async def get_uploaded_file(name: str):
    """Serve ONE uploaded file back, for attachment thumbnails.

    A chip that says "photo.png" and a chip that shows the photo are different
    products: the second one lets you catch "I attached the wrong screenshot"
    before you send it. That needs the bytes back in the browser, which needs
    this route, which is why it is written carefully rather than mounted as a
    static directory.

    THE RULE: the caller supplies a BARE FILENAME, never a path. `Path(name).name`
    strips any directory component, so "../../../etc/passwd" degrades to
    "passwd" and simply misses. The resolved result is then re-checked against
    UPLOAD_DIR with `is_relative_to` — belt and braces, because a symlink inside
    the upload dir would satisfy the first check and escape on resolve.

    404 for anything not in the directory, deliberately without distinguishing
    "no such file" from "outside the sandbox": a probe should not learn which.
    """
    candidate = Path(name).name
    if not candidate:
        return JSONResponse({"error": "not found"}, status_code=404)

    target = (UPLOAD_DIR / candidate).resolve()
    upload_root = UPLOAD_DIR.resolve()
    if not target.is_relative_to(upload_root) or not target.is_file():
        return JSONResponse({"error": "not found"}, status_code=404)

    # IMAGES ONLY, and narrower than the UPLOAD allow-list on purpose. That
    # list is sized for what the MODEL may read with its own Read tool — .env,
    # .py, .sql, .html — and reading a file off disk in a subprocess is a
    # different act from serving it over HTTP from the app's own origin. This
    # route exists solely to draw a thumbnail, so it serves only what can be a
    # thumbnail. Everything else 404s and reaches the model the way it already
    # does.
    #
    # SVG is excluded despite being an image: it is a script-bearing document,
    # and the one image format where "just render it" is not harmless.
    if target.suffix.lower() not in _PREVIEWABLE_EXTENSIONS:
        return JSONResponse({"error": "not found"}, status_code=404)

    return FileResponse(
        target,
        # Never inline: an SVG or HTML served inline from our own origin would
        # run script in the app's context. A thumbnail <img> renders an
        # attachment download just as happily.
        headers={
            "Content-Disposition": f'attachment; filename="{candidate}"',
            "X-Content-Type-Options": "nosniff",
            "Cache-Control": "private, max-age=300",
        },
    )


@app.delete("/api/upload")
async def clear_upload_dir(keep: int = 10):
    """Delete old uploads, keeping the *keep* most-recently-modified files."""
    global _upload_dir_size
    files = sorted(UPLOAD_DIR.iterdir(), key=lambda p: p.stat().st_mtime)
    to_delete = files[:-keep] if keep > 0 else files
    deleted = 0
    async with _upload_lock:
        for f in to_delete:
            try:
                f.unlink()
                deleted += 1
            except OSError:
                logger.debug("Failed to delete upload file %s during cleanup", f, exc_info=True)
        _upload_dir_size = sum(f.stat().st_size for f in UPLOAD_DIR.iterdir())
    return JSONResponse({"deleted": deleted, "kept": len(files) - deleted, "quota_bytes": _upload_dir_size})


# ── Directory Browse ─────────────────────────────────────


# Directories we deliberately never walk: huge and/or pure noise. They are
# still LISTED (with skipped=true) so the UI can show them greyed out.
_BROWSE_SKIP_DIRS = frozenset({
    "node_modules", ".git", "venv", ".venv", "__pycache__",
    "dist", "build", ".next", "target",
})

# git status --porcelain hard timeout (seconds). A slow repo must degrade to
# dirty=null, never to a false "clean".
_GIT_STATUS_TIMEOUT = 3.0


def _git_branch_from_head(dir_path: str) -> tuple[bool, str | None]:
    """(is_git, branch) for *dir_path*, from a plain read of .git/HEAD.

    No subprocess -- this runs once per row in a 60-folder listing, so a
    `git` fork per entry is off the table. Handles both a .git DIRECTORY and
    a .git FILE (worktrees / submodules use `gitdir: <path>`). A detached HEAD
    yields the 7-char short sha. Returns (git, None) when HEAD is unreadable.
    """
    dot_git = os.path.join(dir_path, ".git")
    try:
        if os.path.isdir(dot_git):
            head_path = os.path.join(dot_git, "HEAD")
        elif os.path.isfile(dot_git):
            with open(dot_git, "r", encoding="utf-8", errors="replace") as f:
                content = f.read().strip()
            if not content.lower().startswith("gitdir:"):
                return True, None
            gitdir = content.split(":", 1)[1].strip()
            if not os.path.isabs(gitdir):
                gitdir = os.path.normpath(os.path.join(dir_path, gitdir))
            head_path = os.path.join(gitdir, "HEAD")
        else:
            return False, None
    except OSError:
        logger.debug("browse: .git probe failed for %s", dir_path, exc_info=True)
        return False, None

    try:
        with open(head_path, "r", encoding="utf-8", errors="replace") as f:
            head = f.read().strip()
    except OSError:
        logger.debug("browse: unreadable HEAD at %s", head_path, exc_info=True)
        return True, None

    if head.startswith("ref:"):
        ref = head.split(":", 1)[1].strip()
        prefix = "refs/heads/"
        return True, (ref[len(prefix):] if ref.startswith(prefix) else ref) or None
    if head:
        return True, head[:7]
    return True, None


def _live_session_count_under(dir_path: str) -> int:
    """Live sessions whose working_dir is at or under *dir_path*."""
    try:
        base = os.path.normcase(os.path.normpath(dir_path))
    except (TypeError, ValueError):
        return 0
    count = 0
    for session in list(pty_manager.sessions.values()):
        wd = getattr(session, "working_dir", "") or ""
        if not wd:
            continue
        try:
            norm = os.path.normcase(os.path.normpath(wd))
        except (TypeError, ValueError):
            continue
        if norm == base or norm.startswith(base + os.sep):
            count += 1
    return count


def _browse_entry(dir_path: str) -> dict:
    """Per-row metadata for one directory. Never raises -- an unreadable
    directory yields nulls for the fields it could not source, so one bad
    folder can never fail the whole listing.

    `dirty` is ALWAYS null here: it needs `git status`, which is far too slow
    to run per row. The UI fetches it for the selected row only, via
    GET /api/browse/git.
    """
    name = os.path.basename(dir_path.rstrip("\\/")) or dir_path
    entry = {
        "name": name, "path": dir_path, "git": False, "branch": None,
        "dirty": None, "session_count": 0, "entry_count": None, "skipped": False,
    }
    if name in _BROWSE_SKIP_DIRS:
        entry["skipped"] = True
        return entry
    try:
        entry["git"], entry["branch"] = _git_branch_from_head(dir_path)
    except Exception:
        logger.debug("browse: git metadata failed for %s", dir_path, exc_info=True)
    try:
        entry["session_count"] = _live_session_count_under(dir_path)
    except Exception:
        logger.debug("browse: session count failed for %s", dir_path, exc_info=True)
    try:
        with os.scandir(dir_path) as it:
            entry["entry_count"] = sum(1 for _ in it)
    except PermissionError:
        logger.debug("browse: permission denied counting %s", dir_path, exc_info=True)
    except OSError:
        logger.debug("browse: scandir failed for %s", dir_path, exc_info=True)
    return entry


_BROWSE_MAX_ENTRIES = 2000


def _browse_entries(dirs: list[str]) -> list[dict]:
    """`entries` list parallel to (same order as) *dirs*."""
    return [_browse_entry(d) for d in dirs]


@app.get("/api/browse")
async def browse_directories(path: str = ""):
    """List subdirectories of the given path for folder autocomplete.

    Returns `dirs` (list of absolute path strings -- unchanged legacy shape,
    still consumed by NewSessionDialog) plus a parallel `entries` list carrying
    per-row metadata: git/branch (read straight from .git/HEAD, no subprocess),
    live session_count, entry_count (one scandir; null on PermissionError),
    and skipped=true for heavy dirs we refuse to walk. `dirty` is always null
    in the listing -- use GET /api/browse/git for the selected row.
    """
    if not path:
        if sys.platform == "win32":
            # Return drive roots on Windows
            import string
            drives = []
            for letter in string.ascii_uppercase:
                drive = f"{letter}:\\"
                if os.path.isdir(drive):
                    drives.append(drive)
            return JSONResponse({"dirs": drives, "parent": "", "entries": _browse_entries(drives)})
        else:
            return JSONResponse({"dirs": ["/"], "parent": "", "entries": _browse_entries(["/"])})

    target = Path(path)
    if not target.is_dir():
        # Try parent if path is partial (e.g. "C:\Cod" -> list "C:\" filtered to "Cod*")
        parent = target.parent
        prefix = target.name.lower()
        if parent.is_dir():
            try:
                dirs = sorted(
                    [
                        str(p)
                        for p in parent.iterdir()
                        if p.is_dir()
                        and p.name.lower().startswith(prefix)
                        and not p.name.startswith(".")
                    ],
                    key=lambda d: os.path.basename(d).casefold(),
                )[:20]
                return JSONResponse({"dirs": dirs, "parent": str(parent), "entries": _browse_entries(dirs)})
            except PermissionError:
                return JSONResponse({"dirs": [], "parent": str(parent), "entries": []})
        return JSONResponse({"dirs": [], "parent": "", "entries": []})

    try:
        dirs = sorted(
            [
                str(p)
                for p in target.iterdir()
                if p.is_dir() and not p.name.startswith(".")
            ],
            # Case-insensitive. The old cap of 50 hid repos in a busy code
            # folder with no hint; the ceiling is now high, and SAID when hit.
            key=lambda d: os.path.basename(d).casefold(),
        )
        truncated = len(dirs) > _BROWSE_MAX_ENTRIES
        dirs = dirs[:_BROWSE_MAX_ENTRIES]
        return JSONResponse({"dirs": dirs, "parent": str(target), "entries": _browse_entries(dirs),
                             "truncated": truncated})
    except PermissionError:
        return JSONResponse({"dirs": [], "parent": str(target), "entries": []})


@app.get("/api/browse/git")
async def browse_git_detail(path: str):
    """Full git detail for ONE directory (the row the user selected).

    This is the only place a `git status` runs -- deliberately not in the
    listing, where 60 subprocess forks would stall the request. Hard 3s
    timeout; on timeout/failure/absent git, dirty and changed are null rather
    than a misleading false/0. subprocess is invoked with list argv (never
    shell=True).
    """
    target = Path(path)
    if not await asyncio.to_thread(target.is_dir):
        return JSONResponse({"git": False, "branch": None, "dirty": None, "changed": None})

    # off the loop (R-191): reads .git/HEAD from disk
    is_git, branch = (await asyncio.to_thread(_git_branch_from_head, str(target)))
    if not is_git:
        return JSONResponse({"git": False, "branch": None, "dirty": None, "changed": None})

    dirty = None
    changed = None
    try:
        result = await asyncio.to_thread(
            subprocess.run,
            ["git", "status", "--porcelain"],
            cwd=str(target), capture_output=True, text=True,
            timeout=_GIT_STATUS_TIMEOUT,
        )
        if result.returncode == 0:
            lines = [ln for ln in result.stdout.splitlines() if ln.strip()]
            changed = len(lines)
            dirty = changed > 0
        else:
            logger.debug("browse/git: git status rc=%s for %s", result.returncode, path)
    except subprocess.TimeoutExpired:
        logger.debug("browse/git: git status timed out for %s", path, exc_info=True)
    except (OSError, ValueError):
        logger.debug("browse/git: git status failed for %s", path, exc_info=True)

    return JSONResponse({"git": True, "branch": branch, "dirty": dirty, "changed": changed})


# ── Git Status ────────────────────────────────────────────


@app.get("/api/git/status")
async def git_status(path: str):
    """Get git branch and dirty state for a directory."""
    target = Path(path)
    if not await asyncio.to_thread(target.is_dir):
        return JSONResponse({"git": False})

    try:
        # OFF THE EVENT LOOP (R-191). `subprocess.run` blocks until git exits,
        # and on Windows `communicate` also spawns and joins reader threads —
        # all of it on the ONE thread that serves every request, every pane,
        # the phone and the tunnel. A py-spy profile of the live sidecar caught
        # this as the single largest non-idle frame on MainThread. The UI polls
        # it for every pane every 30 s. Same argv, same timeout, same
        # exceptions: `to_thread` re-raises exactly what the call raised.
        branch_result = await asyncio.to_thread(
            subprocess.run,
            ["git", "rev-parse", "--abbrev-ref", "HEAD"],
            cwd=str(target), capture_output=True, text=True, timeout=5,
        )
        if branch_result.returncode != 0:
            return JSONResponse({"git": False})

        branch = branch_result.stdout.strip()

        status_result = await asyncio.to_thread(
            subprocess.run,
            ["git", "status", "--porcelain"],
            cwd=str(target), capture_output=True, text=True, timeout=5,
        )
        lines = [line for line in status_result.stdout.strip().split("\n") if line.strip()]
        dirty = len(lines) > 0

        return JSONResponse({
            "git": True,
            "branch": branch,
            "dirty": dirty,
            "files_changed": len(lines),
        })
    except Exception:
        logger.debug("Git status failed for %s", path, exc_info=True)
        return JSONResponse({"git": False})


# ── Terminal Output Buffer ────────────────────────────────


@app.get("/api/terminals/{terminal_id}/output")
async def get_terminal_output(terminal_id: str, since: int = 0):
    """Return ANSI-stripped terminal output.

    Args:
        since: Return only lines at index >= since (0 = all lines).
               Use the returned total_lines value as the next since cursor.
    """
    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)
    all_lines = pty_manager.get_output_buffer(terminal_id)
    total = len(all_lines)
    sliced = all_lines[since:] if since > 0 else all_lines
    activity_state = session.tracker.state
    return JSONResponse({
        "terminal_id": terminal_id,
        "lines": sliced,
        "total_lines": total,
        "activity_state": activity_state,
        "context_percent": session.tracker.context_percent,
    })


# ── Background PTY Reader ─────────────────────────────────


async def _session_reader(terminal_id: str):
    """Drain PTY output for a session — feeds state tracker and queues data for WebSocket consumers.

    Runs as a background task for every session. Without this, sessions with no
    active WebSocket connection (e.g. detached/background terminals) have their
    PTY output buffer fill up, stalling or killing the underlying Claude process.
    """
    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return
    while session.alive:
        data = await pty_manager.read_pty(terminal_id)
        if data:
            session.tracker.feed(data)
            session.history.append(data)
            session.history_changed.set()
            # Studio Remote streams wait on their OWN events (one per socket) so
            # a phone neither shares nor consumes the desktop pane's wakeup.
            # Snapshot the set: a socket may unregister from its finally while
            # this loop runs.
            for listener in list(session.remote_listeners):
                listener.set()
            session.last_output_time = _time.monotonic()
            if session.tracker.effort:
                session.effort = session.tracker.effort
            if "\ufffd" in data:
                logger.debug(
                    "PTY replacement chars in terminal %s: %r",
                    terminal_id,
                    data[max(0, data.index("\ufffd") - 20): data.index("\ufffd") + 20],
                )
            try:
                session.output_queue.put_nowait(data)
            except asyncio.QueueFull:
                pass  # WebSocket consumer is slow — data is already in ring buffer
        else:
            if not session.alive:
                break
            await asyncio.sleep(0.01)


# ── Terminal Input ────────────────────────────────────────


@app.post("/api/terminals/{terminal_id}/input")
async def send_terminal_input(terminal_id: str, request: Request):
    """Send text input to a terminal's PTY."""
    body = await request.json()
    text = body.get("text", "")
    if not text:
        return JSONResponse({"error": "No text provided"}, status_code=400)
    if pty_manager.write_pty(terminal_id, text):
        return JSONResponse({"status": "sent"})
    return JSONResponse({"error": "Terminal not found or dead"}, status_code=404)


# ── Terminal Management (REST) ───────────────────────────


class _CreateTerminalRefused(Exception):
    """A create-terminal failure that already knows its HTTP shape.

    Carries the exact (status, payload) the local POST /api/terminals route used
    to build inline, so extracting the body into `_create_terminal_from_body`
    changed no response byte. Studio Remote calls the same helper, so the two
    paths cannot drift — a spend cap, a dead-on-spawn CLI or a missing binary
    behaves identically whether the caller is the desktop or a phone.
    """

    def __init__(self, status: int, payload: dict):
        super().__init__(payload.get("error", "create refused"))
        self.status = status
        self.payload = payload


async def _create_terminal_from_body(body: dict, parent_id: str | None = None,
                                     orch: dict | None = None) -> dict:
    """Spawn a session from a POST /api/terminals body. THE single spawn path.

    Raises ValueError for input pty_manager rejects (bad harness/provider combo)
    and _CreateTerminalRefused for everything that already has an HTTP shape.
    """
    name = body.get("name", "")
    workdir = body.get("workdir", str(Path.cwd()))
    model = body.get("model", "sonnet")
    provider = body.get("provider", "anthropic")
    # Which CLI to spawn ("claude-code" | "codex"). Validated in
    # pty_manager.create_terminal against _ALLOWED_HARNESSES, alongside
    # provider — the two together decide the command build.
    harness = body.get("harness", "claude-code")
    provider_model = body.get("providerModel", "")
    resume_id = body.get("resume_session_id", "")
    continue_last = body.get("continue", False)
    bypass_permissions = body.get("bypassPermissions", False)
    permission_mode = body.get("permissionMode", "default")
    effort = body.get("effort", "")
    fast = body.get("fast", False)
    cols = body.get("cols", 120)
    rows = body.get("rows", 30)

    # Spend guardrail (spend.enforce_on.new_sessions, default OFF). Cheap to
    # honour here: the check happens BEFORE the spawn, so nothing has to be torn
    # down, and it returns immediately without a DB read when the flag is off.
    # Note this bounds NEW sessions only — an already-running session's
    # interactive typing is never blocked.
    spend = await _spend_refusal("new_sessions")
    if spend is not None:
        raise _CreateTerminalRefused(
            409, {"error": _spend_error_text(spend), "spend": spend}
        )

    try:
        session = pty_manager.create_terminal(
            name=name,
            workdir=workdir,
            model=model,
            provider=provider,
            harness=harness,
            provider_model=provider_model,
            resume_session_id=resume_id,
            continue_last=continue_last,
            bypass_permissions=bypass_permissions,
            permission_mode=permission_mode,
            effort=effort,
            fast=fast,
            cols=cols,
            rows=rows,
            # NEVER read from the body: only agent_api, which has authenticated the
            # parent by its spawn token, may set lineage.
            parent_id=parent_id,
            # Same rule as lineage: validated by agent_api, never read from the body.
            orch=orch,
        )
        # Post-spawn health check: give Claude CLI time to initialize Node.js.
        # The 1.5s wait also ensures the fast-mode --settings file has been read
        # by the process before we clean it up below.
        await asyncio.sleep(1.5)
        if not session.pty.isalive():
            # Name the CLI the user actually asked for — telling a Codex user
            # to check their `claude` install sends them to fix the wrong thing.
            _cli_name = {"codex": "codex", "plexar-harness": "plexar-harness"}.get(
                getattr(session, "harness", ""), "claude")
            exit_code = getattr(session.pty, "exitstatus", "?")
            logger.error("Session %s died on spawn (exit: %s)", session.id, exit_code)
            pty_manager.kill_terminal(session.id)
            raise _CreateTerminalRefused(
                500,
                {"error": f"{_cli_name} process exited immediately after spawn. "
                          f"Ensure '{_cli_name}' CLI is installed and authenticated."},
            )

        # Clean up the fast-mode temp settings file now that the process has had
        # 1.5s to read it on startup.  Best-effort: failure is non-fatal.
        fast_settings_path = getattr(session, "_fast_settings_path", None)
        if fast_settings_path:
            try:
                os.unlink(fast_settings_path)
            except Exception:
                logger.debug("Fast mode: failed to remove temp settings file %s", fast_settings_path, exc_info=True)

        logger.info("Session %s alive after spawn", session.id)
        asyncio.create_task(_session_reader(session.id))
        return {
            "id": session.id,
            "name": session.name,
            "model": session.model,
            "provider": session.provider,
            "created_at": session.created_at,
        }
    except _CreateTerminalRefused:
        # Already shaped; must not be flattened into the catch-all below.
        raise
    except (ClaudeCliNotFound, CodexCliNotFound, PlexarHarnessCliNotFound) as e:
        # The resolver already probed every standard install location
        # and built an actionable message (install link + CLAUDE_CLI_PATH
        # escape hatch + what was searched) — surface it verbatim rather than
        # flattening it to "not found".
        logger.error("Harness CLI not found: %s", e)
        raise _CreateTerminalRefused(500, {"error": str(e)}) from e
    except FileNotFoundError as e:
        logger.error("Spawn failed — executable not found", exc_info=True)
        raise _CreateTerminalRefused(
            500, {"error": f"Could not start the session: {e}"}
        ) from e
    except ValueError:
        # Input pty_manager rejected (harness/provider combo). Propagated as
        # ValueError so Studio Remote can answer 400; the local route below
        # re-flattens it to the 500 it has always returned.
        raise
    except Exception as e:
        raise _CreateTerminalRefused(
            500, {"error": f"Failed to spawn terminal: {str(e)}"}
        ) from e


# Terminal ids spawned through Studio Remote (the phone). The desktop UI only
# renders sessions it POSTed itself or adopts from the /api/terminals poll, so a
# phone-created session needs a marker the poll can see: `origin: "remote"`.
# Kept here rather than on TerminalSession so the spawn path stays the one
# shared `_create_terminal_from_body`; ids of dead sessions are harmless.
_remote_origin_ids: set[str] = set()


async def _create_remote_terminal(body: dict) -> dict:
    """Studio Remote's create: the shared spawn path, then tag the id as phone-made."""
    result = await _create_terminal_from_body(body)
    _remote_origin_ids.add(result["id"])
    return {**result, "origin": "remote"}


def _tag_terminal_origins(terminals: list[dict]) -> list[dict]:
    for t in terminals:
        if t.get("id") in _remote_origin_ids:
            t["origin"] = "remote"
    return terminals


@app.post("/api/terminals")
async def create_terminal(request: Request):
    """Create a new interactive Claude CLI terminal session."""
    body = await request.json()
    try:
        return JSONResponse(await _create_terminal_from_body(body))
    except _CreateTerminalRefused as refused:
        return JSONResponse(refused.payload, status_code=refused.status)
    except ValueError as e:
        return JSONResponse(
            {"error": f"Failed to spawn terminal: {str(e)}"},
            status_code=500,
        )


@app.get("/api/terminals")
async def list_terminals():
    """List all active terminal sessions.

    Off-loop: _session_to_dict does os.listdir/getmtime per session via
    _get_jsonl_path, and this route is polled routinely. Safe to run in the
    threadpool alongside the state ticker's own tracker.tick() calls -- tick()
    only reassigns self.state from a deterministic read of self.buffer /
    last_output_time, both simple attribute ops that are atomic under the GIL,
    so two concurrent callers converge on the same value rather than
    corrupting anything.
    """
    terminals = await asyncio.to_thread(pty_manager.list_terminals)
    return JSONResponse({"terminals": _tag_terminal_origins(terminals),
                         "agent_approvals": agent_api.pending_approvals()})


@app.delete("/api/terminals/{terminal_id}")
async def delete_terminal(terminal_id: str):
    """Kill a terminal session."""
    if pty_manager.kill_terminal(terminal_id):
        return JSONResponse({"status": "killed", "id": terminal_id})
    return JSONResponse({"error": "Terminal not found"}, status_code=404)


# ── Per-Session CLI Actions ──────────────────────────────

# Best-effort cap on how long the Claude-side /rename sync waits for the
# target session to go typing-quiet + idle. This runs synchronously inside
# the PATCH request, so it must stay short — the Plexar Studio-side rename has
# already succeeded by this point regardless of the outcome.
_RENAME_SYNC_TIMEOUT = 5.0

# Slash commands the /command route is allowed to inject. Keeps this route
# from becoming an arbitrary-injection surface beyond the existing /input
# route — only a curated set of safe, well-understood commands are allowed.
_ALLOWED_COMMAND_PREFIXES = ("/compact", "/clear", "/rename", "/model", "/fast")

# How long POST /command waits (typing-quiet + idle) before giving up with a
# 409. Short because this is a synchronous user-triggered action — the caller
# is waiting on the HTTP response, unlike a long unattended wait.
_COMMAND_GATE_TIMEOUT = 5.0


async def _sync_claude_rename(terminal_id: str, name: str) -> bool:
    """Best-effort: inject ``/rename <name>`` into the live Claude Code session.

    Gated on typing-quiet + idle (capped at _RENAME_SYNC_TIMEOUT) via the same
    helper bridge_manager's V1 manual relay uses. Any failure — gate timeout,
    dead session, or PTY write failure — is swallowed and reported back as
    False. The caller (PATCH /api/terminals/{id}) has already committed the
    Plexar Studio-side rename by the time this runs, and that must NOT be rolled
    back just because the Claude Code sync didn't land.
    """
    try:
        idle = await _wait_for_idle_simple(terminal_id, timeout=_RENAME_SYNC_TIMEOUT)
        if not idle:
            return False
        return bool(await _paste_and_submit(terminal_id, f"/rename {name}"))
    except Exception:
        logger.warning("Claude rename sync failed for terminal %s", terminal_id, exc_info=True)
        return False


@app.patch("/api/terminals/{terminal_id}")
async def rename_terminal_route(terminal_id: str, request: Request):
    """Rename a Plexar Studio session, optionally syncing the name into Claude Code.

    Body: {"name": str, "sync_claude": bool=false}
    The Plexar Studio-side rename always happens first and always succeeds if the
    terminal exists and the name validates — sync_claude failure never rolls
    it back (see _sync_claude_rename).
    """
    body = await request.json()
    name = body.get("name", "")
    sync_claude = bool(body.get("sync_claude", False))

    if not isinstance(name, str) or not name.strip():
        return JSONResponse({"error": "name is required"}, status_code=400)
    name = name.strip()
    if len(name) > 100:
        return JSONResponse({"error": "name must be 100 characters or fewer"}, status_code=400)

    session = pty_manager.rename_terminal(terminal_id, name)
    if session is None:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    claude_synced = False
    if sync_claude:
        claude_synced = await _sync_claude_rename(terminal_id, name)

    return JSONResponse({
        "ok": True,
        "terminal": pty_manager._session_to_dict(session),
        "sync_requested": sync_claude,
        "claude_synced": claude_synced,
    })


@app.post("/api/terminals/{terminal_id}/interrupt")
async def interrupt_terminal(terminal_id: str):
    """Immediately send ESC to interrupt a busy generation — no idle/typing gating.

    Deliberately bypasses _wait_for_idle_simple: the whole point of an
    interrupt is to reach a session that is currently busy.
    """
    session = pty_manager.get_terminal(terminal_id)
    if session is None or not session.alive:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    ok = await pty_manager.write_pty_async(terminal_id, "\x1b")
    if not ok:
        return JSONResponse({"error": "Failed to send interrupt"}, status_code=500)
    return JSONResponse({"ok": True})


@app.post("/api/terminals/{terminal_id}/command")
async def send_terminal_command(terminal_id: str, request: Request):
    """Inject an allowlisted slash command as if typed, gated on typing-quiet + idle.

    Body: {"command": str} — must start with "/", be a single line, and
    start with one of _ALLOWED_COMMAND_PREFIXES.
    """
    body = await request.json()
    command = body.get("command", "")

    if not isinstance(command, str) or not command.startswith("/"):
        return JSONResponse({"error": "command must start with '/'"}, status_code=400)
    if "\n" in command or "\r" in command:
        return JSONResponse({"error": "command must be a single line"}, status_code=400)
    if len(command) > 500:
        return JSONResponse({"error": "command must be 500 characters or fewer"}, status_code=400)
    if not command.startswith(_ALLOWED_COMMAND_PREFIXES):
        return JSONResponse(
            {"error": f"command must start with one of: {', '.join(_ALLOWED_COMMAND_PREFIXES)}"},
            status_code=400,
        )

    session = pty_manager.get_terminal(terminal_id)
    if session is None or not session.alive:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    idle = await _wait_for_idle_simple(terminal_id, timeout=_COMMAND_GATE_TIMEOUT)
    if not idle:
        return JSONResponse({"ok": False, "error": "Session is busy"}, status_code=409)

    ok = await _paste_and_submit(terminal_id, command)
    if not ok:
        return JSONResponse({"ok": False, "error": "PTY write failed"}, status_code=500)
    return JSONResponse({"ok": True})


def _gpu_percent_blocking() -> float | None:
    """GPU utilisation from nvidia-smi, or None. BLOCKING: call via to_thread."""
    try:
        result = subprocess.run(
            ["nvidia-smi", "--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"],
            capture_output=True, timeout=2.0,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        first_line = result.stdout.decode("utf-8", errors="replace").strip().splitlines()[0]
        return round(float(first_line), 1)
    except (ValueError, IndexError):
        logger.debug("GPU query returned unparseable output", exc_info=True)
    except (FileNotFoundError, OSError):
        logger.debug("nvidia-smi not available", exc_info=True)
    except subprocess.TimeoutExpired:
        logger.debug("GPU query timed out", exc_info=True)
    except Exception:
        logger.debug("GPU query failed", exc_info=True)
    return None


@app.get("/api/system")
async def system_stats():
    """Return system resource usage: CPU, RAM, and GPU (if available).

    GPU utilization is fetched via nvidia-smi. If nvidia-smi is unavailable
    or times out, gpu_percent is null — this never causes the endpoint to fail.
    All float values are rounded to 1 decimal place.
    """
    import psutil

    # OFF THE EVENT LOOP (R-191). `cpu_percent(interval=0.1)` SLEEPS for its
    # interval — it was a guaranteed 100 ms stall of the whole server, and the
    # UI polls this route every 5 s. The sample itself is unchanged; only the
    # thread doing the waiting moved.
    cpu_raw, vm = await asyncio.to_thread(
        lambda: (psutil.cpu_percent(interval=0.1), psutil.virtual_memory())
    )
    cpu = round(cpu_raw, 1)
    ram_percent = round(vm.percent, 1)
    ram_used_gb = round(vm.used / (1024 ** 3), 1)
    ram_total_gb = round(vm.total / (1024 ** 3), 1)

    # OFF THE EVENT LOOP (2026-11-25). `asyncio.create_subprocess_exec` looks
    # asynchronous but on Windows it calls `subprocess.Popen` on the loop thread,
    # and `CreateProcess` waits on the disk the executable lives on. Measured on
    # the live sidecar: this spawn was the largest blocking frame on MainThread,
    # and a 3.1 s pause of drive C: stalled every pane with it. The UI polls this
    # route every 5 s.
    gpu_percent = await asyncio.to_thread(_gpu_percent_blocking)

    return JSONResponse({
        "cpu_percent": cpu,
        "ram_percent": ram_percent,
        "ram_used_gb": ram_used_gb,
        "ram_total_gb": ram_total_gb,
        "gpu_percent": gpu_percent,
    })


def _detect_pty_backend_name() -> str | None:
    """Report which PtyProcess implementation pty_backend.get_backend()
    actually selects on this host, without instantiating it.

    Mirrors the selection logic in pty_backend.get_backend() rather than
    calling it directly, since get_backend() imports (and on Windows dev
    mode, requires) the winpty package as a side effect — we only want to
    know which name it would pick. Returns None if undetermined rather
    than guessing.
    """
    try:
        if sys.platform in ("linux", "darwin"):
            return "unix"
        if sys.platform == "win32":
            return "conpty" if getattr(sys, "_MEIPASS", None) else "winpty"
    except Exception:
        logger.debug("PTY backend detection failed", exc_info=True)
    return None


def _detect_windows_build_number() -> int | None:
    """Return the Windows build number (e.g. 19045) or None off-Windows /
    on failure. Never raises. Uses sys.getwindowsversion() only — no
    shelling out to ver/wmic.
    """
    if sys.platform != "win32":
        return None
    try:
        return sys.getwindowsversion().build
    except Exception:
        logger.debug("Windows build number detection failed", exc_info=True)
        return None


# Computed once at import time — these are OS/process facts that cannot
# change for the lifetime of the process, so there is no need to recompute
# per-request.
_PLATFORM_INFO = {
    "platform": sys.platform,
    "pty_backend": _detect_pty_backend_name(),
    "build_number": _detect_windows_build_number(),
}


@app.get("/api/platform")
async def get_platform():
    """Expose OS/PTY-backend facts the frontend needs to correctly configure
    xterm.js's windowsPty option (backend + buildNumber). Without this,
    xterm re-reflows lines ConPTY has already reflowed, producing
    duplicated/stale row fragments (e.g. a duplicated final markdown-table
    row). Contains no sensitive data — no paths, no software versions
    beyond the OS build. No auth required.
    """
    return JSONResponse(_PLATFORM_INFO)


@app.post("/api/terminals/{terminal_id}/resize")
async def resize_terminal(terminal_id: str, request: Request):
    """Resize a terminal's PTY."""
    body = await request.json()
    cols = body.get("cols", 120)
    rows = body.get("rows", 30)
    if pty_manager.resize_terminal(terminal_id, cols, rows):
        return JSONResponse({"status": "resized", "cols": cols, "rows": rows})
    return JSONResponse({"error": "Terminal not found or dead"}, status_code=404)


# ── WebSocket Terminal Bridge ────────────────────────────


@app.websocket("/ws/terminal/{terminal_id}")
async def websocket_terminal(websocket: WebSocket, terminal_id: str):
    """Bridge xterm.js <-> PTY via WebSocket."""
    # BEFORE accept(), and before the terminal lookup. A WebSocket handshake is not
    # subject to CORS at all, so this route is the one a foreign page can reach
    # directly: it can read output, write input, and — via active_consumer's
    # "latest connection wins" below — supersede the real pane on a terminal the
    # user is already working in. Completing the upgrade and closing afterwards
    # would also hand out a free oracle: 101-then-4004 for a miss versus
    # 101-and-silence for a hit is enough to enumerate terminal ids.
    reason = origin_guard.check_websocket(
        websocket.headers.get("host", ""),
        websocket.headers.get("origin"),
    )
    if reason:
        logger.warning("Refused WS /ws/terminal/%s — %s", terminal_id, reason)
        # MEASURED, and not what an earlier version of this comment claimed: a
        # close() BEFORE accept() is turned by Starlette into an HTTP 403 on the
        # handshake itself — the upgrade never completes, and the 4403 code and
        # reason below are discarded rather than delivered. That is the stronger
        # outcome (a refused origin never gets a live socket at all, not even
        # briefly), so it is kept deliberately.
        #
        # The cost, stated because it is a real one: the browser reports a failed
        # handshake as onerror + onclose(1006), so the client CANNOT distinguish
        # "origin refused" from "server down" and never sees "reload the app".
        # A stale bundle therefore retries and gives up rather than telling the
        # user to reload. Fixing that is a frontend change (probe /api/version on
        # 1006 and surface the 403), and it is NOT done here.
        await websocket.close(code=4403, reason="Origin not allowed — reload the app")
        return

    session = pty_manager.get_terminal(terminal_id)
    await websocket.accept()

    if not session:
        await websocket.close(code=4004, reason="Terminal not found")
        return

    # Re-derive liveness from the process before forwarding. If a transient I/O
    # error previously flagged this session dead while claude.exe kept running,
    # the forwarder below would exit instantly and re-send "[Session ended]" on
    # every reconnect — a pane that could never recover. See resync_alive.
    pty_manager.resync_alive(terminal_id)

    # Bump the generation counter and capture this connection's generation value.
    # If another WS connects to the same terminal later it will bump again, making
    # this forwarder's my_generation stale — the check in pty_to_ws() will stop it.
    # Safe without a lock: all WS handlers run on the single asyncio event loop.
    session.active_consumer += 1
    my_generation = session.active_consumer

    async def replay_to_ws():
        # Delivery is EVENT-DRIVEN, not polled. The previous 25 ms cadence ran per
        # WebSocket, so four or five panes with multi-MB retained buffers kept the
        # single event loop permanently busy re-snapshotting history that had not
        # changed — the stall that made PTY reads appear to time out across every
        # session in the same second.
        from terminal_history import coalesce_chunks

        raw_after = websocket.query_params.get("after")
        try:
            cursor = int(raw_after) if raw_after is not None else None
            if cursor is not None and cursor < 0:
                cursor = None
        except ValueError:
            cursor = None
        initial = True
        # The PTY dims this socket last knew. Starts as the session's own dims,
        # so connecting sends no resize frame; a later change (this page's own
        # resize, a phone, a peer Studio) sends one, so every xterm showing this
        # PTY takes the PTY's size. resize_terminal sets history_changed on a
        # change, so the wake needs no output.
        last_dims = (session.cols, session.rows)
        while session.active_consumer == my_generation:
            # Cleared BEFORE the read: an append that races the sends below re-sets
            # the event and is picked up on the next iteration. Clearing afterwards
            # would swallow that wakeup and stall the pane until the next tick.
            session.history_changed.clear()
            snapshot = session.history.snapshot(cursor)
            try:
                if initial or snapshot["reset"]:
                    await websocket.send_json({"type": "replay_start", "reset": snapshot["reset"],
                                               "truncated": snapshot["truncated"]})
                # One frame per 64 KB rather than one per PTY read: the client treats an
                # output frame's seq as "accepted through seq", so a batch carrying its
                # LAST seq is already correct there. See utils/terminalReplay.js.
                for seq, data in coalesce_chunks(snapshot["chunks"], 64 * 1024):
                    if session.active_consumer != my_generation:
                        return
                    await websocket.send_json({"type": "output", "seq": seq, "data": data})
                cursor = snapshot["sequence"]
                if initial or snapshot["reset"]:
                    await websocket.send_json({"type": "replay_end", "seq": cursor})
                # Only between bursts, never inside replay_start..replay_end, and
                # at most once per actual change (same shape as the remote stream).
                current_dims = (session.cols, session.rows)
                if current_dims != last_dims and session.active_consumer == my_generation:
                    last_dims = current_dims
                    await websocket.send_json({"type": "resize", "cols": current_dims[0],
                                               "rows": current_dims[1]})
            except _WS_SEND_CLOSED_EXC:
                # The peer is already gone (browser closed the tab, reload,
                # etc.) -- end this task quietly rather than let uvicorn log
                # "Exception in ASGI application" for a ConnectionClosed we
                # cannot do anything about. Same posture as pty_to_ws's
                # except clause below.
                logger.debug("replay_to_ws send failed for terminal %s (peer gone)", terminal_id)
                return
            initial = False
            if not session.alive:
                try:
                    await websocket.send_text("\r\n\x1b[33m[Session ended]\x1b[0m\r\n")
                except _WS_SEND_CLOSED_EXC:
                    logger.debug("Failed to send [Session ended] banner for terminal %s (peer gone)", terminal_id)
                return
            # The timeout is ONLY a liveness re-check for the branch above; new
            # output arrives via the event, never by waiting this out.
            try:
                await asyncio.wait_for(session.history_changed.wait(), timeout=0.5)
            except asyncio.TimeoutError:
                pass

    async def pty_to_ws():
        """Forward PTY output to WebSocket (reads from session queue; background reader drains PTY).

        Only the forwarder whose my_generation matches session.active_consumer is the active
        consumer. If a newer WS connects, active_consumer is bumped and this forwarder stops
        draining — "latest connection wins" — preventing split-stream corruption.
        """
        while session.alive and session.active_consumer == my_generation:
            try:
                try:
                    data = await asyncio.wait_for(session.output_queue.get(), timeout=0.5)
                except asyncio.TimeoutError:
                    continue
                # Re-check generation after get() returns — another WS may have connected
                # in the brief window between the get() call and now. If superseded, do NOT
                # send: put the item back so the new consumer receives it intact.
                if session.active_consumer != my_generation:
                    try:
                        session.output_queue.put_nowait(data)
                    except asyncio.QueueFull:
                        pass  # Queue full: one item lost is acceptable on supersession
                    logger.debug(
                        "PTY->WS forwarder for terminal %s superseded (gen %d → %d); stopping.",
                        terminal_id, my_generation, session.active_consumer,
                    )
                    break
                await websocket.send_text(data)
                await asyncio.sleep(0)
            except _WS_SEND_CLOSED_EXC:
                break
            except Exception as e:
                logger.debug("PTY->WS forward error: %s", e)
                await asyncio.sleep(0.05)

        # Only send the drain + "[Session ended]" banner when the session actually died.
        # A superseded forwarder (session still alive, just displaced) must NOT send the
        # banner — that would falsely signal session death to an active popout window.
        if not session.alive:
            # Drain any buffered data before the "Session ended" banner
            while not session.output_queue.empty():
                try:
                    data = session.output_queue.get_nowait()
                    await websocket.send_text(data)
                except Exception:
                    break

            try:
                await websocket.send_text("\r\n\x1b[33m[Session ended]\x1b[0m\r\n")
            except Exception:
                logger.debug("Failed to send [Session ended] banner for terminal %s", terminal_id, exc_info=True)

    async def heartbeat():
        """Send periodic ping to keep the connection alive."""
        while True:
            await asyncio.sleep(30)
            try:
                await websocket.send_text('{"type":"ping"}')
            except Exception:
                break

    reader_task = asyncio.create_task(replay_to_ws() if websocket.query_params.get("replay") == "1" else pty_to_ws())
    heartbeat_task = asyncio.create_task(heartbeat())

    try:
        while True:
            msg = await websocket.receive()

            if msg.get("type") == "websocket.disconnect":
                break

            text = msg.get("text")
            if text:
                if text.startswith("{"):
                    try:
                        ctrl = json.loads(text)
                        if ctrl.get("type") == "resize":
                            resized = pty_manager.resize_terminal(
                                terminal_id,
                                ctrl.get("cols", 120),
                                ctrl.get("rows", 30),
                            )
                            if not resized:
                                # Contract: on a failed resize the client has
                                # already optimistically cached the requested
                                # dims, so PTY size and xterm size would
                                # silently diverge forever. Tell the client
                                # to drop its cached dims and retry on the
                                # next resize event. Non-fatal — do not
                                # close the socket.
                                logger.debug(
                                    "Resize failed for terminal %s (cols=%s rows=%s)",
                                    terminal_id, ctrl.get("cols"), ctrl.get("rows"),
                                )
                                try:
                                    await websocket.send_text('{"type":"resize_failed"}')
                                except Exception:
                                    logger.debug(
                                        "Failed to send resize_failed notice for terminal %s",
                                        terminal_id, exc_info=True,
                                    )
                            else:
                                # Wake any Studio Remote streams (one Event
                                # per phone in session.remote_listeners, same
                                # pattern _session_reader uses) so a phone
                                # picks up the new PTY dims without polling.
                                # The desktop owns the PTY size; this never
                                # resizes anything, only notifies.
                                for listener in list(session.remote_listeners):
                                    listener.set()
                            continue
                        if ctrl.get("type") == "pong":
                            continue
                    except json.JSONDecodeError:
                        logger.debug("Malformed WS control message for terminal %s: %r", terminal_id, text)
                session = pty_manager.get_terminal(terminal_id)
                if session is not None:
                    session.last_user_input_time = _time.monotonic()
                await pty_manager.write_pty_async(terminal_id, text)

            data = msg.get("bytes")
            if data:
                session = pty_manager.get_terminal(terminal_id)
                if session is not None:
                    session.last_user_input_time = _time.monotonic()
                await pty_manager.write_pty_async(terminal_id, data.decode("utf-8", errors="replace"))

    except WebSocketDisconnect:
        logger.debug("WS client disconnected for terminal %s", terminal_id)
    except Exception:
        logger.warning("WS handler error for terminal %s", terminal_id, exc_info=True)
    finally:
        reader_task.cancel()
        heartbeat_task.cancel()
        try:
            await reader_task
        except asyncio.CancelledError:
            pass
        try:
            await heartbeat_task
        except asyncio.CancelledError:
            pass


# ── Bridge / Peer Coordination ────────────────────────────


def _subagents_snapshot() -> dict:
    """{terminal_id: [rows]} for every live Claude Code session. Runs in a thread: it
    lists dirs and reads transcript tails (see subagent_watch)."""
    out = {}
    for tid, session in list(pty_manager.sessions.items()):
        if not session.alive or session.harness != "claude-code":
            continue
        rows = subagent_watch.list_subagents(pty_manager._get_jsonl_path(session))
        if rows:
            out[tid] = rows
    return out


@app.get("/api/subagents")
async def list_subagents_route():
    """Claude Code's in-process Agent-tool subagents per session, READ-ONLY (the sidebar
    nests them under their session). Always 200; an unreadable dir is simply absent."""
    return JSONResponse({"subagents": await asyncio.to_thread(_subagents_snapshot)})


async def _subagent_report(terminal_id: str, agent_id: str, require_known: bool = False) -> dict | None:
    """{"id", "text"} for one subagent, or None for an unknown terminal. Shared by the
    desktop route and Remote v1. `require_known` also answers None for an agent id
    that is not alphanumeric (the traversal guard latest_text applies) or whose
    transcript does not exist; the desktop route keeps its 200-with-null."""
    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return None
    path = await asyncio.to_thread(pty_manager._get_jsonl_path, session)
    if require_known:
        if not isinstance(agent_id, str) or not agent_id.isalnum():
            return None
        directory = await asyncio.to_thread(subagent_watch.subagents_dir, path)
        if not directory or not await asyncio.to_thread(
                os.path.isfile, os.path.join(directory, f"agent-{agent_id}.jsonl")):
            return None
    text = await asyncio.to_thread(subagent_watch.latest_text, path, agent_id)
    return {"id": agent_id, "text": text}


@app.get("/api/terminals/{terminal_id}/subagents/{agent_id}")
async def subagent_report(terminal_id: str, agent_id: str):
    """One subagent's latest text (its report once done). Read-only."""
    body = await _subagent_report(terminal_id, agent_id)
    if body is None:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)
    return JSONResponse(body)


@app.get("/api/terminals/{terminal_id}/latest-assistant")
async def get_latest_assistant(terminal_id: str):
    """Return the text content of the most recent assistant turn from this session's JSONL."""
    from jsonl_watcher import read_all_messages

    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    jsonl_path = pty_manager._get_jsonl_path(session)
    if not jsonl_path:
        return JSONResponse({"text": None, "reason": "no JSONL yet"})

    messages = read_all_messages(jsonl_path)
    for entry in reversed(messages):
        if entry.get("type") != "assistant":
            continue
        text_parts = [
            b.get("text", "")
            for b in entry.get("content", [])
            if isinstance(b, dict) and b.get("type") == "text"
        ]
        joined = "\n".join(p for p in text_parts if p).strip()
        if joined:
            return JSONResponse({
                "text": joined,
                "message_id": entry.get("id"),
                "timestamp": entry.get("timestamp"),
            })
    return JSONResponse({"text": None, "reason": "no assistant message found"})


def _get_workflows_blocking(session) -> dict:
    """Blocking body of get_workflows -- moved off the loop, see N04.

    jsonl_watcher.workflow_calls() and _get_jsonl_path() both do real disk I/O
    (stat/listdir/read), and this route is polled every 3 s per open pane.
    """
    from jsonl_watcher import workflow_calls

    jsonl_path = pty_manager._get_jsonl_path(session)
    if not jsonl_path:
        return {"workflows": []}

    workflows = workflow_calls(jsonl_path)
    # Most recent first
    workflows.sort(key=lambda w: w.get("started_at") or "", reverse=True)
    # Cap to 20 most recent — keeps the response small for polling
    return {"workflows": workflows[:20]}


@app.get("/api/terminals/{terminal_id}/workflows")
async def get_workflows(terminal_id: str):
    """Return recent Workflow tool invocations from this session's JSONL.

    For each `tool_use` whose name is "Workflow", pairs it with its matching
    `tool_result` (if present) and reports `status` as "in_progress" or "completed".
    Used by the per-pane WorkflowsPanel in the frontend.

    The transcript is read INCREMENTALLY (`jsonl_watcher.workflow_calls`, R-193):
    this route is polled every 3 s for every open pane, and re-parsing whole
    transcripts on each poll was a fifth of the sidecar's CPU with six sessions.
    The read itself now runs off the event loop -- see _get_workflows_blocking.
    """
    session = pty_manager.get_terminal(terminal_id)
    if session is None:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)
    return await asyncio.to_thread(_get_workflows_blocking, session)


def _get_terminal_usage_blocking(terminal_id: str, session) -> dict:
    """Blocking body of get_terminal_usage -- moved off the loop, see N04."""
    if session.harness == "codex":
        return pty_manager.refresh_codex_usage(session, usage_tracker)
    summary = usage_tracker.session_summary(terminal_id)
    summary["effort"] = session.effort or None
    return summary


@app.get("/api/terminals/{terminal_id}/usage")
async def get_terminal_usage(terminal_id: str):
    """Return persistent token/cost usage for a session, merged with its live effort level.

    Usage totals come from the SQLite-backed usage_tracker (survives JSONL
    deletion); effort is read from the live in-memory session (parsed from
    PTY output — see SessionStateTracker._EFFORT_RE). usage_tracker hits
    SQLite, so the read runs off the event loop -- see N04.
    """
    session = pty_manager.get_terminal(terminal_id)
    if session is None:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)
    return await asyncio.to_thread(_get_terminal_usage_blocking, terminal_id, session)


@app.get("/api/usage/daily")
async def get_daily_usage(day: str | None = None):
    """Return the daily cost/token rollup, optionally for a specific ``day`` (YYYY-MM-DD).

    usage_tracker.daily_summary hits SQLite; run off the event loop (N04).
    """
    return await asyncio.to_thread(usage_tracker.daily_summary, day)


def _get_codex_transcript_blocking(before: int | None, limit: int, session, detail: str = "messages") -> dict:
    """Blocking body of get_codex_transcript -- moved off the loop, see N04."""
    from codex_transcript import transcript_page

    pty_manager.refresh_codex_usage(session, usage_tracker)
    # A native /new or /resume can rebind this pane while its recording is read.
    # Capture identity and path together; never label old messages with a new ID.
    with session.codex_usage_lock:
        rollout_path = session.codex_rollout_path
        session_id = session.codex_session_id
        binding_status = session.codex_usage.get("binding_status")
    if not rollout_path:
        return {"messages": [], "before": None, "has_more": False, "available": False}
    return {**transcript_page(rollout_path, max(0, before) if before is not None else None, limit, detail),
            "session_id": session_id, "binding_status": binding_status}


@app.get("/api/terminals/{terminal_id}/transcript")
async def get_codex_transcript(terminal_id: str, before: int | None = None, limit: int = 50, detail: str = "messages"):
    """Read only the native transcript already bound to this terminal's process.

    transcript_page() reads the rollout file from disk; run off the event
    loop (N04). ``detail=full`` adds Codex's tool calls and their output; the
    default stays messages-only because the phone's chat view reads this route.
    """
    if detail not in ("messages", "full"):
        return JSONResponse({"error": "detail must be messages or full"}, status_code=400)
    session = pty_manager.get_terminal(terminal_id)
    if session is None or session.harness != "codex":
        return JSONResponse({"error": "Codex terminal not found"}, status_code=404)
    return await asyncio.to_thread(_get_codex_transcript_blocking, before, limit, session, detail)


# ── Spend guardrails ─────────────────────────────────────
#
# spend_guard owns every decision; these are only the enforcement points.
# Interactive typing is NEVER blocked — out of scope by design.


async def _spend_refusal(scope: str):
    """The spend_guard payload if *scope* must be refused, else None.

    Async gotcha: the guard does synchronous sqlite reads (usage + pricing DBs),
    so it runs in a worker thread rather than on the event loop that also serves
    every terminal WebSocket. Both stores are opened check_same_thread=False and
    serialise their own statements, so the hop is safe.
    """
    return await asyncio.to_thread(spend_guard.check_start, scope)


def _spend_error_text(spend: dict) -> str:
    """A one-line human reason for a spend refusal, taken from the payload."""
    reasons = spend.get("reasons") or []
    if reasons:
        return "Spend cap reached: " + "; ".join(str(r) for r in reasons)
    return "Spend cap reached"


@app.get("/api/spend/status")
async def get_spend_status():
    """Current spend posture: window, per-class spend vs cap, and whether
    Plexar Studio is blocking.

    ALWAYS 200. This is a status read the Settings page renders inline; failing
    it would blank the panel and teach the user to ignore it. spend_guard.evaluate
    never raises and reports its own gaps via ``caveats``.
    """
    return JSONResponse(await asyncio.to_thread(spend_guard.evaluate))


@app.get("/api/anthropic/usage")
async def get_anthropic_usage(refresh: bool = False):
    """Real subscription utilization — the 5-hour / weekly bars from `/status`.

    ALWAYS 200, like /api/spend/status: this feeds an inline panel, and an HTTP
    error would blank it. ``available: false`` plus a ``reason`` is how the
    unavailable cases are reported, so the UI can say *why* (expired login vs.
    no subscription vs. offline) instead of showing an empty bar.

    The OAuth token stays server-side — only derived percentages and reset
    timestamps cross to the browser.
    """
    return JSONResponse(await anthropic_usage.fetch_usage(force=refresh))


def _framework_base_url() -> str:
    """Read `framework.url` fresh from settings on every call (not cached at
    import) -- a freshly-saved Settings value must take effect immediately."""
    try:
        return (settings_store.read_settings().get("framework", {}).get("url")
                or "http://127.0.0.1:8430")
    except Exception:
        logger.warning("Could not read the stored framework URL", exc_info=True)
        return "http://127.0.0.1:8430"


@app.get("/api/framework/summary")
async def get_framework_summary():
    """Merged Plexar-Framework summary for the TASKS rail badge and deep link.

    ALWAYS 200: the framework sends no CORS headers, so Studio's frontend
    cannot read its response directly and this route reads it server-side
    instead (HANDOFF-studio-framework-pilot.md §3.3). Read-only -- never
    calls a framework write route. Any failure reports `{"up": False,
    "base": ..., "reason": ...}` rather than a 5xx.
    """
    base = await asyncio.to_thread(_framework_base_url)
    return JSONResponse(await asyncio.to_thread(framework_client.fetch_summary, base))


@app.get("/api/framework/events")
async def get_framework_events(since: str | None = None):
    """Paginated Plexar-Framework task-state events, for the "task finished"
    toast poll (HANDOFF-studio-framework-pilot.md §6). ALWAYS 200; read-only.
    """
    base = await asyncio.to_thread(_framework_base_url)
    return JSONResponse(await asyncio.to_thread(framework_client.fetch_events, base, since))


@app.get("/api/framework/orch-runs")
async def get_framework_orch_runs():
    """Open orchestration runs, for the Orchestrators list and the run dock.

    ALWAYS 200 and read-only, like its siblings; a framework without the orch
    surface answers `{"up": False, "reason": "http 404"}`.
    """
    base = await asyncio.to_thread(_framework_base_url)
    return JSONResponse(await asyncio.to_thread(framework_client.fetch_orch_runs, base))


_FRAMEWORK_NAMES_INTERVAL = 15.0
# Re-send an unchanged list this often, so a framework restarted with an empty
# directory gets its names back without waiting for someone to rename a pane.
_FRAMEWORK_NAMES_RESEND = 300.0


def _framework_session_rows() -> list[dict]:
    """id, name, cwd and parent of every live session. No paths beyond cwd, no cost."""
    return [{"id": s.id, "name": s.name or "", "cwd": s.working_dir or "",
             "parent_id": getattr(s, "parent_id", None)}
            for s in list(pty_manager.sessions.values())]


async def _framework_names_loop() -> None:
    """Publish the session directory when it changed, or every few minutes."""
    last_sent: list[dict] | None = None
    last_ok = 0.0
    while True:
        try:
            await asyncio.sleep(_FRAMEWORK_NAMES_INTERVAL)
            rows = framework_client.session_directory(_framework_session_rows())
            now = _time.monotonic()
            if rows == last_sent and now - last_ok < _FRAMEWORK_NAMES_RESEND:
                continue
            if not rows and last_sent is None:
                continue  # nothing to say yet
            base = await asyncio.to_thread(_framework_base_url)
            result = await asyncio.to_thread(framework_client.put_session_names, base, rows)
            if result.get("up"):
                last_sent, last_ok = rows, now
        except asyncio.CancelledError:
            break
        except Exception:
            logger.debug("Framework session directory publish skipped", exc_info=True)


@app.get("/api/framework/orch-events")
async def get_framework_orch_events(since: int | None = None):
    """The framework's orch run feed (refusals, gate results, halts), for toasts.

    ALWAYS 200; read-only. No `since` seeds: the reply carries no events and the
    cursor to poll from, so history is never toasted. A framework that predates
    the feed answers `up: false`, which the page treats as silence.
    """
    base = await asyncio.to_thread(_framework_base_url)
    if since is not None and since < 0:
        since = 0
    return JSONResponse(await asyncio.to_thread(framework_client.fetch_orch_events, base, since))


# ── Plexar Harness: key, status and the model catalog ──────────────────────
#
# `plexar-harness` sessions are PTY terminals (POST /api/terminals, like codex);
# these routes only carry the key, status and the model/effort catalog the
# TopBar pills read. The key lives in config.json and is NEVER returned.

async def _json_body(request: Request) -> dict | None:
    try:
        body = await request.json()
    except (json.JSONDecodeError, ValueError):
        return None
    return body if isinstance(body, dict) else None


@app.get("/api/harness/status")
async def harness_status():
    return JSONResponse(await harness_manager.status())


@app.get("/api/harness/models")
async def harness_models():
    # Lazy, at most one at a time, only when the cache is empty or >24 h old:
    # a short-lived ACP probe refreshes it (nothing else does now that sessions
    # are PTYs). Never at startup -- only when this route is asked. Both calls
    # block (process spawn, disk), so neither runs on the event loop.
    await asyncio.to_thread(harness_manager_module.probe_models_if_stale)
    return JSONResponse(await asyncio.to_thread(harness_manager_module.list_models))


@app.put("/api/harness/key")
async def harness_set_key(request: Request):
    body = await _json_body(request)
    key = (body or {}).get("key")
    if not isinstance(key, str) or not key.strip() or any(ch.isspace() for ch in key.strip()):
        return JSONResponse({"error": "key must be a non-empty string without whitespace"}, status_code=400)
    await asyncio.to_thread(harness_manager_module.set_key, key.strip())
    logger.info("Plexar Harness key saved")
    return JSONResponse({"key_set": True})


@app.delete("/api/harness/key")
async def harness_clear_key():
    await asyncio.to_thread(harness_manager_module.clear_key)
    logger.info("Plexar Harness key cleared")
    # Clearing the saved key can still leave one in the environment; report the truth.
    source = await asyncio.to_thread(harness_manager_module.key_source)
    return JSONResponse({"key_set": source is not None, "key_source": source})


@app.post("/api/bridge/manual")
async def bridge_manual(request: Request):
    """One-shot relay: inject a message from one session's latest output into another session."""
    body = await request.json()
    from_id = body.get("from_terminal_id", "")
    to_id = body.get("to_terminal_id", "")
    message = body.get("message", "")
    prefix = body.get("prefix")  # optional attribution prefix, may be None
    if not from_id or not to_id or not message:
        return JSONResponse(
            {"ok": False, "error": "from_terminal_id, to_terminal_id, message required"},
            status_code=400,
        )
    if from_id == to_id:
        return JSONResponse(
            {"ok": False, "error": "Cannot bridge a session to itself"},
            status_code=400,
        )
    # Guard: refuse if either session is already enrolled in a live mailbox
    # bridge, whose conversation a manual relay would cut across.
    busy_ids = _bridge_busy_ids()
    if from_id in busy_ids or to_id in busy_ids:
        return JSONResponse(
            {"ok": False, "error": "One or both sessions already in an active bridge"},
            status_code=409,
        )
    result = await bridge_manager.start_manual(from_id, to_id, message, prefix)
    status = 200 if result.get("ok") else 400
    return JSONResponse(result, status_code=status)


# ── Mailbox bridge (V4) ──────────────────────────────────
#
# The self-driving protocol: sessions watch a shared file with their own
# Monitor tool and POST here to speak. See mailbox_bridge.py for why this
# replaced the V2/V3 relay loops (now removed).


def _bridge_busy_ids() -> set[str]:
    """Terminal IDs enrolled in a live mailbox bridge.

    Every start route consults this. A session watching two mailboxes makes its
    replies ambiguous about which conversation they belong to.
    """
    return set(mailbox_manager.member_ids())


@app.post("/api/bridge/mailbox")
async def mailbox_start(request: Request):
    """Start a mailbox bridge: one lead plus N workers on a shared file."""
    body = await request.json()
    lead_id = body.get("lead_id", "")
    worker_ids = body.get("worker_ids", [])
    topic = body.get("topic", "") or body.get("kickoff_prompt", "")
    try:
        max_rounds = int(body.get("max_rounds", 12))
    except (TypeError, ValueError):
        return JSONResponse(
            {"ok": False, "error": "max_rounds must be an integer"}, status_code=400
        )

    if not lead_id or not worker_ids or not topic:
        return JSONResponse(
            {"ok": False, "error": "lead_id, worker_ids, topic required"},
            status_code=400,
        )
    if not isinstance(worker_ids, list) or not all(isinstance(w, str) for w in worker_ids):
        return JSONResponse(
            {"ok": False, "error": "worker_ids must be a list of strings"},
            status_code=400,
        )
    if len(worker_ids) > 7:  # lead + 7 workers = 8, matches MAX_SESSIONS default
        return JSONResponse(
            {"ok": False, "error": "Maximum 7 workers per bridge"}, status_code=400
        )

    overlap = ({lead_id} | set(worker_ids)) & _bridge_busy_ids()
    if overlap:
        return JSONResponse(
            {
                "ok": False,
                "error": f"Sessions already in an active bridge: {sorted(overlap)}",
            },
            status_code=409,
        )

    # Spend guardrail — a mailbox bridge runs unattended between human gates,
    # so it is refused on the spend terms below.
    spend = await _spend_refusal("bridges")
    if spend is not None:
        return JSONResponse(
            {"ok": False, "error": _spend_error_text(spend), "spend": spend},
            status_code=409,
        )

    # The brief tells each session where to POST. It must be an address the
    # session's own shell can reach, which is this server's loopback bind —
    # not the browser's origin, which may be the Vite dev server on :5174.
    base_url = f"http://127.0.0.1:{os.getenv('PORT', '8420')}"
    result = await mailbox_manager.start(
        lead_id, worker_ids, topic, max_rounds, base_url=base_url
    )
    return JSONResponse(result, status_code=200 if result.get("ok") else 400)


@app.post("/api/bridge/mb/{mailbox_id}/post")
async def mailbox_post(mailbox_id: str, request: Request):
    """A participating session sends a message. Called by the session, not the UI.

    This is the one route a *session* calls, via curl from its own shell. It is
    unauthenticated like every other Studio route and sits behind origin_guard's
    loopback Host clause; a session claiming another participant's handle is
    possible and is not defended against, matching the trust posture of the rest
    of the app (all participants are the user's own sessions on the user's own
    machine).
    """
    try:
        body = await request.json()
    except Exception:
        return JSONResponse(
            {"ok": False, "error": "Body must be valid JSON"}, status_code=400
        )
    if not isinstance(body, dict):
        return JSONResponse(
            {"ok": False, "error": "Body must be a JSON object"}, status_code=400
        )

    ack = body.get("ack")
    if ack is not None:
        try:
            ack = int(ack)
        except (TypeError, ValueError):
            return JSONResponse(
                {"ok": False, "error": "ack must be an integer or null"},
                status_code=400,
            )

    result = await mailbox_manager.post(
        mailbox_id,
        sender=str(body.get("from", "")),
        to=str(body.get("to", "")),
        body=body.get("body", ""),
        ack=ack,
        done=bool(body.get("done", False)),
    )
    status = result.pop("status", 200 if result.get("ok") else 400)
    return JSONResponse(result, status_code=status)


@app.post("/api/bridge/mb/{mailbox_id}/extend")
async def mailbox_extend(mailbox_id: str, request: Request):
    """Grant more rounds to a bridge paused at its cap — the human gate."""
    body = await request.json()
    try:
        additional = int(body.get("additional", 0))
    except (TypeError, ValueError):
        return JSONResponse(
            {"ok": False, "error": "additional must be an integer"}, status_code=400
        )
    result = await mailbox_manager.extend(mailbox_id, additional)
    status = result.pop("status", 200 if result.get("ok") else 400)
    return JSONResponse(result, status_code=status)


@app.get("/api/bridge/mb/{mailbox_id}/transcript")
async def mailbox_transcript(mailbox_id: str, limit: int = 200):
    """The conversation so far, for the UI's transcript view."""
    record = mailbox_manager.get(mailbox_id)
    if record is None:
        return JSONResponse({"ok": False, "error": "Bridge not found"}, status_code=404)
    limit = max(1, min(limit, 1000))
    messages = await asyncio.to_thread(read_mailbox, record, limit)
    return JSONResponse({"ok": True, **record.to_dict(), "messages": messages})


@app.delete("/api/bridge/mb/{mailbox_id}")
async def mailbox_stop(mailbox_id: str):
    """Stop a mailbox bridge."""
    ok = await mailbox_manager.stop(mailbox_id)
    if not ok:
        return JSONResponse({"ok": False, "error": "Bridge not found"}, status_code=404)
    return JSONResponse({"ok": True})


@app.get("/api/bridge/mb")
async def mailbox_list():
    """All known mailbox bridges (live, paused, and recently ended)."""
    return JSONResponse({"bridges": mailbox_manager.list_active()})


# ── JSONL Message Stream (SSE) ───────────────────────────


@app.get("/api/terminals/{terminal_id}/messages")
async def get_terminal_messages(terminal_id: str):
    """Return all parsed messages from a session's JSONL file."""
    from jsonl_watcher import read_all_messages

    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    jsonl_path = pty_manager._get_jsonl_path(session)
    if not jsonl_path:
        return JSONResponse({"messages": [], "jsonl_path": None})

    messages = read_all_messages(jsonl_path)
    return JSONResponse({
        "messages": messages,
        "jsonl_path": jsonl_path,
        "claude_session_id": session.claude_session_id,
    })


@app.get("/api/terminals/{terminal_id}/messages/stream")
async def stream_terminal_messages(terminal_id: str, from_beginning: str = "true"):
    """SSE stream of new messages from a session's JSONL file.

    Each SSE event is a JSON-encoded message object.
    Keeps streaming until the client disconnects.
    """
    from jsonl_watcher import tail_jsonl

    session = pty_manager.get_terminal(terminal_id)
    if not session:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    jsonl_path = pty_manager._get_jsonl_path(session)
    if not jsonl_path:
        return JSONResponse({"error": "No JSONL path available"}, status_code=404)

    async def event_generator():
        try:
            async for message in tail_jsonl(
                jsonl_path,
                from_beginning=(from_beginning.lower() == "true"),
            ):
                data = json.dumps(message)
                yield f"data: {data}\n\n"
        except asyncio.CancelledError:
            pass

    return StreamingResponse(
        event_generator(),
        media_type="text/event-stream",
        headers={
            "Cache-Control": "no-cache",
            "Connection": "keep-alive",
            "X-Accel-Buffering": "no",
        },
    )


# ── Markdown Export ───────────────────────────────────────

_EXPORT_FILENAME_UNSAFE_RE = re.compile(r"[^A-Za-z0-9._-]+")


def _sanitize_export_filename(name: str) -> str:
    """Convert a session name into a filesystem-safe ASCII slug for Content-Disposition."""
    ascii_name = name.encode("ascii", "ignore").decode("ascii")
    sanitized = _EXPORT_FILENAME_UNSAFE_RE.sub("-", ascii_name).strip("-")
    return sanitized or "session"


def _extract_markdown_text(message: dict) -> str:
    """Join all text/thinking blocks in a parsed jsonl_watcher message into one string.

    Tool-use/tool-result blocks are intentionally omitted here — the export's
    goal is a readable transcript, not a full tool-call audit trail.
    """
    parts: list[str] = []
    for block in message.get("content", []):
        if not isinstance(block, dict):
            continue
        if block.get("type") == "text":
            text = block.get("text", "")
            if text:
                parts.append(text)
    return "\n\n".join(parts).strip()


def _render_markdown_export(session_name: str, model: str, workdir: str, messages: list[dict]) -> str:
    """Render a parsed message list as a Markdown transcript.

    Format: H1 session name, one metadata line, then ``## User`` / ``## Assistant``
    sections in chronological order. Tool-use/tool-result/system noise is skipped
    (thinking/text blocks are all _extract_markdown_text keeps).
    """
    exported_at = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    lines = [
        f"# {session_name}",
        "",
        f"_Model: {model or 'unknown'} · Workdir: {workdir or 'unknown'} · Exported: {exported_at}_",
        "",
    ]
    for message in messages:
        msg_type = message.get("type")
        if msg_type not in ("user", "assistant"):
            continue  # tool_result / system entries are noise for a conversation transcript
        text = _extract_markdown_text(message)
        if not text:
            continue
        heading = "## User" if msg_type == "user" else "## Assistant"
        lines.append(heading)
        lines.append("")
        lines.append(text)
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


@app.get("/api/terminals/{terminal_id}/export")
async def export_terminal_markdown(terminal_id: str):
    """Render a session's conversation as a downloadable Markdown transcript."""
    from jsonl_watcher import read_all_messages

    session = pty_manager.get_terminal(terminal_id)
    if session is None:
        return JSONResponse({"error": "Terminal not found"}, status_code=404)

    jsonl_path = pty_manager._get_jsonl_path(session)
    if not jsonl_path:
        return JSONResponse({"error": "No conversation to export yet"}, status_code=404)

    messages = read_all_messages(jsonl_path)
    markdown = _render_markdown_export(session.name, session.model, session.working_dir, messages)

    timestamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%d-%H%M")
    filename = f"{_sanitize_export_filename(session.name)}-{timestamp}.md"

    return Response(
        content=markdown,
        media_type="text/markdown",
        headers={"Content-Disposition": f'attachment; filename="{filename}"'},
    )


# ── Awareness API ────────────────────────────────────────


def _read_json_file(path: Path) -> dict | list | None:
    try:
        if path.is_file():
            return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        logger.debug("Failed to read JSON: %s", path, exc_info=True)
    return None


def _read_text_file(path: Path, max_bytes: int = 8192) -> str | None:
    try:
        if path.is_file():
            content = path.read_text(encoding="utf-8", errors="replace")
            if len(content) > max_bytes:
                content = content[:max_bytes] + "\n...(truncated)"
            return content
    except Exception:
        logger.debug("Failed to read text: %s", path, exc_info=True)
    return None


def _get_mcp_servers(workdir: str) -> list[dict]:
    servers = []
    home = Path.home()
    user_settings = _read_json_file(home / ".claude" / "settings.json")
    if user_settings and isinstance(user_settings.get("mcpServers"), dict):
        for name, config in user_settings["mcpServers"].items():
            servers.append({"name": name, "source": "user", "command": config.get("command", "")})
    project_mcp = _read_json_file(Path(workdir) / ".mcp.json")
    if project_mcp and isinstance(project_mcp.get("mcpServers"), dict):
        for name, config in project_mcp["mcpServers"].items():
            servers.append({"name": name, "source": "project", "command": config.get("command", "")})
    return servers


def _get_skills(workdir: str) -> list[dict]:
    skills = []
    seen = set()

    def scan_dir(base: Path, source: str):
        if not base.is_dir():
            return
        for f in sorted(base.iterdir()):
            if f.suffix != ".md" or f.name.startswith("."):
                continue
            name = f.stem
            if name in seen:
                continue
            seen.add(name)
            desc = ""
            try:
                content = f.read_text(encoding="utf-8", errors="replace")[:1024]
                for line in content.split("\n"):
                    stripped = line.strip()
                    if stripped.startswith("description:"):
                        desc = stripped[len("description:"):].strip().strip('"').strip("'")
                        break
            except Exception:
                logger.debug("Failed to read skill description: %s", f, exc_info=True)
            skills.append({"name": name, "description": desc, "source": source})

    scan_dir(Path(workdir) / ".claude" / "commands", "project")
    scan_dir(Path.home() / ".claude" / "commands", "user")
    return skills


def _get_memory(workdir: str) -> dict:
    home = Path.home()
    claude_projects = home / ".claude" / "projects"
    if not claude_projects.is_dir():
        return {"index": None, "files": []}

    # Derive project ID from workdir
    from jsonl_watcher import claude_project_id
    project_id = claude_project_id(workdir)
    memory_dir = claude_projects / project_id / "memory"

    if not memory_dir.is_dir():
        return {"index": None, "files": []}

    index = _read_text_file(memory_dir / "MEMORY.md", max_bytes=4096)
    files = [{"name": f.stem, "filename": f.name}
             for f in sorted(memory_dir.iterdir())
             if f.suffix == ".md" and f.name != "MEMORY.md"]
    return {"index": index, "files": files, "path": str(memory_dir)}


def _get_claude_md(workdir: str) -> str | None:
    current = Path(workdir)
    for _ in range(10):
        for name in ("CLAUDE.md", ".claude/CLAUDE.md"):
            content = _read_text_file(current / name, max_bytes=4096)
            if content is not None:
                return content
        parent = current.parent
        if parent == current:
            break
        current = parent
    return None


@app.get("/api/awareness")
async def get_awareness(workdir: str = ""):
    """Return Claude Code context awareness for a given working directory."""
    if not workdir:
        return JSONResponse({"error": "workdir parameter required"}, status_code=400)
    return JSONResponse({
        "mcp_servers": _get_mcp_servers(workdir),
        "skills": _get_skills(workdir),
        "memory": _get_memory(workdir),
        "claude_md": _get_claude_md(workdir),
    })


@app.post("/api/open-url")
async def open_url(request: Request):
    """Open a URL in the system's default browser."""
    body = await request.json()
    url = body.get("url", "")
    if not (url.startswith("https://") or url.startswith("http://")):
        return JSONResponse({"error": "Only HTTP/HTTPS URLs allowed"}, 400)
    try:
        webbrowser.open(url)
        return JSONResponse({"ok": True})
    except Exception:
        logger.exception("Failed to open URL: %s", url)
        return JSONResponse({"error": "Failed to open URL"}, 500)


# ── Session History ─────────────────────────────────────

_history_cache: dict[str, tuple[float, list[dict]]] = {}


def _derive_project_id(workdir: str) -> str:
    """Derive the Claude Code project ID from a working directory path.

    One rule, owned by jsonl_watcher.claude_project_id.
    """
    from jsonl_watcher import claude_project_id
    return claude_project_id(workdir)


def _read_last_line(filepath: Path) -> str:
    """Efficiently read the last line of a file by seeking backwards from EOF."""
    try:
        with open(filepath, "rb") as f:
            f.seek(0, 2)
            size = f.tell()
            if size == 0:
                return ""
            # Seek backwards to find the last newline
            pos = size - 1
            # Skip trailing newline(s)
            while pos > 0:
                f.seek(pos)
                ch = f.read(1)
                if ch != b"\n" and ch != b"\r":
                    break
                pos -= 1
            # Now find the newline before the last line
            while pos > 0:
                f.seek(pos)
                ch = f.read(1)
                if ch == b"\n":
                    break
                pos -= 1
            if pos > 0:
                f.seek(pos + 1)
            else:
                f.seek(0)
            return f.read().decode("utf-8", errors="replace").strip()
    except Exception:
        logger.debug("Failed to read last line of %s", filepath, exc_info=True)
        return ""


_COMMAND_ARGS_RE = re.compile(r"<command-args>([\s\S]*?)</command-args>")
_XML_BLOCK_RE = re.compile(r"<(?:system-reminder|local-command-caveat)[^>]*>[\s\S]*?</(?:system-reminder|local-command-caveat)>")
_XML_SIMPLE_RE = re.compile(r"</?(?:command-message|command-name|command-args|scheduled-task)[^>]*>")


def _clean_first_message(text: str) -> str:
    """Strip Claude Code command/system XML tags from a user message preview."""
    if not text:
        return text
    # Strip block-level tags (system-reminder, local-command-caveat)
    cleaned = _XML_BLOCK_RE.sub("", text)
    # Extract command-args content if present
    m = _COMMAND_ARGS_RE.search(cleaned)
    if m:
        return m.group(1).strip()
    # Strip remaining simple tags
    cleaned = _XML_SIMPLE_RE.sub("", cleaned).strip()
    return cleaned or text


def _scan_session_file(filepath: Path) -> dict | None:
    """Extract metadata from a single JSONL session file.

    Reads the first 20 lines for session info and the last line for
    last_modified timestamp. Returns a session metadata dict or None.
    """
    try:
        file_size = filepath.stat().st_size
        if file_size == 0:
            return None
    except OSError:
        return None

    session_id: str | None = None
    first_user_message: str | None = None
    model: str | None = None
    cwd: str | None = None

    # Read first 20 lines for metadata
    try:
        with open(filepath, "r", encoding="utf-8", errors="replace") as f:
            for i, line in enumerate(f):
                if i >= 20:
                    break
                line = line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                except json.JSONDecodeError:
                    logger.debug("Skipping malformed JSONL line in %s", filepath, exc_info=True)
                    continue

                if session_id is None:
                    session_id = obj.get("sessionId")

                entry_type = obj.get("type")
                msg = obj.get("message", {})

                if first_user_message is None and entry_type == "user":
                    content = msg.get("content", "")
                    if isinstance(content, str) and content.strip():
                        first_user_message = content.strip()
                    elif isinstance(content, list):
                        # Extract text from content blocks
                        for block in content:
                            if isinstance(block, dict) and block.get("type") == "text":
                                text = block.get("text", "").strip()
                                if text:
                                    first_user_message = text
                                    break

                if model is None and entry_type == "assistant":
                    model = msg.get("model")

                if cwd is None:
                    cwd = obj.get("cwd")
    except Exception:
        logger.debug("Failed to read head of %s", filepath, exc_info=True)
        return None

    if not session_id:
        return None

    # Read last line for timestamp
    last_modified_iso: str | None = None
    last_line = _read_last_line(filepath)
    if last_line:
        try:
            last_obj = json.loads(last_line)
            ts = last_obj.get("timestamp")
            if ts:
                last_modified_iso = ts
        except json.JSONDecodeError:
            logger.debug("Failed to parse last line of %s for timestamp", filepath, exc_info=True)

    if not last_modified_iso:
        # Fall back to file mtime
        mtime = filepath.stat().st_mtime
        last_modified_iso = datetime.datetime.fromtimestamp(
            mtime, tz=datetime.timezone.utc
        ).isoformat()

    # Count lines via file size heuristic (read first 10KB, count lines, extrapolate)
    message_count = 0
    try:
        chunk_size = min(10240, file_size)
        with open(filepath, "r", encoding="utf-8", errors="replace") as f:
            chunk = f.read(chunk_size)
        lines_in_chunk = chunk.count("\n")
        if chunk_size < file_size:
            message_count = int(lines_in_chunk * (file_size / chunk_size))
        else:
            message_count = lines_in_chunk
    except Exception:
        logger.debug("Failed to estimate message count for %s", filepath, exc_info=True)

    # Clean command XML tags from the preview text
    if first_user_message:
        first_user_message = _clean_first_message(first_user_message)

    return {
        "session_id": session_id,
        "first_message": first_user_message or "(no message)",
        "last_modified": last_modified_iso,
        "message_count": message_count,
        "model": model,
        "file_size_kb": round(file_size / 1024, 1),
        "workdir": cwd or "",
    }


def _sort_ts(s: dict) -> float:
    """Sort key for history sessions — converts any timestamp format to epoch seconds."""
    ts = s.get("last_modified", "")
    if not ts:
        return 0.0
    try:
        val = float(ts)
        return val / 1000 if val > 1e12 else val  # ms → s if needed
    except (ValueError, TypeError):
        pass
    try:
        return datetime.datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp()
    except (ValueError, TypeError):
        return 0.0


def _get_all_history_sessions() -> list[dict]:
    """Scan ALL Claude Code project directories and return merged session list."""
    projects_dir = Path.home() / ".claude" / "projects"
    if not projects_dir.is_dir():
        return []

    # Cache the all-sessions result keyed on the projects dir mtime
    try:
        dir_mtime = projects_dir.stat().st_mtime
    except OSError:
        return []

    cache_key = "__all__"
    if cache_key in _history_cache:
        cached_mtime, cached_result = _history_cache[cache_key]
        if cached_mtime == dir_mtime:
            return cached_result

    all_sessions: list[dict] = []
    try:
        for project_dir in projects_dir.iterdir():
            if not project_dir.is_dir():
                continue
            for entry in project_dir.iterdir():
                if entry.suffix != ".jsonl" or not entry.is_file():
                    continue
                meta = _scan_session_file(entry)
                if meta:
                    all_sessions.append(meta)
    except OSError:
        logger.debug("Failed to scan projects dir", exc_info=True)

    all_sessions.sort(key=_sort_ts, reverse=True)
    _history_cache[cache_key] = (dir_mtime, all_sessions)
    return all_sessions


def _get_history_sessions(workdir: str) -> list[dict]:
    """Scan JSONL session files for a project and return metadata list.

    Uses a simple mtime-based cache to avoid rescanning unchanged directories.
    """
    project_id = _derive_project_id(workdir)
    home = Path.home()
    jsonl_dir = home / ".claude" / "projects" / project_id

    if not jsonl_dir.is_dir():
        return []

    try:
        dir_mtime = jsonl_dir.stat().st_mtime
    except OSError:
        return []

    cache_key = project_id
    if cache_key in _history_cache:
        cached_mtime, cached_result = _history_cache[cache_key]
        if cached_mtime == dir_mtime:
            return cached_result

    sessions: list[dict] = []
    try:
        for entry in jsonl_dir.iterdir():
            if entry.suffix != ".jsonl" or not entry.is_file():
                continue
            meta = _scan_session_file(entry)
            if meta:
                # Prefer cwd from the JSONL file; fall back to the requested workdir
                if not meta.get("workdir"):
                    meta["workdir"] = workdir
                sessions.append(meta)
    except OSError:
        logger.debug("Failed to scan JSONL dir: %s", jsonl_dir, exc_info=True)

    sessions.sort(key=_sort_ts, reverse=True)

    _history_cache[cache_key] = (dir_mtime, sessions)
    return sessions


@app.get("/api/history")
async def get_history(workdir: str = ""):
    """Return session metadata. Without workdir, returns ALL sessions across every project."""
    if workdir:
        sessions = _get_history_sessions(workdir)
    else:
        sessions = _get_all_history_sessions()
    return JSONResponse({"sessions": sessions})


@app.get("/api/history/{session_id}/messages")
async def get_history_messages(session_id: str, workdir: str = ""):
    """Return all parsed messages from a specific history session's JSONL file.

    Read-only viewing of past conversation content.
    """
    if not workdir:
        return JSONResponse({"error": "workdir parameter required"}, status_code=400)

    project_id = _derive_project_id(workdir)
    home = Path.home()
    jsonl_path = home / ".claude" / "projects" / project_id / f"{session_id}.jsonl"

    if not jsonl_path.is_file():
        return JSONResponse(
            {"error": f"Session file not found: {session_id}"},
            status_code=404,
        )

    from jsonl_watcher import read_all_messages

    messages = read_all_messages(str(jsonl_path))
    return JSONResponse({"session_id": session_id, "messages": messages})


# ── Settings: OpenRouter API Key ─────────────────────────

# Timeout for the live OpenRouter validation call. Generous (well above a
# normal round-trip) because this runs synchronously inside the POST request
# and a slow/unreachable OpenRouter must not hang the request indefinitely.
_OPENROUTER_VALIDATE_TIMEOUT = 15.0
_OPENROUTER_CREDITS_URL = "https://openrouter.ai/api/v1/credits"


def _validate_openrouter_key(key: str) -> dict:
    """Synchronously validate *key* against OpenRouter's /credits endpoint.

    This is a BLOCKING call (urllib.request) -- the route handler below runs
    it via ``await asyncio.to_thread(...)`` so it never blocks the event
    loop. Kept as a free function (rather than inlined) so tests can
    monkeypatch it directly instead of exercising the real network.

    Returns a dict with:
        status: "ok" | "rejected" | "network_error"
        credits_remaining: float | None (only set when status == "ok")

    The raw key is never included in the return value, and any exception
    logged here only includes the masked form -- never the key itself.
    """
    import urllib.error
    import urllib.request

    req = urllib.request.Request(
        _OPENROUTER_CREDITS_URL,
        headers={"Authorization": f"Bearer {key}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=_OPENROUTER_VALIDATE_TIMEOUT) as resp:
            status_code = resp.getcode()
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        if e.code in (401, 403):
            return {"status": "rejected", "credits_remaining": None}
        logger.warning(
            "OpenRouter credits check returned unexpected HTTP %d for key %s",
            e.code, settings_store.mask_key(key),
        )
        return {"status": "network_error", "credits_remaining": None}
    except (urllib.error.URLError, TimeoutError, OSError, ValueError):
        logger.warning(
            "OpenRouter credits check failed for key %s", settings_store.mask_key(key), exc_info=True,
        )
        return {"status": "network_error", "credits_remaining": None}

    if status_code != 200:
        logger.warning(
            "OpenRouter credits check returned unexpected status %d for key %s",
            status_code, settings_store.mask_key(key),
        )
        return {"status": "network_error", "credits_remaining": None}

    data = payload.get("data", {}) if isinstance(payload, dict) else {}
    total_credits = data.get("total_credits")
    total_usage = data.get("total_usage")
    credits_remaining = None
    if isinstance(total_credits, (int, float)) and isinstance(total_usage, (int, float)):
        credits_remaining = total_credits - total_usage
    return {"status": "ok", "credits_remaining": credits_remaining}


@app.get("/api/settings/openrouter")
async def get_openrouter_settings():
    """Report whether an OpenRouter key is configured, and from where."""
    key, source = settings_store.resolve_openrouter_key()
    return JSONResponse({
        "configured": key is not None,
        "source": source,
        "masked": settings_store.mask_key(key) if key else None,
    })


@app.post("/api/settings/openrouter")
async def set_openrouter_settings(request: Request):
    """Validate and persist a user-supplied OpenRouter API key.

    Body: {"key": str}. The key is live-validated against OpenRouter's
    /credits endpoint before being saved -- an unvalidated key that turns
    out to be wrong would otherwise silently fail later, deep inside a
    session's model calls, with much less context than a save-time 400.
    """
    body = await request.json()
    key = body.get("key", "")

    if not isinstance(key, str):
        return JSONResponse({"ok": False, "error": "key must be a string"}, status_code=400)
    key = key.strip()
    if not key:
        return JSONResponse({"ok": False, "error": "key must not be empty"}, status_code=400)
    if any(ch.isspace() for ch in key):
        return JSONResponse({"ok": False, "error": "key must not contain whitespace"}, status_code=400)

    # Blocking network call -- run off the event loop via to_thread. See
    # _validate_openrouter_key's docstring for why this must never be
    # awaited/called directly on the loop.
    result = await asyncio.to_thread(_validate_openrouter_key, key)

    if result["status"] == "ok":
        settings_store.set_ui_key(key)
        masked = settings_store.mask_key(key)
        logger.info("OpenRouter API key saved (masked: %s)", masked)
        return JSONResponse({
            "ok": True,
            "masked": masked,
            "credits_remaining": result["credits_remaining"],
        })
    if result["status"] == "rejected":
        return JSONResponse({"ok": False, "error": "OpenRouter rejected the key"}, status_code=400)
    return JSONResponse(
        {"ok": False, "error": "Could not reach OpenRouter to validate the key"},
        status_code=502,
    )


@app.delete("/api/settings/openrouter")
async def delete_openrouter_settings():
    """Remove the UI-configured OpenRouter key. The env var (if set) may still provide one."""
    settings_store.delete_ui_key()
    key, source = settings_store.resolve_openrouter_key()
    return JSONResponse({"ok": True, "configured": key is not None, "source": source})


# ── Settings: Anthropic API Key ──────────────────────────
#
# Deliberately the same shape as the OpenRouter routes above (GET/POST/DELETE,
# {configured, source, masked}) so the Settings UI can reuse one card. The key
# is stored in config.json alongside the OpenRouter key -- NEVER settings.json,
# which is an exportable, shareable blob.
#
# Unlike OpenRouter there is no save-time live validation: Anthropic has no
# free "who am I" endpoint that is safe to call unconditionally, and a
# validation probe that costs the user money on every save is worse than a
# late failure. Format is checked instead.


@app.get("/api/settings/anthropic")
async def get_anthropic_settings():
    """Report whether an Anthropic key is configured, and from where."""
    key, source = settings_store.resolve_anthropic_key()
    return JSONResponse({
        "configured": key is not None,
        "source": source,
        "masked": settings_store.mask_key(key) if key else None,
    })


@app.post("/api/settings/anthropic")
async def set_anthropic_settings(request: Request):
    """Persist a user-supplied Anthropic API key. Body: {"key": str}."""
    try:
        body = await request.json()
    except (json.JSONDecodeError, ValueError):
        return JSONResponse({"ok": False, "error": "body must be valid JSON"}, status_code=400)
    if not isinstance(body, dict):
        return JSONResponse({"ok": False, "error": "body must be a JSON object"}, status_code=400)

    key = body.get("key", "")
    if not isinstance(key, str):
        return JSONResponse({"ok": False, "error": "key must be a string"}, status_code=400)
    key = key.strip()
    if not key:
        return JSONResponse({"ok": False, "error": "key must not be empty"}, status_code=400)
    if any(ch.isspace() for ch in key):
        return JSONResponse({"ok": False, "error": "key must not contain whitespace"}, status_code=400)

    settings_store.set_provider_ui_key("anthropic", key)
    masked = settings_store.mask_key(key)
    logger.info("Anthropic API key saved (masked: %s)", masked)
    return JSONResponse({"ok": True, "configured": True, "source": "ui", "masked": masked})


@app.get("/api/settings/plexar")
async def get_plexar_settings():
    """Where Plexar-vLLM is and whether a credential is configured.

    The key itself is NEVER returned — only a mask and its source, the same
    stance as every other provider key. `authenticated` is deliberately absent:
    whether the key WORKS is what /api/local/plexar-vllm/identity answers, and
    conflating "configured" with "accepted" is how a rejected key reads as a
    missing one.
    """
    url, _auth = _plexar_config()
    key, source = settings_store.resolve_provider_key("plexar")
    return JSONResponse({
        "base_url": url,
        "configured": bool(key),
        "source": source,
        "masked": settings_store.mask_key(key) if key else None,
        # Cloudflare Access is being retired; the tunnel stays. Reported so the
        # UI can say whether the legacy pair is still in play rather than
        # guessing from the URL.
        "cf_configured": bool(os.getenv("COCKPIT_PLEXAR_CF_CLIENT_ID")
                              and os.getenv("COCKPIT_PLEXAR_CF_CLIENT_SECRET")),
    })


@app.post("/api/settings/plexar")
async def set_plexar_settings(body: dict):
    """Set the Plexar URL and/or key. Either may be sent alone."""
    if "key" in body:
        key = body.get("key")
        if not isinstance(key, str) or not key.strip():
            return JSONResponse({"ok": False, "error": "key must not be empty"},
                                status_code=400)
        key = key.strip()
        if any(ch.isspace() for ch in key):
            return JSONResponse({"ok": False, "error": "key must not contain whitespace"},
                                status_code=400)
        settings_store.set_provider_ui_key("plexar", key)
        logger.info("Plexar key saved (masked: %s)", settings_store.mask_key(key))

    if "base_url" in body:
        url = body.get("base_url")
        if not isinstance(url, str):
            return JSONResponse({"ok": False, "error": "base_url must be a string"},
                                status_code=400)
        url = url.strip().rstrip("/")
        # An empty string is MEANINGFUL: it clears the override and falls back
        # to the environment, then loopback. Refusing it would make the stored
        # value impossible to undo from the UI.
        if url and not url.startswith(("http://", "https://")):
            return JSONResponse({"ok": False, "error": "base_url must start with http:// or https://"},
                                status_code=400)
        settings_store.update_settings({"providers": {"plexar": {"base_url": url}}})

    url, _auth = _plexar_config()
    key, source = settings_store.resolve_provider_key("plexar")
    return JSONResponse({
        "ok": True, "base_url": url, "configured": bool(key), "source": source,
        "masked": settings_store.mask_key(key) if key else None,
    })


@app.delete("/api/settings/plexar")
async def delete_plexar_key():
    """Remove the UI-configured Plexar key.

    A key from COCKPIT_PLEXAR_KEY cannot be removed here — the server does not
    own the caller's environment. Saying so beats reporting success and leaving
    the key in force.
    """
    settings_store.delete_provider_ui_key("plexar")
    key, source = settings_store.resolve_provider_key("plexar")
    if source == "env":
        return JSONResponse({
            "ok": False, "configured": True, "source": "env",
            "masked": settings_store.mask_key(key),
            "error": ("This key comes from the COCKPIT_PLEXAR_KEY environment "
                      "variable, which Plexar Studio cannot unset."),
        })
    return JSONResponse({"ok": True, "configured": False, "source": None})


@app.delete("/api/settings/anthropic")
async def delete_anthropic_settings():
    """Remove the UI-configured Anthropic key.

    A key that came from ANTHROPIC_API_KEY cannot be removed from here -- the
    server does not own the caller's environment. Saying so beats reporting
    success and leaving the key in force.
    """
    removed = settings_store.delete_provider_ui_key("anthropic")
    key, source = settings_store.resolve_anthropic_key()
    if source == "env":
        return JSONResponse({
            "ok": False,
            "configured": True,
            "source": "env",
            "masked": settings_store.mask_key(key),
            "error": (
                "This key comes from the ANTHROPIC_API_KEY environment variable, "
                "which Plexar Studio cannot unset. Remove it from your environment (or "
                "web/.env) and restart Plexar Studio."
            ),
        })
    return JSONResponse({
        "ok": True,
        "removed": removed,
        "configured": key is not None,
        "source": source,
        "masked": settings_store.mask_key(key) if key else None,
    })


@app.get("/api/settings")
async def get_settings():
    """Return the effective settings blob plus the real resolved path of settings.json.

    The path is reported so the Settings UI can show the user where the file
    actually lives instead of guessing.
    """
    return JSONResponse({
        "path": settings_store.settings_path(),
        "settings": settings_store.read_settings(),
    })


@app.put("/api/settings")
async def put_settings(request: Request):
    """Apply a PARTIAL nested settings patch.

    Body is a nested dict containing only the keys to change. Validation is
    all-or-nothing: a single bad value rejects the whole patch with 400 and
    nothing is written.
    """
    try:
        body = await request.json()
    except (json.JSONDecodeError, ValueError):
        return JSONResponse({"error": "body must be valid JSON"}, status_code=400)

    try:
        effective = settings_store.update_settings(body)
    except ValueError as e:
        return JSONResponse({"error": str(e)}, status_code=400)

    # Log the sections touched, never the values -- settings can carry user
    # palettes and keybindings, and the line should stay short.
    sections = ", ".join(sorted(body)) if isinstance(body, dict) else ""
    logger.info("Settings updated (sections: %s)", sections or "none")

    # "Run when Studio starts" must act NOW, not at the next launch: a patch
    # touching remote.tunnel reconciles the connector immediately rather than
    # only being read by the startup hook. Never let this fail the save.
    if isinstance(body, dict) and isinstance(body.get("remote"), dict) and "tunnel" in body.get("remote", {}):
        try:
            await asyncio.to_thread(remote_tunnel.manager.reconcile)
        except Exception:
            logger.error("Tunnel reconcile after settings save failed", exc_info=True)

    # The local-network listener follows remote.enabled and remote.lan.* the
    # moment they are saved. reconcile() never raises.
    if isinstance(body, dict) and isinstance(body.get("remote"), dict):
        await remote_lan.listener.reconcile()

    return JSONResponse({"path": settings_store.settings_path(), "settings": effective})


@app.post("/api/settings/reveal")
async def reveal_settings_file():
    """Best-effort: open the folder containing settings.json in the OS file manager.

    The folder is created first so a reveal on a fresh install (where nothing
    has been saved yet) still works. A failed reveal is a UI inconvenience, not
    a server error, so this always returns 200.
    """
    path = settings_store.settings_path()
    folder = str(Path(path).parent)
    try:
        Path(folder).mkdir(parents=True, exist_ok=True)
        if sys.platform == "win32":
            argv = ["explorer", folder]
        elif sys.platform == "darwin":
            argv = ["open", folder]
        else:
            argv = ["xdg-open", folder]
        # List argv, never shell=True -- the path is server-derived but a shell
        # invocation here would be a needless injection surface.
        await asyncio.to_thread(subprocess.Popen, argv)  # off the loop (R-191)
    except (OSError, ValueError) as e:
        logger.warning("Failed to reveal settings folder %s", folder, exc_info=True)
        return JSONResponse({"ok": False, "path": path, "error": str(e)})
    return JSONResponse({"ok": True, "path": path})


# ── Claude CLI info (Settings ▸ Claude CLI) ──────────────
#
# Resolution is NOT re-implemented here. pty_manager.resolve_claude_cli() is
# the single owner of "where is claude" -- the same function the spawn path
# uses -- so this endpoint can never disagree with what a new session will
# actually run. All this route adds is: which mechanism won, the --version
# string, and whether the resolved file is named what we expect.

# The name we expect the resolved executable to have, extension aside. npm
# shims are claude.cmd / claude.ps1 and the native installer produces
# claude.exe / claude, so the STEM is what is meaningful, not the suffix.
_EXPECTED_CLI_NAME = "claude"

# Hard ceiling on `claude --version`. A hung or half-installed binary must not
# hold a request open: 3s is far more than a version print needs.
_CLI_VERSION_TIMEOUT = 3.0

# Version cache, keyed on the resolved path. Held for the LIFETIME OF THE
# PROCESS (no TTL): the binary behind a given path does not change while
# cockpit runs, and a user who upgrades the CLI restarts cockpit anyway. A
# changed resolved path re-probes, since the key no longer matches. Failures
# are cached too -- otherwise a missing/hanging binary would be re-probed (and
# re-timed-out) on every page render.
_cli_version_cache: dict[str, str | None] = {}

# Matches a version number inside whatever the CLI prints, e.g.
# "1.10.1 (Claude Code)". Nothing is returned unless a real version-shaped
# token is present -- an error message is not a version.
_CLI_VERSION_RE = re.compile(r"\d+\.\d+(?:\.\d+)?(?:[-+.\w]*)?")


def _probe_cli_version(path: str) -> str | None:
    """Run ``<path> --version`` and extract the version. None on any failure.

    BLOCKING (subprocess.run) -- callers must use asyncio.to_thread so a slow
    binary cannot stall the event loop. subprocess.run's own timeout kills the
    child, so the thread cannot leak either.
    """
    try:
        proc = subprocess.run(
            [path, "--version"],       # list argv, never shell=True
            capture_output=True,
            timeout=_CLI_VERSION_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        logger.warning("`%s --version` timed out after %.0fs", path, _CLI_VERSION_TIMEOUT)
        return None
    except (OSError, ValueError, subprocess.SubprocessError):
        logger.warning("Failed to run `%s --version`", path, exc_info=True)
        return None

    if proc.returncode != 0:
        logger.warning("`%s --version` exited %s", path, proc.returncode)
        return None

    raw = (proc.stdout or b"") + b"\n" + (proc.stderr or b"")
    text = raw.decode("utf-8", errors="replace").strip()
    match = _CLI_VERSION_RE.search(text)
    return match.group(0) if match else None


async def _cli_version_for(path: str) -> str | None:
    """Cached version lookup for *path*."""
    if path in _cli_version_cache:
        return _cli_version_cache[path]
    version = await asyncio.to_thread(_probe_cli_version, path)
    _cli_version_cache[path] = version
    return version


@app.get("/api/cli")
async def get_cli_info():
    """Report the resolved Claude CLI: path, how it was found, and its version.

    ``path: null`` + ``source: "not_found"`` is a real, load-bearing state --
    cockpit cannot spawn any session at all -- so it is reported plainly
    rather than as an error.
    """
    override_raw = os.environ.get(pty_manager_module._CLAUDE_CLI_PATH_ENV, "").strip().strip('"')
    override_set = bool(override_raw)

    try:
        path, _effective_path = await asyncio.to_thread(
            pty_manager_module.resolve_claude_cli, os.environ.get("PATH", "")
        )
    except ClaudeCliNotFound:
        # Expected on a machine without Claude Code installed; the payload
        # below is the honest answer, not a failure.
        logger.info("/api/cli: no `claude` executable could be resolved")
        return JSONResponse({
            "path": None,
            "source": "not_found",
            "version": None,
            "expected_name": _EXPECTED_CLI_NAME,
            "name_matches": False,
            "override_env": pty_manager_module._CLAUDE_CLI_PATH_ENV,
            "override_set": override_set,
        })
    except OSError:
        logger.warning("/api/cli: CLI resolution raised unexpectedly", exc_info=True)
        return JSONResponse({
            "path": None,
            "source": "not_found",
            "version": None,
            "expected_name": _EXPECTED_CLI_NAME,
            "name_matches": False,
            "override_env": pty_manager_module._CLAUDE_CLI_PATH_ENV,
            "override_set": override_set,
        })

    version = await _cli_version_for(path)
    return JSONResponse({
        "path": path,
        # The override is the ONLY branch in resolve_claude_cli that returns
        # without searching, so an override that is set and resolved is "env";
        # everything else (PATH hit or install-dir probe) is "search".
        "source": "env" if override_set else "search",
        "version": version,
        "expected_name": _EXPECTED_CLI_NAME,
        "name_matches": Path(path).stem.lower() == _EXPECTED_CLI_NAME,
        "override_env": pty_manager_module._CLAUDE_CLI_PATH_ENV,
        "override_set": override_set,
    })


# ── Version info (Settings ▸ Updates) ────────────────────
#
# READ-ONLY. The actual update check is Tauri's updater plugin in the frontend
# (it owns signature verification against latest.json); nothing here contacts
# GitHub.

# frontend/package.json is the single source of truth for the app version --
# vite.config.js injects it as VITE_APP_VERSION and tauri.conf.json reads
# "../package.json", so reading the same file means the API can never disagree
# with the number in the title bar or the installer.
_app_version_cache: str | None = None


def _app_version() -> str | None:
    # Read once per process (2026-11-25). The file cannot change under a running
    # build, and this is the route the Tauri watchdog probes every 5 s: reading
    # the disk here on the event loop meant a pause of the drive was reported as
    # a hung server. Only a real version is kept, so a failed read is retried.
    global _app_version_cache
    if _app_version_cache is None:
        _app_version_cache = _read_app_version()
    return _app_version_cache


def _read_app_version() -> str | None:
    candidates = [Path(__file__).parent / "frontend" / "package.json"]
    if getattr(sys, "_MEIPASS", None):
        # PyInstaller bundle layouts, in case package.json is added to the
        # spec's datas. Absent it, we return null rather than a guess.
        candidates.insert(0, Path(sys._MEIPASS) / "package.json")
        candidates.insert(1, Path(sys._MEIPASS) / "frontend_dist" / "package.json")
    for candidate in candidates:
        try:
            if not candidate.is_file():
                continue
            data = json.loads(candidate.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError, ValueError):
            logger.warning("Could not read app version from %s", candidate, exc_info=True)
            continue
        version = data.get("version") if isinstance(data, dict) else None
        if isinstance(version, str) and version:
            return version
    return None


@app.get("/api/version")
async def get_version_info():
    """App / CLI / Python / platform versions. Never 500s; unknowns are null."""
    cli_version = None
    try:
        # OFF THE EVENT LOOP (R-191): `shutil.which` stats every PATH entry for
        # every PATHEXT suffix (85 x 11 on the owner's machine). This is the
        # route the Tauri watchdog probes every 5 s, so the health check was
        # itself one of the stalls it was watching for.
        path, _effective = await asyncio.to_thread(
            pty_manager_module.resolve_claude_cli, os.environ.get("PATH", "")
        )
    except (ClaudeCliNotFound, OSError):
        path = None
    if path:
        cli_version = await _cli_version_for(path)

    return JSONResponse({
        "app": _app_version(),
        "cli": cli_version,
        "python": ".".join(str(p) for p in sys.version_info[:3]),
        "platform": sys.platform,
    })


# ── Logs (Settings ▸ Diagnostics) ────────────────────────

_LOG_LINES_DEFAULT = 500
_LOG_LINES_MAX = 2000
_LOG_LEVELS = ("DEBUG", "INFO", "WARNING", "ERROR")

# Redaction applied to EVERY line handed to the browser. The log viewer's
# output ends up in screenshots the owner pastes into chats, so a secret that
# was mis-logged upstream must not become a second leak here. Patterns:
#   1. provider keys with a known prefix (sk-ant-…, sk-or-…, sk-proj-…, plain
#      sk-… followed by 16+ key characters) -- the prefix is kept so the line
#      still says WHICH kind of key it was;
#   2. Authorization: Bearer <token> -- the token, not the header.
_REDACTIONS = (
    (re.compile(r"\b(sk-(?:ant|or|proj|live|test)-)[A-Za-z0-9_\-]{6,}"), r"\1<redacted>"),
    (re.compile(r"\b(sk-)[A-Za-z0-9_\-]{16,}"), r"\1<redacted>"),
    (re.compile(r"(?i)\b(bearer\s+)[A-Za-z0-9._\-]{12,}"), r"\1<redacted>"),
)


def _redact(line: str) -> str:
    """Replace secret-shaped substrings in *line* with a marker."""
    for pattern, replacement in _REDACTIONS:
        line = pattern.sub(replacement, line)
    return line


def _tail_file(path: Path, lines: int) -> tuple[list[str], bool, int]:
    """Return (last *lines* lines, truncated, size_bytes) for *path*.

    Reads BACKWARDS in 64 KiB blocks from the end of the file, so tailing a
    multi-megabyte log costs a couple of reads instead of loading the whole
    file. A missing/unreadable file is a clean empty result, never an error.
    """
    block = 64 * 1024
    try:
        size = path.stat().st_size
    except OSError:
        return [], False, 0

    chunks: list[bytes] = []
    newlines = 0
    reached_start = False
    try:
        with path.open("rb") as f:
            pos = size
            while pos > 0 and newlines <= lines:
                read_size = min(block, pos)
                pos -= read_size
                f.seek(pos)
                data = f.read(read_size)
                chunks.insert(0, data)
                newlines += data.count(b"\n")
            reached_start = pos == 0
    except OSError:
        logger.warning("Failed to tail log file %s", path, exc_info=True)
        return [], False, size

    text = b"".join(chunks).decode("utf-8", errors="replace")
    region = text.splitlines()
    # The first line of the read region may be a partial line unless we
    # reached byte 0 -- drop it rather than show half a message.
    if not reached_start and region:
        region = region[1:]
    truncated = not reached_start or len(region) > lines
    return [_redact(line) for line in region[-lines:]], truncated, size


def _retained_logs(path: Path) -> dict:
    """Read a bounded, best-effort snapshot, prioritizing the newest files."""
    rotation = logging_config.rotation_config()
    remaining = rotation["max_total_bytes"]
    parts = []
    errors = []
    size_total = 0
    truncated = False
    for suffix in range(rotation["backup_count"] + 1):
        candidate = path if suffix == 0 else path.with_name(f"{path.name}.{suffix}")
        try:
            size = candidate.stat().st_size
        except FileNotFoundError:
            continue
        except OSError:
            errors.append(candidate.name)
            truncated = True
            continue
        size_total += size
        take = min(size, remaining)
        if take < size:
            truncated = True
        if not take and size:
            continue
        try:
            with candidate.open("rb") as stream:
                stream.seek(size - take)
                data = stream.read(take)
            remaining -= take
            if len(data) < take:
                truncated = True
            region = data.decode("utf-8", errors="replace").splitlines()
            if take < size and region:
                region = region[1:]
            parts.append((candidate.name, [_redact(line) for line in region]))
        except OSError:
            errors.append(candidate.name)
            truncated = True
    parts.reverse()
    return {
        "lines": [line for _, lines in parts for line in lines],
        "truncated": truncated,
        "size_bytes": size_total,
        "scope": "retained",
        "files_read": [name for name, _ in parts],
        "read_errors": errors,
    }


@app.get("/api/logs")
async def get_logs(lines: str | None = None):
    """Return the tail of the cockpit log file, secret-redacted.

    ``lines`` is taken as a raw string and parsed here (rather than declared
    ``int``) so junk input falls back to the default instead of producing
    FastAPI's 422 -- a log viewer should always render something.
    """
    try:
        count = _LOG_LINES_DEFAULT if lines is None else int(lines)
    except (TypeError, ValueError):
        count = _LOG_LINES_DEFAULT
    count = max(1, min(_LOG_LINES_MAX, count))

    path = logging_config.log_file_path()
    if lines == "all":
        result = await asyncio.to_thread(_retained_logs, Path(path))
    else:
        tail, truncated, size = await asyncio.to_thread(_tail_file, Path(path), count)
        result = {
            "lines": tail, "truncated": truncated, "size_bytes": size,
            "scope": "active", "files_read": [Path(path).name] if size else [],
            "read_errors": [],
        }
    return JSONResponse({
        "path": path,
        **result,
        "rotation": logging_config.rotation_config(),
        "file_logging": logging_config.file_logging_active(),
    })


@app.get("/api/logs/level")
async def get_log_level():
    """Current level of the ``cockpit`` logger tree, plus the accepted values."""
    return JSONResponse({"level": logging_config.current_level(), "levels": list(_LOG_LEVELS)})


@app.put("/api/logs/level")
async def put_log_level(request: Request):
    """Set the runtime level for the ``cockpit`` logger tree. Body: {"level": str}."""
    try:
        body = await request.json()
    except (json.JSONDecodeError, ValueError):
        return JSONResponse({"error": "body must be valid JSON"}, status_code=400)
    if not isinstance(body, dict):
        return JSONResponse({"error": "body must be a JSON object"}, status_code=400)

    level = body.get("level")
    if not isinstance(level, str) or level.upper() not in _LOG_LEVELS:
        return JSONResponse(
            {"error": f"level must be one of {', '.join(_LOG_LEVELS)}"},
            status_code=400,
        )

    level = level.upper()
    logging.getLogger("cockpit").setLevel(getattr(logging, level))
    logger.info("Log level set to %s", level)
    return JSONResponse({"ok": True, "level": logging_config.current_level()})


@app.post("/api/logs/reveal")
async def reveal_log_folder():
    """Best-effort: open the log folder in the OS file manager. Always 200."""
    path = logging_config.log_file_path()
    folder = str(Path(path).parent)
    try:
        Path(folder).mkdir(parents=True, exist_ok=True)
        if sys.platform == "win32":
            argv = ["explorer", folder]
        elif sys.platform == "darwin":
            argv = ["open", folder]
        else:
            argv = ["xdg-open", folder]
        # List argv, never shell=True.
        await asyncio.to_thread(subprocess.Popen, argv)  # off the loop (R-191)
    except (OSError, ValueError) as e:
        logger.warning("Failed to reveal log folder %s", folder, exc_info=True)
        return JSONResponse({"ok": False, "path": path, "error": str(e)})
    return JSONResponse({"ok": True, "path": path})


# ── Local inference providers ────────────────────────────
#
# THE LANE BROKER IS GONE (T11, 2026-08-04). It was a vendored single-flight
# queueing gateway in front of LM Studio, and `COCKPIT_BROKER_URL` /
# `COCKPIT_BROKER_SHADOW` / `COCKPIT_MANAGED_BROKER` went with it. Nothing
# queues anywhere in Studio now, deliberately -- see CLAUDE.md.

_LOCAL_PROVIDER_TIMEOUT = 3.0
# Validated window set for the metrics routes. Never forward an unbounded
# client string through to a provider.
_LOCAL_METRICS_WINDOWS = ("lifetime", "24h", "session")

# ── Provider registry ─────────────────────────────────────
#
# Multiple local/remote inference backends can be registered; the browser only
# ever sees {id,label,kind,scope,capabilities} — broker_url/management_url/auth
# are server-side only (an SSRF stance: proxying an arbitrary client-supplied
# URL would be a hole, so every base is fixed server-side).
#
# `broker_url` KEEPS ITS NAME. It is the registry's INFERENCE-base-url field
# for every provider (vLLM's own port, Plexar's gateway, LM Studio's server)
# and it never meant "the lane broker" for two of the three. Renaming a
# required key across the registry, its validator, the persisted config
# override and the tests is a separate change from removing the broker.

# Raw COCKPIT_MANAGED_VLLM, or None when the operator did NOT set it. The
# "unset" case has to stay distinguishable from an explicit "0", because the
# stored setting (providers.vllm.managed) is only consulted when no env var
# speaks — see _vllm_managed_intent below.
COCKPIT_MANAGED_VLLM = os.getenv("COCKPIT_MANAGED_VLLM")
COCKPIT_VLLM_PORT = os.getenv("COCKPIT_VLLM_PORT", "8001")
COCKPIT_VLLM_MODEL = os.getenv("COCKPIT_VLLM_MODEL", "/models/Qwen3-Coder-30B-A3B-AWQ")
COCKPIT_VLLM_SERVED_NAME = os.getenv("COCKPIT_VLLM_SERVED_NAME", "qwen3-coder-30b-awq")
COCKPIT_VLLM_IMAGE = os.getenv("COCKPIT_VLLM_IMAGE", "vllm/vllm-openai:latest")
COCKPIT_VLLM_GPU_UUID = os.getenv("COCKPIT_VLLM_GPU_UUID", "")
COCKPIT_VLLM_MODELS_DIR = os.getenv("COCKPIT_VLLM_MODELS_DIR", "")
# Runtime-settable mirror of COCKPIT_VLLM_MODELS_DIR — seeded from the env var
# above, but overridable at runtime via PUT /api/local/{id}/models-dir and
# persisted to survive restart (see _load_vllm_models_dir/_save_vllm_models_dir
# below). This is the HOST path Plexar Studio scans on disk. The vLLM container only
# ever sees it bind-mounted at /models (see _vllm_docker_argv), so any model id
# reported for restart purposes must be expressed as "/models/<name>" — the
# CONTAINER path — while the host path stays around for display only.
_vllm_models_dir = COCKPIT_VLLM_MODELS_DIR
# SCAN path above (what Python enumerates -- see _scan_vllm_models_dir).
# MOUNT path below (what docker's -v receives -- see _vllm_docker_argv). On
# POSIX these are always identical; on Windows+WSL they diverge (see
# _derive_models_dir_paths). RAW below is the exact string the user typed,
# kept for display/persistence/re-derivation at startup.
_vllm_models_dir_mount = COCKPIT_VLLM_MODELS_DIR
_vllm_models_dir_raw = COCKPIT_VLLM_MODELS_DIR
COCKPIT_VLLM_MAX_MODEL_LEN = os.getenv("COCKPIT_VLLM_MAX_MODEL_LEN", "49152")
COCKPIT_VLLM_MAX_NUM_SEQS = os.getenv("COCKPIT_VLLM_MAX_NUM_SEQS", "2")
COCKPIT_VLLM_GPU_UTIL = os.getenv("COCKPIT_VLLM_GPU_UTIL", "0.90")
COCKPIT_VLLM_TOOL_PARSER = os.getenv("COCKPIT_VLLM_TOOL_PARSER", "qwen3_coder")
_VLLM_URL = "http://127.0.0.1:" + COCKPIT_VLLM_PORT

# The direct-to-vLLM provider, kept as a named constant rather than inlined
# below because it can be DEREGISTERED at startup (see
# _retire_vllm_local_if_unused) and re-registered by anyone who declares a
# direct vLLM. Popping it out of _PROVIDERS must not destroy its definition.
_VLLM_LOCAL_PROVIDER = {
    "id": "vllm-local", "label": "vLLM (local)", "kind": "vllm",
    "scope": "local",
    # vLLM does its own continuous batching and is served DIRECT. It was
    # never behind the lane broker (which is now gone entirely) -- routing
    # continuous batching through a single-flight queue serialises the exact
    # property the GPU is for. Measured 2026-08-04 against the live rig at
    # max_num_seqs=1: three concurrent 192-token requests came back
    # 1.27s / 2.50s / 3.73s -- a ~1.23s staircase, i.e. served one at a time,
    # with ZERO refusals (no 429, no 503, no 529). vLLM does not push back on
    # concurrency; it silently makes you wait.
    "broker_url": _VLLM_URL,
    "management_url": _VLLM_URL,
    "auth": {"type": "none"},
    # vLLM DOES export a Prometheus /metrics endpoint that _vllm_metrics
    # reshapes into the metrics contract (cumulative-since-start; see adapter).
    "capabilities": ["models", "health", "metrics", "model-discovery"],
}

_PROVIDERS = {
    "lmstudio-local": {
        "id": "lmstudio-local", "label": "LM Studio (local)", "kind": "lmstudio",
        "scope": "local",
        # BOTH URLs are LM Studio's own server now. `broker_url` used to be
        # the vendored lane broker on :1235, which relayed here; the broker
        # is removed (T11) and there is no hop left.
        "broker_url": os.getenv("COCKPIT_LMSTUDIO_URL", "http://127.0.0.1:1234").rstrip("/"),
        "management_url": os.getenv("COCKPIT_LMSTUDIO_URL", "http://127.0.0.1:1234").rstrip("/"),
        "auth": {"type": "none"},
        # `queue`, `metrics` and `traces` are GONE, not temporarily absent.
        # All three were served by the BROKER, never by LM Studio: /queue was
        # the broker's queue snapshot, /metrics its jobs.jsonl aggregate and
        # /traces its trace index. LM Studio serves none of those shapes, so
        # advertising them would promise routes that cannot answer -- the same
        # "a capability is a PROMISE" rule that kept model-control off Plexar.
        # What this costs is measured, not assumed: the broker's telemetry
        # store was EMPTY (jobs.jsonl absent in both data homes, /traces
        # {"count":0}, one lifetime run and it was a test fixture). Per-run
        # token/cost recording for LM Studio is NOT here -- it is in
        # lmstudio_proxy._record_local_run -> usage.sqlite3, and it survives.
        "capabilities": ["models", "health"],
    },
    "vllm-local": _VLLM_LOCAL_PROVIDER,
    "plexar-vllm": {
        "id": "plexar-vllm", "label": "Plexar-vLLM", "kind": "plexar",
        "scope": "local",
        # Plexar is a FIXED-BIND gateway in front of one or more vLLM
        # containers: the address never changes, model swaps and restarts
        # happen behind it, and a not-ready engine answers 503 + Retry-After
        # rather than ECONNREFUSED. So there is exactly one URL here and
        # Plexar Studio needs no changes when it goes multi-model — it just points at
        # the address and reads /v1/models.
        #
        # broker_url is set to the same address only because the field is
        # required by the registry shape; Plexar has NO broker in front of it
        # and must never be queue-probed (see get_provider_health). That is
        # what omitting the "queue" capability means.
        "broker_url": os.getenv("COCKPIT_PLEXAR_URL", "http://127.0.0.1:8760").rstrip("/"),
        "management_url": os.getenv("COCKPIT_PLEXAR_URL", "http://127.0.0.1:8760").rstrip("/"),
        # TWO INDEPENDENT credential layers, and neither substitutes for the
        # other (see plexar_client.auth_headers):
        #   * Cloudflare Access service token — gets past the tunnel, and no
        #     further. NOT authentication for Plexar.
        #   * Plexar bearer — the actual identity.
        # Both are empty for the local-loopback case, which needs no credential
        # at all and is the default. As of 2026-07-31 a REMOTE Plexar gates
        # /api/* too, not just /v1/*: leaving the control plane open meant every
        # tunnel guest could delete instances. So a remote target without
        # COCKPIT_PLEXAR_KEY now 401s, and that is the breaking change.
        # Like every other provider secret, these never reach the browser.
        "auth": {
            "type": "bearer",
            "bearer": os.getenv("COCKPIT_PLEXAR_KEY", ""),
            "cf_client_id": os.getenv("COCKPIT_PLEXAR_CF_CLIENT_ID", ""),
            "cf_client_secret": os.getenv("COCKPIT_PLEXAR_CF_CLIENT_SECRET", ""),
        },
        # "model-control" was correctly ABSENT while Plexar owned lifecycle and
        # exposed no way to drive it -- offering a button Plexar Studio could not
        # honour is the false-advertising bug the vLLM entry documents. Plexar
        # added POST /api/instances/{id}/{load,unload} on 2026-07-31, so the
        # capability is now a promise Plexar Studio can actually keep. Note this is
        # load/unload only: RESTART stays Plexar's, because Plexar Studio still does
        # not own those containers.
        # "instances" / "reports" / "gpus" are Plexar-shaped reads that no other
        # provider serves. Plexar Studio KEEPS its own reporting; these are a second
        # source beside it, never a replacement -- and every Plexar figure
        # carries its own source label so the two are never silently merged.
        # "timeseries" is bucketed HISTORY, which "reports" (window totals)
        # structurally cannot provide -- so it is a separate promise, not an
        # implied part of the reporting one.
        "capabilities": ["models", "health", "instances", "reports", "gpus",
                         "timeseries", "model-control", "identity"],
    },
}
_DEFAULT_PROVIDER = "lmstudio-local"

# A capability is a PROMISE that the matching route will accept the call. Both
# model-control providers therefore advertise it conditionally:
#
#   LM Studio — load/unload runs through its `lms` CLI. No CLI on PATH (common
#   in a packaged sidecar) → no "model-control", so the UI hides the buttons
#   instead of offering a control that would always fail.
#
#   vLLM — there is no hot-swap API (one model per process, fixed by --model at
#   launch), so the only mechanism is restarting the process. Plexar Studio can only
#   do that for a container IT owns, i.e. the configured intent is on
#   (COCKPIT_MANAGED_VLLM=1, else settings.json providers.vllm.managed) AND the
#   double-bind guard did not hand ownership to an external process. When vLLM
#   is external (the default — neither source opts in), advertising
#   "model-control" was unconditional false advertising: the UI showed a
#   Restart/Swap button and the route answered 409 every single time.
_LMS_CLI = shutil.which("lms")
if _LMS_CLI:
    _PROVIDERS["lmstudio-local"]["capabilities"].append("model-control")


# Memoized providers.vllm.managed, resolved from settings.json AT MOST ONCE per
# process. The memo is not an optimisation, it is the semantics: the container
# is launched during startup, so the only honest moment to read the stored
# intent is startup. Re-reading it live would let a Settings save flip
# _vllm_is_managed() mid-process, which would (a) make the "model-control"
# capability list disagree with reality — nothing re-runs
# _refresh_vllm_model_control() on a settings write — and (b) advertise a
# restart for a container Plexar Studio never started. Freezing it keeps effective
# ownership changeable at exactly two moments, both of which already refresh the
# capability list: import and the startup double-bind probe.
#
# None = not resolved yet. _reset_vllm_managed_cache() exists for tests.
_VLLM_MANAGED_SETTING: bool | None = None


def _reset_vllm_managed_cache() -> None:
    """Drop the memoized settings.json intent (tests; never called at runtime)."""
    global _VLLM_MANAGED_SETTING
    _VLLM_MANAGED_SETTING = None


def _vllm_managed_setting(*, live: bool = False) -> bool:
    """providers.vllm.managed from settings.json.

    Read LAZILY (never at import of settings_store's data) and memoized, so the
    file is touched once. `live=True` bypasses the memo — used only by the
    ownership surface, which has to be able to say "you changed this and it has
    not taken effect yet".
    """
    global _VLLM_MANAGED_SETTING
    if live or _VLLM_MANAGED_SETTING is None:
        try:
            value = bool(
                settings_store.read_settings()
                .get("providers", {})
                .get("vllm", {})
                .get("managed", False)
            )
        except Exception:
            logger.warning("Could not read providers.vllm.managed; assuming off", exc_info=True)
            value = False
        if live:
            return value
        _VLLM_MANAGED_SETTING = value
    return _VLLM_MANAGED_SETTING


def _vllm_managed_intent(*, live: bool = False) -> bool:
    """The CONFIGURED intent to have Plexar Studio own vLLM — precedence, in order:

      1. COCKPIT_MANAGED_VLLM, when explicitly set (any non-empty value): it
         wins outright. An operator who exports the variable means it, and it is
         what CI/headless runs use — so "0" in the env is a hard off even with
         the toggle on, and "1" is a hard on even with the toggle off.
      2. Otherwise providers.vllm.managed from settings.json (the Settings ▸
         Providers ▸ vLLM toggle).

    Intent only. Whether Plexar Studio ACTUALLY owns the process is _vllm_is_managed(),
    which additionally defers to an external server holding the port.
    """
    if COCKPIT_MANAGED_VLLM:
        return COCKPIT_MANAGED_VLLM == "1"
    return _vllm_managed_setting(live=live)


def _vllm_is_managed() -> bool:
    """True when Plexar Studio owns the vLLM process's lifecycle.

    Two conditions, both required:
      * the configured intent is on — _vllm_managed_intent(): COCKPIT_MANAGED_VLLM
        when explicitly set, else settings.json's providers.vllm.managed. Both
        are read through module state so tests, the capability refresh and the
        restart route all see the same answer.
      * the startup double-bind guard did not find something already answering
        on the vLLM port. `start_managed_vllm` records that verdict in
        _MANAGED_VLLM["external"]; with the intent on but an external server
        already up, Plexar Studio is a pure observer and must not claim otherwise.
        This guard overrides BOTH config sources — it is the only one that
        reflects what is actually running.

    Single source of truth for the "model-control" capability, the `managed`
    flag on GET /api/local/providers, and the restart route's refusal.
    """
    if not _vllm_managed_intent():
        return False
    return not _MANAGED_VLLM.get("external", False)


def _vllm_ownership() -> dict:
    """Who owns vLLM right now, and whether the user is waiting on a restart.

    Three states the UI must be able to tell apart:
      * external — something else answers on the vLLM port. Turning the toggle
        on changes NOTHING until that process stops; a Plexar Studio restart will not
        help, so pending_restart is False.
      * pending_restart — the configured intent (live from env/settings.json)
        disagrees with what this process resolved at startup. The container is
        launched during startup, so the save is real but dormant.
      * settled — configured and effective agree.
    """
    external = bool(_MANAGED_VLLM.get("external", False))
    effective = _vllm_is_managed()
    configured = _vllm_managed_intent(live=True)
    source = "external" if external else ("env" if COCKPIT_MANAGED_VLLM else "settings")
    pending = (not external) and (configured != effective)
    if external:
        reason = (
            "An external vLLM is already answering on this port, so Plexar Studio defers to it "
            "and will keep doing so until that process stops. Restarting Plexar Studio will not "
            "change this."
        )
    elif pending and configured:
        reason = (
            "Saved. Plexar Studio starts the vLLM container during startup, so this takes effect "
            "the next time Plexar Studio restarts."
        )
    elif pending:
        reason = (
            "Saved. Plexar Studio still owns the container it started; it is released the next "
            "time Plexar Studio restarts."
        )
    elif effective:
        reason = "Plexar Studio owns this vLLM container."
    else:
        reason = "vLLM is external — start and stop it where you started it."
    return {
        "effective": effective,
        "configured": configured,
        "external": external,
        "source": source,
        "pending_restart": pending,
        "requires_restart": pending,
        "env_set": bool(COCKPIT_MANAGED_VLLM),
        "reason": reason,
    }


@app.get("/api/local/vllm/ownership")
async def get_vllm_ownership():
    """Ownership of the local vLLM process — see _vllm_ownership. Always 200."""
    return JSONResponse(_vllm_ownership())


# ── Retiring `vllm-local` (2026-07-31) ───────────────────
#
# `vllm-local` points DIRECT at a vLLM container on COCKPIT_VLLM_PORT. Plexar
# now owns vLLM lifecycle and publishes its containers loopback-only on a port
# it allocates itself, reachable ONLY through its gateway — deliberately, so
# nothing can bypass the gateway's auth, its request records, or the in-flight
# accounting a drain waits on. So for a Plexar-managed engine the direct path
# is not merely unused, it is structurally impossible to recreate.
#
# `vllm-local` and `plexar` are therefore NOT two views of one engine (which
# would argue for deduping them). One is the current architecture and the other
# is the thing it replaced. Left registered, it is a permanently unreachable
# provider row — and a red row that is always red teaches people to ignore red
# rows, which is the same argument the reporting honesty rules make.
#
# It is DEREGISTERED, not deleted: the managed-container lifecycle, the
# Prometheus adapter and the restart path all still work, and anyone genuinely
# running a direct vLLM keeps them by declaring so. Two ways back:
#   * managed intent on (COCKPIT_MANAGED_VLLM=1 / providers.vllm.managed) —
#     Plexar Studio launches that container itself, so the provider MUST exist;
#   * COCKPIT_VLLM_DIRECT=1 — an external direct vLLM that Plexar Studio does not own.
# Deleting the machinery outright is a separate, larger decision and is not
# taken here.
COCKPIT_VLLM_DIRECT = os.getenv("COCKPIT_VLLM_DIRECT", "")


def _register_vllm_local() -> None:
    """Put the direct-vLLM provider back. Idempotent."""
    _PROVIDERS.setdefault("vllm-local", _VLLM_LOCAL_PROVIDER)


def _retire_vllm_local_if_unused() -> None:
    """Drop the direct-vLLM provider unless someone actually declared one."""
    if COCKPIT_VLLM_DIRECT == "1" or _vllm_managed_intent():
        return _register_vllm_local()
    if _PROVIDERS.pop("vllm-local", None) is not None:
        logger.info(
            "vllm-local not registered: no direct vLLM declared "
            "(set COCKPIT_VLLM_DIRECT=1 to keep it). Plexar serves vLLM."
        )


_retire_vllm_local_if_unused()


def _refresh_vllm_model_control() -> None:
    """Sync vllm-local's "model-control" capability with _vllm_is_managed().

    Called at import and again after the managed-vLLM start attempt, because
    the double-bind guard can only resolve ownership once it has probed the
    port. Idempotent.
    """
    provider = _PROVIDERS.get("vllm-local")
    if provider is None:
        return
    caps = provider["capabilities"]
    if _vllm_is_managed():
        if "model-control" not in caps:
            caps.append("model-control")
    elif "model-control" in caps:
        caps.remove("model-control")

_PROVIDER_REQUIRED_KEYS = ("id", "label", "kind", "scope", "broker_url", "capabilities")


def _is_safe_provider_url(url) -> bool:
    """True when *url* parses to an http(s) scheme with a non-empty netloc.

    Guards the proxy against a malformed/malicious COCKPIT_PROVIDERS_FILE
    pointing broker_url/management_url at file://, gopher://, or other
    schemes urllib would happily "fetch" for us.
    """
    import urllib.parse

    if not isinstance(url, str):
        return False
    parsed = urllib.parse.urlsplit(url)
    return parsed.scheme in ("http", "https") and bool(parsed.netloc)


def _is_allowed_local_host(host) -> bool:
    """SSRF host allowlist shared by the endpoint setter and the persistence
    loader. True iff *host* is the literal "localhost" OR an IP literal that,
    after rejecting the dangerous ranges (unspecified / link-local / multicast /
    reserved) FIRST, is loopback or private (RFC-1918 / ULA).

    Non-IP, non-"localhost" hostnames are rejected to prevent DNS rebinding.
    Reject-first ordering mirrors set_provider_endpoint exactly — a link-local
    IPv4 also matches is_private in some stdlib versions.
    """
    import ipaddress

    if not isinstance(host, str):
        return False
    if host == "localhost":
        return True
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return False
    if ip.is_unspecified or ip.is_link_local or ip.is_multicast or ip.is_reserved:
        return False
    return bool(ip.is_loopback or ip.is_private)


def _load_providers_from_file(path: str) -> dict | None:
    """Parse COCKPIT_PROVIDERS_FILE into a {id: provider} map, or None on failure.

    Validated: each entry needs the required keys, and broker_url/
    management_url (when present) must be http(s) URLs with a host — all-or-
    nothing, same as the required-key check. Any parse/validation failure is
    the caller's cue to log a warning and keep the default registry.
    """
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
        entries = data["providers"]
        providers = {}
        for entry in entries:
            if not all(k in entry for k in _PROVIDER_REQUIRED_KEYS):
                return None
            if not _is_safe_provider_url(entry["broker_url"]):
                return None
            if "management_url" in entry and not _is_safe_provider_url(entry["management_url"]):
                return None
            providers[entry["id"]] = entry
        if not providers:
            return None
        return providers
    except Exception:
        return None


_providers_file = os.getenv("COCKPIT_PROVIDERS_FILE")
if _providers_file:
    _loaded = _load_providers_from_file(_providers_file)
    if _loaded is not None:
        _PROVIDERS = _loaded
        _DEFAULT_PROVIDER = next(iter(_PROVIDERS))
    else:
        logger.warning(
            "COCKPIT_PROVIDERS_FILE=%s failed to parse/validate; keeping default provider registry",
            _providers_file,
        )


# ── Configurable local-provider endpoints (persisted) ────
#
# The browser may reconfigure a LOCAL provider's endpoint (host:port). The
# server proxies to whatever URL is stored, so this is an SSRF surface — the
# setter route (POST /api/local/{id}/endpoint) does the validation. Here we
# only persist/restore the *already-validated* result. Config lives beside the
# managed-broker state at ~/.claude-cockpit/.
_PROVIDER_ENDPOINTS_FILE = str(app_paths.data_path("provider-endpoints.json"))


def _load_provider_endpoints() -> dict:
    """Read the {provider_id: url} map. Returns {} on missing/parse error."""
    try:
        with open(_PROVIDER_ENDPOINTS_FILE, "r", encoding="utf-8") as f:
            data = json.load(f)
        if not isinstance(data, dict):
            logger.warning(
                "provider-endpoints.json is not a JSON object; ignoring"
            )
            return {}
        return data
    except FileNotFoundError:
        logger.debug("No provider-endpoints.json at %s", _PROVIDER_ENDPOINTS_FILE)
        return {}
    except Exception:
        logger.warning(
            "Failed to read %s; ignoring persisted endpoints",
            _PROVIDER_ENDPOINTS_FILE,
            exc_info=True,
        )
        return {}


def _save_provider_endpoints(mapping: dict) -> None:
    """Best-effort write of the {provider_id: url} map. Never raises."""
    try:
        os.makedirs(os.path.dirname(_PROVIDER_ENDPOINTS_FILE), exist_ok=True)
        with open(_PROVIDER_ENDPOINTS_FILE, "w", encoding="utf-8") as f:
            json.dump(mapping, f, indent=2)
    except Exception:
        logger.error(
            "Failed to persist provider endpoints to %s",
            _PROVIDER_ENDPOINTS_FILE,
            exc_info=True,
        )


# ── Configurable vLLM models directory (persisted) ────────
#
# Operator-facing config, same trust level as COCKPIT_PROVIDERS_FILE, but the
# HTTP setter still validates every path from the browser (see
# set_vllm_models_dir) since it drives a filesystem scan. Persisted beside the
# provider-endpoints file above.
_VLLM_MODELS_DIR_FILE = str(app_paths.data_path("vllm-models-dir.json"))
_VLLM_MODELS_DIR_MAX_LEN = 4096


def _load_vllm_models_dir() -> str:
    """Read the persisted host models-dir path. Returns "" on missing/parse error."""
    try:
        with open(_VLLM_MODELS_DIR_FILE, "r", encoding="utf-8") as f:
            data = json.load(f)
        path = data.get("path") if isinstance(data, dict) else None
        return path if isinstance(path, str) else ""
    except FileNotFoundError:
        logger.debug("No vllm-models-dir.json at %s", _VLLM_MODELS_DIR_FILE)
        return ""
    except Exception:
        logger.warning(
            "Failed to read %s; ignoring persisted models dir",
            _VLLM_MODELS_DIR_FILE,
            exc_info=True,
        )
        return ""


def _save_vllm_models_dir(path: str) -> None:
    """Best-effort write of the models-dir path. Never raises."""
    try:
        os.makedirs(os.path.dirname(_VLLM_MODELS_DIR_FILE), exist_ok=True)
        with open(_VLLM_MODELS_DIR_FILE, "w", encoding="utf-8") as f:
            json.dump({"path": path}, f, indent=2)
    except Exception:
        logger.error(
            "Failed to persist vLLM models dir to %s",
            _VLLM_MODELS_DIR_FILE,
            exc_info=True,
        )


def apply_persisted_vllm_models_dir() -> None:
    """Override _vllm_models_dir from the persisted config at startup.

    Re-validates the persisted path the same way the PUT route does — a bad or
    stale config file must never block startup, and a path that has since
    disappeared/changed type on disk must not be silently trusted.
    """
    global _vllm_models_dir, _vllm_models_dir_mount, _vllm_models_dir_raw

    persisted = _load_vllm_models_dir()
    if not persisted:
        return
    ok, _error, mount_path, scan_path = _validate_models_dir(persisted)
    if not ok:
        logger.warning("ignoring unsafe/stale persisted vLLM models dir: %s", persisted)
        return
    _vllm_models_dir = scan_path
    _vllm_models_dir_mount = mount_path
    _vllm_models_dir_raw = persisted
    logger.info(
        "Applied persisted vLLM models dir: raw=%s mount=%s scan=%s",
        persisted, mount_path, scan_path,
    )


_QUANT_HINTS = ("awq", "gptq", "int4", "int8", "fp8", "q4", "q8")


def _sniff_quantization(name: str) -> str | None:
    """Best-effort quantization guess from a model directory name. None if unknown."""
    lowered = name.lower()
    for hint in _QUANT_HINTS:
        if hint in lowered:
            return hint
    return None


_WSL_DISTRO_CACHE: dict[str, str | None] = {}


def _detect_wsl_distro() -> str | None:
    """Best-effort default WSL distro name via `wsl -l -q`, cached after the
    first call (successful or not -- a failure here is almost certainly
    environmental, i.e. WSL not installed, and retrying every request just
    adds latency).

    Returns None on any failure (WSL missing, timeout, unparsable output);
    callers must degrade gracefully rather than rejecting the models-dir path
    outright -- the docker bind-mount may still work even if Plexar Studio can't
    enumerate it from Windows.
    """
    if "name" in _WSL_DISTRO_CACHE:
        return _WSL_DISTRO_CACHE["name"]
    name = None
    try:
        result = subprocess.run(
            ["wsl", "-l", "-q"], capture_output=True, timeout=5,
        )
        raw = result.stdout or b""
        for encoding in ("utf-16-le", "utf-8"):
            try:
                text = raw.decode(encoding)
            except Exception:
                continue
            lines = [ln.strip().strip("\x00") for ln in text.splitlines()]
            lines = [ln for ln in lines if ln]
            if lines:
                name = lines[0]
                break
    except Exception:
        logger.debug("WSL distro detection failed", exc_info=True)
        name = None
    _WSL_DISTRO_CACHE["name"] = name
    return name


def _derive_models_dir_paths(raw_path: str) -> tuple[str, str]:
    """Return (mount_path, scan_path) for a models-dir input.

    docker (via _vllm_docker_argv) runs INSIDE WSL on Windows, so the bind
    mount source must be a WSL/Linux-style path; Python (running natively on
    Windows) needs a Windows-visible path to enumerate. On POSIX platforms
    there is no split -- both are the raw path, unchanged from before.

    Two accepted input shapes on Windows:
      - WSL/POSIX-style ("/home/lenbo/models"): this already IS the mount
        path docker needs. The scan path is derived as the UNC form
        \\\\wsl$\\<distro>\\home\\lenbo\\models (verified listable from
        Windows Explorer/Python) using the default WSL distro name.
      - Windows-style ("C:\\models"): this already IS the scan path. The
        mount path is derived as /mnt/c/models (lowercase drive letter),
        the standard WSL mapping into a Windows drive.
    """
    if sys.platform != "win32":
        return raw_path, raw_path

    if raw_path.startswith("/"):
        mount_path = raw_path
        distro = _detect_wsl_distro()
        if distro is None:
            scan_path = ""  # undeterminable -- caller treats as unscannable
        else:
            scan_path = f"\\\\wsl$\\{distro}" + raw_path.replace("/", "\\")
        return mount_path, scan_path

    # Windows-style: "C:\models\sub" -> "/mnt/c/models/sub"
    drive, _, rest = raw_path.partition(":")
    mount_path = "/mnt/" + drive.lower() + rest.replace("\\", "/")
    return mount_path, raw_path


def _validate_models_dir(raw_path: str) -> tuple[bool, str | None, str | None, str | None]:
    """Validate a browser-supplied filesystem path for the vLLM models dir.

    Returns (ok, error_message, mount_path, scan_path). This is a filesystem
    path coming straight from the browser, so it is validated defensively
    even though it is operator-facing config:
      - must be a non-empty string, under _VLLM_MODELS_DIR_MAX_LEN chars
      - must not contain a NUL byte
      - must be an ABSOLUTE path (WSL/POSIX-style OR Windows-style on
        win32; POSIX-absolute only on POSIX platforms)
      - the SCAN path (see _derive_models_dir_paths) is resolved
        (Path.resolve()) and re-checked as an existing directory -- closes
        off traversal games where the pre-resolve string looks fine but
        resolves somewhere else entirely. EXCEPTION: a WSL-style path whose
        distro can't be detected is accepted anyway with an empty scan path
        -- the mount may still be valid even though Plexar Studio can't verify it.
    """
    if not isinstance(raw_path, str) or not raw_path:
        return False, "path must be a non-empty string", None, None
    if len(raw_path) > _VLLM_MODELS_DIR_MAX_LEN:
        return False, f"path must be at most {_VLLM_MODELS_DIR_MAX_LEN} characters", None, None
    if "\x00" in raw_path:
        return False, "path must not contain a NUL byte", None, None

    if sys.platform == "win32":
        is_wsl_style = raw_path.startswith("/")
        is_windows_style = Path(raw_path).is_absolute()  # drive-letter or UNC
        if not (is_wsl_style or is_windows_style):
            return False, "path must be absolute", None, None

        mount_path, scan_path = _derive_models_dir_paths(raw_path)

        if is_wsl_style and not scan_path:
            return True, None, mount_path, ""

        try:
            resolved = Path(scan_path).resolve(strict=False)
        except Exception:
            logger.debug("Failed to resolve models dir %r", scan_path, exc_info=True)
            return False, "path could not be resolved", None, None
        if not resolved.is_dir():
            return False, "path does not exist or is not a directory", None, None
        # For WSL-style input, mount_path is kept exactly as typed (it's
        # already docker-ready); only the scan side gets resolved. For
        # Windows-style input, mount_path was derived from the raw string,
        # and the scan side is the resolved Windows path.
        return True, None, mount_path, str(resolved)

    # POSIX: no WSL split -- mount and scan are the same resolved path,
    # exactly the pre-existing behavior.
    p = Path(raw_path)
    if not p.is_absolute():
        return False, "path must be absolute", None, None
    try:
        resolved = p.resolve(strict=False)
    except Exception:
        logger.debug("Failed to resolve models dir %r", raw_path, exc_info=True)
        return False, "path could not be resolved", None, None
    if not resolved.is_dir():
        return False, "path does not exist or is not a directory", None, None
    return True, None, str(resolved), str(resolved)


def _scan_vllm_models_dir() -> list[dict]:
    """Best-effort scan of _vllm_models_dir's immediate subdirectories.

    Each entry that looks like a model directory (contains config.json, or --
    failing that -- is simply any subdirectory) becomes a disk-only catalog
    entry. Never raises; an unreadable/unset dir yields [].

    The "id" is the CONTAINER path ("/models/<name>") since that's what a
    vLLM --model restart arg needs (see _vllm_docker_argv's bind mount); the
    "host_path" is the real path on disk, kept around for display only.
    """
    if not _vllm_models_dir:
        return []
    try:
        base = Path(_vllm_models_dir)
        if not base.is_dir():
            return []
        entries = []
        for child in sorted(base.iterdir()):
            if not child.is_dir():
                continue
            entries.append({
                "id": f"/models/{child.name}",
                "name": child.name,
                "host_path": str(child),
                "state": "available",
                "quantization": _sniff_quantization(child.name),
                "arch": None,
                "max_context_length": None,
                # Disk-scanned entries already ARE the container path (the
                # scanner computes it as "/models/<name>") -- same value as
                # "id", included for shape consistency with served entries.
                "container_path": f"/models/{child.name}",
            })
        return entries
    except Exception:
        logger.debug("Failed to scan vLLM models dir %s", _vllm_models_dir, exc_info=True)
        return []


def apply_persisted_endpoints() -> None:
    """Override management_url/broker_url from the persisted config at startup.

    Only LOCAL providers present in the registry are touched, and only when the
    persisted URL is http(s) AND its host passes the SAME allowlist as the
    endpoint setter (_is_allowed_local_host) — closing the crafted-json /
    arbitrary-host bypass at load. Defensive — a bad config file must never
    block startup.
    """
    import urllib.parse

    mapping = _load_provider_endpoints()
    for provider_id, url in mapping.items():
        provider = _PROVIDERS.get(provider_id)
        if provider is None:
            logger.debug("Persisted endpoint for unknown provider %s ignored", provider_id)
            continue
        if provider.get("scope") != "local":
            logger.debug("Persisted endpoint for non-local provider %s ignored", provider_id)
            continue
        parsed = urllib.parse.urlsplit(url) if isinstance(url, str) else None
        if parsed is None or parsed.scheme not in ("http", "https") or not _is_allowed_local_host(parsed.hostname):
            logger.warning(
                "ignoring unsafe persisted endpoint for %s: %s", provider_id, url
            )
            continue
        provider["management_url"] = url
        provider["broker_url"] = url
        logger.info("Applied persisted endpoint for provider %s: %s", provider_id, url)


def _endpoint_hint(p: dict) -> str | None:
    """Display-only host:port for a LOCAL provider, so the UI can tell the user
    where to boot the service ("vLLM · 127.0.0.1:8001 · offline").

    LOCAL scope only. Returns just the netloc (host:port) -- never the scheme,
    path, query, or auth, which stay server-side (the SSRF stance is about not
    leaking full/controllable URLs, not a bare localhost host:port the user runs
    themselves). Remote providers get None.
    """
    if p.get("scope") != "local":
        return None
    import urllib.parse
    parsed = urllib.parse.urlsplit(p.get("management_url") or p.get("broker_url") or "")
    host = parsed.hostname  # .hostname (not .netloc) drops any user:pass@ userinfo
    if not host:
        return None
    return f"{host}:{parsed.port}" if parsed.port else host


def _provider_managed(p: dict) -> bool:
    """True when Plexar Studio owns this provider's service lifecycle.

    Resolved from the SAME determination each subsystem already uses, never a
    second guess:
      * vLLM → _vllm_is_managed(), the same call that gates the
        "model-control" capability and the restart route's refusal.
    Everything else (remote scope, LM Studio, a provider from
    COCKPIT_PROVIDERS_FILE pointing at somebody else's server) is external by
    definition.

    **vLLM IS NOW THE ONLY MANAGED KIND.** The lane broker was the other one --
    Studio ran it in-process and reported `managed: true` for it -- and it is
    removed (T11). LM Studio has always been somebody else's process: Studio
    never started it and cannot restart it, so `false` here is the truth and
    not a gap.

    A boolean only — no URL, no auth. The UI uses it to EXPLAIN ("external
    process — restart it where you started it") instead of guessing.
    """
    if p.get("scope") != "local":
        return False
    if p.get("kind") == "vllm":
        return _vllm_is_managed()
    return False


def _provider_key_state(p: dict) -> dict:
    """Whether this provider takes a credential, and whether one is set.

    Two booleans, no secret: `needs_key` is a property of the BACKEND KIND and
    `configured` says only that a non-empty value exists, never what it is or
    whether the provider accepts it. Whether a key WORKS is what
    /api/local/{id}/models already answers with `authorized`, and the picker
    must keep telling those apart -- a rejected key and a missing one send the
    user to opposite fixes.

    `needs_key` is TRUE for Plexar even though a loopback, unproxied Plexar
    needs no credential at all. It means "this backend has a credential the
    user can set", not "this backend will refuse you without one" -- so the
    picker uses it only to explain an absence it has ALREADY observed, never to
    put an "add a key" prompt over a keyless rig that is serving fine.
    """
    if p.get("scope") != "local":
        return {"needs_key": False, "configured": True}
    if p.get("kind") == "plexar":
        _url, auth = _plexar_config()
        return {"needs_key": True, "configured": bool(auth.get("bearer"))}
    return {"needs_key": False, "configured": True}


@app.get("/api/local/providers")
async def get_local_providers():
    """List registered providers -- full URLs and auth are never sent to the
    browser; local providers carry a display-only host:port endpoint_hint and a
    `managed` boolean saying whether Plexar Studio owns that service's lifecycle."""
    def _rows() -> list[dict]:
        rows = []
        for p in _PROVIDERS.values():
            # Refreshed first so a plexar entry carries the URL and credential
            # the user configured -- the probe below dials it.
            resolved = _require_provider(p["id"]) or p
            # This whole function runs in a to_thread (see below), so it is the
            # right place to pay for the blocking scope probe -- and it is the
            # call the frontend makes on mount, so the cache is warm before any
            # capability-gated surface is rendered.
            if p.get("kind") == "plexar":
                _plexar_scope_refresh(resolved)
                resolved = _require_provider(p["id"]) or p
            rows.append({
                "id": p["id"],
                "label": p["label"],
                "kind": p["kind"],
                "scope": p["scope"],
                # The NARROWED view, not the raw registry list. The frontend
                # builds its surfaces off this payload, so publishing the
                # declared set here would re-offer every page the credential
                # cannot use -- the narrowing would exist and change nothing a
                # user sees.
                "capabilities": resolved["capabilities"],
                "endpoint_hint": _endpoint_hint(p),
                "managed": _provider_managed(p),
                # true / false / null -- null is UNKNOWN and must never be
                # rendered as "no". See _probe_responses_api.
                "responses_api": (
                    _probe_responses_api(resolved) if p.get("scope") == "local" else None
                ),
                **_provider_key_state(p),
            })
        return rows

    # The probe is a blocking HTTP call per local provider (cached 5 min), and
    # no route in this file may be a plain `def` or block the loop -- see the
    # event-loop hygiene rule in CLAUDE.md.
    return JSONResponse({"providers": await asyncio.to_thread(_rows)})




class _NoRedirect(_urllib_request.HTTPRedirectHandler):
    """Refuse to follow HTTP 3xx redirects on server-side proxy fetches.

    SSRF hardening: a validated loopback/private endpoint could otherwise 302 us
    to an arbitrary (e.g. cloud-metadata) URL. Returning None makes urllib raise
    the 3xx as an HTTPError, which the fetch helpers' callers already treat as
    unreachable/error — the correct safe outcome.
    """

    def redirect_request(self, *args, **kwargs):
        return None


_NO_REDIRECT_OPENER = _urllib_request.build_opener(_NoRedirect)


def _broker_get(path: str, query: str = "", base_url: str | None = None) -> dict:
    """GET {base_url}{path}?{query} and return the parsed JSON.

    **THE NAME IS A FOSSIL AND IT IS DELIBERATE.** This is the generic
    provider-GET helper, not a lane-broker client: it is what reads vLLM's
    ``/v1/models``, Prometheus's ``/api/v1/query_range`` and every registered
    provider's routes. It was only ever *named* for the broker because the
    broker was its first caller. Renaming it is a mechanical sweep across
    every call site and the tests that monkeypatch it BY NAME, which is a
    separate change from removing the broker (T11) and was not folded in.

    ``base_url`` is REQUIRED in practice -- it used to default to the broker's
    address, and with the broker gone there is no sensible default left. A
    caller that omits it is a bug, so it raises rather than quietly reading
    from a dead port. Blocking (urllib); callers run it via
    ``asyncio.to_thread`` so it never blocks the event loop. Raises on any
    transport/parse error; route handlers translate that into a 503 so the
    best-effort frontend poller can silently swallow an offline provider.
    """
    import urllib.request

    if not base_url:
        raise ValueError("_broker_get requires an explicit base_url")
    url = f"{base_url}{path}"
    if query:
        url += f"?{query}"
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    with _NO_REDIRECT_OPENER.open(req, timeout=_LOCAL_PROVIDER_TIMEOUT) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _models_path(provider: dict) -> str:
    """Return the model-catalog path for *provider*'s management plane.

    LM Studio exposes its richer catalog at /api/v0/models; everything else
    (vLLM and any OpenAI-compatible server) uses the standard /v1/models.
    """
    return "/api/v0/models" if provider.get("kind") == "lmstudio" else "/v1/models"


def _mgmt_get(provider: dict, path: str) -> dict:
    """GET {provider[management_url]}{path} and return the parsed JSON.

    Sibling of ``_broker_get`` for the management-plane URL (e.g. LM Studio's
    REST API) rather than the broker. Same blocking/monkeypatch/timeout shape.
    """
    import urllib.request

    url = f"{provider['management_url']}{path}"
    # THE CREDENTIAL BELONGS HERE TOO. This helper predates any authenticated
    # provider and sent only an Accept header, so every route through it
    # (/models, /health) reached an authenticated Plexar anonymously, got a
    # 401, and reported a healthy engine as UNREACHABLE — while /identity,
    # which goes via plexar_client, authenticated fine. The two disagreeing was
    # the symptom.
    #
    # auth_headers is reused rather than reimplemented so the both-or-neither
    # rule for the Cloudflare pair holds on this path as well; a provider with
    # no auth block gets exactly the old headers back.
    req = urllib.request.Request(
        url, headers=plexar_client.auth_headers(provider.get("auth"))
    )
    with _NO_REDIRECT_OPENER.open(req, timeout=_LOCAL_PROVIDER_TIMEOUT) as resp:
        return json.loads(resp.read().decode("utf-8"))


# ── Which wire protocol does this engine speak? (Codex support) ──
#
# THE CODEX HARNESS NEEDS THE RESPONSES API, AND THIS IS MEASURED, NOT ASSUMED.
# Studio refused every local provider under Codex on the stated grounds that
# "Codex speaks only the Responses API; LM Studio / vLLM / Plexar serve Chat
# Completions". Half of that is still true -- the CLI rejects
# `wire_api = "chat"` outright, verified against codex-cli 0.153.4 -- and half
# went stale: vLLM gained a Responses endpoint and Plexar passes it through, so
# a live rig answers POST /v1/responses with a proper response object and
# `codex` drives it end to end. The refusal was defending a premise that had
# stopped being true, which is the DEC-36/R38 failure exactly: a number nobody
# re-measured after the world moved.
#
# So the question is asked of the engine instead of inferred from its kind.
# GET /v1/responses is used as the probe because it is SIDE-EFFECT FREE: a POST
# would bill a real generation just to find out whether a route exists. The
# route answering "wrong method" is proof it is there.
#
#   200 / 405  -> the route exists          -> True
#   404        -> the route is absent       -> False
#   anything else (timeout, 5xx, refused)   -> None, meaning UNKNOWN
#
# UNKNOWN IS NOT FALSE. A provider that could not be reached has told us nothing
# about its protocols, and rendering that as "does not support Codex" is the
# same false claim about machine state that `authorized` exists to avoid. Only a
# measured False may disable the Codex pairing; None leaves it offered.
#
# NOTE, stated because it is not yet verified: the 404 arm is reasoned, not
# observed. No Chat-Completions-only engine was running on this machine when
# this was written, so the negative case has never been seen in the wild. If a
# real one turns out to answer something other than 404 for an absent route,
# this lands in UNKNOWN and stays offered -- which is the safe direction.
_RESPONSES_PROBE_TTL = 300.0
_responses_probe_cache: dict[str, tuple[float, bool | None]] = {}


def _probe_responses_api(provider: dict) -> bool | None:
    """True / False / None -- see the block comment above. Cached, best-effort."""
    import urllib.error
    import urllib.request

    provider_id = provider.get("id") or ""
    now = _time.monotonic()
    cached = _responses_probe_cache.get(provider_id)
    if cached and (now - cached[0]) < _RESPONSES_PROBE_TTL:
        return cached[1]

    base = (provider.get("management_url") or "").rstrip("/")
    verdict: bool | None = None
    if base:
        req = urllib.request.Request(
            f"{base}/v1/responses",
            headers=plexar_client.auth_headers(provider.get("auth")),
        )
        try:
            with _NO_REDIRECT_OPENER.open(req, timeout=_LOCAL_PROVIDER_TIMEOUT) as resp:
                verdict = resp.getcode() in (200, 405)
        except urllib.error.HTTPError as exc:
            if exc.code == 404:
                verdict = False
            elif exc.code in (200, 405):
                verdict = True
            else:
                # 401/403 mean the credential is the problem, NOT that the route
                # is missing -- a refusal is not an absence, the same rule the
                # models route already follows.
                verdict = None
        except (urllib.error.URLError, OSError, ValueError):
            logger.debug("Responses-API probe failed for %s", provider_id, exc_info=True)
            verdict = None

    _responses_probe_cache[provider_id] = (now, verdict)
    return verdict


# ── vLLM /metrics adapter (Prometheus → the metrics contract) ──
#
# vLLM exports a Prometheus
# text-exposition /metrics endpoint. This adapter scrapes it and reshapes it
# into the same contract the broker's /metrics returns, so a vLLM provider can
# carry the `metrics` capability and light up the Routing & Reporting dashboard
# exactly like the broker-fronted providers.
#
# HONESTY BOUNDARIES (surfaced in the payload, not hidden):
#   - vLLM counters are cumulative SINCE SERVER START -- there is no 24h/session
#     windowing, so `window_exact` is True only for "lifetime".
#   - by_session/by_agent/by_lane_class are empty: vLLM tags samples by
#     model_name only, not by client/agent/lane class.


def _http_get_text(url: str, timeout: float | None = None) -> str:
    """GET *url* and return the raw response body as text (no JSON parse).

    Used for scraping Prometheus text-exposition endpoints (vLLM /metrics).
    Same no-redirect / blocking / monkeypatch-friendly shape as ``_broker_get``.
    """
    import urllib.request

    req = urllib.request.Request(url, headers={"Accept": "text/plain"})
    with _NO_REDIRECT_OPENER.open(req, timeout=timeout or _LOCAL_PROVIDER_TIMEOUT) as resp:
        return resp.read().decode("utf-8", "replace")


def _split_labels(label_str: str) -> list:
    """Split a Prometheus label block ``a="1",b="2"`` on commas OUTSIDE quotes.

    Naive ``str.split(",")`` would break on a comma inside a quoted value (e.g.
    a model path); this respects quotes.
    """
    pairs, buf, in_q = [], [], False
    for ch in label_str:
        if ch == '"':
            in_q = not in_q
            buf.append(ch)
        elif ch == "," and not in_q:
            pairs.append("".join(buf))
            buf = []
        else:
            buf.append(ch)
    if "".join(buf).strip():
        pairs.append("".join(buf))
    return pairs


def _parse_prometheus(text: str) -> dict:
    """Parse Prometheus text-exposition format into {name: [(labels, value), ...]}.

    Minimal and dependency-free: skips ``# HELP``/``# TYPE`` comment lines,
    splits each sample into metric name, optional ``{label="v",...}`` set, and a
    float value. Malformed lines are skipped rather than raising -- a scrape is
    best-effort telemetry.
    """
    out: dict = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "{" in line:
            name, rest = line.split("{", 1)
            label_str, _, val_str = rest.rpartition("}")
        else:
            parts = line.split()
            if len(parts) < 2:
                continue
            name, label_str, val_str = parts[0], "", parts[1]
        name = name.strip()
        val_str = val_str.strip().split()[0] if val_str.strip() else ""
        try:
            value = float(val_str)
        except ValueError:
            continue
        labels = {}
        for pair in _split_labels(label_str):
            if "=" in pair:
                k, v = pair.split("=", 1)
                labels[k.strip()] = v.strip().strip('"')
        out.setdefault(name, []).append((labels, value))
    return out


def _hist_sum_count(samples: dict, base: str) -> tuple:
    """Return (sum, count) totalled across all label sets for a histogram."""
    total = sum(v for _, v in samples.get(base + "_sum", []))
    count = sum(v for _, v in samples.get(base + "_count", []))
    return total, count


def _hist_quantile(samples: dict, base: str, q: float):
    """Approximate the *q*-quantile (0..1) of a Prometheus histogram by linear
    interpolation across cumulative ``_bucket{le=...}`` counts.

    Returns the value in the histogram's native unit (seconds for vLLM latency
    histograms), or None if the histogram is absent/empty. Buckets are summed
    across label sets (vLLM tags by model_name; we aggregate the whole server).
    """
    def _le(x):
        return float("inf") if x in ("+Inf", "Inf") else float(x)

    buckets: dict = {}
    for labels, v in samples.get(base + "_bucket", []):
        le = labels.get("le")
        if le is None:
            continue
        buckets[le] = buckets.get(le, 0.0) + v
    if not buckets:
        return None
    ordered = sorted(buckets.items(), key=lambda kv: _le(kv[0]))
    total = ordered[-1][1]
    if total <= 0:
        return None
    target = q * total
    prev_le, prev_c = 0.0, 0.0
    for le_str, cum in ordered:
        if cum >= target:
            le = _le(le_str)
            if le == float("inf"):
                return prev_le or None
            if cum == prev_c:
                return le
            frac = (target - prev_c) / (cum - prev_c)
            return prev_le + frac * (le - prev_le)
        prev_le, prev_c = _le(le_str), cum
    return None


def _vllm_metrics(base_url: str, window: str) -> dict:
    """Scrape vLLM's Prometheus /metrics and map it into the broker's metrics
    contract shape. Raises on transport error (route handler -> 503)."""
    s = _parse_prometheus(_http_get_text(base_url + "/metrics"))

    def _sum(name):
        return sum(v for _, v in s.get(name, []))

    runs = int(_sum("vllm:request_success_total"))
    pt = int(_sum("vllm:prompt_tokens_total"))
    ct = int(_sum("vllm:generation_tokens_total"))

    # The served model name rides on every counter's labels; surface it so the
    # reporting UI can subtitle the vLLM backend column.
    served_model = None
    for _name in ("vllm:generation_tokens_total", "vllm:prompt_tokens_total", "vllm:request_success_total"):
        for labels, _v in s.get(_name, []):
            if labels.get("model_name"):
                served_model = labels["model_name"]
                break
        if served_model:
            break

    e2e_sum, _e2e_count = _hist_sum_count(s, "vllm:e2e_request_latency_seconds")
    # Per-output-token histogram was renamed across vLLM versions
    # (time_per_output_token_seconds -> request_time_per_output_token_seconds);
    # accept whichever this build exposes.
    tpot_sum, tpot_count = _hist_sum_count(s, "vllm:request_time_per_output_token_seconds")
    if tpot_count == 0:
        tpot_sum, tpot_count = _hist_sum_count(s, "vllm:time_per_output_token_seconds")

    tps_avg = round(ct / e2e_sum, 2) if e2e_sum > 0 and ct else None
    decode_avg = round(tpot_count / tpot_sum, 2) if tpot_sum > 0 else None

    def _ms(name, q):
        v = _hist_quantile(s, name, q)
        return round(v * 1000, 1) if v is not None else None

    # Live in-engine queue depth + KV headroom (vLLM's own continuous-batching
    # state -- NOT the broker's lane queue). running = decoding now; waiting =
    # admitted-but-parked (no free KV slot). kv_cache_max_concurrency is how many
    # FULL max_model_len contexts the KV can hold at once -- the real swarm limit.
    kv_pct_samples = s.get("vllm:kv_cache_usage_perc", [])
    kv_pct = round(kv_pct_samples[0][1] * 100, 1) if kv_pct_samples else None
    kv_tokens = None
    max_conc = None
    cfg = s.get("vllm:cache_config_info", [])
    if cfg:
        cfg_labels = cfg[0][0]
        _tok = cfg_labels.get("kv_cache_size_tokens", "")
        if _tok.isdigit():
            kv_tokens = int(_tok)
        try:
            max_conc = round(float(cfg_labels.get("kv_cache_max_concurrency")), 2)
        except (TypeError, ValueError):
            max_conc = None
    engine = {
        "running": int(_sum("vllm:num_requests_running")),
        "waiting": int(_sum("vllm:num_requests_waiting")),
        "kv_cache_pct": kv_pct,
        "kv_cache_tokens": kv_tokens,
        "max_concurrency": max_conc,
    }

    # Per-request context sizes (for worker-card tuning): how big are the prompts
    # we actually send (IN) and the completions we actually get (OUT). avg is
    # exact (sum/count); p95 is the histogram's practical-max (coarse at the top
    # bucket, so a floor). model ceiling comes from /v1/models via the caller.
    def _avg(base):
        tot, cnt = _hist_sum_count(s, base)
        return int(round(tot / cnt)) if cnt else None

    def _p95_tokens(base):
        v = _hist_quantile(s, base, 0.95)
        return int(round(v)) if v is not None else None

    context = {
        "in": {"avg": _avg("vllm:request_prompt_tokens"), "p95": _p95_tokens("vllm:request_prompt_tokens")},
        "out": {"avg": _avg("vllm:request_generation_tokens"), "p95": _p95_tokens("vllm:request_generation_tokens")},
        "model_max": None,  # filled by the caller from /v1/models (ceiling)
    }

    return {
        "window": window,
        "engine": engine,
        "context": context,
        "window_exact": window == "lifetime",
        "source": "vllm-prometheus",
        "served_model": served_model,
        "note": "vLLM counters are cumulative since server start; time windows are not applied.",
        "persisted": False,
        "runs_total": runs,
        "prompts_total": runs,  # vLLM has no distinct X-Trace-Id / prompt concept
        "tokens_total": {"prompt": pt, "completion": ct},
        "tokens_per_sec": {"current": None, "avg": tps_avg},
        "decode_tokens_per_sec": {"current": None, "avg": decode_avg, "p50": None},
        "ttft_ms": {
            "p50": _ms("vllm:time_to_first_token_seconds", 0.50),
            "p95": _ms("vllm:time_to_first_token_seconds", 0.95),
        },
        "queue_wait_ms": {
            "p50": _ms("vllm:request_queue_time_seconds", 0.50),
            "p95": _ms("vllm:request_queue_time_seconds", 0.95),
        },
        "run_time_ms": {
            "p50": _ms("vllm:e2e_request_latency_seconds", 0.50),
            "p95": _ms("vllm:e2e_request_latency_seconds", 0.95),
        },
        "by_session": [],
        "by_agent": [],
        "by_lane_class": [],
    }


# ── vLLM metrics persistence (crude, DB-free dataset) ─────
#
# vLLM's Prometheus counters reset to zero on every container restart, so a
# restart would otherwise lose all history. Plexar Studio persists them under
# ~/.claude-cockpit/ as a plain dataset the user can open directly:
#   vllm-metrics.jsonl        -- append-only, one timestamped sample per line
#   vllm-metrics-rollup.json  -- running lifetime total, reset-detected
# The rollup "banks" the last-seen totals whenever a counter drops (= restart),
# so the reported lifetime survives restarts and downtime. Single writer: the
# background sampler loop (via _record_vllm_sample). The /metrics read path only
# OVERLAYS the persisted baseline (read-only) and honors an un-banked reset so
# the number never dips in the window before the next sample.

_VLLM_METRICS_DIR = str(app_paths.data_dir())
_VLLM_METRICS_LOG = os.path.join(_VLLM_METRICS_DIR, "vllm-metrics.jsonl")
_VLLM_METRICS_ROLLUP = os.path.join(_VLLM_METRICS_DIR, "vllm-metrics-rollup.json")
_VLLM_SAMPLE_INTERVAL = float(os.getenv("COCKPIT_VLLM_SAMPLE_INTERVAL", "60"))
_VLLM_COUNTER_KEYS = ("runs", "prompt", "completion")


def _now_iso() -> str:
    import datetime

    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def _raw_counters(m: dict) -> dict:
    """Extract the three cumulative counters from a live _vllm_metrics dict."""
    tt = m.get("tokens_total") or {}
    return {
        "runs": int(m.get("runs_total") or 0),
        "prompt": int(tt.get("prompt") or 0),
        "completion": int(tt.get("completion") or 0),
    }


def _load_vllm_rollup() -> dict:
    """Read the rollup; a fresh (zeroed) rollup on missing/parse error."""
    try:
        with open(_VLLM_METRICS_ROLLUP, "r", encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, dict):
            return data
    except FileNotFoundError:
        pass
    except Exception:
        logger.warning("Failed to read %s; starting fresh", _VLLM_METRICS_ROLLUP, exc_info=True)
    return {"carried": {k: 0 for k in _VLLM_COUNTER_KEYS}, "last_raw": None}


def _save_vllm_rollup(rollup: dict) -> None:
    """Best-effort write of the rollup. Never raises."""
    try:
        os.makedirs(_VLLM_METRICS_DIR, exist_ok=True)
        with open(_VLLM_METRICS_ROLLUP, "w", encoding="utf-8") as f:
            json.dump(rollup, f, indent=2)
    except Exception:
        logger.error("Failed to persist vLLM rollup to %s", _VLLM_METRICS_ROLLUP, exc_info=True)


def _vllm_effective(raw: dict, rollup: dict) -> dict:
    """Effective lifetime counters = live raw + banked carried (+ an un-banked
    pre-reset total, if a restart is visible but the sampler hasn't banked it
    yet). Pure -- shared by the overlay and by tests."""
    carried = {k: int((rollup.get("carried") or {}).get(k, 0)) for k in _VLLM_COUNTER_KEYS}
    last = rollup.get("last_raw") or {}
    reset_pending = bool(last) and any(raw[k] < int(last.get(k, 0)) for k in _VLLM_COUNTER_KEYS)
    add = last if reset_pending else {}
    return {k: raw[k] + carried[k] + int(add.get(k, 0)) for k in _VLLM_COUNTER_KEYS}


def _append_vllm_sample(raw: dict, m: dict, ts: str) -> None:
    """Append one line to the JSONL dataset. Best-effort; never raises."""
    try:
        os.makedirs(_VLLM_METRICS_DIR, exist_ok=True)
        line = {
            "ts": ts,
            "runs": raw["runs"],
            "prompt_tokens": raw["prompt"],
            "completion_tokens": raw["completion"],
            "decode_tps_avg": (m.get("decode_tokens_per_sec") or {}).get("avg"),
            "tps_avg": (m.get("tokens_per_sec") or {}).get("avg"),
        }
        with open(_VLLM_METRICS_LOG, "a", encoding="utf-8") as f:
            f.write(json.dumps(line) + "\n")
    except Exception:
        logger.error("Failed to append vLLM metrics sample", exc_info=True)


def _record_vllm_sample(m: dict) -> dict:
    """Reset-aware accumulate + append (SINGLE WRITER -- sampler loop only).

    Banks the pre-restart totals into ``carried`` when any counter dropped since
    the last sample, updates ``last_raw``, appends the raw sample to the dataset,
    and returns the new rollup.
    """
    raw = _raw_counters(m)
    rollup = _load_vllm_rollup()
    last = rollup.get("last_raw")
    carried = {k: int((rollup.get("carried") or {}).get(k, 0)) for k in _VLLM_COUNTER_KEYS}
    if last and any(raw[k] < int(last.get(k, 0)) for k in _VLLM_COUNTER_KEYS):
        for k in _VLLM_COUNTER_KEYS:
            carried[k] += int(last.get(k, 0))
        logger.info("vLLM counter reset detected; banked pre-restart totals into rollup")
    rollup = {"carried": carried, "last_raw": raw, "updated": _now_iso()}
    _save_vllm_rollup(rollup)
    _append_vllm_sample(raw, m, rollup["updated"])
    return rollup


def _vllm_apply_persistence(m: dict) -> dict:
    """Overlay the persisted lifetime baseline onto a live-scraped metrics dict
    (read-only on the rollup). Percentiles stay live-session -- only the
    cumulative counters carry across restarts."""
    raw = _raw_counters(m)
    eff = _vllm_effective(raw, _load_vllm_rollup())
    out = dict(m)
    out["runs_total"] = eff["runs"]
    out["prompts_total"] = eff["runs"]
    out["tokens_total"] = {"prompt": eff["prompt"], "completion": eff["completion"]}
    out["persisted"] = True
    out["live_session"] = {
        "runs": raw["runs"],
        "tokens": {"prompt": raw["prompt"], "completion": raw["completion"]},
    }
    return out


def _vllm_metrics_persisted(base_url: str, window: str) -> dict:
    """Live scrape + persisted-baseline overlay, in one blocking call for
    ``asyncio.to_thread``. Raises on transport error (route -> 503)."""
    return _vllm_apply_persistence(_vllm_metrics(base_url, window))


def _vllm_offline_snapshot() -> dict | None:
    """When vLLM is DOWN, build a metrics dict from the persisted rollup alone so
    the backend still appears in reports (marked stale) instead of vanishing —
    the user swaps LM Studio <-> vLLM on one GPU, and the idle one must not drop
    off the report. Returns None when there is no persisted history to show.

    Live-only fields (engine/latency/decode) are null: they're unknown while the
    engine is off. Cumulative counters come from carried + last-seen raw.
    """
    rollup = _load_vllm_rollup()
    eff = _vllm_effective({"runs": 0, "prompt": 0, "completion": 0}, rollup)
    if eff["runs"] <= 0:
        return None
    return {
        "reachable": True, "stale": True, "source": "vllm-persisted",
        "note": "vLLM is offline; showing persisted lifetime totals.",
        "window": "lifetime", "window_exact": True, "persisted": True,
        "runs_total": eff["runs"], "prompts_total": eff["runs"],
        "tokens_total": {"prompt": eff["prompt"], "completion": eff["completion"]},
        "tokens_per_sec": {"current": None, "avg": None},
        "decode_tokens_per_sec": {"current": None, "avg": None, "p50": None},
        "ttft_ms": {"p50": None, "p95": None},
        "queue_wait_ms": {"p50": None, "p95": None},
        "run_time_ms": {"p50": None, "p95": None},
        "engine": None, "context": None,
        "by_session": [], "by_agent": [], "by_lane_class": [],
    }


async def _vllm_sampler_loop() -> None:
    """Background sampler: every _VLLM_SAMPLE_INTERVAL, scrape the vLLM provider
    and accumulate+append. Best-effort -- a scrape failure (vLLM down/absent) is
    swallowed so the loop keeps running until shutdown cancels it."""
    provider = _PROVIDERS.get("vllm-local")
    if provider is None:
        return
    while True:
        try:
            await asyncio.sleep(_VLLM_SAMPLE_INTERVAL)
            m = await asyncio.to_thread(_vllm_metrics, provider["broker_url"], "lifetime")
            await asyncio.to_thread(_record_vllm_sample, m)
        except asyncio.CancelledError:
            break
        except Exception:
            logger.debug("vLLM metrics sample skipped (provider unreachable?)", exc_info=True)


# ── Self-contained fleet history (no Prometheus/Grafana needed) ──
#
# Plexar Studio is already the metrics hub; it samples EVERY provider to a local JSONL
# time-series so the in-app History view can be derived from Plexar Studio alone. One
# line per provider per tick. Age-capped so the file can't grow unbounded.

_FLEET_LOG = str(app_paths.data_path("fleet-metrics.jsonl"))
_FLEET_INTERVAL = float(os.getenv("COCKPIT_FLEET_SAMPLE_INTERVAL", "60"))
_FLEET_RETENTION_S = float(os.getenv("COCKPIT_FLEET_RETENTION_S", str(45 * 86400)))  # ~45 days
_FLEET_MAX_LINES = 200_000
# History metric key -> record field. Curated set the History view charts.
_FLEET_METRICS = {
    "throughput_tps": "tps",
    "decode_tps": "decode",
    # `queue_depth` REMOVED (T11). With the broker's lane queue gone its only
    # remaining source was the engine's own `waiting` counter -- which is
    # already charted as "waiting" one line down. Keeping the key would have
    # drawn the SAME series under two names, one of which promises a lane
    # queue that no longer exists.
    "running": "running",
    "waiting": "waiting",
    "kv_cache_pct": "kv",
    "ttft_p95_seconds": "ttft_p95",
    "run_time_p95_seconds": "run_time_p95",
    "prompt_tokens_p95": "prompt_p95",
    "completion_tokens_p95": "completion_p95",
    "runs_total": "runs",
}
_FLEET_WINDOW_S = {"session": 3600, "24h": 86400, "7d": 604800, "lifetime": 2592000}


def _fleet_record(provider: dict, snap: dict, ts: int) -> dict:
    """Flatten one provider snapshot into a compact time-series record."""
    m = snap.get("metrics") if isinstance(snap.get("metrics"), dict) else {}
    m = m if (m and m.get("reachable") is not False) else {}
    tps = (m.get("tokens_per_sec") or {})
    dec = (m.get("decode_tokens_per_sec") or {})
    ttft = (m.get("ttft_ms") or {})
    rt = (m.get("run_time_ms") or {})
    eng = (m.get("engine") or {})
    ctx = (m.get("context") or {})
    cin = (ctx.get("in") or {})
    cout = (ctx.get("out") or {})
    def _s(v):  # ms -> seconds
        return round(v / 1000, 3) if isinstance(v, (int, float)) else None

    return {
        "ts": ts, "provider": provider["id"], "kind": provider.get("kind", ""),
        "up": bool(snap.get("up")),
        "runs": m.get("runs_total"),
        "tps": tps.get("avg") if tps.get("avg") is not None else tps.get("current"),
        "decode": dec.get("avg") if dec.get("avg") is not None else dec.get("current"),
        "running": eng.get("running"),
        "waiting": eng.get("waiting"),
        "kv": eng.get("kv_cache_pct"),
        "ttft_p95": _s(ttft.get("p95")),
        "run_time_p95": _s(rt.get("p95")),
        "prompt_p95": cin.get("p95"),
        "completion_p95": cout.get("p95"),
    }


def _append_fleet_samples(records: list) -> None:
    """Append records + age/size-trim. Best-effort; never raises."""
    try:
        os.makedirs(os.path.dirname(_FLEET_LOG), exist_ok=True)
        with open(_FLEET_LOG, "a", encoding="utf-8") as f:
            for r in records:
                f.write(json.dumps(r) + "\n")
        _trim_fleet_log()
    except Exception:
        logger.error("Failed to append fleet samples", exc_info=True)


#: Seconds between full trim passes over one log file. A pass reads and may
#: rewrite the whole file, so it must not run on every sample.
_FLEET_TRIM_INTERVAL_S = 3600.0
_fleet_last_trim: dict[str, float] = {}


def _trim_fleet_log() -> None:
    """Drop lines older than retention (and hard-cap total lines).

    At most one pass per file per ``_FLEET_TRIM_INTERVAL_S``. Measured
    2026-11-25: once the file was as old as the retention window its first line
    was stale on every tick, so all 31 MB were read, parsed and rewritten every
    60 s. Retention is therefore exact to within an hour, which is enough for a
    45-day window.
    """
    now = _time.monotonic()
    last = _fleet_last_trim.get(_FLEET_LOG)
    if last is not None and now - last < _FLEET_TRIM_INTERVAL_S:
        return
    _fleet_last_trim[_FLEET_LOG] = now
    try:
        with open(_FLEET_LOG, "r", encoding="utf-8") as f:
            lines = f.readlines()
    except FileNotFoundError:
        return
    if not lines:
        return
    cutoff = int(_time.time() - _FLEET_RETENTION_S)
    try:
        first_ts = json.loads(lines[0]).get("ts", 0)
    except Exception:
        first_ts = 0
    if len(lines) <= _FLEET_MAX_LINES and first_ts >= cutoff:
        return
    kept = []
    for ln in lines[-_FLEET_MAX_LINES:]:
        try:
            if json.loads(ln).get("ts", 0) >= cutoff:
                kept.append(ln)
        except Exception:
            continue
    try:
        with open(_FLEET_LOG, "w", encoding="utf-8") as f:
            f.writelines(kept)
    except Exception:
        logger.error("Failed to trim fleet log", exc_info=True)


def _query_fleet_history(metric_field: str, provider: str, span_s: int, max_points: int = 240) -> dict:
    """Read the JSONL, filter to window + provider, return {provider: [[ts,v],...]}
    downsampled to <= max_points per series. Blocking; run via to_thread."""
    since = int(_time.time() - span_s)
    series: dict = {}
    try:
        with open(_FLEET_LOG, "r", encoding="utf-8") as f:
            for ln in f:
                try:
                    r = json.loads(ln)
                except Exception:
                    continue
                if r.get("ts", 0) < since:
                    continue
                if provider != "all" and r.get("provider") != provider:
                    continue
                v = r.get(metric_field)
                if not isinstance(v, (int, float)):
                    continue
                series.setdefault(r.get("provider", "?"), {"kind": r.get("kind", ""), "points": []})
                series[r["provider"]]["points"].append([r["ts"], v])
    except FileNotFoundError:
        return {}
    # downsample each series by striding
    for s in series.values():
        pts = s["points"]
        if len(pts) > max_points:
            stride = len(pts) // max_points + 1
            s["points"] = pts[::stride]
    return series


async def _fleet_history_loop() -> None:
    """Background: every _FLEET_INTERVAL, snapshot ALL providers to the JSONL
    time-series. Best-effort; the loop survives any per-tick failure."""
    while True:
        try:
            await asyncio.sleep(_FLEET_INTERVAL)
            providers = list(_PROVIDERS.values())
            snaps = await asyncio.gather(*[asyncio.to_thread(_provider_snapshot, p) for p in providers])
            ts = int(_time.time())
            records = [_fleet_record(p, s, ts) for p, s in zip(providers, snaps)]
            await asyncio.to_thread(_append_fleet_samples, records)
        except asyncio.CancelledError:
            break
        except Exception:
            logger.debug("Fleet history sample skipped", exc_info=True)


# ── Service shape validation ─────────────────────────────
#
# LM Studio's dev server answers UNKNOWN paths with "200 anyway" + an error
# body, so a bare 200 proves nothing and every proxy response is still
# shape-validated before it is believed.
#
# THE SERVICE-IDENTITY FINGERPRINT IS GONE (T11, 2026-08-04), and the three
# things it did collapsed together rather than one at a time. `_detect_service`
# read `/queue` to answer THREE questions at once -- is the queue empty, is the
# thing at this address really the lane broker, and does Studio therefore own
# the port -- and all three were questions ABOUT A BROKER. With no broker there
# is no port to own, no service to disambiguate from it, and no queue state.
# `GET /api/local/status`, `_cached_detect`, `_QUEUE_SHAPE_KEYS` and the
# lmstudio/vllm/ollama fingerprint probes went with it.
_METRICS_SHAPE_KEYS = ("runs_total", "prompts_total", "tokens_total", "tokens_per_sec")


def _looks_like(data, keys) -> bool:
    """True when *data* is a dict carrying at least one contract key."""
    return isinstance(data, dict) and any(k in data for k in keys)


# ── Managed vLLM (coexisting local provider) ──────────────
#
# vLLM does its own continuous batching, so it must be served DIRECT (not
# never behind a queue, which would serialize requests and kill vLLM's
# throughput). Plexar Studio optionally owns a vLLM container: opt-in,
# double-bind guarded, best-effort, and
# never blocking startup/shutdown.
#
# "external": set True by start_managed_vllm's double-bind probe when something
# else already answers on the vLLM port. It starts False (nothing probed yet),
# and _vllm_is_managed() reads it — see that function for why ownership cannot
# be decided from the env var alone.
_MANAGED_VLLM = {"proc": None, "container": "cockpit-vllm", "external": False}

# Now that _MANAGED_VLLM exists, settle vllm-local's "model-control" capability
# for the default (pre-startup) state. start_managed_vllm calls this again once
# the double-bind probe has actually resolved ownership.
_refresh_vllm_model_control()

# The vLLM container bakes its model in as a launch arg (no hot-swap), so the
# active model is a runtime-mutable value seeded from the env default. The
# restart route (POST /api/local/vllm-local/restart) rewrites this after
# validating the incoming string, then stop→start cycles the container.
_vllm_runtime_model = COCKPIT_VLLM_MODEL

# A vLLM --model value becomes a discrete docker arg AND (on Windows) is joined
# into a `bash -lc "<string>"` shell command, so it is the sharp edge. Only
# model-path/tag characters are permitted — no spaces, no shell metacharacters —
# which makes the win32 shell-join inherently injection-safe.
_VLLM_MODEL_RE = re.compile(r"^[A-Za-z0-9._:/\-]{1,256}$")


def _vllm_docker_argv(action: str = "run") -> list[str]:
    """Build the docker argv (or WSL-wrapped shell string) for run/rm.

    On Windows the Docker CLI lives in WSL, so the command is wrapped as
    ["wsl", "-e", "bash", "-lc", "<docker ... as one shell string>"]; on
    other platforms the argv is returned as-is for direct exec.
    """
    if action == "rm":
        docker_argv = ["docker", "rm", "-f", _MANAGED_VLLM["container"]]
    else:
        gpus = f'--gpus "device={COCKPIT_VLLM_GPU_UUID}"' if COCKPIT_VLLM_GPU_UUID else "--gpus all"
        # MOUNT path (not scan path) -- docker itself runs inside WSL on
        # Windows (see the wrap below), so -v's source must be WSL/Linux-
        # style. See _derive_models_dir_paths.
        mount = f"-v {_vllm_models_dir_mount}:/models" if _vllm_models_dir_mount else ""
        gpu_pin = (
            f"-e CUDA_DEVICE_ORDER=PCI_BUS_ID -e CUDA_VISIBLE_DEVICES={COCKPIT_VLLM_GPU_UUID}"
            if COCKPIT_VLLM_GPU_UUID else ""
        )
        parts = [
            "docker", "run", "-d", "--rm", "--name", _MANAGED_VLLM["container"], "--ipc=host",
            "-p", f"{COCKPIT_VLLM_PORT}:8001", gpus, gpu_pin, mount,
            COCKPIT_VLLM_IMAGE,
            "--model", _vllm_runtime_model,
            "--served-model-name", COCKPIT_VLLM_SERVED_NAME,
            "--quantization", "awq_marlin", "--dtype", "half",
            "--enable-auto-tool-choice", "--tool-call-parser", COCKPIT_VLLM_TOOL_PARSER,
            "--max-model-len", COCKPIT_VLLM_MAX_MODEL_LEN,
            "--gpu-memory-utilization", COCKPIT_VLLM_GPU_UTIL,
            "--max-num-seqs", COCKPIT_VLLM_MAX_NUM_SEQS, "--port", "8001",
        ]
        docker_argv = [p for p in parts if p]

    if sys.platform == "win32":
        shell_str = " ".join(docker_argv)
        return ["wsl", "-e", "bash", "-lc", shell_str]
    return docker_argv


async def start_managed_vllm() -> bool:
    """Launch the managed vLLM container unless disabled or already answering.

    Returns True when Plexar Studio's own vLLM container is (being) launched.

    Opt-in is the SAME determination the rest of the module uses
    (_vllm_managed_intent: env var when set, else settings.json) so the toggle
    the user flipped in Settings is what actually launches the container.
    """
    if not _vllm_managed_intent():
        return False
    if _MANAGED_VLLM["proc"] is not None:
        return True
    try:
        await asyncio.to_thread(_broker_get, "/v1/models", "", _VLLM_URL)
        logger.info("External vLLM already at %s — not spawning managed one", _VLLM_URL)
        # Ownership went to the external process: drop "model-control" so the UI
        # never offers a restart Plexar Studio is not entitled to perform.
        _MANAGED_VLLM["external"] = True
        _refresh_vllm_model_control()
        return False
    except Exception:
        pass  # nothing listening — ours to run

    _MANAGED_VLLM["external"] = False
    _refresh_vllm_model_control()

    try:
        argv = _vllm_docker_argv("run")
        proc = await asyncio.create_subprocess_exec(
            *argv,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        await proc.communicate()
        _MANAGED_VLLM["proc"] = proc
        logger.info(
            "Managed vLLM starting: container=%s image=%s model=%s port=%s",
            _MANAGED_VLLM["container"], COCKPIT_VLLM_IMAGE, _vllm_runtime_model, COCKPIT_VLLM_PORT,
        )
        return True
    except Exception:
        logger.error("Managed vLLM startup failed", exc_info=True)
        return False


async def stop_managed_vllm() -> None:
    if _MANAGED_VLLM["proc"] is None:
        return
    try:
        argv = _vllm_docker_argv("rm")
        proc = await asyncio.create_subprocess_exec(
            *argv,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        await proc.communicate()
    except Exception:
        logger.error("Managed vLLM shutdown failed", exc_info=True)
    _MANAGED_VLLM["proc"] = None


# ── Provider-keyed local routes ───────────────────────────
#
# Thin wrappers around the same _broker_get/_mgmt_get machinery above,
# parameterized by a registered provider. `GET /api/local/status` used to sit
# here and reported the broker's address plus whether Studio owned it; both
# facts died with the broker (T11).

_MODEL_FIELDS = ("id", "type", "arch", "quantization", "state",
                  "max_context_length", "loaded_context_length", "container_path",
                  # Plexar addresses load/unload by INSTANCE, not by model name:
                  # its catalog can list the same served name more than once.
                  # Null for every other backend.
                  "instance_id")


def _normalize_vllm_raw_model(m: dict) -> dict:
    """Map vLLM's native /v1/models shape onto the common model-fields shape.

    Ground-truth vLLM payload has no state/arch/quantization/max_context_length
    -- only id/root/max_model_len (root is the in-container model path, exactly
    what a restart's --model needs). LM Studio's /api/v0/models genuinely
    provides state/arch/quantization/context fields, so this function is only
    ever applied to vLLM upstream entries -- never touch the LM Studio path.
    """
    out = dict(m)

    # A model returned by vLLM's /v1/models IS being served, by definition --
    # vLLM has no concept of a "known but unloaded" model in that response.
    if out.get("state") is None:
        out["state"] = "loaded"

    max_model_len = m.get("max_model_len")
    if max_model_len is not None:
        # For vLLM the served context IS the loaded context (no separate
        # "loaded vs max" concept like LM Studio) -- but never overwrite a
        # genuine value if one is somehow already present.
        if out.get("max_context_length") is None:
            out["max_context_length"] = max_model_len
        if out.get("loaded_context_length") is None:
            out["loaded_context_length"] = max_model_len

    root = m.get("root")
    out["container_path"] = root

    if out.get("quantization") is None:
        sniff_source = root or m.get("id") or ""
        out["quantization"] = _sniff_quantization(sniff_source) if sniff_source else None

    return out


def _is_plexar_non_llm(m) -> bool:
    """True for a catalog entry the rig marks as something other than an LLM.

    Plexar's envelope carries ``plexar.kind`` (``llm`` | ``classifier``).
    Measured 2026-09-25 on llm.plexar.tech: only the classifier
    (``plexar-signal``) carries the field; LLM entries omit it. So an ABSENT
    kind is an LLM, and only an explicit non-``llm`` kind is dropped -- a
    classifier offered as a chat model would spawn a session that cannot talk.
    """
    envelope = m.get("plexar") if isinstance(m, dict) else None
    kind = envelope.get("kind") if isinstance(envelope, dict) else None
    return kind is not None and kind != "llm"


def _normalize_plexar_raw_model(m: dict) -> dict:
    """Map Plexar's /v1/models shape onto the common model-fields shape.

    Plexar synthesises an OpenAI-shaped catalog and hangs its state envelope
    off a ``plexar`` key rather than a top-level ``state``::

        {"id": "...", "plexar": {"state": "serving", "available": true,
                                 "reason": ..., "eta_seconds": ...}}

    Without this, every Plexar model rendered ``state: null`` — so the UI
    highlighted nothing and the catalog looked empty while an engine was
    actively serving.

    ``serving`` and ``degraded`` both map to "loaded" because both can take a
    request. Anything else (``loading``, ``stopped``, ``failed``) is NOT loaded
    and must not be dressed up as though it were — the point of Plexar's
    envelope is that "not ready" carries a reason instead of masquerading as
    either ready or absent.
    """
    out = dict(m)
    envelope = m.get("plexar")
    if isinstance(envelope, dict):
        state = envelope.get("state")
        out["state"] = "loaded" if state in ("serving", "degraded") else state
        # Keep the envelope's own words — a UI that wants to explain WHY a
        # model is not servable should not have to re-derive it.
        out["reason"] = envelope.get("reason")
        out["eta_seconds"] = envelope.get("eta_seconds")
        # Plexar's load/unload are keyed by INSTANCE, not by model name, and
        # the catalog can carry the same served name twice. Carrying the id
        # through is what lets a picker toggle a row without Plexar Studio guessing
        # which instance a name meant.
        out["instance_id"] = envelope.get("instance_id")

    # THE PUBLISHED WINDOW, WHICH THIS NORMALIZER USED TO DROP ON THE FLOOR.
    # Plexar's catalog carries `max_model_len` exactly like vLLM's does (it is a
    # vLLM gateway), and _normalize_vllm_raw_model has always mapped it -- this
    # sibling never did, so every Plexar model arrived with a null window.
    #
    # Measured 2026-09-22: the rig publishes max_model_len 131072 while
    # /api/local/plexar-vllm/models reported max_context_length null. Three
    # things were reading that null and quietly degrading:
    #   * Codex had no window to be told, so it fell back to its own generic
    #     metadata and displayed 72.6K/258.4K -- roughly TWICE the real 131072.
    #     It would keep packing the conversation toward an imagined ceiling and
    #     start getting refused by vLLM while the ring still showed headroom.
    #   * resolve_local_output_reservation returned None, so the claude harness
    #     used the flat 8000 fallback instead of the derived quarter-window the
    #     function exists to compute.
    #   * any local context ring had nothing to render.
    # The data was there the whole way; only this mapping was missing.
    #
    # Same both-fields rule as the vLLM sibling: for a vLLM-backed engine the
    # served context IS the loaded context, and a genuine value already present
    # is never overwritten.
    max_model_len = m.get("max_model_len")
    if max_model_len is not None:
        if out.get("max_context_length") is None:
            out["max_context_length"] = max_model_len
        if out.get("loaded_context_length") is None:
            out["loaded_context_length"] = max_model_len

    if out.get("quantization") is None:
        sniff_source = m.get("id") or ""
        out["quantization"] = _sniff_quantization(sniff_source) if sniff_source else None

    return out


def _plexar_config() -> tuple[str, dict]:
    """Resolve Plexar's URL and auth at CALL time, not at import.

    The key can be set from Settings, and a value read once at import would
    mean a freshly-entered key does nothing until the app is restarted -- which
    reads as "the key does not work". Precedence matches every other provider
    key: a UI-configured value beats the environment variable.
    """
    url = settings_store.resolve_plexar_base_url()

    key = None
    try:
        key, _source = settings_store.resolve_provider_key("plexar")
    except Exception:
        logger.warning("Could not resolve the Plexar key", exc_info=True)

    return url, {
        "type": "bearer",
        "bearer": key or "",
        # Cloudflare Access is being retired in favour of the tunnel alone. The
        # pair stays supported because half a service token must still never be
        # sent, and a deployment that has not migrated yet keeps working.
        "cf_client_id": os.getenv("COCKPIT_PLEXAR_CF_CLIENT_ID", ""),
        "cf_client_secret": os.getenv("COCKPIT_PLEXAR_CF_CLIENT_SECRET", ""),
    }


# ── What can THIS CREDENTIAL do? (Plexar scope → capabilities) ──
#
# A CAPABILITY IS A PROPERTY OF THE CREDENTIAL, NOT OF THE BACKEND KIND. The
# registry declares what a Plexar rig can serve; a key's SCOPE decides how much
# of that the holder may reach. Studio conflated the two, advertised every
# capability to everyone, called the routes, and handed the user Plexar's own
# refusal prose:
#
#     "This credential is scoped 'guest' -- inference only ... call the models
#      that are currently serving ... This route is outside that scope."
#
# Reported by a user trying to connect a guest key. MEASURED on this rig the
# same day with a `model-control` key, so it is not only a guest problem:
#     /v1/models 200 · /api/me 200 · /api/status 200
#     /api/reports/summary 403 · /api/reports/timeseries 403 · /api/planner/gpus 403
#
# Same shape as the Codex/local-provider defect: answering a question about one
# instance from the category it belongs to. Ask the credential instead.
#
# Narrowing here means the existing uniform gate ("<cap> not in capabilities" ->
# 404 "capability not available") does the rest, so the surface simply is not
# offered. That is the difference between a product that does not show you a
# page and a product that shows you an error.
_PLEXAR_SCOPE_TTL = 300.0
_plexar_scope_cache: dict[tuple[str, str], tuple[float, str | None]] = {}

#: Capabilities each Plexar scope may reach. A scope ABSENT from this map, and a
#: scope we could not read at all, both narrow NOTHING -- see _require_provider.
#:
#: `model-control` is MEASURED (the three 403s above). `guest` is taken from
#: Plexar's own published scope prose ("inference only ... Cannot change
#: anything, cannot see anyone else's usage"), NOT from a probe: there is no
#: guest key on this machine and Plexar has no self-service minting, so the
#: guest row is UNVERIFIED. That is exactly why the reactive demotion below
#: exists -- the table is not allowed to be the only defence.
_PLEXAR_SCOPE_CAPABILITIES: dict[str, set[str]] = {
    "owner": set(),  # empty set == no narrowing; owner reaches everything declared
    "model-control": {"models", "health", "identity", "instances", "model-control"},
    "guest": {"models", "health", "identity"},
}


def _plexar_scope(provider: dict) -> str | None:
    """This credential's Plexar scope, READ FROM CACHE ONLY. Never dials.

    **THIS FUNCTION MUST NOT DO I/O, AND THAT IS NOT A STYLE PREFERENCE.** Its
    caller is `_require_provider`, which is synchronous and is invoked inline by
    every `/api/local/*` async route. A blocking `urlopen` behind it therefore
    parks the single event loop for up to `_LOCAL_PROVIDER_TIMEOUT` on every one
    of those calls -- which is exactly the class of defect that produced the
    2026-09-11 terminal-disconnect incident (a GIL/loop-blocking worker on a
    route path, every pane dropped). The first draft of this change did precisely
    that; the timeseries tests caught it by going 404 while the probe dialled the
    real rig from inside a unit test.

    So the probe is split out into `_plexar_scope_refresh` and only ever runs
    inside an existing `asyncio.to_thread` context -- the same rule
    `_probe_responses_api` already follows.

    A cold cache returns None, which is UNKNOWN, which narrows NOTHING. That is
    the safe direction: before the first refresh the user sees every capability
    the rig declares (and the reactive 403 demotion still protects them), rather
    than having working surfaces hidden by a probe that has not run yet.
    """
    url = (provider.get("management_url") or "").rstrip("/")
    bearer = (provider.get("auth") or {}).get("bearer") or ""
    # Process-local cache key only -- never logged, never persisted, never sent.
    # Keyed on the bearer as well as the url so entering a NEW key re-probes at
    # once instead of serving the previous key's scope until the TTL lapses.
    ck = (url, bearer)
    now = _time.monotonic()
    hit = _plexar_scope_cache.get(ck)
    if hit and (now - hit[0]) < _PLEXAR_SCOPE_TTL:
        return hit[1]
    return None


def _scope_from_me(me: dict | None) -> str | None:
    """`identity.scope` out of a `/api/me` body, or None if it is not stated."""
    ident = (me or {}).get("identity")
    if isinstance(ident, dict):
        raw = ident.get("scope")
        if isinstance(raw, str) and raw.strip():
            return raw.strip()
    return None


def _plexar_scope_refresh(provider: dict, me: dict | None = None) -> str | None:
    """BLOCKING. Refresh the cached scope. Call ONLY from an `asyncio.to_thread`.

    Pass `me` when the caller has already fetched `/api/me` (the identity route
    has), so the scope rides a request that was being made anyway rather than
    costing a second round trip per poll.
    """
    url = (provider.get("management_url") or "").rstrip("/")
    bearer = (provider.get("auth") or {}).get("bearer") or ""
    ck = (url, bearer)
    if me is None:
        try:
            me = plexar_client.fetch_me(url, provider.get("auth"))
        except Exception:  # noqa: BLE001 - a scope probe must never break a route
            logger.debug("Plexar scope probe failed", exc_info=True)
            me = None
    scope = _scope_from_me(me)
    _plexar_scope_cache[ck] = (_time.monotonic(), scope)
    return scope


def _capabilities_for_scope(declared: list[str], scope: str | None) -> list[str]:
    """`declared` narrowed to what `scope` may reach, order preserved.

    UNKNOWN (None) and any scope name this build has never heard of narrow
    NOTHING. A scope Plexar adds later must not silently disable a user's
    working surfaces because this table predates it -- the reactive demotion
    catches that case with one real refusal instead of a guess.
    """
    allowed = _PLEXAR_SCOPE_CAPABILITIES.get(scope or "")
    if not allowed:
        return list(declared)
    return [c for c in declared if c in allowed]


def _demote_forbidden_capability(provider_id: str, capability: str, payload: dict) -> dict:
    """Drop `capability` when Plexar said 403, then hand the payload back.

    THE BACKSTOP FOR A MAPPING THAT CANNOT BE FULLY TESTED. A 403 is not a
    transient failure -- it is the server stating this credential may not have
    this -- so the honest response is to stop offering it rather than re-ask
    every poll and re-surface the same refusal. The user sees at most one.

    Deliberately narrow: only the capability that was actually refused, only on
    403, and never on 401 (a bad key is a credential problem whose remedy is to
    fix the key, not to hide the feature).
    """
    if not isinstance(payload, dict) or payload.get("reason") != "forbidden":
        return payload
    provider = _PROVIDERS.get(provider_id)
    if provider and capability in provider.get("capabilities", []):
        provider["capabilities"] = [c for c in provider["capabilities"] if c != capability]
        logger.info(
            "Plexar refused %r for this credential's scope; capability withdrawn "
            "so it is no longer offered", capability,
        )
    return payload


def _require_provider(provider_id: str):
    """Look up a provider by id, or None if unknown.

    Plexar's URL and credential are refreshed here rather than baked in at
    import, so this is the ONE place every route picks them up.
    """
    provider = _PROVIDERS.get(provider_id)
    if provider is not None and provider.get("kind") == "plexar":
        url, auth = _plexar_config()
        provider["broker_url"] = url
        provider["management_url"] = url
        provider["auth"] = auth
        # Narrow to what THIS CREDENTIAL may reach. Returned as a copy rather
        # than written back to the registry: the declared list is what the rig
        # can serve and must survive a key change, while this view is per-call
        # and follows whoever is authenticated right now. (The reactive
        # demotion is the one path that edits the registry, because a measured
        # 403 outranks the table.)
        scope = _plexar_scope(provider)
        narrowed = _capabilities_for_scope(provider["capabilities"], scope)
        if narrowed != provider["capabilities"]:
            provider = {**provider, "capabilities": narrowed}
    return provider


# ── Tier 2: local-provider ANTHROPIC_BASE_URL resolution ──
#
# Seam for pty_manager's provider="local" launch path. The browser only ever
# sends a provider id + model name (never a URL) — same SSRF stance as the
# rest of this registry. pty_manager.create_terminal() lazy-imports this
# module (server.py already imports pty_manager, so importing server from
# pty_manager at module scope would be circular) and calls this function to
# turn a local provider id into the base URL the spawned `claude` CLI's
# ANTHROPIC_BASE_URL should point at. Only scope=="local" providers are
# eligible — a "remote" scoped provider (someone's hosted LM Studio/vLLM) is
# never eligible to become a session's live Anthropic endpoint via this path.
_TERMINAL_ID_RE = re.compile(r"^[A-Za-z0-9_\-]{1,64}$")


def resolve_local_base_url(provider_id: str, terminal_id: str | None = None) -> str | None:
    """Return the ANTHROPIC_BASE_URL for a local provider id, or None if the
    id is unknown or not local-scoped.

    - "lmstudio-local": previously resolved directly to the broker's
      broker_url (the broker already speaks the Anthropic-compatible
      /v1/messages shape). It now resolves to cockpit's own
      /shim/lmstudio tagging proxy instead -- a byte-verbatim passthrough
      that just ADDS X-Lane-Class/X-Client-Id/X-Agent-Id headers on the way
      out. This indirection exists purely for ATTRIBUTION: the `claude` CLI
      cannot be told to send custom headers, and the broker's by_agent/
      by_session breakdowns are keyed off those headers -- so cockpit tags
      the traffic itself rather than relying on the CLI to.
    - "vllm-local": vLLM is OpenAI-only and would 404 a raw Anthropic call,
      so this points at cockpit's own /shim/vllm translation route instead
      of vLLM's port directly.

    When ``terminal_id`` is given (and passes a strict allowlist regex), the
    returned URL is SESSION-SCOPED via a ``/s/{terminal_id}`` path segment so
    the receiving shim can attribute the call to a specific Plexar Studio session
    without needing any custom header support from the CLI. An invalid
    terminal_id is never interpolated into the URL -- falls back to the
    un-scoped form instead (same behavior as terminal_id=None).
    """
    # _require_provider, NOT _PROVIDERS.get: for a plexar-kind provider the
    # registry's broker_url is the value frozen at IMPORT from
    # COCKPIT_PLEXAR_URL, and a URL entered in Settings only lands on the entry
    # when _require_provider refreshes it. Reading the dict directly meant the
    # picker and every /api/local/* route used the new address while the
    # SPAWNED SESSION kept pointing at the old one -- the model was listed,
    # selectable, and then every turn failed against a host the user had
    # already corrected. Same call-time-resolution rule as
    # resolve_local_auth_token directly below.
    provider = _require_provider(provider_id)
    if provider is None or provider.get("scope") != "local":
        return None

    scoped_segment = ""
    if terminal_id and _TERMINAL_ID_RE.match(terminal_id):
        scoped_segment = f"/s/{terminal_id}"

    port = int(os.getenv("PORT", "8420"))
    if provider_id == "vllm-local":
        return f"http://127.0.0.1:{port}/shim/vllm{scoped_segment}"
    if provider_id == "lmstudio-local":
        return f"http://127.0.0.1:{port}/shim/lmstudio{scoped_segment}"
    return provider.get("broker_url")


def resolve_local_openai_base_url(provider_id: str) -> str | None:
    """The OpenAI-style base URL a `codex` session should be pointed at.

    NOT resolve_local_base_url. That one hands back Studio's own
    /shim/lmstudio and /shim/vllm routes, which exist to translate the
    ANTHROPIC wire shape for the `claude` CLI -- pointing Codex at them would
    hand an Anthropic translator a Responses request. Codex wants the engine's
    own OpenAI surface, so this returns the provider's real address with the
    /v1 prefix Codex expects to append its paths to.

    None for an unknown or non-local id, the same contract as its sibling.
    """
    provider = _require_provider(provider_id)
    if provider is None or provider.get("scope") != "local":
        return None
    base = (provider.get("management_url") or provider.get("broker_url") or "").rstrip("/")
    return f"{base}/v1" if base else None


def provider_speaks_responses(provider_id: str) -> bool | None:
    """Seam for pty_manager: can this provider serve the Codex harness?

    Three-valued on purpose (see _probe_responses_api). pty_manager refuses the
    pairing ONLY on a measured False.
    """
    provider = _require_provider(provider_id)
    if provider is None or provider.get("scope") != "local":
        return None
    return _probe_responses_api(provider)


def resolve_local_auth_token(provider_id: str) -> str | None:
    """The credential a session's `claude` CLI must send to a local provider.

    THE BUG THIS CLOSES. Every local provider used to be unauthenticated, so
    pty_manager hard-coded ``ANTHROPIC_AUTH_TOKEN = "local"`` — a dummy that
    exists only because the CLI refuses an empty one. Plexar now gates
    ``/v1/*``, so that dummy is a 401: the picker offered the model, the
    session launched, and every turn failed with a credential error that named
    nothing the user had configured.

    Returns None when the provider genuinely has no credential (LM Studio, the
    lane broker). The caller keeps the dummy in that case — None here means
    "none needed", NOT "we could not find one", and the two must not be
    collapsed or an unauthenticated provider starts sending an empty header.
    """
    provider = _PROVIDERS.get(provider_id)
    if provider is None or provider.get("scope") != "local":
        return None
    # Resolved at call time, not import: a key entered in Settings must work
    # on the next session without restarting the app.
    if provider.get("kind") == "plexar":
        _url, auth = _plexar_config()
        return auth.get("bearer") or None
    return (provider.get("auth") or {}).get("bearer") or None


def resolve_local_context_window(provider_id: str, model_id: str) -> int | None:
    """The context window a local model actually has, or None if unpublished.

    THE CODEX HARNESS HAS NO OTHER WAY TO KNOW. Unlike the claude CLI it carries
    its own per-model metadata table, and a served name like "qwen3.8-27b" is not
    in it -- so it warns ("Model metadata for `qwen3.8-27b` not found. Defaulting
    to fallback metadata; this can degrade performance and cause issues") and
    substitutes a generic window.

    That substitution is not cosmetic. MEASURED 2026-09-22: Codex displayed
    `72.6K/258.4K` against an engine whose real `max_model_len` is 131072 -- it
    believed it had roughly TWICE the context it had, on turn one. Left alone it
    keeps filling toward the imagined ceiling and starts getting refused by vLLM
    somewhere past the real limit, while its own ring still shows headroom. The
    failure reads as "Codex broke", not "context exhausted".

    None means the provider published no window, and the caller must then emit
    NO flag rather than a guess: a wrong window is worse than Codex's own
    fallback, because ours would look authoritative.
    """
    window = context_window.resolve_context_window(model_id, provider="local")
    if not isinstance(window, int) or window <= 0:
        return None
    return window


def resolve_local_output_reservation(provider_id: str, model_id: str) -> int | None:
    """How many tokens the CLI may reserve for OUTPUT on a local model.

    The CLI reserves ~32k for output by default and counts it against the
    window, so a small local window leaves almost nothing for input and the
    server 500s partway through a conversation. A flat 8000 was fine for the
    49152-token vLLM card it was written for; against Plexar's currently
    served window of 12288 it would leave ~4k of usable input.

    So it is DERIVED from the window the provider actually published (via
    context_window, which is fed by GET /api/local/{id}/models) rather than
    assumed: a quarter of the window, floored at 1024 so a tiny window still
    permits a reply. An unknown window returns None and the caller falls back
    to the old constant — we do not invent a window in order to divide it.
    """
    window = context_window.resolve_context_window(model_id, provider="local")
    if not isinstance(window, int) or window <= 0:
        return None
    return max(1024, min(8000, window // 4))


@app.get("/api/local/{provider_id}/metrics")
async def get_provider_metrics(provider_id: str, window: str = "lifetime"):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "metrics" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    if window not in _LOCAL_METRICS_WINDOWS:
        return JSONResponse(
            {"error": f"window must be one of {list(_LOCAL_METRICS_WINDOWS)}"},
            status_code=400,
        )
    try:
        if provider.get("kind") == "vllm":
            data = await asyncio.to_thread(_vllm_metrics_persisted, provider["broker_url"], window)
        else:
            data = await asyncio.to_thread(_broker_get, "/metrics", f"window={window}", provider["broker_url"])
    except Exception:
        logger.debug("Provider %s /metrics unreachable", provider_id, exc_info=True)
        # vLLM offline: serve persisted lifetime so the backend stays in reports
        # (stale) instead of vanishing when the GPU is running the other engine.
        if provider.get("kind") == "vllm":
            snap = await asyncio.to_thread(_vllm_offline_snapshot)
            if snap is not None:
                return JSONResponse(snap)
        return JSONResponse({"reachable": False}, status_code=503)
    if not _looks_like(data, _METRICS_SHAPE_KEYS):
        return JSONResponse({"reachable": True, "compatible": False}, status_code=502)
    return JSONResponse(data)


@app.post("/api/local/{provider_id}/endpoint")
async def set_provider_endpoint(provider_id: str, request: Request):
    """Reconfigure a LOCAL provider's endpoint (host:port).

    SECURITY-CRITICAL: whatever URL is stored here is fetched server-side, so
    this is an SSRF surface. Only loopback / RFC-1918 private IP literals (plus
    the literal "localhost") are accepted; non-IP hostnames are rejected to
    prevent DNS rebinding, and link-local / cloud-metadata / multicast /
    reserved / unspecified / public addresses are rejected explicitly.
    """
    import ipaddress

    provider = _PROVIDERS.get(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if provider["scope"] != "local":
        return JSONResponse({"error": "endpoint config is local-only"}, status_code=403)

    try:
        body = await request.json()
    except Exception:
        return JSONResponse({"error": "body must be JSON"}, status_code=400)
    if not isinstance(body, dict):
        return JSONResponse({"error": "body must be a JSON object"}, status_code=400)

    host = body.get("host")
    port = body.get("port")
    if not isinstance(host, str) or isinstance(port, bool) or not isinstance(port, int):
        return JSONResponse(
            {"error": "body must carry host (str) and port (int)"}, status_code=400
        )

    # Port range.
    if port < 1 or port > 65535:
        return JSONResponse({"error": "port must be in 1..65535"}, status_code=400)

    host = host.strip()
    if not host:
        return JSONResponse({"error": "host must not be empty"}, status_code=400)

    # Host: accept the literal "localhost"; otherwise require a loopback/private
    # IP literal. The reject-first allowlist lives in _is_allowed_local_host so
    # the persistence loader can apply the SAME decision.
    if not _is_allowed_local_host(host):
        return JSONResponse(
            {"error": "host must be 'localhost' or a loopback/private IP address"},
            status_code=400,
        )

    # Bracket IPv6 literals so the assembled URL is well-formed (the allowlist
    # already gated the host; "localhost"/IPv4 pass through unchanged).
    host_for_url = host
    try:
        if host != "localhost" and ipaddress.ip_address(host).version == 6:
            host_for_url = f"[{host}]"
    except ValueError:
        logger.error("host %r passed allowlist but failed to parse as IP", host, exc_info=True)
        return JSONResponse({"error": "invalid host"}, status_code=400)

    url = f"http://{host_for_url}:{port}"
    provider["management_url"] = url
    provider["broker_url"] = url
    mapping = _load_provider_endpoints()
    mapping[provider_id] = url
    _save_provider_endpoints(mapping)
    logger.info("Provider %s endpoint set to %s", provider_id, url)
    return JSONResponse({"ok": True, "endpoint_hint": f"{host}:{port}"})


@app.get("/api/local/{provider_id}/models-dir")
async def get_vllm_models_dir(provider_id: str):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if provider["scope"] != "local" or provider["kind"] != "vllm":
        return JSONResponse({"error": "models-dir config is vLLM-local-only"}, status_code=404)
    exists = bool(_vllm_models_dir) and Path(_vllm_models_dir).is_dir()
    return JSONResponse({
        "path": _vllm_models_dir_raw or "",
        "mount_path": _vllm_models_dir_mount or "",
        "scan_path": _vllm_models_dir or "",
        "exists": exists,
        "writable_config": True,
        "current_model": _vllm_runtime_model,
    })


@app.put("/api/local/{provider_id}/models-dir")
async def set_vllm_models_dir(provider_id: str, request: Request):
    """Reconfigure the HOST directory Plexar Studio scans for on-disk vLLM models.

    SECURITY: this is a filesystem path supplied by the browser, so it is
    validated defensively (see _validate_models_dir) even though it is
    operator-facing config at the same trust level as COCKPIT_PROVIDERS_FILE:
    must be absolute, resolve to an existing directory, no NUL bytes, capped
    length. Only vLLM-local supports this (LM Studio's catalog is already
    complete via /api/v0/models).
    """
    global _vllm_models_dir, _vllm_models_dir_mount, _vllm_models_dir_raw

    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if provider["scope"] != "local" or provider["kind"] != "vllm":
        return JSONResponse({"error": "models-dir config is vLLM-local-only"}, status_code=409)

    try:
        body = await request.json()
    except Exception:
        return JSONResponse({"error": "body must be JSON"}, status_code=400)
    if not isinstance(body, dict):
        return JSONResponse({"error": "body must be a JSON object"}, status_code=400)

    raw_path = body.get("path")
    ok, error, mount_path, scan_path = _validate_models_dir(raw_path)
    if not ok:
        return JSONResponse({"error": error}, status_code=400)

    _vllm_models_dir = scan_path
    _vllm_models_dir_mount = mount_path
    _vllm_models_dir_raw = raw_path
    # Persist the RAW value as typed -- both mount/scan paths are re-derived
    # from it at startup (see apply_persisted_vllm_models_dir), which also
    # re-runs WSL distro detection rather than trusting a stale cached form.
    _save_vllm_models_dir(raw_path)
    logger.info(
        "Provider %s models dir set: raw=%s mount=%s scan=%s",
        provider_id, raw_path, mount_path, scan_path,
    )
    exists = bool(scan_path) and Path(scan_path).is_dir()
    return JSONResponse({
        "path": raw_path,
        "mount_path": mount_path,
        "scan_path": scan_path,
        "exists": exists,
        "writable_config": True,
        "current_model": _vllm_runtime_model,
    })


@app.get("/api/local/{provider_id}/models")
async def get_provider_models(provider_id: str):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "models" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)

    disk_models: list[dict] = []
    if provider.get("kind") == "vllm":
        disk_models = await asyncio.to_thread(_scan_vllm_models_dir)

    try:
        data = await asyncio.to_thread(_mgmt_get, provider, _models_path(provider))
    except urllib.error.HTTPError as exc:
        # THE PROVIDER ANSWERED. Reporting that as `unreachable` is a false
        # claim about machine state -- the same defect plexar_client._refused
        # was written to prevent, on the path that feeds the model picker.
        # HTTPError is a SUBCLASS of URLError and of Exception, so the bare
        # `except Exception` below swallowed a 401 and rendered a healthy,
        # authenticated-and-refusing rig identically to a dead one.
        #
        # 401 and 403 stay separate for the reason _refused already gives:
        # telling a guest to re-enter a key that was never wrong sends them to
        # fix the one thing that is not broken.
        if exc.code in (401, 403):
            logger.debug(
                "Provider %s /models refused the credential (HTTP %s)",
                provider_id, exc.code, exc_info=True,
            )
            unauthorized = exc.code == 401
            return JSONResponse({
                # TRUE, and the whole point: the rig is up and talking to us.
                "reachable": True,
                "authorized": False,
                "models": [],
                "reason": "unauthorized" if unauthorized else "forbidden",
                "action": (
                    "Plexar did not accept the credential. Set a key in "
                    "Settings ▸ Providers, or set COCKPIT_PLEXAR_KEY."
                    if unauthorized else
                    "This key is valid but not permitted to list models here. "
                    "Ask the rig owner to widen its scope."
                ),
            })
        logger.debug(
            "Provider %s /models refused (HTTP %s)", provider_id, exc.code, exc_info=True,
        )
        if disk_models:
            return JSONResponse({
                "reachable": True,
                "models": disk_models,
                "reason": "server_refused_disk_only",
            })
        return JSONResponse(
            {"reachable": True, "reason": "refused", "detail": f"HTTP {exc.code}"},
            status_code=502,
        )
    except Exception:
        logger.debug("Provider %s /models unreachable", provider_id, exc_info=True)
        if disk_models:
            # vLLM offline but its models dir is configured/scannable: still
            # useful to the UI ("load this one"), so this is 200 not 503 --
            # a deliberate shape change from the plain-unreachable case below.
            return JSONResponse({
                "reachable": False,
                "models": disk_models,
                "reason": "server_offline_disk_only",
            })
        return JSONResponse({"reachable": False, "reason": "unreachable"}, status_code=503)

    raw_models = data.get("data") if isinstance(data, dict) else None
    if raw_models is None:
        raw_models = []
    if provider.get("kind") == "vllm":
        raw_models = [
            _normalize_vllm_raw_model(m) if isinstance(m, dict) else m
            for m in raw_models
        ]
    elif provider.get("kind") == "plexar":
        raw_models = [
            _normalize_plexar_raw_model(m) if isinstance(m, dict) else m
            for m in raw_models
            if not _is_plexar_non_llm(m)
        ]
    models = [
        {
            **{field: m.get(field) if isinstance(m, dict) else None for field in _MODEL_FIELDS},
            "name": m.get("name") if isinstance(m, dict) else None,
            "host_path": m.get("host_path") if isinstance(m, dict) else None,
        }
        for m in raw_models
    ]

    if disk_models:
        # De-dup by id -- but a served model's id is typically the plain
        # --served-model-name (e.g. "qwen3-coder-30b-awq"), NOT the container
        # path our disk scan reports ("/models/qwen3-coder-30b-awq"), so also
        # match on the bare directory name to catch that common case.
        served_ids = {m["id"] for m in models}
        for entry in disk_models:
            if entry["id"] in served_ids or entry["name"] in served_ids:
                continue
            models.append({
                **{field: entry.get(field) for field in _MODEL_FIELDS},
                "name": entry.get("name"),
                "host_path": entry.get("host_path"),
            })

    # Feed the resolver the windows this provider just published, so a session
    # running a LOCAL model gets a real context ring instead of an em dash.
    # context_window prefers `loaded_context_length` over `max_context_length`
    # (the running instance's actual window, not its ceiling) and makes no
    # network call of its own -- this is the only place that data arrives.
    try:
        context_window.set_local_model_windows(provider_id, models)
    except Exception:
        logger.debug("Could not record context windows for provider %s", provider_id, exc_info=True)

    return JSONResponse({"reachable": True, "models": models})


def _provider_models_loaded_count(data) -> int:
    """How many of a provider's listed models are actually serving.

    Three catalog dialects, and reading only LM Studio's meant every other
    backend reported "0 models" while happily serving one:

    * **LM Studio** tags each entry ``state: "loaded" | "not-loaded"`` — it
      lists models it *could* load, so the filter is essential.
    * **Plexar** nests the state envelope under a ``plexar`` key
      (``{"plexar": {"state": "serving", "available": true}}``); there is no
      top-level ``state``, so the LM Studio filter matched nothing.
    * **Plain OpenAI-compatible** (vLLM direct) has no state field at all — one
      process serves exactly the model it was launched with, so anything it
      lists IS loaded. Counting 0 there was simply wrong.

    Counting a serving engine as 0 is the same class of error as rendering an
    unreachable backend as 0%: it makes a working system look broken.
    """
    raw_models = data.get("data") if isinstance(data, dict) else None
    if not raw_models:
        return 0

    count = 0
    for m in raw_models:
        if not isinstance(m, dict):
            continue
        plexar = m.get("plexar")
        if isinstance(plexar, dict):
            # Plexar states: only "serving" (and "degraded", still answering)
            # can take a request. loading/stopped/failed cannot.
            if plexar.get("state") in ("serving", "degraded"):
                count += 1
            continue
        if "state" in m:
            if m.get("state") == "loaded":
                count += 1
            continue
        # No state reported anywhere: listed means served.
        count += 1
    return count


@app.get("/api/local/{provider_id}/health")
async def get_provider_health(provider_id: str):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "health" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)

    # NOTHING IS BROKER-PROBED ANY MORE. The lane broker was the only thing
    # that ever answered /queue and it is removed (T11), so `broker` is now
    # permanently `{applicable: false, reachable: null}` for every provider.
    # The KEY IS KEPT rather than dropped: it is on the wire that the frontend
    # reads, and `applicable: false` already meant "there is no broker here",
    # which is now simply true everywhere. Removing the key would be a
    # breaking shape change to say something the shape can already say.

    async def probe_provider():
        """(reachable, models_loaded, raw, refusal) for the management plane.

        A REFUSAL IS NOT UNREACHABILITY — the same defect `/models` was fixed
        for on 2026-08-02 (S9), which was never fixed here. `_mgmt_get` raises
        `HTTPError`, a subclass of `Exception`, so the bare `except Exception`
        this replaces reported a rig that was UP and REFUSING THE CREDENTIAL as
        `reachable: false`, byte-identical to a dead rig — and then the Plexar
        branch below said "Plexar is not answering on its address", which is a
        false claim about machine state with the wrong remedy attached.
        Measured live 2026-09-02: it said exactly that while the rig was
        serving and answering.
        """
        try:
            data = await asyncio.to_thread(_mgmt_get, provider, _models_path(provider))
            return True, _provider_models_loaded_count(data), data, None
        except urllib.error.HTTPError as exc:
            # It answered. We cannot read the catalog, so models_loaded stays 0
            # and `raw` stays None — but reachability is now a measured fact.
            return True, 0, None, ("forbidden" if exc.code == 403 else
                                   "unauthorized" if exc.code == 401 else "refused")
        except Exception:
            return False, 0, None, None

    provider_reachable, models_loaded, raw, refusal = await probe_provider()

    body = {
        # `applicable: false` + `reachable: null` says "no broker here", which
        # is not the same statement as "the broker is down". It is now the
        # only answer this key ever gives.
        "broker": {"applicable": False, "reachable": None},
        "provider": {"reachable": provider_reachable, "models_loaded": models_loaded},
        # `ok` keeps meaning REACHABILITY, so a refusing rig is `ok: true`.
        # Callers asking whether work can run read `engine.available`.
        "ok": bool(provider_reachable),
    }
    if refusal:
        body["provider"]["authorized"] = False
        body["provider"]["reason"] = refusal

    # Plexar is a GATEWAY: it answers 200 on /v1/models even while the engine
    # behind it is restarting or dead, because a stable address is the whole
    # product. So `provider.reachable` here means "the gateway answered", NOT
    # "you can send a request" — and reporting only the former would call a
    # dead engine healthy. The envelope says which of serving / loading /
    # unreachable / stopped / failed it actually is, why, and the ETA.
    #
    # `ok` deliberately keeps meaning REACHABILITY across every provider rather
    # than quietly meaning something different for one of them. Callers that
    # care whether work can actually run read `engine.available`.
    if provider.get("kind") == "plexar" and raw is not None:
        body["engine"] = plexar_client.engine_summary(raw)
    elif provider.get("kind") == "plexar":
        # Two DIFFERENT situations with opposite remedies, and collapsing them
        # is what sent a user to restart a rig that was already running.
        if refusal:
            body["engine"] = {
                "serving": 0, "total": 0, "state": None, "available": False,
                "reason": "Plexar is running but did not accept the credential.",
                "action": ("Set a key in Settings ▸ Providers."
                           if refusal == "unauthorized" else
                           "This key is valid but not permitted here. "
                           "Ask the rig owner to widen its scope."),
                "eta_seconds": None,
            }
        else:
            body["engine"] = {
                "serving": 0, "total": 0, "state": None, "available": False,
                "reason": "Plexar is not answering on its address.",
                "action": "Start Plexar, or check its base URL in Settings ▸ Providers.",
                "eta_seconds": None,
            }

    return JSONResponse(body)


# ── Plexar reads (instances · reports · GPUs) ─────────────
#
# Plexar Studio KEEPS its own reporting. These are a SECOND source beside it, not a
# replacement: Plexar knows what the GPU did and what consumers experienced at
# the gateway; Plexar Studio knows sessions, tokens and cost. Every Plexar figure
# arrives carrying its own `source` and `window_exact` labels, and those are
# passed through untouched — merging the two without saying which is which
# produces numbers nobody can defend.
#
# All three ALWAYS return 200 with an availability envelope, like
# /api/spend/status: these feed inline panels, and an HTTP error would blank a
# panel rather than explain itself.


@app.get("/api/local/{provider_id}/instances")
async def get_provider_instances(provider_id: str):
    """Engine instances with their state envelope and live gauges."""
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "instances" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    return JSONResponse(_demote_forbidden_capability(provider_id, "instances",
        await asyncio.to_thread(plexar_client.fetch_status, provider["management_url"], provider.get("auth"))
    ))


@app.get("/api/local/{provider_id}/reports")
async def get_provider_reports(provider_id: str, range: str = "lifetime"):
    """Plexar's own reporting summary — both sources, each figure labelled."""
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "reports" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    # A bad range is a real client error and should be loud, not an envelope.
    if range not in plexar_client.REPORT_RANGES:
        return JSONResponse(
            {"error": f"range must be one of {list(plexar_client.REPORT_RANGES)}"},
            status_code=400,
        )
    return JSONResponse(_demote_forbidden_capability(provider_id, "reports",
        await asyncio.to_thread(
            plexar_client.fetch_reports, provider["management_url"], range,
            provider.get("auth"),
        )
    ))


@app.get("/api/local/{provider_id}/identity")
async def get_provider_identity(provider_id: str):
    """Who Plexar Studio authenticates to the provider AS. Always 200.

    Plexar contracts `/api/me` to answer 200 even unauthenticated, precisely so
    a consumer can tell "wrong credential" from "server down" — a 401 here
    would collapse two states with opposite remedies. Plexar Studio preserves that:
    this route reports the answer, it does not become one.

    The scope prose is Plexar's and is passed through verbatim. Hard-coding
    what a guest may do goes stale the first time the allow-list changes.
    """
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "identity" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)

    def _fetch_and_learn_scope() -> dict:
        # /api/me IS the scope's source, so this call answers the route AND
        # refreshes the capability narrowing for free -- no second round trip,
        # and it is already off the loop in the to_thread below.
        me = plexar_client.fetch_me(provider["management_url"], provider.get("auth"))
        if provider.get("kind") == "plexar":
            _plexar_scope_refresh(provider, me)
        return me

    return JSONResponse(await asyncio.to_thread(_fetch_and_learn_scope))


@app.get("/api/local/{provider_id}/timeseries")
async def get_provider_timeseries(
    provider_id: str,
    range: str = "24h",
    bucket: str = None,
    instance_id: str = None,
):
    """Bucketed engine history — the two sources as separate named series.

    `reports` gives window totals; this gives their shape over time. Both
    series arrive with their own `window_exact` flag and are never summed.
    """
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "timeseries" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    # A bad range/bucket is a genuine client error and stays loud, matching
    # both the sibling /reports route and Plexar's own behaviour.
    if range not in plexar_client.TIMESERIES_RANGES:
        return JSONResponse(
            {"error": f"range must be one of {list(plexar_client.TIMESERIES_RANGES)}"},
            status_code=400,
        )
    if bucket is not None and bucket not in plexar_client.TIMESERIES_BUCKETS:
        return JSONResponse(
            {"error": f"bucket must be one of {list(plexar_client.TIMESERIES_BUCKETS)}"},
            status_code=400,
        )
    return JSONResponse(_demote_forbidden_capability(provider_id, "timeseries",
        await asyncio.to_thread(
            plexar_client.fetch_timeseries,
            provider["management_url"], range, bucket, instance_id,
            provider.get("auth"),
        )
    ))


@app.get("/api/local/{provider_id}/gpus")
async def get_provider_gpus(provider_id: str):
    """Physical GPUs behind the provider: VRAM totals, free, display usage."""
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "gpus" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    return JSONResponse(_demote_forbidden_capability(provider_id, "gpus",
        await asyncio.to_thread(plexar_client.fetch_gpus, provider["management_url"], provider.get("auth"))
    ))


# ── Model control (load / unload / restart) ───────────────
#
# The only WRITE path on local model state. LM Studio hot-loads/unloads via its
# `lms` CLI; vLLM cannot hot-swap, so its "control" is a validated restart of
# the managed container with a new --model. Progress is not reported by either
# backend, so the UI infers it by polling /models (state=="loaded") and /health.
_LOCAL_MODEL_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:/@\-]{0,255}$")


async def _lms_load_bg(model_id: str) -> None:
    """Fire-and-forget `lms load`; the UI polls /models for state=="loaded".

    Runs as a background task so the HTTP request returns immediately (a load
    can take tens of seconds). Failures are logged, not surfaced synchronously.
    """
    try:
        proc = await asyncio.create_subprocess_exec(
            _LMS_CLI, "load", model_id, "--gpu", "max",
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        _out, err = await proc.communicate()
        if proc.returncode != 0:
            logger.error("lms load %s failed rc=%s: %s", model_id, proc.returncode,
                         (err or b"").decode(errors="replace"))
    except Exception:
        logger.error("lms load %s crashed", model_id, exc_info=True)


def _plexar_instance_for_model(provider: dict, model_id: str):
    """Resolve a served model name to the instance that serves it.

    Plexar Studio's control routes are keyed by MODEL (that is what a picker row
    is); Plexar's are keyed by INSTANCE. So this is a lookup, not a rename.

    THE COLLISION IS REAL AND NARROWER THAN THIS COMMENT USED TO CLAIM. Plexar
    ruled on it 2026-08-02 (Plexar-Plan.txt §3.22, after Studio asked in §2.15
    whether the branch below was reachable at all): served_model_name
    uniqueness IS enforced across DECLARED instances, but it is NOT absolute
    across the catalog, because the adopt-external path never runs that check
    while adopted externals ARE published in /v1/models. So exactly two things
    can share a served name: a declared instance and an adopted stranger.

    That is why the branch stays. It is not defensive padding against a state
    Plexar forbids — it is the one shape Plexar's own guarantee does not cover,
    and the two candidates are different engines on different GPUs.

    Returns ``(instance_id, None)`` or ``(None, JSONResponse)``. **Ambiguity is
    refused, never resolved by picking the first match** — the two candidates
    are different engines on different GPUs, and silently toggling whichever
    happened to sort first is the class of guess that made the old container
    name a lie.
    """
    try:
        catalog = _mgmt_get(provider, "/v1/models")
    except Exception:
        logger.warning("Plexar catalog unreadable during model control", exc_info=True)
        return None, JSONResponse(
            {"error": "Plexar is not answering, so the instance could not be identified."},
            status_code=502,
        )

    entries = catalog.get("data") if isinstance(catalog, dict) else None
    if not isinstance(entries, list):
        return None, JSONResponse({"error": "Plexar catalog was not catalog-shaped."},
                                  status_code=502)

    matches = [
        e for e in entries
        if isinstance(e, dict) and e.get("id") == model_id
        and isinstance(e.get("plexar"), dict) and e["plexar"].get("instance_id")
    ]
    if not matches:
        return None, JSONResponse(
            {"error": f"no Plexar instance serves {model_id!r}"}, status_code=404)
    if len(matches) > 1:
        return None, JSONResponse(
            {"error": (
                f"{len(matches)} instances serve {model_id!r}; Plexar Studio will not guess "
                "which one to control. Address it by instance in Plexar."
            )},
            status_code=409,
        )
    return matches[0]["plexar"]["instance_id"], None


async def _plexar_control(provider: dict, model_id: str, action: str):
    """Shared body for Plexar's load/unload."""
    instance_id, err = _plexar_instance_for_model(provider, model_id)
    if err is not None:
        return err
    result = await asyncio.to_thread(
        plexar_client.control_instance, provider["management_url"], instance_id, action,
        provider.get("auth"),
    )
    if not result.get("ok"):
        # A write that did not take must not answer 200 — the UI would show a
        # toggle that moved while the GPU did nothing.
        return JSONResponse(
            {"error": result.get("detail") or f"{action} failed", "reason": result.get("reason")},
            status_code=502,
        )
    return JSONResponse(result)


@app.post("/api/local/{provider_id}/models/{model_id:path}/load")
async def load_provider_model(provider_id: str, model_id: str):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "model-control" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    if provider.get("scope") != "local":
        return JSONResponse({"error": "control not available for remote providers"}, status_code=403)
    if not _LOCAL_MODEL_ID_RE.match(model_id):
        return JSONResponse({"error": "invalid model id"}, status_code=400)
    if provider.get("kind") == "plexar":
        # Plexar keeps an unloaded instance in /v1/models as `state: down`, so
        # this genuinely is a load — not a create.
        return await _plexar_control(provider, model_id, "load")
    if provider.get("kind") == "vllm":
        return JSONResponse(
            {"error": (
                "vLLM cannot hot-load a model — it serves one model per process, fixed "
                "by --model at launch. Use POST /api/local/vllm-local/restart with a "
                "model instead (managed containers only)."
            )},
            status_code=409,
        )
    if not _LMS_CLI:
        return JSONResponse({"error": "lms CLI not available"}, status_code=503)
    if not _LOCAL_MODEL_ID_RE.match(model_id):
        return JSONResponse({"error": "invalid model id"}, status_code=400)
    asyncio.create_task(_lms_load_bg(model_id))
    return JSONResponse({"ok": True, "status": "loading", "model": model_id})


@app.post("/api/local/{provider_id}/models/{model_id:path}/unload")
async def unload_provider_model(provider_id: str, model_id: str):
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if "model-control" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    if provider.get("scope") != "local":
        return JSONResponse({"error": "control not available for remote providers"}, status_code=403)
    if not _LOCAL_MODEL_ID_RE.match(model_id):
        return JSONResponse({"error": "invalid model id"}, status_code=400)
    if provider.get("kind") == "plexar":
        # Frees the GPU but KEEPS the declaration, so the row stays in the
        # picker as `state: down` and can be toggled back on. Deliberately not
        # DELETE, which forgets the instance and its whole config.
        return await _plexar_control(provider, model_id, "unload")
    if provider.get("kind") == "vllm":
        return JSONResponse(
            {"error": (
                "vLLM cannot unload a single model — it serves one model per process. "
                "Stopping the process is the only unload, and Plexar Studio only does that for "
                "a container it owns (Settings ▸ Providers ▸ vLLM ▸ \"Managed by Plexar Studio\", "
                "or COCKPIT_MANAGED_VLLM=1)."
            )},
            status_code=409,
        )
    if not _LMS_CLI:
        return JSONResponse({"error": "lms CLI not available"}, status_code=503)
    if not _LOCAL_MODEL_ID_RE.match(model_id):
        return JSONResponse({"error": "invalid model id"}, status_code=400)
    try:
        proc = await asyncio.create_subprocess_exec(
            _LMS_CLI, "unload", model_id,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        _out, err = await proc.communicate()
    except Exception:
        logger.error("lms unload %s crashed", model_id, exc_info=True)
        return JSONResponse({"error": "unload failed"}, status_code=502)
    if proc.returncode != 0:
        logger.error("lms unload %s failed rc=%s: %s", model_id, proc.returncode,
                     (err or b"").decode(errors="replace"))
        return JSONResponse({"error": "unload failed"}, status_code=502)
    return JSONResponse({"ok": True})


@app.post("/api/local/{provider_id}/restart")
async def restart_provider_model(provider_id: str, request: Request):
    """Restart the managed vLLM container with a new model (vLLM has no hot-swap).

    Only valid for the managed vLLM provider; an EXTERNAL vLLM (nothing opted in
    — neither COCKPIT_MANAGED_VLLM=1 nor settings.json providers.vllm.managed —
    or the startup double-bind probe found something already serving) is not
    Plexar Studio's to restart → 409. Killing a container the user started by hand
    would be destructive, so the refusal names the ACTUAL cause (external server,
    save-not-yet-in-effect, or simply off) rather than a single generic line.
    """
    provider = _require_provider(provider_id)
    if provider is None:
        return JSONResponse({"error": "unknown provider"}, status_code=404)
    if provider.get("scope") != "local" or provider.get("kind") != "vllm":
        return JSONResponse({"error": "restart is only supported for the local vLLM provider"}, status_code=409)
    # Ownership is checked BEFORE the capability gate, deliberately: withdrawing
    # "model-control" from an external vLLM is what stops the UI offering the
    # button, but a direct/stale call still deserves the explanation rather than
    # a bare "capability not available".
    if not _vllm_is_managed():
        ownership = _vllm_ownership()
        preamble = (
            "vLLM has no model hot-swap API — one model per process, fixed by "
            "--model at launch — so changing model means restarting the process. "
            "Plexar Studio can only do that for a container it owns. "
        )
        if ownership["external"]:
            cause = (
                "An external vLLM is already answering on this port, so Plexar Studio defers to it. "
                "Restart it where you started it, with the new --model."
            )
        elif ownership["pending_restart"]:
            cause = (
                "\"Managed by Plexar Studio\" is saved but not in effect yet — the container is "
                "started during Plexar Studio startup, so restart Plexar Studio first."
            )
        else:
            cause = (
                "This vLLM is external. Turn on Settings ▸ Providers ▸ vLLM ▸ \"Managed by "
                "Plexar Studio\" (or start Plexar Studio with COCKPIT_MANAGED_VLLM=1) and restart Plexar Studio, "
                "or restart vLLM where you started it, with the new --model."
            )
        return JSONResponse(
            {
                "error": preamble + cause,
                "managed": False,
                "env": "COCKPIT_MANAGED_VLLM",
                "ownership": ownership,
            },
            status_code=409,
        )
    # Reachable only if a COCKPIT_PROVIDERS_FILE entry strips the capability
    # while Plexar Studio still owns the container.
    if "model-control" not in provider["capabilities"]:
        return JSONResponse({"error": "capability not available"}, status_code=404)
    try:
        body = await request.json()
    except Exception:
        return JSONResponse({"error": "invalid JSON body"}, status_code=400)
    model = (body.get("model") or "").strip() if isinstance(body, dict) else ""
    # Hard validation BEFORE any stop/start — the model becomes a docker --model
    # arg (WSL-shell-joined on Windows); reject anything but model-path chars.
    if not _VLLM_MODEL_RE.match(model):
        return JSONResponse({"error": "invalid model — allowed: letters, digits, . _ : / -"}, status_code=400)
    global _vllm_runtime_model
    _vllm_runtime_model = model
    await stop_managed_vllm()
    await start_managed_vllm()
    return JSONResponse({"ok": True, "status": "restarting", "model": model})




# ── API-side usage summary + reference pricing ────────────

_USAGE_SUMMARY_WINDOWS = ("session", "24h", "7d", "lifetime")

# Fallback pricing when web/pricing_models.json (owned by usage_tracker/W3) is
# missing or unreadable -- keeps GET /api/pricing/models always returning 200
# rather than surfacing an em-dash grid. $/1M tokens.
_DEFAULT_PRICING_MODELS = [
    {"id": "claude-sonnet", "label": "Claude Sonnet", "input_per_mtok": 3.0, "output_per_mtok": 15.0, "fetched_at": None},
    {"id": "claude-opus", "label": "Claude Opus", "input_per_mtok": 5.0, "output_per_mtok": 25.0, "fetched_at": None},
    {"id": "claude-haiku", "label": "Claude Haiku", "input_per_mtok": 1.0, "output_per_mtok": 5.0, "fetched_at": None},
    {"id": "fable", "label": "Fable", "input_per_mtok": 10.0, "output_per_mtok": 50.0, "fetched_at": None},
]

_PRICING_MODELS_PATH = os.path.join(os.path.dirname(__file__), "pricing_models.json")


@app.get("/api/usage/summary")
async def get_usage_summary(window: str = "lifetime"):
    """API-side usage comparison data, sourced from usage_tracker (never the broker).

    Shape per the routing/reporting handoff: {runs, tokens{prompt,completion},
    ttft_ms{p50,p95}, wall_ms{p50,p95}, errors_total, cost_usd, by_model:[...]}.
    The API side has no queue -- callers null any field it genuinely cannot
    supply rather than rendering a misleading 0.
    """
    if window not in _USAGE_SUMMARY_WINDOWS:
        return JSONResponse(
            {"error": f"window must be one of {list(_USAGE_SUMMARY_WINDOWS)}"},
            status_code=400,
        )
    try:
        data = usage_tracker.summary(window)
    except Exception:
        logger.debug("usage_tracker.summary(%s) failed", window, exc_info=True)
        return JSONResponse({"reachable": False}, status_code=503)
    return JSONResponse(data)


_USAGE_REPORT_RANGES = ("24h", "7d", "30d", "all")


@app.get("/api/usage/report")
async def get_usage_report(range: str = "7d"):
    """Everything the Reports page renders, in ONE call (KPIs + day series +
    per-model spend + per-tool calls + sessions table + prior-period KPIs).
    See usage_tracker.range_report for the exact formulas; the important ones:

      * cost is API-EQUIVALENT (list $/1M rates), NOT a subscription bill. It
        is the SUM of per-event costs FROZEN at ingest using the price in
        effect at that event's timestamp -- it is never recomputed from current
        prices, so a vendor price change cannot move a past report.
        Local-provider tokens are costed at $0 and never inflate cost; they are
        counted separately and surface via kpis.local_share.
      * cost_basis = {exact, backfilled, unpriced} counts of API events in the
        range. `backfilled` rows were priced retroactively (they predate
        cost-at-ingest), so the UI must say part of the range was priced after
        the fact rather than implying every figure was locked in at the time.
        `unpriced` rows have no price on file: their tokens count, their cost
        is 0.
      * cache_hit_rate = cache_read / (cache_read + input), 0.0 when the
        denominator is 0.
      * by_day is gap-filled -- every day in the range is present, zeroed
        where there was no activity.
      * kpis.tool_calls / sessions[].tool_calls / by_tool are REAL counts of
        persisted `tool_use` blocks (usage_tracker.tool_events). Rows ingested
        before tool tracking shipped carry no tool events, so
        `tool_events_since` gives the earliest recorded tool event (or null) --
        the UI must label the number "recorded since <date>" rather than
        implying full coverage of the range.
      * previous = {available, kpis} for the immediately preceding window of
        equal length. available is false for range=all (no meaningful prior
        period) and whenever the prior window has no data at all, so the UI
        renders no delta instead of a misleading +100%.

    Live session display names are attached where the terminal is still
    running; historical rows keep name=null.
    """
    if range not in _USAGE_REPORT_RANGES:
        return JSONResponse(
            {"error": f"range must be one of {list(_USAGE_REPORT_RANGES)}"},
            status_code=400,
        )
    try:
        data = usage_tracker.range_report(range)
    except ValueError:
        return JSONResponse(
            {"error": f"range must be one of {list(_USAGE_REPORT_RANGES)}"},
            status_code=400,
        )
    except Exception:
        logger.error("usage_tracker.range_report(%s) failed", range, exc_info=True)
        return JSONResponse({"reachable": False}, status_code=503)

    # Best-effort name enrichment from the live session registry.
    try:
        live = pty_manager.sessions
        for row in data.get("sessions", []):
            s = live.get(row.get("terminal_id"))
            if s is not None and getattr(s, "name", None):
                row["name"] = s.name
    except Exception:
        logger.debug("usage report: session name enrichment failed", exc_info=True)

    return JSONResponse(data)


@app.get("/api/reporting/models")
async def get_reporting_models(window: str = "lifetime"):
    """Merged per-model usage report across every pipeline Plexar Studio observes:
    Anthropic + OpenRouter (usage_events, from Claude Code JSONL) and local
    providers (local_runs, from the vLLM/LM Studio tagging shims), with
    per-repo attribution. This is the merge point -- see usage_tracker.model_report.
    """
    if window not in _USAGE_SUMMARY_WINDOWS:
        return JSONResponse(
            {"error": f"window must be one of {list(_USAGE_SUMMARY_WINDOWS)}"},
            status_code=400,
        )
    try:
        data = usage_tracker.model_report(window)
    except ValueError:
        return JSONResponse(
            {"error": f"window must be one of {list(_USAGE_SUMMARY_WINDOWS)}"},
            status_code=400,
        )
    except Exception:
        logger.error("usage_tracker.model_report(%s) failed", window, exc_info=True)
        return JSONResponse({"reachable": False}, status_code=503)
    return JSONResponse(data)


@app.get("/api/pricing/models")
async def get_pricing_models():
    """Reference pricing table for the Ledger's 'avoided cost' math.

    Reads web/pricing_models.json (owned by usage_tracker/W3, a checked-in
    JSON with a fetched_at date, not a live call on render). Falls back to a
    small inline default -- and still returns 200 -- when the file is missing
    or unreadable.
    """
    try:
        with open(_PRICING_MODELS_PATH, "r", encoding="utf-8") as f:
            data = json.load(f)
        models = data["models"] if isinstance(data, dict) else data
        if not isinstance(models, list) or not models:
            raise ValueError("pricing_models.json has no models")
        return JSONResponse(models)
    except Exception:
        logger.debug("pricing_models.json unreadable, falling back to default pricing", exc_info=True)
        return JSONResponse(_DEFAULT_PRICING_MODELS)


# ── Live model prices (append-only snapshots + daily OpenRouter poll) ──
#
# The store is APPEND-ONLY: a price change writes a NEW row with a later
# effective_from and never touches the old one. usage_tracker freezes each
# event's cost at ingest from the rate in effect at that moment, so refreshing
# prices changes what FUTURE turns cost and can never re-price history.

# The loop wakes often but only polls when the cadence
# (COCKPIT_PRICING_REFRESH_HOURS, default 24h) has actually elapsed. Short ticks
# instead of one 24h sleep so a long-running desktop app that was suspended
# mid-sleep still refreshes promptly after waking.
_PRICING_LOOP_TICK_SECONDS = 900


async def _pricing_refresh_loop() -> None:
    """Poll OpenRouter for current prices on a cadence. Best-effort.

    Runs the blocking urllib fetch via ``asyncio.to_thread`` so the event loop
    is never blocked. A network failure logs a warning and changes nothing --
    the loop keeps going, and Plexar Studio keeps serving with the prices it already
    has.
    """
    try:
        while True:
            try:
                due = await asyncio.to_thread(
                    pricing_store.refresh_due, pricing_store_module.SOURCE_OPENROUTER
                )
                if due:
                    await asyncio.to_thread(pricing_store.refresh_openrouter)
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.error("Pricing refresh loop iteration failed", exc_info=True)
            await asyncio.sleep(_PRICING_LOOP_TICK_SECONDS)
    except asyncio.CancelledError:
        pass


def _pricing_payload() -> dict:
    return {
        "models": pricing_store.latest_prices(),
        "last_refresh": {
            "openrouter": pricing_store.last_refresh(pricing_store_module.SOURCE_OPENROUTER),
            "json": pricing_store.last_refresh(pricing_store_module.SOURCE_JSON),
        },
        "next_refresh": pricing_store.next_refresh(pricing_store_module.SOURCE_OPENROUTER),
        "refresh_hours": pricing_store_module.refresh_hours(),
    }


@app.get("/api/pricing")
async def get_pricing():
    """Current effective price per model, plus refresh bookkeeping.

    `models` is the NEWEST snapshot per model (`$/1M tokens`, with null meaning
    "the vendor did not publish this rate" -- distinct from 0.0, which means
    genuinely free). Older snapshots are retained but not returned here; they
    exist so historical costs stay pinned to the rate that was in effect.
    """
    try:
        return JSONResponse(_pricing_payload())
    except Exception:
        logger.error("Failed building pricing payload", exc_info=True)
        return JSONResponse({"reachable": False}, status_code=503)


@app.post("/api/pricing/refresh")
async def post_pricing_refresh():
    """Manually poll OpenRouter now, ignoring the cadence.

    Always returns 200 with the refresh outcome (`ok`, `models_seen`,
    `rows_written`, `error`) plus the resulting pricing payload -- a failed poll
    is a reportable result, not a server error, and it leaves prices untouched.
    """
    try:
        result = await asyncio.to_thread(pricing_store.refresh_openrouter)
    except Exception:
        logger.error("Manual pricing refresh failed", exc_info=True)
        result = {"ok": False, "source": pricing_store_module.SOURCE_OPENROUTER,
                  "models_seen": 0, "rows_written": 0, "error": "refresh failed"}
    payload = {"refresh": result}
    try:
        payload.update(_pricing_payload())
    except Exception:
        logger.error("Failed building pricing payload after refresh", exc_info=True)
    return JSONResponse(payload)


# Legacy routes: delegate to the default provider so old clients keep working.


# ── Unified Prometheus exporter (Plexar Studio as the fleet metrics hub) ──
#
# vLLM speaks Prometheus natively; LM Studio does NOT (the lane broker used to
# synthesise counters for it, and that went with the broker in T11 -- so LM
# Studio now contributes `up` and its model ceiling, and no run counters).
# Plexar Studio already holds every provider's stats via its adapters and re-exports
# them ALL as one Prometheus target at GET /metrics, each series labeled by
# provider — so Prometheus/Grafana see every backend (vLLM + LM Studio + future)
# side by side from a single scrape. Read-only; best-effort per provider.

def _provider_snapshot(provider: dict) -> dict:
    """Blocking: normalized {metrics, up} for one provider (or up:False)."""
    caps = provider.get("capabilities", [])
    out = {"up": False, "metrics": None}
    if "metrics" in caps:
        try:
            if provider.get("kind") == "vllm":
                out["metrics"] = _vllm_metrics(provider["broker_url"], "lifetime")
            else:
                out["metrics"] = _broker_get("/metrics", "window=lifetime", provider["broker_url"])
            out["up"] = True
        except Exception:
            logger.debug("Prometheus export: %s metrics unreachable", provider["id"], exc_info=True)
            # vLLM offline: keep exporting persisted lifetime so the Grafana
            # series stays continuous (up=0 but counters don't drop to nothing).
            if provider.get("kind") == "vllm":
                out["metrics"] = _vllm_offline_snapshot()
    if "models" in caps:
        try:
            md = _mgmt_get(provider, _models_path(provider))
            rows = md.get("data") or md.get("models") or []
            ceilings = [m.get("max_model_len") or m.get("max_context_length") for m in rows]
            ceilings = [c for c in ceilings if isinstance(c, (int, float)) and c > 0]
            out["model_max"] = max(ceilings) if ceilings else None
        except Exception:
            logger.debug("Prometheus export: %s models unreachable", provider["id"], exc_info=True)
    return out


def _render_prometheus(pairs: list) -> str:
    """Render (provider, snapshot) pairs as Prometheus text-exposition format.

    Emits a stable ``cockpit_provider_*`` gauge family, each series labeled
    ``provider`` + ``kind``. Null sub-values are skipped (no misleading zeros).
    """
    seen_help: set = set()
    lines: list = []

    def emit(name, help_text, provider, kind, value):
        if value is None:
            return
        try:
            v = float(value)
        except (TypeError, ValueError):
            return
        if name not in seen_help:
            lines.append(f"# HELP {name} {help_text}")
            lines.append(f"# TYPE {name} gauge")
            seen_help.add(name)
        pid = str(provider).replace("\\", "").replace('"', "")
        k = str(kind).replace("\\", "").replace('"', "")
        lines.append(f'{name}{{provider="{pid}",kind="{k}"}} {v}')

    for provider, snap in pairs:
        pid = provider["id"]
        kind = provider.get("kind", "")
        emit("cockpit_provider_up", "1 if the provider answered this scrape", pid, kind, 1 if snap["up"] else 0)
        m = snap.get("metrics")
        if isinstance(m, dict) and m.get("reachable") is not False:
            tt = m.get("tokens_total") or {}
            emit("cockpit_provider_runs_total", "Completed runs (lifetime)", pid, kind, m.get("runs_total"))
            emit("cockpit_provider_prompt_tokens_total", "Prompt tokens (lifetime)", pid, kind, tt.get("prompt"))
            emit("cockpit_provider_completion_tokens_total", "Completion tokens (lifetime)", pid, kind, tt.get("completion"))
            tps = m.get("tokens_per_sec") or {}
            emit(
                "cockpit_provider_tps", "Tokens/sec (completion ÷ wall)", pid, kind,
                tps.get("avg") if tps.get("avg") is not None else tps.get("current"),
            )
            dec = m.get("decode_tokens_per_sec") or {}
            emit(
                "cockpit_provider_decode_tps", "Per-stream decode tokens/sec", pid, kind,
                dec.get("avg") if dec.get("avg") is not None else dec.get("current"),
            )
            ttft = m.get("ttft_ms") or {}
            emit(
                "cockpit_provider_ttft_p50_seconds", "Time-to-first-token p50", pid, kind,
                (ttft.get("p50") / 1000) if isinstance(ttft.get("p50"), (int, float)) else None,
            )
            emit(
                "cockpit_provider_ttft_p95_seconds", "Time-to-first-token p95", pid, kind,
                (ttft.get("p95") / 1000) if isinstance(ttft.get("p95"), (int, float)) else None,
            )
            rt = m.get("run_time_ms") or {}
            emit(
                "cockpit_provider_run_time_p50_seconds", "Wall time per run p50", pid, kind,
                (rt.get("p50") / 1000) if isinstance(rt.get("p50"), (int, float)) else None,
            )
            emit(
                "cockpit_provider_run_time_p95_seconds", "Wall time per run p95", pid, kind,
                (rt.get("p95") / 1000) if isinstance(rt.get("p95"), (int, float)) else None,
            )
            eng = m.get("engine") or {}
            emit("cockpit_provider_running", "Requests decoding now (in-engine)", pid, kind, eng.get("running"))
            emit("cockpit_provider_waiting", "Requests waiting (in-engine)", pid, kind, eng.get("waiting"))
            emit("cockpit_provider_kv_cache_pct", "KV-cache utilization %", pid, kind, eng.get("kv_cache_pct"))
            ctx = m.get("context") or {}
            cin = ctx.get("in") or {}
            cout = ctx.get("out") or {}
            emit("cockpit_provider_req_prompt_tokens_avg", "Avg prompt (input) tokens per request", pid, kind, cin.get("avg"))
            emit("cockpit_provider_req_prompt_tokens_p95", "p95 prompt (input) tokens per request", pid, kind, cin.get("p95"))
            emit(
                "cockpit_provider_req_completion_tokens_avg", "Avg completion (output) tokens per request", pid, kind,
                cout.get("avg"),
            )
            emit(
                "cockpit_provider_req_completion_tokens_p95", "p95 completion (output) tokens per request", pid, kind,
                cout.get("p95"),
            )
            emit("cockpit_provider_model_max_tokens", "Model max context window (ceiling)", pid, kind, snap.get("model_max"))
        # `cockpit_provider_queue_depth` was emitted here from the lane
        # broker's /queue snapshot and is GONE with it (T11). The in-engine
        # `cockpit_provider_waiting` series above is the surviving depth
        # signal and it is a different measurement -- vLLM's own scheduler
        # backlog, not a front-end lane queue. Grafana panels keyed on the
        # old series will go empty rather than silently read the new one.

    return "\n".join(lines) + "\n"


@app.get("/metrics")
async def prometheus_metrics():
    """Unified Prometheus scrape for ALL registered providers (fleet hub)."""
    providers = list(_PROVIDERS.values())
    snaps = await asyncio.gather(*[asyncio.to_thread(_provider_snapshot, p) for p in providers])
    body = _render_prometheus(list(zip(providers, snaps)))
    return Response(body, media_type="text/plain; version=0.0.4; charset=utf-8")


# ── Time-series history (Prometheus proxy for the in-app History view) ──
#
# Plexar Studio fronts its own themed History view instead of Grafana. PromQL stays
# SERVER-SIDE (curated named metrics only) — the browser sends a metric key +
# provider + window, never raw PromQL, and never learns the Prometheus URL
# (same SSRF stance as the broker proxy). Read-only.

_PROMETHEUS_URL = os.getenv("COCKPIT_PROMETHEUS_URL", "http://127.0.0.1:9491").rstrip("/")

# metric key -> PromQL template (%s = provider label regex). All are gauges the
# Plexar Studio exporter emits, so query_range over them is a clean time-series.
_TSDB_METRICS = {
    "throughput_tps": 'cockpit_provider_tps{provider=~"%s"}',
    "decode_tps": 'cockpit_provider_decode_tps{provider=~"%s"}',
    # `queue_depth` is REMOVED, not re-pointed. The exporter no longer emits
    # cockpit_provider_queue_depth (it came from the lane broker, T11), and
    # aliasing this key to `waiting` would answer a question about a lane
    # queue with a number about vLLM's scheduler -- a different measurement
    # wearing the old name.
    "running": 'cockpit_provider_running{provider=~"%s"}',
    "waiting": 'cockpit_provider_waiting{provider=~"%s"}',
    "kv_cache_pct": 'cockpit_provider_kv_cache_pct{provider=~"%s"}',
    "ttft_p95_seconds": 'cockpit_provider_ttft_p95_seconds{provider=~"%s"}',
    "run_time_p95_seconds": 'cockpit_provider_run_time_p95_seconds{provider=~"%s"}',
    "prompt_tokens_p95": 'cockpit_provider_req_prompt_tokens_p95{provider=~"%s"}',
    "completion_tokens_p95": 'cockpit_provider_req_completion_tokens_p95{provider=~"%s"}',
    "runs_total": 'cockpit_provider_runs_total{provider=~"%s"}',
}
# window -> (range seconds, step seconds)
_TSDB_WINDOWS = {
    "session": (3600, 15),
    "24h": (86400, 300),
    "7d": (604800, 3600),
    "lifetime": (2592000, 21600),
}
_TSDB_PROVIDER_RE = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")


@app.get("/api/tsdb/status")
async def tsdb_status():
    """Is the Prometheus history store reachable? (History view gates on this.)"""
    try:
        await asyncio.to_thread(_http_get_text, _PROMETHEUS_URL + "/-/ready")
        return JSONResponse({"reachable": True})
    except Exception:
        return JSONResponse({"reachable": False})


@app.get("/api/tsdb/query_range")
async def tsdb_query_range(metric: str, provider: str = "all", window: str = "24h"):
    """Curated time-series for the in-app History view. Server owns the PromQL."""
    expr = _TSDB_METRICS.get(metric)
    if expr is None:
        return JSONResponse({"error": "unknown metric"}, status_code=404)
    if window not in _TSDB_WINDOWS:
        return JSONResponse({"error": "unknown window"}, status_code=400)
    if provider != "all" and not _TSDB_PROVIDER_RE.match(provider):
        return JSONResponse({"error": "invalid provider"}, status_code=400)
    import urllib.parse
    prov = ".*" if provider == "all" else provider
    span, step = _TSDB_WINDOWS[window]
    now = int(_time.time())
    query = urllib.parse.urlencode({"query": expr % prov, "start": now - span, "end": now, "step": step})
    try:
        data = await asyncio.to_thread(_broker_get, "/api/v1/query_range", query, _PROMETHEUS_URL)
    except Exception:
        logger.debug("TSDB query_range unreachable (metric=%s)", metric, exc_info=True)
        return JSONResponse({"reachable": False}, status_code=503)
    return JSONResponse(data)


# ── In-app history from Plexar Studio's OWN store (no Prometheus dependency) ──

@app.get("/api/history/status")
async def history_status():
    """History is derived from Plexar Studio's own JSONL — always 'reachable'; report
    how many samples have accrued so the UI can show an empty-until-warm state."""
    try:
        with open(_FLEET_LOG, "r", encoding="utf-8") as f:
            n = sum(1 for _ in f)
    except FileNotFoundError:
        n = 0
    return JSONResponse({"reachable": True, "samples": n})


@app.get("/api/history/query")
async def history_query(metric: str, provider: str = "all", window: str = "24h"):
    """Curated time-series from Plexar Studio's fleet log — the self-contained History
    view backend (replaces the Prometheus proxy; no external TSDB needed)."""
    field = _FLEET_METRICS.get(metric)
    if field is None:
        return JSONResponse({"error": "unknown metric"}, status_code=404)
    if window not in _FLEET_WINDOW_S:
        return JSONResponse({"error": "unknown window"}, status_code=400)
    if provider != "all" and not _TSDB_PROVIDER_RE.match(provider):
        return JSONResponse({"error": "invalid provider"}, status_code=400)
    grouped = await asyncio.to_thread(_query_fleet_history, field, provider, _FLEET_WINDOW_S[window])
    series = [{"provider": pid, "kind": g["kind"], "points": g["points"]} for pid, g in grouped.items()]
    return JSONResponse({"reachable": True, "series": series})


@app.get("/api/local/metrics")
async def get_local_metrics(window: str = "lifetime"):
    """Proxy the broker's read-only metrics aggregates for a time window.

    ``window`` is validated against the broker's documented set BEFORE
    forwarding — an unbounded client string is never passed to the broker.
    """
    return await get_provider_metrics(_DEFAULT_PROVIDER, window)


# ── Studio Remote (protocol v1) ──────────────────────────

import subagent_watch  # noqa: E402 -- read-only view of Claude Agent-tool subagents
import agent_api  # noqa: E402 -- agent sub-sessions; token-scoped, see its docstring
agent_api.configure(pty_manager=pty_manager, create_from_body=_create_terminal_from_body,
                    paste_and_submit=_paste_and_submit, wait_for_idle=_wait_for_idle_simple)
app.include_router(agent_api.router)
import remote_gateway  # noqa: E402 -- grouped with the other post-app-creation router wiring
from remote_devices import DeviceStore  # noqa: E402


@app.websocket("/remote/v1/sessions/{terminal_id}/stream")
async def websocket_remote_stream(websocket: WebSocket, terminal_id: str):
    """Read-only live terminal stream for a paired device.

    Deliberately NOT the desktop's `/ws/terminal/{id}`: this handler never reads
    or writes `session.active_consumer`. That counter is the desktop's
    latest-connection-wins generation, and a phone attaching must never displace
    the pane the owner is typing in. Input from a device goes through the REST
    `/remote/v1/sessions/{id}/input` route instead, so this socket is output-only.

    Every refusal is a close BEFORE accept(): Starlette turns that into an HTTP
    403 on the handshake, so a caller without a device token never holds a live
    socket, and 101-then-close never leaks a terminal-id oracle.
    """
    if not remote_gateway.remote_enabled():
        await websocket.close(code=4403, reason="remote disabled")
        return
    device = remote_gateway.authenticate_websocket(websocket)
    if device is None:
        await websocket.close(code=4401, reason="unauthorized")
        return
    session = pty_manager.get_terminal(terminal_id)
    if session is None:
        await websocket.close(code=4004, reason="Terminal not found")
        return

    await websocket.accept()
    remote_gateway.registry.register(device.id, websocket)

    from terminal_history import coalesce_chunks

    raw_after = websocket.query_params.get("after")
    try:
        cursor = int(raw_after) if raw_after is not None else None
        if cursor is not None and cursor < 0:
            cursor = None
    except ValueError:
        cursor = None

    # This socket's OWN wakeup. _session_reader sets every member of
    # remote_listeners on append, so N devices and the desktop pane each wake
    # independently and none consumes another's event.
    listener = asyncio.Event()
    session.remote_listeners.add(listener)

    async def stream_to_ws():
        nonlocal cursor
        initial = True
        # The dims this socket last told the phone about. Set from
        # session.cols/rows every time a replay_start goes out (it already
        # carries the current dims), and again whenever a resize frame is
        # sent -- so a wake with unchanged dims never sends anything extra.
        last_dims = None
        while True:
            # Cleared BEFORE the snapshot: an append racing the sends below
            # re-sets the event and is picked up next iteration. Clearing after
            # would swallow that wakeup and stall the phone.
            listener.clear()
            snapshot = session.history.snapshot(cursor)
            if initial or snapshot["reset"]:
                last_dims = (session.cols, session.rows)
                await websocket.send_json({"type": "replay_start", "reset": snapshot["reset"],
                                           "truncated": snapshot["truncated"],
                                           "cols": last_dims[0], "rows": last_dims[1]})
            for seq, data in coalesce_chunks(snapshot["chunks"], 64 * 1024):
                await websocket.send_json({"type": "output", "seq": seq, "data": data})
            cursor = snapshot["sequence"]
            if initial or snapshot["reset"]:
                await websocket.send_json({"type": "replay_end", "seq": cursor})
            initial = False
            if not session.alive:
                await websocket.send_json({"type": "ended"})
                return
            # Every wake -- a real append or the liveness timeout below --
            # re-checks the PTY's own dims (the desktop is the only writer of
            # session.cols/rows; this loop never resizes anything). A resize
            # frame therefore only ever follows a replay_end, never rides
            # inside the replay_start/output/replay_end burst above, and goes
            # out at most once per actual change.
            current_dims = (session.cols, session.rows)
            if current_dims != last_dims:
                last_dims = current_dims
                await websocket.send_json({"type": "resize", "cols": current_dims[0],
                                           "rows": current_dims[1]})
            # A liveness re-check for the branch above ONLY; new output arrives
            # via the event, never by waiting this out.
            try:
                await asyncio.wait_for(listener.wait(), timeout=0.5)
            except asyncio.TimeoutError:
                pass

    async def ws_to_stream():
        while True:
            raw = await websocket.receive_text()
            try:
                message = json.loads(raw)
            except (ValueError, TypeError):
                continue
            if isinstance(message, dict) and message.get("type") == "ping":
                await websocket.send_json({"type": "pong"})

    stream_task = asyncio.create_task(stream_to_ws())
    read_task = asyncio.create_task(ws_to_stream())
    try:
        done, pending = await asyncio.wait(
            [stream_task, read_task], return_when=asyncio.FIRST_COMPLETED
        )
        for task in pending:
            task.cancel()
        for task in done:
            task.result()
    except WebSocketDisconnect:
        pass
    except _WS_SEND_CLOSED_EXC as e:
        # Covers RuntimeError/ConnectionError plus a bare ConnectionClosed from
        # the underlying websockets library when the phone is already gone --
        # end quietly rather than let uvicorn log "Exception in ASGI
        # application". Same posture as /ws/terminal's replay_to_ws/pty_to_ws.
        logger.debug("Remote stream for terminal %s ended: %s", terminal_id, e)
    finally:
        session.remote_listeners.discard(listener)
        remote_gateway.registry.unregister(device.id, websocket)


app.include_router(remote_gateway.router)
app.include_router(remote_gateway.admin_router)
import slash_catalog  # noqa: E402 -- phone slash-command catalogue, wired beside the gateway

app.include_router(slash_catalog.router)

# The Studio-managed Cloudflare connector. Its routes live under /api/remote/
# and are therefore ordinary origin-guarded /api routes — no exemption is added
# or wanted; only /remote/v1/* (the phone's surface) is exempt.
import remote_tunnel  # noqa: E402 -- grouped with the remote router wiring above

app.include_router(remote_tunnel.router)

# Studio-to-Studio peers: this Studio pairs with ANOTHER machine's Studio the way
# the phone does and proxies its sessions. Ordinary origin-guarded /api and /ws
# routes; the peer's token stays in config.json and never reaches the page.
import remote_peers  # noqa: E402 -- grouped with the remote router wiring above
import remote_lan  # noqa: E402 -- the local-network listener; started in lifespan

app.include_router(remote_peers.router)

# The app background image (Settings > Appearance).
import background_image  # noqa: E402 -- router wiring, same grouping

app.include_router(background_image.router)

import dictation  # noqa: E402 -- local speech-to-text router, same grouping

app.include_router(dictation.router)

def _remote_claude_messages(session) -> list[dict]:
    """`RemoteBackend.messages_claude`: this session's JSONL, parsed, or [].

    The path comes from `pty_manager._get_jsonl_path` — the SAME discovery the
    rest of Studio uses, including its refusal to hand a non-claude-code session
    somebody else's transcript. A session that has not written one yet is an
    empty list, not an error.
    """
    from jsonl_watcher import read_all_messages

    path = pty_manager._get_jsonl_path(session)
    if not path:
        return []
    return read_all_messages(str(path))


def _remote_codex_transcript(session, before: int | None, limit: int):
    """`RemoteBackend.transcript_codex`: the EXACT route the desktop reads.

    Keyed by terminal id rather than by the session object only because that is
    the route's own signature; going through it keeps the rebinding guard and
    the usage refresh that route performs.
    """
    return get_codex_transcript(getattr(session, "id", "") or "", before, limit)


# Held in a module global as well as handed to the gateway: the handshake route
# below needs the SAME store, and a second DeviceStore over the same file would
# be a second cache of the same truth.
_remote_device_store = DeviceStore(app_paths.data_path("remote_devices.json"))

# Wired at IMPORT time, not in lifespan: a TestClient-based test constructs the
# app without ever running startup, and an unconfigured gateway would 500 there
# while working in production — the kind of split that hides a real defect.
remote_gateway.configure(
    remote_gateway.RemoteBackend(
        settings=settings_store.read_settings,
        app_version=_app_version,
        list_sessions=lambda: _tag_terminal_origins(pty_manager.list_terminals()),
        get_session=pty_manager.get_terminal,
        create_session=_create_remote_terminal,
        submit=_paste_and_submit,
        resize=pty_manager.resize_terminal,
        # The desktop's own subagent reads, so a peer Studio sees what the sidebar does.
        subagents=_subagents_snapshot,
        subagent_report=lambda tid, aid: _subagent_report(tid, aid, require_known=True),
        # The same framework reads the desktop's own orch routes make.
        orch_runs=lambda: framework_client.fetch_orch_runs(_framework_base_url()),
        orch_events=lambda since: framework_client.fetch_orch_events(_framework_base_url(), since),
        write_raw=pty_manager.write_pty_async,
        interrupt=lambda terminal_id: pty_manager.write_pty_async(terminal_id, "\x1b"),
        # The four below are wired to the EXACT callables the desktop's own
        # routes use, not to copies: browse_directories is GET /api/browse,
        # kill_terminal is DELETE /api/terminals/{id}, get_models is
        # GET /api/models. A wrapper here would be a second code path to drift.
        browse=browse_directories,
        delete_session=pty_manager.kill_terminal,
        recent_workdirs=usage_tracker.recent_workdirs,
        anthropic_models=get_models,
        messages_claude=_remote_claude_messages,
        transcript_codex=_remote_codex_transcript,
        upload_dir=lambda: str(UPLOAD_DIR),
        save_upload=_remote_save_upload,
        git_branch=lambda workdir: _git_branch_from_head(workdir)[1] if workdir else None,
    ),
    _remote_device_store,
)


# ── The Plexar handshake ─────────────────────────────────
#
# One route, shared by every Plexar product (Studio, Chat, LLM, Email), so a hub
# can ask "what are you, and am I signed in?" without knowing the product first.
# The products' APIs are deliberately NOT unified — only this handshake is.

# What Studio offers a paired phone once remote access is on. Empty when it is
# off: a client must hide a surface whose capability is absent rather than
# render a control that 404s.
_HANDSHAKE_CAPABILITIES = ("sessions", "terminal", "chat", "spawn", "upload", "files")


def _handshake_authenticated(request: Request) -> bool:
    """True only for a request carrying a currently-valid device bearer token.

    Deliberately NOT routed through `remote_gateway.require_device`, which
    RAISES 401/404. Here a missing, malformed or revoked token is simply
    `authenticated: false` — an answer, where a 401 would merge "wrong
    credential" with "server down" and those have opposite remedies.
    """
    if not remote_gateway.remote_enabled():
        return False
    try:
        token = remote_gateway._bearer_token(request.headers)
        return bool(token) and _remote_device_store.authenticate(token) is not None
    except Exception:  # noqa: BLE001 - the handshake answers 200 whenever we are up
        logger.warning("Handshake device lookup failed", exc_info=True)
        return False


@app.get("/.well-known/plexar")
async def plexar_handshake(request: Request):
    """The estate-wide handshake. Always 200 while the process is up.

    Origin-exempt (`origin_guard.is_origin_exempt`) and unauthenticated. The
    body carries no secret, no filesystem path, no hostname and no private
    count — a reviewer must be able to check that by reading the literal below,
    and a test asserts it.

    It answers 200 with empty capabilities even when `remote.enabled` is false.
    That is the ONE place the remote surface is not 404-when-disabled, and it is
    deliberate: a hub must be able to tell "off" from "absent", so the user sees
    "remote access is off" instead of a useless "unreachable".
    """
    enabled = remote_gateway.remote_enabled()
    return JSONResponse({
        "plexar": 1,
        "product": "studio",
        "name": "Plexar Studio",
        "version": _app_version(),
        "authenticated": _handshake_authenticated(request),
        "auth": "device-token",
        "capabilities": list(_HANDSHAKE_CAPABILITIES) if enabled else [],
        "detail": {"remote_enabled": enabled},
    })


# ── Static files ─────────────────────────────────────────


# Serve React frontend assets (JS, CSS, images from Vite build)
@app.get("/assets/{path:path}")
async def frontend_assets(path: str):
    if FRONTEND_DIST.is_dir():
        file_path = FRONTEND_DIST / "assets" / path
        if file_path.is_file():
            # Vite content-hashes all asset filenames (e.g. index-Cy6SfuEk.js),
            # so these are safe to cache forever.
            return FileResponse(
                file_path,
                headers={"Cache-Control": "public, max-age=31536000, immutable"},
            )
    return HTMLResponse("Not found", 404)


# Serve frontend root-level static files (favicon, icons, etc.)
@app.get("/favicon.svg")
@app.get("/favicon.png")
@app.get("/icons.svg")
@app.get("/app-icon.png")
@app.get("/icon-192.png")
@app.get("/icon-512.png")
async def frontend_root_files(request: Request):
    if FRONTEND_DIST.is_dir():
        filename = request.url.path.lstrip("/")
        file_path = FRONTEND_DIST / filename
        if file_path.is_file():
            return FileResponse(file_path)
    return HTMLResponse("Not found", 404)


#: Exit code meaning "stopped so the installer can replace me -- do NOT restart".
#: lib.rs treats it like ATTACH_EXIT_CODE (3): the supervisor stands down.
UPDATE_EXIT_CODE = 4


@app.post("/api/shutdown")
async def api_shutdown(reason: str = ""):
    """Stop the sidecar -- called by the auto-updater before replacing the exe.

    WHY `reason=update` EXISTS. The plain path ends the process with an exit the
    Tauri supervisor cannot tell from a crash, so its Terminated handler restarted
    the sidecar after a 2 s backoff -- while the updater was still downloading a
    52 MB installer. By the time NSIS ran, a fresh sidecar held
    plexar-studio-server.exe open, the file could not be replaced, the install
    did not take, and the next launch offered the same update again. A user saw
    "update available" on every start. Exiting UPDATE_EXIT_CODE tells lib.rs this
    exit was requested, so nothing respawns into the installer's way.

    os._exit, not a signal: on Windows os.kill(pid, 15) is TerminateProcess with
    code 15 anyway (no graceful path existed), and _exit lets us choose the code.
    """
    loop = asyncio.get_event_loop()
    if reason == "update":
        loop.call_later(0.3, lambda: os._exit(UPDATE_EXIT_CODE))
    else:
        loop.call_later(0.3, lambda: os.kill(os.getpid(), 15))  # after the response is sent
    return {"status": "shutting down", "reason": reason or None}


# Hosts considered loopback-only — anything else means the API (which has no
# authentication) is reachable from other machines on the LAN.
_LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}

# uvicorn's built-in WebSocket ping/pong is a LIVENESS signal, and this app
# already has a stronger one: the 30 s application-level heartbeat in
# websocket_terminal, plus client-side replay-from-cursor on reconnect. What
# uvicorn's defaults (ws_ping_interval=20.0, ws_ping_timeout=20.0) actually do
# here is turn an event-loop STALL into a mass disconnect: a GIL-holding scan
# elsewhere on the loop for >20s means uvicorn never gets to send or process a
# pong in time, and it closes EVERY open terminal socket with 1011 "keepalive
# ping timeout" the moment the loop frees up — the client sees every pane say
# "[Reconnecting in 1s...]" at once for a server that was never actually gone.
# ws_ping_timeout is widened to 120s (matching the Tauri watchdog's
# HEALTH_FAILURES_BEFORE_KILL tolerance of 24 x 5s) so a stall shorter than
# that self-heals via reconnect-and-replay instead of a hard close.
def _tag_api_routes() -> None:
    """Assign each route its /docs section by path prefix (see _API_TAGS), and
    stamp the real app version (defined after `app`, so not in the constructor)."""
    app.version = _app_version() or "dev"

    def _routes(routes, prefix=""):
        for route in routes:
            # Included routers stay wrapped; their routes carry paths relative
            # to the router's own prefix.
            inner = getattr(route, "original_router", None)
            if inner is not None:
                yield from _routes(inner.routes, prefix)
            else:
                yield prefix, route

    for prefix, route in _routes(app.routes):
        path = prefix + getattr(route, "path", "")
        if not hasattr(route, "tags") or route.tags:
            continue
        route.tags = [next((name for p, name, _ in _API_TAGS if path.startswith(p)), "System")]


_tag_api_routes()

_WS_PING_INTERVAL_S = 20.0
_WS_PING_TIMEOUT_S = 120.0


def main():
    import uvicorn
    port = int(os.getenv("PORT", "8420"))
    # Default to loopback-only. The server has no authentication, so binding
    # 0.0.0.0 by default would expose filesystem browse/upload endpoints and
    # arbitrary process spawn (new PTY sessions run `claude`) to the whole
    # LAN. HOST still overrides for anyone who explicitly wants that.
    host = os.getenv("HOST", "127.0.0.1")
    url = f"http://localhost:{port}"
    logger.info("Plexar Studio -> %s", url)
    if host not in _LOOPBACK_HOSTS:
        logger.warning(
            "Plexar Studio is binding to %s, which is NOT loopback-only — the API has "
            "no authentication, so it will be reachable by anyone on the LAN "
            "(filesystem browse/upload, arbitrary process spawn). Set HOST=127.0.0.1 "
            "unless you specifically intend to expose it.",
            host,
        )
    # Port-holder guard. The sidecar deliberately outlives the desktop app
    # (Tauri kills only the PyInstaller bootloader; measured 2026-09-08 the
    # Python child keeps answering on its port), which is how sessions
    # survive a window close. On relaunch the port is therefore usually held
    # by a previous Studio: a HEALTHY one is attached to (exit
    # ATTACH_EXIT_CODE, which lib.rs treats as "do not restart"), a HUNG one
    # is terminated so this instance can bind, and a foreign holder is named
    # and left alone. Without this, a hung 2.1.6 sidecar produced twelve
    # consecutive bind failures this morning, each invisible in cockpit.log.
    from instance_guard import ATTACH_EXIT_CODE, resolve_port
    verdict = resolve_port(host, port, logger=logger)
    if verdict.state == "healthy":
        sys.exit(ATTACH_EXIT_CODE)
    # Auto-open browser unless suppressed
    if os.getenv("NO_BROWSER", "").lower() not in ("1", "true", "yes"):
        import threading
        threading.Timer(1.5, lambda: webbrowser.open(url)).start()
    # log_config=None: uvicorn's default dictConfig strips every handler from
    # its own loggers, which is how "[Errno 10048]" never reached cockpit.log.
    # logging_config.setup() already routes uvicorn.* to stderr + the file.
    # ws_ping_interval/ws_ping_timeout: see _WS_PING_INTERVAL_S / _WS_PING_TIMEOUT_S
    # above -- a stall is not a dead client, and the app already has its own
    # heartbeat + reconnect-and-replay.
    uvicorn.run(
        app, host=host, port=port, log_config=None,
        ws_ping_interval=_WS_PING_INTERVAL_S, ws_ping_timeout=_WS_PING_TIMEOUT_S,
    )


if __name__ == "__main__":
    main()
