"""Downloads for desktop dictation: the Whisper models and the NVIDIA runtime.

Everything dictation fetches from the network lives here, together with its
place on disk. No FastAPI in this module; `dictation.py` wraps it in routes.

Layout under `<data dir>/dictation/`:

    models/<id>/   model files, plus `.complete` written LAST once every file verified
    cuda/          flat folder of DLLs, plus `.complete`
    tmp/           `.part` files (resumable)

Every file is pinned by size and hash at a fixed revision. The GPU runtime is
DLLs that Studio later loads into its own process, so a wheel is verified over
the WHOLE file before a single member is extracted, and members are written by
basename only. That ordering is the point of the module, not polish.
"""

from __future__ import annotations

import hashlib
import logging
import shutil
import sys
import threading
import zipfile
from pathlib import Path

import app_paths

logger = logging.getLogger("cockpit.dictation")

TARGET_GPU = "gpu-runtime"
_MODEL_PREFIX = "model:"
_COMPLETE = ".complete"

_CHUNK = 256 * 1024
_MAX_REDIRECTS = 10
_SPACE_MARGIN = 1.10

# Pinned catalogue. Insertion order is display order. Small files carry the
# git blob sha1 (the ETag Hugging Face reports for a non-LFS file); model.bin
# carries its LFS sha256. Revisions are commits, never a branch name.
MODELS: dict[str, dict] = {
    "large-v3-turbo": {
        "label": "Large v3 Turbo",
        "note": "Most accurate for its speed. Recommended. Needs a GPU to feel instant.",
        "repo": "dropbox-dash/faster-whisper-large-v3-turbo",
        "revision": "0a363e9161cbc7ed1431c9597a8ceaf0c4f78fcf",
        "files": [
            {"name": "config.json", "size": 2263, "git_sha1": "0351d1d6870005e865747b781b5d7c23ea0459cd"},
            {"name": "model.bin", "size": 1617884929,
             "sha256": "e76620f83d5f5b69efd3d87e3dc180c1bd21df9fbebacfd4335e5e1efcc018da"},
            {"name": "preprocessor_config.json", "size": 340,
             "git_sha1": "931c77a740890c46365c7ae0c9d350ba3cca908f"},
            {"name": "tokenizer.json", "size": 2710337, "git_sha1": "17456db595adc78a973f97d69d8cb50bc87c0b1c"},
            {"name": "vocabulary.json", "size": 1068114, "git_sha1": "0adcd01e7c237205d593b707e66dd5d7bc785d2d"},
        ],
    },
    "large-v3": {
        "label": "Large v3",
        "note": "Slightly more accurate than Turbo, about twice as slow and twice the size.",
        "repo": "Systran/faster-whisper-large-v3",
        "revision": "edaa852ec7e145841d8ffdb056a99866b5f0a478",
        "files": [
            {"name": "config.json", "size": 2394, "git_sha1": "75336feae814999bae6ccccdecf177639ffc6f9d"},
            {"name": "model.bin", "size": 3087284237,
             "sha256": "69f74147e3334731bc3a76048724833325d2ec74642fb52620eda87352e3d4f1"},
            {"name": "preprocessor_config.json", "size": 340,
             "git_sha1": "931c77a740890c46365c7ae0c9d350ba3cca908f"},
            {"name": "tokenizer.json", "size": 2480617, "git_sha1": "3a5e2ba63acdcac9a19ba56cf9bd27f185bfff61"},
            {"name": "vocabulary.json", "size": 1068114, "git_sha1": "0adcd01e7c237205d593b707e66dd5d7bc785d2d"},
        ],
    },
    "small": {
        "label": "Small",
        "note": "Runs acceptably without a GPU. Noticeably less accurate, especially on technical words.",
        "repo": "Systran/faster-whisper-small",
        "revision": "536b0662742c02347bc0e980a01041f333bce120",
        "files": [
            {"name": "config.json", "size": 2370, "git_sha1": "e5047537059bd8f182d9ca64c470201585015187"},
            {"name": "model.bin", "size": 483546902,
             "sha256": "3e305921506d8872816023e4c273e75d2419fb89b24da97b4fe7bce14170d671"},
            {"name": "tokenizer.json", "size": 2203239, "git_sha1": "7818adb6de9fa3064d3ff81226fdd675be1f6344"},
            {"name": "vocabulary.txt", "size": 459861, "git_sha1": "c9074644d9d1205686f16d411564729461324b75"},
        ],
    },
    "base": {
        "label": "Base",
        "note": "Fastest and least accurate. For slow machines.",
        "repo": "Systran/faster-whisper-base",
        "revision": "ebe41f70d5b6dfa9166e2c581c45c9c0cfc57b66",
        "files": [
            {"name": "config.json", "size": 2309, "git_sha1": "867cf1a0fece1394e01d55e287ba2f09a577c046"},
            {"name": "model.bin", "size": 145217532,
             "sha256": "d01c3014881c9c6f3133c182f3d2887eb6ca1c789a7538c5c007196857a0a6a9"},
            {"name": "tokenizer.json", "size": 2203239, "git_sha1": "7818adb6de9fa3064d3ff81226fdd675be1f6344"},
            {"name": "vocabulary.txt", "size": 459861, "git_sha1": "c9074644d9d1205686f16d411564729461324b75"},
        ],
    },
}

