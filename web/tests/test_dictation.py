"""Tests for dictation.py with the engine and the downloader replaced by fakes.

Nothing here imports faster_whisper or ctranslate2, and nothing touches the network.
"""

from __future__ import annotations

import ast
import struct
import math
import pathlib
from types import SimpleNamespace

import pytest
from fastapi import FastAPI
from starlette.testclient import TestClient

import dictation
import settings_store

CATALOGUE = [
    {"id": "large-v3-turbo", "label": "Large v3 Turbo", "size_bytes": 10, "note": "n1"},
    {"id": "large-v3", "label": "Large v3", "size_bytes": 20, "note": "n2"},
    {"id": "small", "label": "Small", "size_bytes": 5, "note": "n3"},
    {"id": "base", "label": "Base", "size_bytes": 3, "note": "n4"},
]


class FakeDownload:
    TARGET_GPU = "gpu-runtime"
    GPU_RUNTIME_BYTES = 962336601

    def __init__(self):
        self.ready = {"large-v3-turbo"}
        self.cuda = None
        self.calls = []

    def catalogue(self):
        return [dict(c) for c in CATALOGUE]

    def status(self, target):
        if target == self.TARGET_GPU:
            state = "ready" if self.cuda else "absent"
        else:
            state = "ready" if target.split(":", 1)[1] in self.ready else "absent"
        return {"state": state, "done_bytes": 0, "total_bytes": 0, "error": None}

    def _act(self, name, target):
        self.calls.append((name, target))
        return self.status(target)

    def start(self, target):
        return self._act("start", target)

    def cancel(self, target):
        return self._act("cancel", target)

    def delete(self, target):
        return self._act("delete", target)

    def model_dir(self, model_id):
        return pathlib.Path("/fake") / model_id if model_id in self.ready else None

    def cuda_dir(self):
        return self.cuda


class FakeModel:
    def __init__(self, device, compute):
        self.device, self.compute = device, compute
        self.seen = []

    def transcribe(self, samples, **kw):
        self.seen.append((len(samples), kw))
        segs = [
            SimpleNamespace(text=" hello ", no_speech_prob=0.0, avg_logprob=-0.2),
            SimpleNamespace(text="noise", no_speech_prob=0.9, avg_logprob=-2.0),
            SimpleNamespace(text="world\n now", no_speech_prob=0.1, avg_logprob=-0.1),
        ]
        return iter(segs), SimpleNamespace(duration=len(samples) / 16000)


def pcm(seconds=1.0, rate=16000, amp=0.5):
    n = int(seconds * rate)
    return b"".join(
        struct.pack("<h", int(amp * 32767 * math.sin(i / 7))) for i in range(n)
    )


@pytest.fixture()
def env(monkeypatch):
    dictation._unload_engine(None)
    fake = FakeDownload()
    monkeypatch.setattr(dictation, "dictation_download", fake)
    state = SimpleNamespace(built=[], cuda_count=1, gpu_fail=False, models=[])

    def build(path, device, compute):
        state.built.append((path, device, compute))
        if device == "cuda" and state.gpu_fail:
            raise RuntimeError("Library cublas64_12.dll is not found or cannot be loaded")
        m = FakeModel(device, compute)
        state.models.append(m)
        return m

    cfg = {"enabled": True, "model": "large-v3-turbo", "device": "cpu", "language": "en", "vocabulary": ""}
    monkeypatch.setattr(dictation, "_build_model", build)
    monkeypatch.setattr(dictation, "_cuda_count", lambda: state.cuda_count)
    monkeypatch.setattr(dictation, "_engine_available", lambda: True)
    monkeypatch.setattr(dictation, "_dictation_settings", lambda: dict(cfg))
    state.preflight = None
    state.preflighted = []

    def preflight(folder):
        state.preflighted.append(str(folder))
        return state.preflight

    monkeypatch.setattr(dictation, "_preflight_cuda", preflight)
    monkeypatch.setattr(dictation, "_preflight_cache", {})
    monkeypatch.setattr(dictation, "_add_cuda_dlls", lambda: None)
    monkeypatch.setattr(dictation, "_arm_idle_timer", lambda: None)
    monkeypatch.setattr(dictation, "_gpu_detected", None)
    monkeypatch.setattr(dictation, "_gpu_error", None)
    monkeypatch.setattr(dictation, "_gpu_failed_sig", None)
    monkeypatch.setattr(dictation, "_last", None)
    app = FastAPI()
    app.include_router(dictation.router)
    client = TestClient(app, base_url="http://127.0.0.1:8420")
    yield SimpleNamespace(c=client, dl=fake, st=state, cfg=cfg)
    dictation._unload_engine(None)


