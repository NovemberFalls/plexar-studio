"""Persistent server-side settings store for user-configurable API keys.

Stores provider API keys entered via Settings in a small JSON config file
under the resolved application data directory (normally
``~/.plexar-studio/config.json``). This is independent of
``web/.env`` (which is read once via ``load_dotenv()`` in server.py); the UI
key takes precedence, and the env var is the fallback for headless/dev setups.

Nothing in this module ever logs or returns a full key -- see ``mask_key``.
"""

from __future__ import annotations

import app_paths

import json
import logging
import os
import re
import tempfile
import threading
from pathlib import Path

logger = logging.getLogger("cockpit.settings")

# Resolved through app_paths like every other store. This module was MISSED in
# the Claude Cockpit -> Plexar move, which is why both directories kept
# existing: the four data stores migrated and settings/config carried on
# writing to the old one, so the migration warning fired on every start and a
# key entered in Settings landed somewhere the rest of the app had left.
CONFIG_DIR = app_paths.data_dir()
CONFIG_FILE = CONFIG_DIR / "config.json"
# Sibling of config.json. config.json holds SECRETS (the OpenRouter key);
# settings.json holds only non-secret user preferences and is safe to export.
# Preferences share the resolved application data directory with the stores;
# app_paths handles environment overrides and legacy data migrations.
SETTINGS_FILE = CONFIG_DIR / "settings.json"

_KEY_FIELD = "openrouter_api_key"
_ANTHROPIC_KEY_FIELD = "anthropic_api_key"

# Both provider keys live in config.json (secrets), NEVER in settings.json --
# settings.json is user-exportable by design, so a key must never land there.
_PLEXAR_KEY_FIELD = "plexar_api_key"

_KEY_FIELDS = {
    "openrouter": (_KEY_FIELD, "OPENROUTER_API_KEY"),
    "anthropic": (_ANTHROPIC_KEY_FIELD, "ANTHROPIC_API_KEY"),
    # Plexar-vLLM's app key. It belongs HERE rather than in a .env beside the
    # source, because .env is loaded relative to the working directory and is
    # not bundled -- so it reaches `python server.py` and never reaches the
    # installed desktop app. A credential a packaged user cannot set is not
    # configuration, it is a dead end.
    "plexar": (_PLEXAR_KEY_FIELD, "COCKPIT_PLEXAR_KEY"),
}


def _read_json_object(path: Path) -> dict:
    """Read *path* as a JSON object, returning {} if missing, empty, or corrupt.

    Never raises: a missing file, empty file, non-object JSON, or invalid
    JSON are all treated identically as "no settings yet" so a damaged
    on-disk file can never crash a settings read.
    """
    if not path.is_file():
        return {}
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError:
        logger.warning("Failed to read config file %s -- treating as empty", path, exc_info=True)
        return {}

    if not raw.strip():
        return {}

    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        logger.warning("Config file %s contains invalid JSON -- treating as empty", path, exc_info=True)
        return {}

    if not isinstance(data, dict):
        logger.warning("Config file %s did not contain a JSON object -- treating as empty", path)
        return {}
    return data


def _write_json_object(path: Path, data: dict, *, prefix: str = "config_") -> None:
    """Atomically write *data* to *path*.

    Writes to a temp file in the same directory first, then ``os.replace``s
    it over the real file. os.replace is atomic on both POSIX and Windows, so
    a crash or concurrent read mid-write can never observe a half-written file.
    """
    parent = path.parent
    parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=prefix, suffix=".json.tmp", dir=str(parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2)
        os.replace(tmp_path, path)
    except OSError:
        logger.warning("Failed to write config file %s", path, exc_info=True)
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            logger.debug("Failed to clean up temp config file %s", tmp_path, exc_info=True)
        raise


def _read_config() -> dict:
    """Read config.json (the secrets file), returning {} if missing or corrupt."""
    return _read_json_object(CONFIG_FILE)


def _write_config(data: dict) -> None:
    """Atomically write *data* to config.json (the secrets file).

    Not for read-modify-write: use `update_config`, or a concurrent save of a
    different key is lost.
    """
    _write_json_object(CONFIG_FILE, data, prefix="config_")