# Windows x64 only.
GPU_RUNTIME: list[dict] = [
    {"name": "cublas",
     "url": "https://files.pythonhosted.org/packages/e2/2a/4f27ca96232e8b5269074a72e03b4e0d43aa68c9b965058b1684d07c6ff8/nvidia_cublas_cu12-12.4.5.8-py3-none-win_amd64.whl",
     "size": 396895858, "sha256": "5a796786da89203a0657eda402bcdcec6180254a8ac22d72213abc42069522dc"},
    {"name": "cudnn",
     "url": "https://files.pythonhosted.org/packages/b6/b2/3f60d15f037fa5419d9d7f788b100ef33ea913ae5315c87ca6d6fa606c35/nvidia_cudnn_cu12-9.5.1.17-py3-none-win_amd64.whl",
     "size": 565440743, "sha256": "d7af0f8a4f3b4b9dbb3122f2ef553b45694ed9c384d5a75bab197b8eefb79ab8"},
]

GPU_RUNTIME_BYTES: int = sum(w["size"] for w in GPU_RUNTIME)


class DownloadError(Exception):
    """A failure with a message fit to show the user."""


class _Cancelled(Exception):
    pass


# ── storage root ─────────────────────────────────────────────────────────────

_data_dir_override: Path | None = None


def set_data_dir_for_tests(path: Path | None) -> None:
    global _data_dir_override
    _data_dir_override = Path(path) if path is not None else None


def _root() -> Path:
    base = _data_dir_override if _data_dir_override is not None else app_paths.data_dir()
    return Path(base) / "dictation"


def _tmp_dir() -> Path:
    return _root() / "tmp"


def _model_folder(model_id: str) -> Path:
    return _root() / "models" / model_id


def _cuda_folder() -> Path:
    return _root() / "cuda"


def _gpu_supported() -> bool:
    return sys.platform == "win32"


def model_dir(model_id: str) -> Path | None:
    if model_id not in MODELS:
        return None
    d = _model_folder(model_id)
    return d if (d / _COMPLETE).is_file() else None


def cuda_dir() -> Path | None:
    d = _cuda_folder()
    return d if (d / _COMPLETE).is_file() else None


def catalogue() -> list[dict]:
    return [
        {"id": mid, "label": m["label"], "size_bytes": sum(f["size"] for f in m["files"]), "note": m["note"]}
        for mid, m in MODELS.items()
    ]


# ── targets ──────────────────────────────────────────────────────────────────