def post(e, body, rate=None):
    url = "/api/dictation/transcribe" + (f"?rate={rate}" if rate is not None else "")
    return e.c.post(url, content=body, headers={"content-type": "application/octet-stream"})


def test_status_shape_and_always_200(env):
    r = env.c.get("/api/dictation/status")
    assert r.status_code == 200
    j = r.json()
    assert set(j) >= {"enabled", "engine", "settings", "models", "gpu", "loaded", "last", "ready"}
    assert [m["id"] for m in j["models"]] == [c["id"] for c in CATALOGUE]
    assert j["models"][0]["selected"] is True and j["models"][0]["state"] == "ready"
    assert j["gpu"]["runtime"]["size_bytes"] == 962336601
    assert j["loaded"] is None and j["last"] is None
    assert j["gpu"]["detected"] is True


def test_ready_false_until_selected_model_ready(env):
    assert env.c.get("/api/dictation/status").json()["ready"] is True
    env.dl.ready.clear()
    assert env.c.get("/api/dictation/status").json()["ready"] is False


def test_transcribe_happy_path(env):
    r = post(env, pcm())
    assert r.status_code == 200
    j = r.json()
    assert j["ok"] is True and j["text"] == "hello world now"
    assert j["device"] == "cpu" and j["model"] == "large-v3-turbo"
    assert env.st.built == [(str(pathlib.Path("/fake/large-v3-turbo")), "cpu", "int8")]
    kw = env.st.models[0].seen[0][1]
    assert kw["beam_size"] == 5 and kw["vad_filter"] is False
    assert kw["condition_on_previous_text"] is False
    assert kw["language"] == "en" and kw["hotwords"] is None
    # the model is reused, and status reports it
    post(env, pcm())
    assert len(env.st.built) == 1
    st = env.c.get("/api/dictation/status").json()
    assert st["loaded"]["device"] == "cpu" and st["last"]["model"] == "large-v3-turbo"


def test_language_blank_means_detect_and_vocabulary_passed(env):
    env.cfg.update(language="", vocabulary="Plexar, ConPTY")
    post(env, pcm())
    kw = env.st.models[0].seen[0][1]
    assert kw["language"] is None and kw["hotwords"] == "Plexar, ConPTY"


def test_silence_and_too_short_never_build_the_model(env):
    r = post(env, pcm(amp=0.0))
    assert r.json()["empty"] == "silence" and r.json()["text"] == ""
    r = post(env, pcm(seconds=0.1))
    assert r.json()["empty"] == "too_short"
    assert env.st.built == []


def test_409_when_disabled_and_when_model_missing(env):
    env.cfg["enabled"] = False
    r = post(env, pcm())
    assert r.status_code == 409 and r.json()["reason"] == "disabled"
    env.cfg["enabled"] = True
    env.dl.ready.clear()
    r = post(env, pcm())
    assert r.status_code == 409 and r.json()["reason"] == "model_missing"
    assert r.json()["ok"] is False and r.json()["error"]


def test_503_when_engine_missing(env, monkeypatch):
    monkeypatch.setattr(dictation, "_engine_available", lambda: False)
    r = post(env, pcm())
    assert r.status_code == 503 and r.json()["reason"] == "engine_unavailable"


@pytest.mark.parametrize("rate", ["7999", "48001", "abc", "0"])
def test_bad_rate_is_400(env, rate):
    assert post(env, pcm(0.5), rate=rate).status_code == 400


def test_odd_and_empty_bodies_are_400(env):
    assert post(env, b"\x00\x01\x02").status_code == 400
    assert post(env, b"").status_code == 400