# ONE lock for every config.json writer in the process. Each module used to do
# its own read, modify, write, so a peer token save racing a tunnel-token,
# provider-key or harness-key save silently dropped one of them. Reentrant so a
# mutator may call a reader. Never hold it across network I/O.
_CONFIG_LOCK = threading.RLock()


def update_config(mutate) -> dict:
    """Read-modify-write config.json under the process-wide config lock.

    *mutate* receives the current dict and either mutates it in place (returning
    None) or returns a replacement. The file is written only when the result
    differs from what was read. Returns the resulting dict. Best-effort 0600,
    because this file holds secrets.
    """
    with _CONFIG_LOCK:
        data = _read_config()
        before = json.dumps(data, sort_keys=True)
        result = mutate(data)
        if result is None:
            result = data
        if json.dumps(result, sort_keys=True) != before:
            _write_config(result)
            try:
                os.chmod(CONFIG_FILE, 0o600)
            except OSError:
                logger.debug("Could not chmod %s to 0600", CONFIG_FILE, exc_info=True)
        return result


def get_ui_key() -> str | None:
    """Return the UI-supplied OpenRouter key, or None if not configured."""
    value = _read_config().get(_KEY_FIELD)
    return value if isinstance(value, str) and value else None


def set_ui_key(key: str) -> None:
    """Persist *key* as the UI-supplied OpenRouter key (overwrites any existing value)."""
    update_config(lambda data: data.__setitem__(_KEY_FIELD, key))


def delete_ui_key() -> bool:
    """Remove the UI-supplied key, if any.

    Returns:
        True if a key was actually present and removed, False if there was
        nothing to remove.
    """
    removed = []

    def drop(data: dict) -> None:
        if data.get(_KEY_FIELD):
            del data[_KEY_FIELD]
            removed.append(True)

    update_config(drop)
    return bool(removed)


def resolve_openrouter_key() -> tuple[str | None, str | None]:
    """Resolve the effective OpenRouter key.

    UI-configured keys (config.json) always take precedence over the
    environment. server.py calls ``load_dotenv()`` before any other cockpit
    module is imported, so ``web/.env``'s OPENROUTER_API_KEY (if any) is
    already in os.environ by the time this runs.

    Returns:
        (key, source) where source is "ui", "env", or (None, None) if
        neither is configured.
    """
    ui_key = get_ui_key()
    if ui_key:
        return ui_key, "ui"
    env_key = os.environ.get("OPENROUTER_API_KEY")
    if env_key:
        return env_key, "env"
    return None, None


def get_provider_ui_key(provider: str) -> str | None:
    """Return the UI-supplied key for *provider*, or None if not configured."""
    field, _env = _KEY_FIELDS[provider]
    value = _read_config().get(field)
    return value if isinstance(value, str) and value else None


def set_provider_ui_key(provider: str, key: str) -> None:
    """Persist *key* as the UI-supplied key for *provider* (overwrites any existing value)."""
    field, _env = _KEY_FIELDS[provider]
    update_config(lambda data: data.__setitem__(field, key))


def delete_provider_ui_key(provider: str) -> bool:
    """Remove the UI-supplied key for *provider*.

    Returns True if a key was actually present and removed.
    """
    field, _env = _KEY_FIELDS[provider]
    removed = []

    def drop(data: dict) -> None:
        if data.get(field):
            del data[field]
            removed.append(True)

    update_config(drop)
    return bool(removed)


def resolve_provider_key(provider: str) -> tuple[str | None, str | None]:
    """Resolve the effective key for *provider*.

    Precedence mirrors ``resolve_openrouter_key``: a UI-configured key
    (config.json) always beats the environment variable.

    Returns (key, source) where source is "ui", "env", or (None, None).
    """
    field, env_var = _KEY_FIELDS[provider]
    ui_key = get_provider_ui_key(provider)
    if ui_key:
        return ui_key, "ui"
    env_key = os.environ.get(env_var)
    if env_key:
        return env_key, "env"
    return None, None


def resolve_anthropic_key() -> tuple[str | None, str | None]:
    """Resolve the effective Anthropic key (UI-set beats ANTHROPIC_API_KEY)."""
    return resolve_provider_key("anthropic")