def _check_target(target: str) -> None:
    if target == TARGET_GPU:
        return
    if target.startswith(_MODEL_PREFIX) and target[len(_MODEL_PREFIX):] in MODELS:
        return
    raise ValueError(f"unknown dictation target: {target!r}")


def _part_prefix(target: str) -> str:
    # One flat tmp/ folder, so the target is folded into each .part name.
    return target.replace(":", "_") + "__"


def _total_bytes(target: str) -> int:
    if target == TARGET_GPU:
        return GPU_RUNTIME_BYTES
    return sum(f["size"] for f in MODELS[target[len(_MODEL_PREFIX):]]["files"])


def _part_bytes(target: str) -> int:
    tmp = _tmp_dir()
    if not tmp.is_dir():
        return 0
    total = 0
    for p in tmp.glob(_part_prefix(target) + "*.part"):
        try:
            total += p.stat().st_size
        except OSError:
            logger.debug("could not stat %s", p, exc_info=True)
    return total


class _Job:
    def __init__(self, target: str):
        self.target = target
        self.state = "downloading"
        self.done = 0
        self.total = _total_bytes(target)
        self.error: str | None = None
        self.cancel = threading.Event()
        self.thread: threading.Thread | None = None


_lock = threading.Lock()
_jobs: dict[str, _Job] = {}
_errors: dict[str, str] = {}   # last failure per target, kept until the next start or delete


def _status_dict(state: str, done: int, total: int, error: str | None) -> dict:
    return {"state": state, "done_bytes": int(done), "total_bytes": int(total), "error": error}


def status(target: str) -> dict:
    _check_target(target)
    total = _total_bytes(target)
    if target == TARGET_GPU and not _gpu_supported():
        return _status_dict("unsupported", 0, total, None)
    with _lock:
        job = _jobs.get(target)
        if job is not None and job.thread is not None and job.thread.is_alive():
            return _status_dict(job.state, job.done, job.total, None)
        err = _errors.get(target)
    done_dir = cuda_dir() if target == TARGET_GPU else model_dir(target[len(_MODEL_PREFIX):])
    if done_dir is not None:
        return _status_dict("ready", total, total, None)
    if err is not None:
        return _status_dict("error", _part_bytes(target), total, err)
    return _status_dict("absent", _part_bytes(target), total, None)


def start(target: str) -> dict:
    _check_target(target)
    if target == TARGET_GPU and not _gpu_supported():
        return status(target)
    with _lock:
        job = _jobs.get(target)
        if job is not None and job.thread is not None and job.thread.is_alive():
            return _status_dict(job.state, job.done, job.total, None)
    if status(target)["state"] == "ready":
        return status(target)
    with _lock:
        _errors.pop(target, None)
        job = _Job(target)
        job.thread = threading.Thread(target=_run, args=(job,), name=f"dictation-dl-{target}", daemon=True)
        _jobs[target] = job
        job.thread.start()
        return _status_dict(job.state, job.done, job.total, None)


def cancel(target: str) -> dict:
    _check_target(target)
    with _lock:
        job = _jobs.get(target)
    if job is not None:
        job.cancel.set()
        if job.thread is not None:
            # The thread notices at the next chunk; a short join makes the
            # returned status reflect that in the common case.
            job.thread.join(timeout=2.0)
    return status(target)


def delete(target: str) -> dict:
    _check_target(target)
    with _lock:
        job = _jobs.get(target)
    if job is not None:
        job.cancel.set()
        if job.thread is not None:
            job.thread.join(timeout=10.0)
    folder = _cuda_folder() if target == TARGET_GPU else _model_folder(target[len(_MODEL_PREFIX):])
    err: str | None = None
    try:
        # .complete goes first so a half-deleted folder never reads as ready.
        (folder / _COMPLETE).unlink(missing_ok=True)
        if folder.exists():
            shutil.rmtree(folder)
    except OSError as exc:
        logger.warning("could not delete %s", folder, exc_info=True)
        err = f"Could not delete {folder}: {exc}"
    tmp = _tmp_dir()
    if tmp.is_dir():
        for p in tmp.glob(_part_prefix(target) + "*"):
            try:
                p.unlink()
            except OSError:
                logger.warning("could not delete %s", p, exc_info=True)
    with _lock:
        _jobs.pop(target, None)
        if err is not None:
            _errors[target] = err
        else:
            _errors.pop(target, None)
    return status(target)


