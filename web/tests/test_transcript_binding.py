"""A pane binds only its OWN transcript (backport of Studio-Rust QA M8 F1/F2/F3).

Python Studio and another app can run side by side in one project folder, so a
transcript that is merely the most recently written one is not evidence.
"""
import asyncio
import json
import os
import sys
import time
from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest

from pty_manager import PtyManager, TerminalSession, normalize_cli_title

needs_birth_time = pytest.mark.skipif(
    sys.platform != "win32" and not hasattr(os.stat_result, "st_birthtime"),
    reason="file creation time is not recorded on this platform",
)


def make_session(terminal_id="t1", harness="claude-code", wd="C:/proj/p", name="qa"):
    pty = MagicMock()
    pty.isalive.return_value = True
    return TerminalSession(
        id=terminal_id, name=name, pty=pty, created_at="2026-01-01T00:00:00Z",
        model="sonnet", harness=harness, working_dir=wd,
    )


def project_dir(tmp_path, monkeypatch, wd):
    from jsonl_watcher import claude_project_id
    monkeypatch.setattr(os.path, "expanduser", lambda p: str(tmp_path))
    d = tmp_path / ".claude" / "projects" / claude_project_id(wd)
    d.mkdir(parents=True)
    return d


def touch(path, age=1.0, title=None):
    path.write_text(
        (json.dumps({"type": "custom-title", "customTitle": title}) if title else "{}") + "\n")
    ts = time.time() - age
    os.utime(path, (ts, ts))


def manager(*sessions):
    mgr = PtyManager()
    mgr.sessions = {s.id: s for s in sessions}
    return mgr


def type_line(session, text):
    session.stamp_user_input(text)


def test_f1_assigned_id_never_relocks_to_a_foreign_live_transcript(tmp_path, monkeypatch):
    wd = "C:/proj/f1"
    d = project_dir(tmp_path, monkeypatch, wd)
    touch(d / "foreign.jsonl", age=1)
    s = make_session(wd=wd)
    s.claude_session_id = "own"
    s.session_id_assigned = True
    s._pre_spawn_files = {"foreign.jsonl"}
    s.last_output_time = time.monotonic()
    s.last_user_input_time = time.monotonic()  # a prompt was typed; NOT a /resume
    mgr = manager(s)
    assert mgr._get_jsonl_path(s) is None
    assert s.claude_session_id == "own"
    touch(d / "own.jsonl", age=1)
    touch(d / "foreign.jsonl", age=0.5)
    assert mgr._get_jsonl_path(s) == str(d / "own.jsonl")
    # Own file quiet > 180 s while the foreign one keeps being written, and the
    # user typed another prompt: recency is not evidence.
    touch(d / "own.jsonl", age=600)
    s.last_user_input_time = time.monotonic()
    touch(d / "foreign.jsonl", age=0.5)
    assert mgr._get_jsonl_path(s) == str(d / "own.jsonl")
    assert s.claude_session_id == "own"


def test_typed_prompt_is_not_resume_evidence_for_strategy_three(tmp_path, monkeypatch):
    wd = "C:/proj/s3"
    d = project_dir(tmp_path, monkeypatch, wd)
    touch(d / "external.jsonl", age=2)
    s = make_session(wd=wd)
    s._pre_spawn_files = {"external.jsonl"}
    s.last_output_time = time.monotonic()
    s.last_user_input_time = time.monotonic()
    assert manager(s)._get_jsonl_path(s) is None
    type_line(s, "hello there\r")
    assert manager(s)._get_jsonl_path(s) is None


def test_stamp_user_input_records_only_a_submitted_resume():
    s = make_session()
    type_line(s, "\x1b[200~Reply with PONG\x1b[201~")
    type_line(s, "\r")
    assert s.resume_typed_at is None
    type_line(s, "/resu")
    assert s.resume_typed_at is None  # not submitted yet
    type_line(s, "me\r")
    assert s.resume_typed_at is not None
    s2 = make_session()
    type_line(s2, "/res\r")  # 4+ char prefix counts, like the CLI's own matching
    assert s2.resume_typed_at is not None
    s3 = make_session()
    type_line(s3, "/rename foo\r")
    assert s3.resume_typed_at is None


def test_pty_writes_stamp_a_typed_resume():
    s = make_session()
    mgr = manager(s)
    s.pty.write = MagicMock(return_value=None)
    asyncio.run(mgr.write_pty_async("t1", "/resume\r"))
    assert s.resume_typed_at is not None


def test_typed_resume_follows_only_positive_evidence(tmp_path, monkeypatch):
    wd = "C:/proj/resume"
    d = project_dir(tmp_path, monkeypatch, wd)
    touch(d / "picked.jsonl", age=60, title="Session 25")
    touch(d / "foreign.jsonl", age=60)
    s = make_session(wd=wd)
    s.claude_session_id = "own"
    s.session_id_assigned = True
    s.last_output_time = time.monotonic()
    touch(d / "own.jsonl", age=120)
    mgr = manager(s)
    time.sleep(0.05)
    type_line(s, "/resume\r")
    touch(d / "foreign.jsonl", age=0)       # written after the /resume: recency only
    touch(d / "picked.jsonl", age=0, title="Session 25")
    assert mgr._get_jsonl_path(s) == str(d / "own.jsonl"), "recency after /resume is not evidence"
    assert s.claude_session_id == "own"
    s.tracker.osc_title = "\u2733 Session 25"
    assert mgr._get_jsonl_path(s) == str(d / "picked.jsonl")
    assert s.claude_session_id == "picked"


