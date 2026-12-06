"""Regenerate the M3 parity fixture by running the PYTHON usage_tracker.

    python gen_fixture.py

Writes (next to this file):
  t1.jsonl, t2.jsonl, t3.jsonl   synthetic Claude Code transcripts
  local_runs.json                rows inserted into local_runs with fixed ts
  expected.json                  what the Python tracker reports over them

The Rust test (`usage::tests::python_parity`) ingests the same files and must
produce identical numbers. All time-dependent reports are computed with
`datetime.now` pinned to FIXED_NOW, which the Rust test passes explicitly.
"""
import json, os, sys, tempfile, shutil
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
WEB = Path(os.environ.get("PLEXAR_WEB_DIR", str(HERE.parents[5] / "web")))
tmp = Path(tempfile.mkdtemp(prefix="m3fix_"))
os.environ["PLEXAR_DATA_DIR"] = str(tmp / "isolated-data")   # keep the import-time singleton off real data
sys.path.insert(0, str(WEB))

import usage_tracker as ut  # noqa: E402

BS = chr(92)
WIN_ALPHA = BS.join(["C:", "Code", "Personal", "alpha"])
FIXED_NOW = datetime(2026, 7, 20, 12, 0, 0, tzinfo=timezone.utc)

class _Dt(datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED_NOW if tz else FIXED_NOW.replace(tzinfo=None)

def asst(uuid, ts, model, usage=None, tools=(), extra=None):
    msg = {"model": model, "content": [{"type": "text", "text": "x"}]}
    for name in tools:
        msg["content"].append({"type": "tool_use", "id": "tu_" + uuid + name, "name": name})
    if usage is not None:
        msg["usage"] = usage
    o = {"type": "assistant", "uuid": uuid, "timestamp": ts, "message": msg}
    if extra:
        o.update(extra)
    return json.dumps(o)

def u(i, o, cw=0, cr=0):
    return {"input_tokens": i, "output_tokens": o,
            "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr}

t1 = [
    asst("a1", "2026-07-19T10:00:00.000Z", "claude-opus-5-20260601", u(1000, 500, 2000, 10000), ["Read", "Bash"]),
    asst("a2", "2026-07-19T10:05:00.000Z", "claude-opus-5-20260601", u(200, 100, 0, 30000), ["Edit"]),
    asst("a3", "2026-07-19T23:59:59.999Z", "claude-sonnet-5-20260601", u(5000, 2500, 100, 400)),
    asst("a4", "2026-07-20T08:30:00.000Z", "claude-sonnet-5-20260601", None, ["Read", "Read", "Grep"]),   # tools, no usage
    json.dumps({"type": "user", "uuid": "u1", "timestamp": "2026-07-20T08:31:00Z", "message": {"content": "hi"}}),
    "{not json",
    asst("a1", "2026-07-19T10:00:00.000Z", "claude-opus-5-20260601", u(1000, 500, 2000, 10000), ["Read", "Bash"]),  # duplicate
    asst("a5", "2026-07-20T09:00:00Z", "deepseek/deepseek-v4-pro", u(3000, 900)),                          # unpriced
    asst("a6", "2026-07-13T12:00:00Z", "claude-haiku-4-5-20251001", u(400, 80, 10, 20), ["Bash"]),        # prior-7d window
]
t2 = [
    asst("b1", "2026-07-20T11:00:00Z", "claude-fable-5-x", u(100, 50, 0, 0), ["WebFetch"]),
    asst("b2", "2026-07-18T01:00:00Z", "claude-opus-5-20260601", u(7, 3, 1, 2)),
    asst("b3", "2026-06-01T00:00:00Z", "claude-mystery-9", u(10, 10)),                                      # no price at all
    asst("b4", "2026-07-20T11:30:00Z", "claude-sonnet-5-20260601", {"input_tokens": "12", "output_tokens": 7.9}),  # coercions
]
t3 = [
    asst("c1", "2026-07-19T15:00:00Z", "claude-sonnet-5-20260601", u(0, 0, 0, 0), ["unknown_tool"]),
]
files = {"t1.jsonl": t1, "t2.jsonl": t2, "t3.jsonl": t3}
for name, lines in files.items():
    (HERE / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

local_runs = [
    ["2026-07-19T12:00:00+00:00", "t1", WIN_ALPHA, "vllm-local", "qwen3", 1500, 500, 800.0],
    ["2026-07-20T10:00:00+00:00", "t2", "/home/x/beta", "lmstudio-local", "gemma", None, None, None],
    ["2026-07-10T10:00:00+00:00", None, None, "vllm-local", "qwen3", 100, 100, 10.0],
]
(HERE / "local_runs.json").write_text(json.dumps(local_runs), encoding="utf-8")

work = {"t1": WIN_ALPHA, "t2": "/home/x/beta", "t3": None}
tr = ut.UsageTracker(db_path=tmp / "usage.sqlite3")
for name, tid in (("t1.jsonl", "t1"), ("t2.jsonl", "t2"), ("t3.jsonl", "t3")):
    tr.ingest_jsonl(tid, str(HERE / name), work[tid])
for r in local_runs:
    tr._conn.execute("INSERT INTO local_runs (ts, terminal_id, workdir, provider_id, model, input_tokens, output_tokens, wall_ms) "
                     "VALUES (?,?,?,?,?,?,?,?)", (r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]))
tr._conn.commit()

ut.datetime = _Dt   # pin "now" for every time-relative report
exp = {"fixed_now": FIXED_NOW.isoformat()}
for rk in ("all", "7d", "30d", "24h"):
    exp["report_" + rk] = tr.range_report(rk)
for w in ("lifetime", "24h", "7d"):
    exp["summary_" + w] = tr.summary(w)
    exp["model_report_" + w] = tr.model_report(w)
exp["daily_2026-07-19"] = tr.daily_summary("2026-07-19")
exp["session_t1"] = tr.session_summary("t1")
exp["session_t2"] = tr.session_summary("t2")
exp["latest_turn_t1"] = tr.latest_turn("t1")
exp["recent_workdirs"] = tr.recent_workdirs(30)
(HERE / "expected.json").write_text(json.dumps(exp, indent=1, sort_keys=False), encoding="utf-8")
tr.close()
shutil.rmtree(tmp, ignore_errors=True)
print("ok", len(exp), "reports")