# ── download worker ──────────────────────────────────────────────────────────

def _make_client():
    """Build the HTTP client. Tests replace this with a MockTransport client."""
    import httpx

    return httpx.Client(timeout=httpx.Timeout(60.0, connect=15.0), follow_redirects=False)


def _new_hasher(spec: dict):
    if "sha256" in spec:
        return hashlib.sha256()
    # A git blob id is sha1 over "blob <size>\0" followed by the content.
    h = hashlib.sha1()
    h.update(b"blob %d\0" % spec["size"])
    return h


def _expected_digest(spec: dict) -> str:
    return spec["sha256"] if "sha256" in spec else spec["git_sha1"]


def _hash_file(path: Path, hasher, job: _Job) -> None:
    with open(path, "rb") as fh:
        while True:
            if job.cancel.is_set():
                raise _Cancelled()
            block = fh.read(1024 * 1024)
            if not block:
                return
            hasher.update(block)


def _open_stream(client, url: str, headers: dict):
    """Send a GET and follow redirects by hand, refusing any hop that is not https."""
    for _ in range(_MAX_REDIRECTS + 1):
        if not url.lower().startswith("https://"):
            raise DownloadError(f"Refused a download address that is not https: {url}")
        req = client.build_request("GET", url, headers=headers)
        resp = client.send(req, stream=True)
        if resp.status_code in (301, 302, 303, 307, 308):
            location = resp.headers.get("location")
            resp.close()
            if not location:
                raise DownloadError("The download server sent a redirect without an address.")
            url = str(resp.request.url.join(location))
            continue
        return resp
    raise DownloadError("The download server redirected too many times.")


def _fetch(client, url: str, spec: dict, part: Path, job: _Job, base_done: int) -> None:
    """Download one pinned file into `part`, then verify it. Raises on any mismatch."""
    size = spec["size"]
    have = part.stat().st_size if part.exists() else 0
    if have > size:
        part.unlink()
        have = 0
    hasher = _new_hasher(spec)
    if have < size:
        headers = {"Range": f"bytes={have}-"} if have else {}
        resp = _open_stream(client, url, headers)
        try:
            if have and resp.status_code == 206:
                # Resume: the hash has to cover the bytes already on disk too.
                _hash_file(part, hasher, job)
                mode = "ab"
            elif resp.status_code == 200:
                have = 0
                mode = "wb"
            else:
                raise DownloadError(f"The download server answered {resp.status_code} for {spec['name']}.")
            job.done = base_done + have
            with open(part, mode) as out:
                for chunk in resp.iter_bytes(_CHUNK):
                    if job.cancel.is_set():
                        raise _Cancelled()
                    out.write(chunk)
                    hasher.update(chunk)
                    have += len(chunk)
                    job.done = base_done + have
                    if have > size:
                        break
        finally:
            resp.close()
    else:
        job.state = "verifying"
        _hash_file(part, hasher, job)
    job.state = "verifying"
    actual_size = part.stat().st_size
    if actual_size != size:
        part.unlink(missing_ok=True)
        raise DownloadError(f"{spec['name']} is the wrong size ({actual_size} bytes, expected {size}). "
                            "The file was deleted; try again.")
    if hasher.hexdigest() != _expected_digest(spec):
        part.unlink(missing_ok=True)
        raise DownloadError(f"{spec['name']} did not match its pinned checksum. The file was deleted; try again.")
    job.state = "downloading"


