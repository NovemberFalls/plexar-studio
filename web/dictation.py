"""Local dictation: raw PCM in, text out, on this machine only.

Audio is held in memory for the length of one request and never written to disk.
Transcript text is never logged (only audio seconds, wall seconds, device, model).

``faster_whisper``, ``ctranslate2`` and ``numpy`` are imported ONLY inside the
engine thread (see ``_build_model``, ``_cuda_count`` and ``_run``). The event loop
never imports them, and a build or test run without them still imports this module.
"""

from __future__ import annotations

import asyncio
import importlib.util
import logging
import os
import re
import threading
import time
from concurrent.futures import ThreadPoolExecutor

from fastapi import APIRouter, Request
from fastapi.responses import JSONResponse

import dictation_download
import settings_store

logger = logging.getLogger("cockpit.dictation")

router = APIRouter()

# Twenty minutes of 16 kHz 16-bit mono is 38.4 MB; the page stops recording there.
MAX_BODY_BYTES = 48 * 1024 * 1024
_MIN_RATE, _MAX_RATE, _DEFAULT_RATE = 8000, 48000, 16000
_TARGET_RATE = 16000
_MIN_SECONDS = 0.3
_SILENCE_PEAK = 0.01
_IDLE_UNLOAD_S = 600.0
_GPU_COMPUTE_TYPES = ("float16", "int8_float32", "float32")
_STATUS_DETECT_WAIT_S = 0.25

# One worker: a model load or a transcription never overlaps another, and
# requests queue behind each other.
_executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="dictation")
_lock = threading.Lock()  # guards the fields below; the engine thread writes them

_model = None  # the loaded WhisperModel
_loaded_key: tuple | None = None
_loaded_info: dict | None = None  # {"model", "device", "compute_type"}
_last: dict | None = None
_gpu_detected: bool | None = None
_gpu_error: str | None = None
_gpu_failed_sig: tuple | None = None  # the (device, runtime) state the GPU last failed under
_dll_dir_added = False
_idle_timer: threading.Timer | None = None
_detect_future = None
_engine_ok: bool | None = None


class _GpuFailed(RuntimeError):
    """The GPU was required (device "gpu") and could not run."""


# --- heavy-import seams (tests replace these) ---------------------------------


def _engine_available() -> bool:
    """Whether faster_whisper can be imported, found without importing it."""
    global _engine_ok
    if _engine_ok is None:
        try:
            _engine_ok = importlib.util.find_spec("faster_whisper") is not None
        except (ImportError, ValueError):
            logger.warning("faster_whisper lookup failed", exc_info=True)
            _engine_ok = False
    return _engine_ok


def _build_model(path: str, device: str, compute_type: str):
    from faster_whisper import WhisperModel  # engine thread only

    return WhisperModel(path, device=device, compute_type=compute_type)


def _cuda_count() -> int:
    try:
        import ctranslate2  # engine thread only

        return int(ctranslate2.get_cuda_device_count())
    except Exception:
        logger.warning("CUDA device check failed", exc_info=True)
        return 0


# --- engine (runs on the worker thread) ----------------------------------------


def _add_cuda_dlls() -> None:
    """Make the downloaded NVIDIA libraries loadable, once per process."""
    global _dll_dir_added
    if _dll_dir_added:
        return
    folder = dictation_download.cuda_dir()
    if folder is None:
        return
    try:
        if hasattr(os, "add_dll_directory"):
            os.add_dll_directory(str(folder))
        os.environ["PATH"] = str(folder) + os.pathsep + os.environ.get("PATH", "")
        _dll_dir_added = True
    except OSError:
        logger.warning("could not add the GPU runtime folder", exc_info=True)


def _preflight_cuda(folder) -> str | None:
    """Load every DLL in the GPU runtime folder; return an error text or None.

    ctranslate2 aborts the whole process (it does not raise) when a cuDNN library
    is missing at inference time, and this process owns every terminal session. So
    CUDA is only attempted after each library is proven loadable here.
    """
    if os.name != "nt":
        return None
    import ctypes
    import pathlib

    for dll in sorted(pathlib.Path(folder).glob("*.dll")):
        try:
            ctypes.WinDLL(str(dll))
        except OSError as exc:
            return f"{dll.name} could not be loaded: {exc}"
    return None


_preflight_cache: dict = {}


def _preflight_once(folder) -> str | None:
    key = str(folder)
    if key not in _preflight_cache:
        _add_cuda_dlls()
        _preflight_cache[key] = _preflight_cuda(folder)
    return _preflight_cache[key]


def _gpu_sig(device: str) -> tuple:
    folder = dictation_download.cuda_dir()
    return (device, None if folder is None else str(folder))