def resolve_plexar_base_url() -> str:
    """The Plexar provider's rig address, precedence shared by every caller
    that talks to the Plexar rig (server.py's ``_plexar_config`` and
    harness_manager.py's rig resolution): stored ``providers.plexar.base_url``
    -> ``COCKPIT_PLEXAR_URL`` env var -> the loopback default. Both call sites
    MUST stay in sync with this precedence; this function is the single
    source of it."""
    stored_url = ""
    try:
        stored_url = (read_settings()
                      .get("providers", {}).get("plexar", {}).get("base_url") or "")
    except Exception:
        logger.warning("Could not read the stored Plexar URL", exc_info=True)
    return (stored_url or os.getenv("COCKPIT_PLEXAR_URL")
            or "http://127.0.0.1:8760").rstrip("/")


def mask_key(key: str) -> str:
    """Mask *key* for safe display/logging -- the full key must NEVER appear
    in any log line or API response.

    Format: first 8 characters + "…" + last 4 characters (e.g.
    "sk-or-v1…7f3a"). Keys shorter than 14 characters can't be split that
    way without the two halves overlapping (leaking most of the secret), so
    those are masked down to a single "…" instead of any real characters.
    """
    if not key:
        return ""
    if len(key) < 14:
        return "…"
    return f"{key[:8]}…{key[-4:]}"


# ---------------------------------------------------------------------------
# settings.json -- non-secret user preferences
# ---------------------------------------------------------------------------

