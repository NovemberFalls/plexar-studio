"""dictation_download: pinned, verified, resumable downloads. No network: every
request goes to an httpx.MockTransport, and the catalogue is swapped for tiny
fake entries."""

import hashlib
import io
import threading
import time
import zipfile

import httpx
import pytest

import dictation_download as dd


def _blob_sha1(data: bytes) -> str:
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


CONFIG = b'{"a": 1}'
WEIGHTS = bytes(range(256)) * 8   # 2048 bytes


def _fake_model(weights_sha=None, weights_size=None):
    return {
        "label": "Fake",
        "note": "fake",
        "repo": "org/fake",
        "revision": "abc123",
        "files": [
            {"name": "config.json", "size": len(CONFIG), "git_sha1": _blob_sha1(CONFIG)},
            {"name": "model.bin", "size": weights_size if weights_size is not None else len(WEIGHTS),
             "sha256": weights_sha or hashlib.sha256(WEIGHTS).hexdigest()},
        ],
    }


@pytest.fixture
def env(tmp_path, monkeypatch):
    dd.set_data_dir_for_tests(tmp_path)
    monkeypatch.setattr(dd, "_CHUNK", 64)
    monkeypatch.setattr(dd, "_gpu_supported", lambda: True)
    monkeypatch.setattr(dd, "_jobs", {})
    monkeypatch.setattr(dd, "_errors", {})
    monkeypatch.setattr(dd, "MODELS", {"fake": _fake_model()})
    state = {"handler": None, "requests": []}

    def transport(request):
        state["requests"].append(request)
        return state["handler"](request)

    monkeypatch.setattr(
        dd, "_make_client",
        lambda: httpx.Client(transport=httpx.MockTransport(transport), follow_redirects=False),
    )
    yield state
    dd.set_data_dir_for_tests(None)


def _serve_model(request):
    name = request.url.path.rsplit("/", 1)[-1]
    return httpx.Response(200, content={"config.json": CONFIG, "model.bin": WEIGHTS}[name])