def _load_gpu(path: str) -> tuple:
    _add_cuda_dlls()
    last_err = ""
    for compute in _GPU_COMPUTE_TYPES:
        try:
            return _build_model(path, "cuda", compute), "gpu", compute
        except (RuntimeError, ValueError) as exc:
            last_err = str(exc)
            logger.info("GPU load with %s failed: %s", compute, last_err)
    raise _GpuFailed(last_err or "the GPU could not load the model")


def _load_cpu(path: str) -> tuple:
    return _build_model(path, "cpu", "int8"), "cpu", "int8"


_NO_GPU_LIBS = "The GPU libraries are not downloaded. Download them in Settings > Dictation."


def _record_gpu_failure(message: str) -> None:
    global _gpu_error, _gpu_failed_sig
    with _lock:
        _gpu_error = message
        _gpu_failed_sig = _gpu_sig("auto")


def _unload_locked() -> None:
    global _model, _loaded_key, _loaded_info
    _model = None
    _loaded_key = None
    _loaded_info = None


def _ensure_model(model_id: str, device_setting: str):
    """Return (model, device) for the wanted settings, loading if needed."""
    global _model, _loaded_key, _loaded_info, _gpu_error, _gpu_failed_sig, _gpu_detected
    key = (model_id, device_setting, _gpu_sig(device_setting))
    with _lock:
        if _model is not None and _loaded_key == key:
            return _model, _loaded_info["device"]
        _unload_locked()

    path = dictation_download.model_dir(model_id)
    if path is None:
        raise RuntimeError("the selected model is not downloaded")
    path = str(path)

    model = device = compute = None
    if device_setting == "cpu":
        model, device, compute = _load_cpu(path)
    else:
        count = _cuda_count()
        with _lock:
            _gpu_detected = count > 0
        folder = dictation_download.cuda_dir()
        if device_setting == "gpu":
            if folder is None:
                raise _GpuFailed(_NO_GPU_LIBS)
            if count <= 0:
                raise _GpuFailed("No NVIDIA GPU was detected.")
            err = _preflight_once(folder)
            if err:
                raise _GpuFailed(err)
            model, device, compute = _load_gpu(path)
        else:  # auto: no libraries means nothing went wrong, just no GPU use
            sig = _gpu_sig("auto")
            if folder is not None and count > 0 and _gpu_failed_sig != sig:
                try:
                    err = _preflight_once(folder)
                    if err:
                        raise _GpuFailed(err)
                    model, device, compute = _load_gpu(path)
                    with _lock:
                        _gpu_error = None
                        _gpu_failed_sig = None
                except _GpuFailed as exc:
                    logger.warning("GPU unavailable, using CPU: %s", exc)
                    _record_gpu_failure(str(exc))
            if model is None:
                model, device, compute = _load_cpu(path)

    with _lock:
        _model = model
        _loaded_key = key
        _loaded_info = {"model": model_id, "device": device, "compute_type": compute}
    return model, device


def _resample(samples, rate: int):
    import numpy as np  # engine thread only

    if rate == _TARGET_RATE or len(samples) == 0:
        return samples
    new_n = max(1, int(round(len(samples) * _TARGET_RATE / rate)))
    x_new = np.linspace(0, len(samples) - 1, new_n)
    return np.interp(x_new, np.arange(len(samples)), samples).astype(np.float32)


def _decode(model, samples, language: str, vocabulary: str) -> list:
    segments, _info = model.transcribe(
        samples,
        language=language or None,
        beam_size=5,
        vad_filter=False,
        condition_on_previous_text=False,
        hotwords=vocabulary or None,
    )
    parts = []
    for seg in segments:
        if getattr(seg, "no_speech_prob", 0.0) > 0.6 and getattr(seg, "avg_logprob", 0.0) < -1.0:
            continue
        parts.append(seg.text)
    return parts