DEFAULT_SETTINGS = {
    "general": {"autostart_broker": True, "minimize_to_tray": False, "check_updates": True},
    "providers": {
        "lmstudio": {"base_url": "http://127.0.0.1:1234", "cli_path": "", "models_dir": "", "default": True},
        "vllm": {"base_url": "http://127.0.0.1:8001", "managed": False, "launch_command": "", "gpu_util": 0.90},
        "ollama": {"base_url": "http://127.0.0.1:11434", "enabled": False},
        "openrouter": {"enabled": False},
        # Plexar-vLLM. The URL is NOT a secret and lives here; the key lives in
        # config.json beside the other provider keys. Empty means "fall back to
        # COCKPIT_PLEXAR_URL, then loopback" -- a stored empty string must not
        # beat an env var an operator deliberately set.
        "plexar": {"base_url": ""},
    },
    # Plexar Chat, opened in a Studio-OWNED WINDOW rather than embedded.
    #
    # NOT AN IFRAME, AND THAT IS NOT A STYLE CHOICE. Measured 2026-09-22: Chat
    # serves `frame-ancestors 'none'` and Studio's own Tauri CSP is
    # `default-src 'self'` with no frame-src -- two independent refusals, and
    # relaxing Chat's would spend a public product's clickjacking defence so one
    # desktop client could embed it. A Tauri WebviewWindow is a top-level
    # browsing context, so neither header applies and neither has to move.
    #
    # The address is a SETTING, not a constant in the frontend: DEC-175 makes
    # Chat's address "known and shown, editable only behind 'Use a different
    # address' for self-hosters". Empty means "use the built-in default".
    "chat": {"url": "https://chat.plexar.tech"},
    # Plexar-Framework (`plexar up`), embedded in the TASKS view's own Tauri
    # webview the same way Chat is. Loopback by default -- the framework has
    # no auth of its own, so this must never be widened to a public address.
    "framework": {"url": "http://127.0.0.1:8430"},
    # Plexar Harness (the `plexar-harness` session kind). The KEY is NOT here --
    # it lives in config.json. `root` is a dev-only fallback harness checkout.
    # `rig_url` overrides the harness's own default rig address (LAN-only by
    # default) -- e.g. the public tunnel, for a machine off the LAN. Empty
    # means "harness default". Validated (http/https) in harness_manager, not
    # here -- a malformed value is a graceful start-time refusal, not a 400
    # on save (the same reason `chat.url` is unvalidated at this layer).
    "harness": {"permission_mode": "workspace-write", "root": "", "rig_url": ""},
    # Terminal rendering. `no_color` is OFF by default and is the ONLY way to
    # get a colourless terminal: `pty_manager` STRIPS an inherited NO_COLOR
    # (launcher noise -- a GUI app's rendering must not depend on which shell
    # started it) and re-applies it from here (intent).
    "claude_cli": {"binary_path": "", "detected_version": None},
    "sessions": {"model": None, "permission_mode": None, "effort": None, "fast": False, "max_sessions": 0},
    "appearance": {
        "theme": None, "accent": None, "glow_enabled": True, "glow_size": 30,
        "token_overrides": {}, "user_palettes": {},
        "background": {"enabled": False, "dim": 0.55, "blur": 0, "pane_opacity": 0.85, "speed": 1.0},
    },
    "data": {"retention_days": 90},
    # Spend guardrails. These paths are the contract the Settings UI
    # (components/settings/SpendGuardrails.jsx) writes and spend_guard.py reads --
    # do not rename a leaf without changing both sides.
    #
    # Two caps, deliberately asymmetric:
    #   caps.real_usd       -- money actually billed (OpenRouter, direct API).
    #   caps.equivalent_usd -- includes subscription-covered Claude turns, whose
    #                          marginal cost is zero. spend_guard REFUSES to
    #                          enforce a block on this class while
    #                          mode == "subscription", regardless of block.equivalent
    #                          -- the UI interlock is not a security boundary.
    # A cap of null means "no cap"; a cap of 0 is rejected at validation because
    # it is indistinguishable from a mistyped "off" while meaning "block all".
    "spend": {
        "mode": "subscription",           # "subscription" | "api"
        "period": "monthly",              # "daily" | "weekly" | "monthly"
        "monthly_reset_day": 1,           # 1..28 -- a subscription resets on the
                                          # signup anniversary, not the 1st
        "caps": {"real_usd": None, "equivalent_usd": None},
        "alert_at_percent": 80,           # 1..100
        "block": {"real": False, "equivalent": False},
        "enforce_on": {"bridges": True, "new_sessions": False},
    },
    "system": {"keybindings": {}},
    # Studio Remote (protocol v1). OFF by default and deliberately so: enabling
    # it opens `/remote/v1/*`, the one route family exempt from the browser
    # origin guard (the device token is the boundary there instead). `hostname`
    # is the PUBLIC base URL a phone should dial, e.g.
    # "https://studio.example.com" with no trailing slash; empty means "not
    # configured" and the pairing payload falls back to http://<lan-ipv4>:<port>.
    # `access_required` is purely informational to the pairing payload -- it
    # tells a phone the operator has also put Cloudflare Access in front of
    # the tunnel, so `qr_payload` carries `"access": true` when set. Studio
    # itself does not enforce Access; that is Cloudflare's job upstream of us.
    #
    # `tunnel` is the Studio-managed Cloudflare connector (remote_tunnel.py).
    # Note what is NOT here: the connector TOKEN. settings.json is exportable
    # by design, so the token lives in config.json beside the provider keys.
    # Only the non-secret intent is stored here.
    "remote": {
        "enabled": False,
        "hostname": "",
        "access_required": False,
        "tunnel": {"enabled": False, "autostart": True, "cloudflared_path": ""},
        # Local-network mode (remote_lan.py): a second port, on every interface,
        # serving ONLY the device-token routes. Off by default; needs
        # remote.enabled as well.
        "lan": {"enabled": False, "port": 8421},
    },
    # Terminal (xterm.js) options. These are Cockpit's own -- the `claude` CLI
    # neither sees nor restricts them. NOT yet read by TerminalPane, which still
    # hard-codes its values; the Settings page says so rather than implying they
    # are live. This section exists because `update_settings` rejects an unknown
    # top-level section ALL-OR-NOTHING: without it, saving a terminal edit 400s
    # and silently discards every other page's pending edit in the same patch.
    "terminal": {
        # STRIPPED from the child env when False, RE-APPLIED when True.
        # An inherited NO_COLOR is launcher noise; a configured one is
        # intent. See pty_manager. This key lived in a SECOND "terminal"
        # dict literal until 2026-08-03 -- Python keeps the last, so it
        # was silently discarded and the escape hatch did not exist.
        "no_color": False,
        "font_family": "",       # "" = use the mono stack from index.css
        "font_size": 13,
        "scrollback": 10000,
        "cursor_style": "",      # "" = xterm default (bar, per TerminalPane)
        "cursor_blink": True,
    },
    # Local speech-to-text. Audio never leaves the machine.
    "dictation": {
        "enabled": True,
        "model": "large-v3-turbo",
        "device": "auto",
        "language": "en",        # "" = detect the language
        "vocabulary": "",        # words to recognise more reliably, <= 500 chars
    },
}