def _check_space(job: _Job) -> None:
    root = _root()
    root.mkdir(parents=True, exist_ok=True)
    needed = int(max(0, job.total - _part_bytes(job.target)) * _SPACE_MARGIN)
    free = shutil.disk_usage(root).free
    if free < needed:
        raise DownloadError(f"Not enough free disk space: {needed / 1e9:.1f} GB needed, "
                            f"{free / 1e9:.1f} GB free.")


def _run(job: _Job) -> None:
    try:
        _check_space(job)
        _tmp_dir().mkdir(parents=True, exist_ok=True)
        with _make_client() as client:
            if job.target == TARGET_GPU:
                _run_gpu(client, job)
            else:
                _run_model(client, job)
        logger.info("dictation download complete: %s", job.target)
    except _Cancelled:
        logger.info("dictation download cancelled: %s", job.target)
    except DownloadError as exc:
        logger.warning("dictation download failed: %s: %s", job.target, exc)
        with _lock:
            _errors[job.target] = str(exc)
    except Exception as exc:
        logger.error("dictation download failed: %s", job.target, exc_info=True)
        with _lock:
            _errors[job.target] = f"Download failed: {exc}"


def _run_model(client, job: _Job) -> None:
    model_id = job.target[len(_MODEL_PREFIX):]
    m = MODELS[model_id]
    final = _model_folder(model_id)
    verified: list[tuple[Path, str]] = []
    base = 0
    for spec in m["files"]:
        part = _tmp_dir() / (_part_prefix(job.target) + spec["name"] + ".part")
        url = f"https://huggingface.co/{m['repo']}/resolve/{m['revision']}/{spec['name']}"
        _fetch(client, url, spec, part, job, base)
        verified.append((part, spec["name"]))
        base += spec["size"]
        job.done = base
    # Every file is verified before any of them enters models/<id>/, so a
    # failure part-way never leaves a half model in the final folder.
    final.mkdir(parents=True, exist_ok=True)
    (final / _COMPLETE).unlink(missing_ok=True)
    for part, name in verified:
        part.replace(final / name)
    (final / _COMPLETE).write_text("ok\n", encoding="utf-8")


def _safe_basename(member: str) -> str | None:
    """The basename a wheel member may be written under, or None to refuse it."""
    base = member.replace("\\", "/").rsplit("/", 1)[-1]
    if not base or base in (".", "..") or ".." in base or ":" in base or "/" in base or "\\" in base:
        return None
    if not base.lower().endswith(".dll"):
        return None
    return base


def _extract_dlls(wheel: Path, target_dir: Path, job: _Job) -> int:
    count = 0
    with zipfile.ZipFile(wheel) as zf:
        for info in zf.infolist():
            if info.is_dir() or not info.filename.lower().endswith(".dll"):
                continue
            name = _safe_basename(info.filename)
            if name is None:
                logger.warning("refused wheel member %r", info.filename)
                continue
            if job.cancel.is_set():
                raise _Cancelled()
            # Never join the member path to the target: only the vetted basename.
            with zf.open(info) as src, open(target_dir / name, "wb") as out:
                shutil.copyfileobj(src, out, _CHUNK)
            count += 1
    return count


def _run_gpu(client, job: _Job) -> None:
    final = _cuda_folder()
    final.mkdir(parents=True, exist_ok=True)
    (final / _COMPLETE).unlink(missing_ok=True)
    base = 0
    for spec in GPU_RUNTIME:
        part = _tmp_dir() / (_part_prefix(job.target) + spec["name"] + ".whl.part")
        _fetch(client, spec["url"], spec, part, job, base)
        # Verified over the whole file above; only now is anything extracted.
        job.state = "verifying"
        n = _extract_dlls(part, final, job)
        part.unlink(missing_ok=True)
        logger.info("dictation GPU runtime: %d DLLs from %s", n, spec["name"])
        base += spec["size"]
        job.done = base
        job.state = "downloading"
    (final / _COMPLETE).write_text("ok\n", encoding="utf-8")