@needs_birth_time
def test_typed_resume_follows_a_transcript_created_after_it(tmp_path, monkeypatch):
    wd = "C:/proj/born"
    d = project_dir(tmp_path, monkeypatch, wd)
    touch(d / "old.jsonl", age=60)
    s = make_session(wd=wd)
    s.claude_session_id = "own"
    s.session_id_assigned = True
    s.last_output_time = time.monotonic()
    touch(d / "own.jsonl", age=120)
    mgr = manager(s)
    time.sleep(0.05)
    type_line(s, "/resume\r")
    touch(d / "old.jsonl", age=0)            # exists already, merely written
    assert mgr._get_jsonl_path(s) == str(d / "own.jsonl")
    time.sleep(0.05)
    touch(d / "born-after.jsonl", age=0)
    assert mgr._get_jsonl_path(s) == str(d / "born-after.jsonl")


def test_f2_rename_follow_ignores_a_foreign_transcript_title(tmp_path, monkeypatch):
    wd = "C:/proj/f2"
    d = project_dir(tmp_path, monkeypatch, wd)
    touch(d / "foreign.jsonl", age=1, title="rust port")
    s = make_session(wd=wd, name="qa-claude")
    s.claude_session_id = "own"
    s.session_id_assigned = True
    s._pre_spawn_files = {"foreign.jsonl"}
    s.last_output_time = time.monotonic()
    s.last_user_input_time = time.monotonic()
    mgr = manager(s)
    assert mgr._refresh_cli_title(s) is None
    assert s.name == "qa-claude"
    touch(d / "own.jsonl", age=1)
    s._cli_title_checked = 0.0
    assert mgr._refresh_cli_title(s) is None
    assert s.name == "qa-claude"
    touch(d / "own.jsonl", age=1, title="mine now")
    s._cli_title_checked = 0.0
    assert mgr._refresh_cli_title(s) == "mine now"


def test_codex_default_title_after_exe_path_is_seeded_not_adopted():
    s = make_session(harness="codex", name="qa-codex", wd="C:/Code/Personal/plexar-studio")
    mgr = manager(s)
    s.tracker.osc_title = r"C:\Users\x\AppData\Local\OpenAI\Codex\bin\9ba\codex.exe"
    assert mgr._refresh_cli_title(s) is None
    s.tracker.osc_title = "\u283c plexar-studio"
    s._cli_title_checked = 0.0
    assert mgr._refresh_cli_title(s) is None
    assert s.name == "qa-codex"


def test_normalize_title_refuses_binary_paths():
    assert normalize_cli_title(r"C:\x\bin\codex.exe") is None
    assert normalize_cli_title("/usr/local/bin/claude") is None
    assert normalize_cli_title("CODEX.EXE") is None
    assert normalize_cli_title("plexar-studio") == "plexar-studio"
    assert normalize_cli_title("my codex notes") == "my codex notes"


# ---------------------------------------------------------------- codex (F3)

def write_rollout(path, cwd, sid, mtime):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"type": "session_meta", "payload": {
        "id": sid, "source": "cli", "cwd": str(cwd)}}) + "\n")
    os.utime(path, (mtime, mtime))
    return path


def test_f3_a_rollout_last_written_before_the_spawn_never_binds(tmp_path):
    from codex_usage import discover_rollout
    root = tmp_path / "sessions"
    now = time.time()
    # Previous pane's rollout, last written 32 s before this spawn. Creation time
    # is "now" on a freshly written test file, so cap it by backdating birth via
    # the mtime-only branch: discovery uses max(birth, mtime), so assert on a
    # file whose birth is also old by creating it before the spawn stamp.
    old = write_rollout(root / "rollout-old.jsonl", tmp_path, "old", now - 32)
    spawn = time.time() + 5.0   # the next pane spawns after the old file's last write
    assert discover_rollout(123, str(tmp_path), sessions_root=root, spawned_at=spawn) is None
    assert old.exists()


def test_f3_an_ended_panes_rollout_stays_claimed(tmp_path, monkeypatch):
    import threading
    path = tmp_path / "rollout-old.jsonl"
    path.write_text(json.dumps({"type": "session_meta", "payload": {"id": "old"}}) + "\n")
    seen = []

    def fake_discover(pid, cwd, claimed, **kw):
        seen.append((list(claimed), kw.get("expected_session_id")))
        return None
    monkeypatch.setattr("codex_usage.discover_rollout", fake_discover)

    def codex(sid):
        return SimpleNamespace(
            id=sid, harness="codex", alive=True, pty=SimpleNamespace(pid=7, isalive=lambda: True),
            working_dir=str(tmp_path), codex_usage_lock=threading.Lock(), codex_usage_checked=0,
            codex_rollout_path=None, codex_usage_reader=None, codex_session_id=None,
            codex_usage={}, effort="high", created_at=None)
    old, new = codex("old-pane"), codex("new-pane")
    mgr = object.__new__(PtyManager)
    mgr.sessions = {"old-pane": old, "new-pane": new}
    old.codex_rollout_path = str(path)
    mgr.refresh_codex_usage(old)      # the old pane is seen holding its rollout
    old.alive = False
    del mgr.sessions["old-pane"]      # DELETEd: pruned from the live set
    mgr.refresh_codex_usage(new)
    assert str(path) in seen[-1][0], "an ended pane's rollout must stay claimed"
    new.codex_usage_checked = 0
    new.codex_discover_checked = 0
    new.codex_session_id = "exact-id"  # a `codex resume <id>` search may rebind it
    mgr.refresh_codex_usage(new)
    assert str(path) not in seen[-1][0]
    assert seen[-1][1] == "exact-id"