# Free-form dict leaves: their *contents* are user-defined (theme tokens,
# palettes, keybindings), so we only validate that they are JSON-serializable
# dicts rather than recursing into them against a default shape.
_FREEFORM_LEAVES = frozenset({"token_overrides", "user_palettes", "keybindings"})

# Dotted key -> (min, max) inclusive numeric bounds.
_NUMERIC_BOUNDS = {
    "providers.vllm.gpu_util": (0.05, 1.0),
    "appearance.glow_size": (0, 48),
    # Background image treatment. dim is capped below 1 so the image can never be
    # fully hidden behind its own scrim; pane_opacity has a floor so terminal
    # text stays legible over any picture.
    "appearance.background.dim": (0.0, 0.95),
    "appearance.background.blur": (0, 40),
    "appearance.background.pane_opacity": (0.3, 1.0),
    # Playback rate for an animated background; 0 pauses on the current frame.
    "appearance.background.speed": (0.0, 4.0),
    # 0 means NO LIMIT (owner ruling 2026-10-06) and is the default; a positive
    # value is an opt-in ceiling. The grid's 8 panes per page is display only.
    "sessions.max_sessions": (0, 1024),
    "data.retention_days": (1, 3650),
    # Above the privileged range; never the main listener's own port by default.
    "remote.lan.port": (1024, 65535),
    "spend.monthly_reset_day": (1, 28),
    "spend.alert_at_percent": (1, 100),
    # 8 is the smallest legible mono size; past ~28 a pane holds too few columns
    # to be useful. Scrollback is per-pane and Cockpit runs up to 8 of them, so
    # the ceiling is a memory bound, not a preference.
    "terminal.font_size": (8, 28),
    "terminal.scrollback": (100, 100000),
}

# Bounded leaves that must be whole numbers (JSON has one number type, so 3.0 is
# accepted and 3.5 is not).
_INT_LEAVES = frozenset({"appearance.background.blur", "remote.lan.port"})

# Dotted key -> allowed values. A value outside the set is rejected rather than
# stored: spend_guard branches on these strings, and an unknown mode would make
# the "never block equivalent under a subscription" refusal undecidable.
_ENUM_VALUES = {
    "spend.mode": ("subscription", "api"),
    "spend.period": ("daily", "weekly", "monthly"),
    "dictation.model": ("large-v3-turbo", "large-v3", "small", "base"),
    "dictation.device": ("auto", "gpu", "cpu"),
}

# Dictation free-text leaves: the language is a short lowercase code ("" = detect),
# and the vocabulary is capped so it cannot bloat every transcribe call.
_DICTATION_LANGUAGE_RE = re.compile(r"^[a-z]{0,3}$")
_DICTATION_VOCAB_MAX = 500

# Dotted keys whose value must be null (= no cap) or a number STRICTLY greater
# than zero. Zero is rejected on purpose: a $0 cap means "block everything", and
# accepting it would turn a slipped keystroke into a total work stoppage. "Off"
# already has an unambiguous representation -- null.
_POSITIVE_OR_NULL_LEAVES = frozenset({
    "spend.caps.real_usd",
    "spend.caps.equivalent_usd",
})


def settings_path() -> str:
    """Absolute path to settings.json, as a string (for display in the UI)."""
    return str(SETTINGS_FILE.resolve() if SETTINGS_FILE.exists() else SETTINGS_FILE.absolute())


def _deep_merge(base: dict, overlay: dict) -> dict:
    """Return a new dict: *base* with *overlay* merged in, overlay winning per-leaf.

    Only dict-vs-dict pairs recurse; any other overlay value replaces the base
    value wholesale (so a free-form dict replacement still works because the
    caller passes the whole dict).
    """
    out = dict(base)
    for key, value in overlay.items():
        current = out.get(key)
        if isinstance(current, dict) and isinstance(value, dict) and key not in _FREEFORM_LEAVES:
            out[key] = _deep_merge(current, value)
        else:
            out[key] = value
    return out


def read_settings() -> dict:
    """Return DEFAULT_SETTINGS deep-merged with settings.json (disk wins per-leaf).

    Never raises. Unknown keys present on disk are preserved so a newer build's
    settings survive a rollback to an older build.
    """
    return _deep_merge(DEFAULT_SETTINGS, _read_json_object(SETTINGS_FILE))