def _run(pcm: bytes, rate: int, model_id: str, device_setting: str, language: str, vocabulary: str) -> dict:
    global _last
    import numpy as np  # engine thread only

    started = time.monotonic()
    samples = np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768.0
    samples = _resample(samples, rate)
    audio_seconds = round(len(samples) / _TARGET_RATE, 2)

    # Whisper hallucinates words ("Thank you.") on silence, so decide before the
    # model is loaded or touched.
    if audio_seconds < _MIN_SECONDS:
        return {"text": "", "empty": "too_short", "audio_seconds": audio_seconds}
    if float(np.max(np.abs(samples))) < _SILENCE_PEAK:
        return {"text": "", "empty": "silence", "audio_seconds": audio_seconds}

    model, device = _ensure_model(model_id, device_setting)
    try:
        parts = _decode(model, samples, language, vocabulary)
    except RuntimeError as exc:
        # A missing CUDA library only surfaces while the segments are iterated.
        if device != "gpu" or isinstance(exc, _GpuFailed):
            raise
        if device_setting != "auto":
            raise _GpuFailed(str(exc)) from exc
        logger.warning("GPU transcription failed, retrying on CPU: %s", exc)
        _record_gpu_failure(str(exc))
        with _lock:
            _unload_locked()
        model, device = _ensure_model(model_id, device_setting)
        parts = _decode(model, samples, language, vocabulary)
    transcript = re.sub(r"\s+", " ", " ".join(parts)).strip()
    seconds = round(time.monotonic() - started, 2)
    with _lock:
        _last = {"audio_seconds": audio_seconds, "seconds": seconds, "device": device, "model": model_id}
    logger.info(
        "transcribed %.1fs of audio in %.1fs on %s with %s", audio_seconds, seconds, device, model_id
    )
    _arm_idle_timer()
    return {
        "text": transcript,
        "audio_seconds": audio_seconds,
        "seconds": seconds,
        "device": device,
        "model": model_id,
    }


def _arm_idle_timer() -> None:
    global _idle_timer
    with _lock:
        if _idle_timer is not None:
            _idle_timer.cancel()
        _idle_timer = threading.Timer(_IDLE_UNLOAD_S, _idle_fire)
        _idle_timer.daemon = True
        _idle_timer.start()


def _idle_fire() -> None:
    _executor.submit(_unload_engine, None)


def _unload_engine(model_id: str | None, gpu_only: bool = False) -> None:
    """Drop the loaded model (all of it, or only when it is `model_id` / on GPU)."""
    with _lock:
        if _model is None:
            return
        if model_id is not None and _loaded_info and _loaded_info["model"] != model_id:
            return
        if gpu_only and _loaded_info and _loaded_info["device"] != "gpu":
            return
        _unload_locked()
    logger.info("dictation model unloaded")


def _detect_gpu() -> None:
    global _gpu_detected
    count = _cuda_count()
    with _lock:
        _gpu_detected = count > 0


async def _maybe_detect_gpu() -> None:
    """Ask ctranslate2 once, on the engine thread, without making a status call wait long."""
    global _detect_future
    if _gpu_detected is not None or not _engine_available():
        return
    if _detect_future is None:
        _detect_future = asyncio.wrap_future(_executor.submit(_detect_gpu))
    try:
        await asyncio.wait_for(asyncio.shield(_detect_future), _STATUS_DETECT_WAIT_S)
    except asyncio.TimeoutError:
        pass
    except Exception:
        logger.warning("GPU detection failed", exc_info=True)


# --- helpers -------------------------------------------------------------------


def _known_model(model_id: str) -> bool:
    return any(m["id"] == model_id for m in dictation_download.catalogue())


def _dictation_settings() -> dict:
    return settings_store.read_settings().get("dictation", {})


def _gpu_runtime_missing() -> bool:
    """True when an NVIDIA card was detected but its runtime folder is not ready."""
    with _lock:
        detected = _gpu_detected
    if not detected:
        return False
    return dictation_download.status(dictation_download.TARGET_GPU)["state"] != "ready"


def _status_payload() -> dict:
    cfg = _dictation_settings()
    selected = cfg.get("model", "large-v3-turbo")
    models = []
    for entry in dictation_download.catalogue():
        st = dictation_download.status(f"model:{entry['id']}")
        models.append({**entry, "selected": entry["id"] == selected, **st})
    runtime = dictation_download.status(dictation_download.TARGET_GPU)
    enabled = bool(cfg.get("enabled", True))
    available = _engine_available()
    selected_ready = any(m["selected"] and m["state"] == "ready" for m in models)
    with _lock:
        loaded = dict(_loaded_info) if _loaded_info else None
        last = dict(_last) if _last else None
        detected, gpu_error = _gpu_detected, _gpu_error
    return {
        "enabled": enabled,
        "engine": {
            "available": available,
            "error": None if available else "The speech engine (faster-whisper) is not installed in this build.",
        },
        "settings": {
            "model": selected,
            "device": cfg.get("device", "auto"),
            "language": cfg.get("language", "en"),
        },
        "models": models,
        "gpu": {
            "detected": detected,
            "error": gpu_error,
            "runtime": {**runtime, "size_bytes": dictation_download.GPU_RUNTIME_BYTES},
        },
        "loaded": loaded,
        "last": last,
        "ready": enabled and available and selected_ready,
    }


def _refusal(status: int, reason: str, error: str) -> JSONResponse:
    return JSONResponse({"ok": False, "reason": reason, "error": error}, status_code=status)