def test_body_over_limit_is_413(env):
    big = b"\x00\x00" * (dictation.MAX_BODY_BYTES // 2 + 1)
    assert post(env, big).status_code == 413
    assert env.st.built == []


def test_resample_hands_engine_16k_samples(env):
    r = post(env, pcm(seconds=1.0, rate=48000), rate=48000)
    assert r.status_code == 200
    assert env.st.models[0].seen[0][0] == 16000
    assert r.json()["audio_seconds"] == 1.0


def test_auto_falls_back_to_cpu_and_reports_gpu_error(env):
    env.cfg["device"] = "auto"
    env.dl.cuda = pathlib.Path("/fake/cuda")
    env.st.gpu_fail = True
    r = post(env, pcm())
    assert r.status_code == 200 and r.json()["device"] == "cpu"
    assert [b[1] for b in env.st.built] == ["cuda", "cuda", "cuda", "cpu"]
    st = env.c.get("/api/dictation/status").json()
    assert "cublas" in st["gpu"]["error"]
    # the GPU is not retried on the next request
    post(env, pcm())
    assert [b[1] for b in env.st.built].count("cuda") == 3


def test_auto_retries_gpu_after_runtime_state_changes(env):
    env.cfg["device"] = "auto"
    env.dl.cuda = pathlib.Path("/fake/cuda")
    env.st.gpu_fail = True
    post(env, pcm())
    env.st.gpu_fail = False
    env.dl.cuda = pathlib.Path("/fake/cuda2")
    r = post(env, pcm())
    assert r.json()["device"] == "gpu"
    assert env.c.get("/api/dictation/status").json()["gpu"]["error"] is None


def test_gpu_device_does_not_fall_back(env):
    env.cfg["device"] = "gpu"
    env.dl.cuda = pathlib.Path("/fake/cuda")
    env.st.gpu_fail = True
    r = post(env, pcm())
    assert r.status_code == 500 and r.json()["reason"] == "gpu_failed"
    assert "cublas" in r.json()["error"]
    assert all(b[1] == "cuda" for b in env.st.built)


def test_gpu_device_without_gpu_is_gpu_failed(env):
    env.cfg["device"] = "gpu"
    env.dl.cuda = pathlib.Path("/fake/cuda")
    env.st.cuda_count = 0
    r = post(env, pcm())
    assert r.status_code == 500 and r.json()["reason"] == "gpu_failed"


def _gpu_runtime(env):
    env.dl.cuda = pathlib.Path("/fake/cuda")


def test_cuda_never_attempted_without_runtime_folder(env):
    for device in ("auto", "gpu"):
        env.cfg["device"] = device
        r = post(env, pcm())
        if device == "auto":
            assert r.json()["device"] == "cpu"
            assert env.c.get("/api/dictation/status").json()["gpu"]["error"] is None
        else:
            assert r.status_code == 500 and r.json()["reason"] == "gpu_failed"
            assert "not downloaded" in r.json()["error"]
    assert all(b[1] != "cuda" for b in env.st.built)
    assert env.st.preflighted == []


def test_failed_preflight_blocks_cuda_auto_and_gpu(env):
    _gpu_runtime(env)
    env.st.preflight = "cudnn64_9.dll could not be loaded: boom"
    env.cfg["device"] = "auto"
    r = post(env, pcm())
    assert r.json()["device"] == "cpu"
    assert "cudnn64_9.dll" in env.c.get("/api/dictation/status").json()["gpu"]["error"]
    post(env, pcm())  # no retry for the same signature
    assert len(env.st.preflighted) == 1
    env.cfg["device"] = "gpu"
    r = post(env, pcm())
    assert r.status_code == 500 and "cudnn64_9.dll" in r.json()["error"]
    assert all(b[1] != "cuda" for b in env.st.built)


def test_preflight_passes_then_cuda_is_used_and_preflighted_once(env):
    _gpu_runtime(env)
    env.cfg["device"] = "gpu"
    assert post(env, pcm()).json()["device"] == "gpu"
    env.cfg["model"] = "small"
    env.dl.ready.add("small")
    post(env, pcm())
    assert env.st.preflighted == ["/fake/cuda".replace("/", "\\")] or len(env.st.preflighted) == 1


def _raise_on_iterate(env):
    def transcribe(self, samples, **kw):
        def gen():
            raise RuntimeError("Library cublas64_12.dll is not found or cannot be loaded")
            yield

        return gen(), SimpleNamespace(duration=1)

    env.orig = FakeModel.transcribe
    return transcribe


def test_iteration_failure_on_gpu_auto_retries_on_cpu(env, monkeypatch):
    _gpu_runtime(env)
    env.cfg["device"] = "auto"
    bad = _raise_on_iterate(env)
    monkeypatch.setattr(
        FakeModel, "transcribe",
        lambda self, s, **kw: bad(self, s, **kw) if self.device == "cuda" else env.orig(self, s, **kw),
    )
    r = post(env, pcm())
    assert r.status_code == 200 and r.json()["device"] == "cpu"
    assert r.json()["text"] == "hello world now"
    assert "cublas" in env.c.get("/api/dictation/status").json()["gpu"]["error"]
    post(env, pcm())
    assert [b[1] for b in env.st.built].count("cuda") == 1


def test_iteration_failure_on_gpu_device_is_gpu_failed(env, monkeypatch):
    _gpu_runtime(env)
    env.cfg["device"] = "gpu"
    bad = _raise_on_iterate(env)
    monkeypatch.setattr(FakeModel, "transcribe", lambda self, s, **kw: bad(self, s, **kw))
    r = post(env, pcm())
    assert r.status_code == 500 and r.json()["reason"] == "gpu_failed"
    assert "cublas" in r.json()["error"]
    assert all(b[1] == "cuda" for b in env.st.built)


def test_cpu_failure_is_plain_failed(env, monkeypatch):
    env.cfg["device"] = "cpu"
    bad = _raise_on_iterate(env)
    monkeypatch.setattr(FakeModel, "transcribe", lambda self, s, **kw: bad(self, s, **kw))
    r = post(env, pcm())
    assert r.status_code == 500 and r.json()["reason"] == "failed"


def test_changing_model_reloads(env):
    env.dl.ready.add("small")
    post(env, pcm())
    env.cfg["model"] = "small"
    post(env, pcm())
    assert [b[0] for b in env.st.built] == [str(pathlib.Path("/fake") / "large-v3-turbo"), str(pathlib.Path("/fake") / "small")]


def test_unknown_model_id_is_404(env):
    for call in (
        env.c.post("/api/dictation/models/nope/download"),
        env.c.post("/api/dictation/models/nope/cancel"),
        env.c.delete("/api/dictation/models/nope"),
    ):
        assert call.status_code == 404 and call.json() == {"error": "unknown model"}


def test_download_routes_call_the_downloader(env):
    assert env.c.post("/api/dictation/models/small/download").status_code == 200
    assert env.c.post("/api/dictation/models/small/cancel").status_code == 200
    assert env.c.delete("/api/dictation/models/small").status_code == 200
    assert env.c.post("/api/dictation/gpu-runtime/download").status_code == 200
    assert env.c.post("/api/dictation/gpu-runtime/cancel").status_code == 200
    assert env.c.delete("/api/dictation/gpu-runtime").status_code == 200
    assert env.dl.calls == [
        ("start", "model:small"), ("cancel", "model:small"), ("delete", "model:small"),
        ("start", "gpu-runtime"), ("cancel", "gpu-runtime"), ("delete", "gpu-runtime"),
    ]


def test_deleting_the_loaded_model_unloads_it(env):
    post(env, pcm())
    assert env.c.get("/api/dictation/status").json()["loaded"] is not None
    env.c.delete("/api/dictation/models/large-v3-turbo")
    dictation._executor.submit(lambda: None).result(timeout=5)  # drain the unload
    assert env.c.get("/api/dictation/status").json()["loaded"] is None


def test_structure_routes_async_and_no_heavy_top_level_imports():
    src = pathlib.Path(dictation.__file__).read_text(encoding="utf-8")
    tree = ast.parse(src)
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef):
            for dec in node.decorator_list:
                target = dec.func if isinstance(dec, ast.Call) else dec
                if isinstance(target, ast.Attribute) and isinstance(target.value, ast.Name) \
                        and target.value.id == "router":
                    pytest.fail(f"route {node.name} must be async def")
    heavy = {"faster_whisper", "ctranslate2", "numpy"}
    for node in tree.body:
        if isinstance(node, ast.Import):
            assert not heavy & {a.name.split(".")[0] for a in node.names}
        if isinstance(node, ast.ImportFrom):
            assert (node.module or "").split(".")[0] not in heavy


def test_no_transcript_text_in_log_calls():
    src = pathlib.Path(dictation.__file__).read_text(encoding="utf-8")
    for node in ast.walk(ast.parse(src)):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) \
                and isinstance(node.func.value, ast.Name) and node.func.value.id == "logger":
            names = {n.id for a in node.args for n in ast.walk(a) if isinstance(n, ast.Name)}
            assert not names & {"text", "transcript"}


def test_default_settings_present():
    assert settings_store.DEFAULT_SETTINGS["dictation"]["model"] == "large-v3-turbo"


def test_cpu_run_with_a_card_and_no_runtime_says_so(env, monkeypatch):
    """A card is present but its runtime was never downloaded: the reply flags it."""
    monkeypatch.setattr(dictation, "_gpu_detected", True)
    r = post(env, pcm())
    assert r.status_code == 200 and r.json()["device"] == "cpu"
    assert r.json()["gpu_runtime_missing"] is True


def test_cpu_run_without_a_card_is_not_flagged(env, monkeypatch):
    monkeypatch.setattr(dictation, "_gpu_detected", False)
    r = post(env, pcm())
    assert r.json()["gpu_runtime_missing"] is False