def _wait(target, timeout=5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        st = dd.status(target)
        if st["state"] not in ("downloading", "verifying"):
            return st
        time.sleep(0.01)
    raise AssertionError("download did not finish")


def test_happy_path_writes_complete_last(env, tmp_path):
    env["handler"] = _serve_model
    assert dd.model_dir("fake") is None
    dd.start("model:fake")
    st = _wait("model:fake")
    assert st["state"] == "ready", st
    d = dd.model_dir("fake")
    assert d == tmp_path / "dictation" / "models" / "fake"
    assert (d / "model.bin").read_bytes() == WEIGHTS
    assert (d / "config.json").read_bytes() == CONFIG
    complete_mtime = (d / ".complete").stat().st_mtime_ns
    assert all((d / n).stat().st_mtime_ns <= complete_mtime for n in ("model.bin", "config.json"))
    assert not list((tmp_path / "dictation" / "tmp").glob("*.part"))
    # The pinned revision is in every URL, never a branch.
    for r in env["requests"]:
        assert str(r.url).startswith("https://huggingface.co/org/fake/resolve/abc123/")


def test_wrong_sha256_leaves_final_folder_empty(env, tmp_path, monkeypatch):
    monkeypatch.setattr(dd, "MODELS", {"fake": _fake_model(weights_sha="0" * 64)})
    env["handler"] = _serve_model
    dd.start("model:fake")
    st = _wait("model:fake")
    assert st["state"] == "error"
    assert "checksum" in st["error"]
    final = tmp_path / "dictation" / "models" / "fake"
    assert not final.exists() or not any(final.iterdir())
    assert dd.model_dir("fake") is None
    assert not (tmp_path / "dictation" / "tmp" / "model_fake__model.bin.part").exists()


def test_wrong_size_leaves_final_folder_empty(env, tmp_path, monkeypatch):
    monkeypatch.setattr(dd, "MODELS", {"fake": _fake_model(weights_size=len(WEIGHTS) - 10)})
    env["handler"] = _serve_model
    dd.start("model:fake")
    st = _wait("model:fake")
    assert st["state"] == "error"
    assert "wrong size" in st["error"]
    final = tmp_path / "dictation" / "models" / "fake"
    assert not final.exists() or not any(final.iterdir())


def test_resume_with_206(env, tmp_path):
    tmp = tmp_path / "dictation" / "tmp"
    tmp.mkdir(parents=True)
    (tmp / "model_fake__model.bin.part").write_bytes(WEIGHTS[:1000])
    seen = {}

    def handler(request):
        name = request.url.path.rsplit("/", 1)[-1]
        if name == "model.bin":
            seen["range"] = request.headers.get("range")
            return httpx.Response(206, content=WEIGHTS[1000:])
        return httpx.Response(200, content=CONFIG)

    env["handler"] = handler
    dd.start("model:fake")
    assert _wait("model:fake")["state"] == "ready"
    assert seen["range"] == "bytes=1000-"
    assert (dd.model_dir("fake") / "model.bin").read_bytes() == WEIGHTS


def test_resume_answered_200_restarts(env, tmp_path):
    tmp = tmp_path / "dictation" / "tmp"
    tmp.mkdir(parents=True)
    (tmp / "model_fake__model.bin.part").write_bytes(b"x" * 500)   # garbage prefix
    env["handler"] = _serve_model
    dd.start("model:fake")
    assert _wait("model:fake")["state"] == "ready"
    assert (dd.model_dir("fake") / "model.bin").read_bytes() == WEIGHTS


def test_cancel_keeps_part(env, tmp_path):
    gate = threading.Event()
    first = threading.Event()

    def body():
        yield WEIGHTS[:128]
        first.set()
        gate.wait(5)
        yield WEIGHTS[128:]

    def handler(request):
        name = request.url.path.rsplit("/", 1)[-1]
        if name == "model.bin":
            return httpx.Response(200, content=body())
        return httpx.Response(200, content=CONFIG)

    env["handler"] = handler
    dd.start("model:fake")
    assert first.wait(5)
    threading.Timer(0.1, gate.set).start()
    dd.cancel("model:fake")
    st = _wait("model:fake")
    assert st["state"] == "absent"
    part = tmp_path / "dictation" / "tmp" / "model_fake__model.bin.part"
    assert part.exists() and part.read_bytes() == WEIGHTS[:128]
    assert dd.model_dir("fake") is None


def test_start_while_running_is_noop(env):
    gate = threading.Event()
    calls = []

    def handler(request):
        calls.append(request)
        gate.wait(5)
        return _serve_model(request)

    env["handler"] = handler
    dd.start("model:fake")
    st = dd.start("model:fake")
    assert st["state"] == "downloading"
    gate.set()
    assert _wait("model:fake")["state"] == "ready"
    assert len(calls) == 2   # one request per file, not two jobs


def test_http_redirect_refused(env):
    env["handler"] = lambda r: httpx.Response(302, headers={"location": "http://evil.example/x"})
    dd.start("model:fake")
    st = _wait("model:fake")
    assert st["state"] == "error"
    assert "https" in st["error"]
    assert all(r.url.scheme == "https" for r in env["requests"])


def test_https_redirect_followed(env):
    def handler(request):
        if request.url.host == "huggingface.co":
            return httpx.Response(307, headers={"location": "https://cdn.example" + request.url.path})
        return _serve_model(request)

    env["handler"] = handler
    dd.start("model:fake")
    assert _wait("model:fake")["state"] == "ready"


def test_delete_removes_folder_and_parts(env, tmp_path):
    env["handler"] = _serve_model
    dd.start("model:fake")
    assert _wait("model:fake")["state"] == "ready"
    (tmp_path / "dictation" / "tmp" / "model_fake__stale.part").write_bytes(b"x")
    st = dd.delete("model:fake")
    assert st["state"] == "absent"
    assert not (tmp_path / "dictation" / "models" / "fake").exists()
    assert not list((tmp_path / "dictation" / "tmp").glob("model_fake__*"))


def test_unknown_target_raises(env):
    with pytest.raises(ValueError):
        dd.start("model:nope")
    with pytest.raises(ValueError):
        dd.status("bogus")


def _wheel(members: dict) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in members.items():
            zf.writestr(name, data)
    return buf.getvalue()


def test_wheel_extracts_dll_basenames_only(env, tmp_path, monkeypatch):
    wheel = _wheel({
        "nvidia/cublas/bin/good.dll": b"good",
        "../evil.dll": b"evil",
        "sub/dir/x.dll": b"x",
        "nvidia/cublas/readme.txt": b"no",
        "nvidia/cublas/lib/thing.lib": b"no",
    })
    monkeypatch.setattr(dd, "GPU_RUNTIME", [{
        "name": "fakewheel", "url": "https://files.example/fake.whl",
        "size": len(wheel), "sha256": hashlib.sha256(wheel).hexdigest(),
    }])
    env["handler"] = lambda r: httpx.Response(200, content=wheel)
    dd.start(dd.TARGET_GPU)
    st = _wait(dd.TARGET_GPU)
    assert st["state"] == "ready", st
    cuda = dd.cuda_dir()
    assert cuda == tmp_path / "dictation" / "cuda"
    assert sorted(p.name for p in cuda.iterdir()) == [".complete", "evil.dll", "good.dll", "x.dll"]
    assert not (tmp_path / "dictation" / "evil.dll").exists()
    assert not (tmp_path / "evil.dll").exists()
    assert not list((tmp_path / "dictation" / "tmp").glob("*"))   # wheel deleted


def test_wheel_bad_hash_extracts_nothing(env, tmp_path, monkeypatch):
    wheel = _wheel({"a.dll": b"a"})
    monkeypatch.setattr(dd, "GPU_RUNTIME", [{
        "name": "fakewheel", "url": "https://files.example/fake.whl",
        "size": len(wheel), "sha256": "0" * 64,
    }])
    env["handler"] = lambda r: httpx.Response(200, content=wheel)
    dd.start(dd.TARGET_GPU)
    assert _wait(dd.TARGET_GPU)["state"] == "error"
    cuda = tmp_path / "dictation" / "cuda"
    assert not cuda.exists() or not any(cuda.iterdir())
    assert dd.cuda_dir() is None


@pytest.mark.parametrize("member", ["..", "C:evil.dll", "a..b.dll", "dir/", "x.txt"])
def test_safe_basename_refuses(member):
    assert dd._safe_basename(member) is None


def test_gpu_unsupported_off_windows(env, monkeypatch):
    monkeypatch.setattr(dd, "_gpu_supported", lambda: False)
    assert dd.status(dd.TARGET_GPU)["state"] == "unsupported"
    assert dd.start(dd.TARGET_GPU)["state"] == "unsupported"
    assert env["requests"] == []


def test_pinned_catalogue():
    real = dd
    assert list(real.MODELS) == ["large-v3-turbo", "large-v3", "small", "base"]
    pins = {
        "large-v3-turbo": ("0a363e9161cbc7ed1431c9597a8ceaf0c4f78fcf", 1617884929,
                           "e76620f83d5f5b69efd3d87e3dc180c1bd21df9fbebacfd4335e5e1efcc018da"),
        "large-v3": ("edaa852ec7e145841d8ffdb056a99866b5f0a478", 3087284237,
                     "69f74147e3334731bc3a76048724833325d2ec74642fb52620eda87352e3d4f1"),
        "small": ("536b0662742c02347bc0e980a01041f333bce120", 483546902,
                  "3e305921506d8872816023e4c273e75d2419fb89b24da97b4fe7bce14170d671"),
        "base": ("ebe41f70d5b6dfa9166e2c581c45c9c0cfc57b66", 145217532,
                 "d01c3014881c9c6f3133c182f3d2887eb6ca1c789a7538c5c007196857a0a6a9"),
    }
    for mid, (rev, size, sha) in pins.items():
        m = real.MODELS[mid]
        assert m["revision"] == rev
        weights = next(f for f in m["files"] if f["name"] == "model.bin")
        assert weights["size"] == size and weights["sha256"] == sha
        for f in m["files"]:
            assert f["size"] > 0
            assert len(f.get("sha256") or f.get("git_sha1")) in (40, 64)
    assert real.GPU_RUNTIME_BYTES == 396895858 + 565440743 == 962336601
    assert [c["id"] for c in real.catalogue()] == list(pins)
    assert real.catalogue()[0]["label"] == "Large v3 Turbo"