def _bad_model() -> JSONResponse:
    return JSONResponse({"error": "unknown model"}, status_code=404)


# --- routes --------------------------------------------------------------------


@router.get("/api/dictation/status")
async def dictation_status():
    await _maybe_detect_gpu()
    return JSONResponse(await asyncio.to_thread(_status_payload))


async def _model_action(model_id: str, action: str) -> JSONResponse:
    known = await asyncio.to_thread(_known_model, model_id)
    if not known:
        return _bad_model()
    fn = getattr(dictation_download, action)
    result = await asyncio.to_thread(fn, f"model:{model_id}")
    if action == "delete":
        _executor.submit(_unload_engine, model_id)
    return JSONResponse(result)


@router.post("/api/dictation/models/{model_id}/download")
async def download_model(model_id: str):
    return await _model_action(model_id, "start")


@router.post("/api/dictation/models/{model_id}/cancel")
async def cancel_model(model_id: str):
    return await _model_action(model_id, "cancel")


@router.delete("/api/dictation/models/{model_id}")
async def delete_model(model_id: str):
    return await _model_action(model_id, "delete")


@router.post("/api/dictation/gpu-runtime/download")
async def download_gpu_runtime():
    return JSONResponse(await asyncio.to_thread(dictation_download.start, dictation_download.TARGET_GPU))


@router.post("/api/dictation/gpu-runtime/cancel")
async def cancel_gpu_runtime():
    return JSONResponse(await asyncio.to_thread(dictation_download.cancel, dictation_download.TARGET_GPU))


@router.delete("/api/dictation/gpu-runtime")
async def delete_gpu_runtime():
    result = await asyncio.to_thread(dictation_download.delete, dictation_download.TARGET_GPU)
    _executor.submit(_unload_engine, None, True)
    return JSONResponse(result)


@router.post("/api/dictation/transcribe")
async def transcribe(request: Request, rate: str = str(_DEFAULT_RATE)):
    try:
        rate_hz = int(rate)
    except ValueError:
        rate_hz = 0
    if not (_MIN_RATE <= rate_hz <= _MAX_RATE):
        return JSONResponse({"error": f"rate must be {_MIN_RATE} to {_MAX_RATE}"}, status_code=400)

    cfg = await asyncio.to_thread(_dictation_settings)
    if not cfg.get("enabled", True):
        return _refusal(409, "disabled", "Dictation is turned off in Settings.")

    declared = request.headers.get("content-length")
    if declared and declared.isdigit() and int(declared) > MAX_BODY_BYTES:
        return JSONResponse({"error": "audio exceeds the 20 minute limit"}, status_code=413)
    chunks: list[bytes] = []
    total = 0
    async for chunk in request.stream():
        total += len(chunk)
        if total > MAX_BODY_BYTES:
            return JSONResponse({"error": "audio exceeds the 20 minute limit"}, status_code=413)
        chunks.append(chunk)
    pcm = b"".join(chunks)
    if not pcm or len(pcm) % 2:
        return JSONResponse({"error": "body must be non-empty 16-bit PCM"}, status_code=400)

    model_id = cfg.get("model", "large-v3-turbo")
    ready = await asyncio.to_thread(
        lambda: dictation_download.status(f"model:{model_id}")["state"] == "ready"
    )
    if not ready:
        return _refusal(409, "model_missing", "The selected dictation model is not downloaded.")
    if not _engine_available():
        return _refusal(503, "engine_unavailable", "The speech engine is not installed in this build.")

    loop = asyncio.get_running_loop()
    try:
        result = await loop.run_in_executor(
            _executor,
            _run,
            pcm,
            rate_hz,
            model_id,
            cfg.get("device", "auto"),
            cfg.get("language", "en"),
            cfg.get("vocabulary", ""),
        )
    except _GpuFailed as exc:
        logger.warning("dictation GPU failed: %s", exc)
        return _refusal(500, "gpu_failed", f"The GPU could not run dictation: {exc}")
    except Exception as exc:
        logger.error("dictation failed", exc_info=True)
        return _refusal(500, "failed", f"Dictation failed: {exc}")

    body = {"ok": True, **result}
    body.setdefault("seconds", 0.0)
    body.setdefault("device", None)
    body.setdefault("model", model_id)
    # A graphics card is present but its runtime was never downloaded, so this ran
    # on the processor. Measured 2026-11-25 on the owner's desktop: 30 s of speech
    # took 24 s that way. The page says so once, with the way to fix it.
    body["gpu_runtime_missing"] = bool(
        body["device"] == "cpu" and not body.get("empty") and await asyncio.to_thread(_gpu_runtime_missing)
    )
    return JSONResponse(body)