def _is_json_serializable(value) -> bool:
    try:
        json.dumps(value)
    except (TypeError, ValueError):
        return False
    return True


def _same_json_type(default, value) -> bool:
    """True if *value* is type-compatible with *default*.

    bool is checked FIRST because ``isinstance(True, int)`` is True in Python --
    a bool must never satisfy an int default and vice versa. int and float are
    interchangeable for numeric defaults (JSON has one number type, and 1 is a
    perfectly good gpu_util).
    """
    if isinstance(default, bool):
        return isinstance(value, bool)
    if isinstance(default, (int, float)):
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if isinstance(default, str):
        return isinstance(value, str)
    if isinstance(default, dict):
        return isinstance(value, dict)
    if isinstance(default, list):
        return isinstance(value, list)
    return True


def _validate_patch(patch, defaults, prefix: str) -> None:
    """Recursively validate *patch* against *defaults*. Raises ValueError."""
    for key, value in patch.items():
        dotted = f"{prefix}.{key}" if prefix else key
        if not isinstance(key, str):
            raise ValueError(f"setting keys must be strings (near '{prefix or 'root'}')")

        if not _is_json_serializable(value):
            raise ValueError(f"'{dotted}' is not JSON-serializable")

        if key in _FREEFORM_LEAVES:
            if not isinstance(value, dict):
                raise ValueError(f"'{dotted}' must be an object")
            continue

        if isinstance(defaults, dict) and key in defaults:
            default = defaults[key]
            if value is not None and not _same_json_type(default, value):
                raise ValueError(
                    f"'{dotted}' must be {type(default).__name__} or null"
                )
            if dotted in _ENUM_VALUES and value is not None:
                allowed = _ENUM_VALUES[dotted]
                if value not in allowed:
                    raise ValueError(
                        f"'{dotted}' must be one of {', '.join(allowed)}"
                    )
            if dotted == "dictation.language" and value is not None:
                if not _DICTATION_LANGUAGE_RE.match(value):
                    raise ValueError(f"'{dotted}' must be a short language code or empty")
            if dotted == "dictation.vocabulary" and value is not None:
                if len(value) > _DICTATION_VOCAB_MAX:
                    raise ValueError(f"'{dotted}' must be at most {_DICTATION_VOCAB_MAX} characters")
            if dotted in _POSITIVE_OR_NULL_LEAVES and value is not None:
                # The default for these leaves is None, so _same_json_type above
                # accepts anything -- the type check has to happen here.
                if isinstance(value, bool) or not isinstance(value, (int, float)):
                    raise ValueError(f"'{dotted}' must be a number or null")
                if value <= 0:
                    raise ValueError(
                        f"'{dotted}' must be greater than 0, or null for no cap"
                    )
            if dotted in _INT_LEAVES and value is not None and (
                isinstance(value, float) and not value.is_integer()
            ):
                raise ValueError(f"'{dotted}' must be a whole number")
            if dotted in _NUMERIC_BOUNDS and value is not None:
                low, high = _NUMERIC_BOUNDS[dotted]
                if not (low <= value <= high):
                    raise ValueError(f"'{dotted}' must be between {low} and {high}")
            if isinstance(default, dict) and isinstance(value, dict):
                _validate_patch(value, default, dotted)
        elif isinstance(value, dict):
            # No default to compare against (a key this build doesn't know);
            # still recurse so nested non-serializable values are caught.
            _validate_patch(value, {}, dotted)


def update_settings(patch: dict) -> dict:
    """Validate *patch* all-or-nothing, deep-merge it into settings.json, and
    return the new effective settings.

    Raises:
        ValueError: with a message naming the offending dotted key. Nothing is
            written when validation fails -- the on-disk blob is untouched.
    """
    if not isinstance(patch, dict):
        raise ValueError("settings patch must be an object")

    unknown = [k for k in patch if k not in DEFAULT_SETTINGS]
    if unknown:
        raise ValueError(f"unknown settings section '{unknown[0]}'")

    _validate_patch(patch, DEFAULT_SETTINGS, "")

    on_disk = _read_json_object(SETTINGS_FILE)
    merged = _deep_merge(on_disk, patch)
    _write_json_object(SETTINGS_FILE, merged, prefix="settings_")
    return _deep_merge(DEFAULT_SETTINGS, merged)
