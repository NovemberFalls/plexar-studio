#!/usr/bin/env python3
"""Composed check for the Plexar account: two real sidecars + the local service.

Starts a fake OIDC issuer (crates/studio-server/src/account/fake_issuer.mjs),
`wrangler dev --local` with Google pointed at it, and two sidecars with their
own data dirs. Signs both in, pairs laptop <-> desktop, drives a shell on each
machine through the other's peer API (over the service relay), times keystroke
echoes both ways, then revokes both directions. Standard library only; needs node, the
remote-service/node_modules, and a built sidecar (built here unless --no-build).
Never contacts anything off this machine.
"""
import base64, hashlib, http.client as hc, json, os, random, re, secrets, shutil, socket, statistics
import struct, subprocess, sys, tempfile, time, urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXE = "plexar-studio-rust-server" + (".exe" if os.name == "nt" else "")
procs, failures = [], []


def step(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (f" ({detail})" if detail else ""), flush=True)
    if not ok:
        failures.append(name)
        raise StepFailed(name)


class StepFailed(Exception):
    pass


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def spawn(cmd, **kw):
    if os.name == "nt":
        kw["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
    p = subprocess.Popen(cmd, **kw)
    procs.append(p)
    return p


def kill_all():
    for p in procs:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(p.pid), "/T", "/F"], capture_output=True)
        else:
            p.kill()
        try:
            p.wait(5)
        except Exception:
            pass


def http(port, method, path, body=None, headers=None, timeout=20):
    c = hc.HTTPConnection("127.0.0.1", port, timeout=timeout)
    h = dict(headers or {})
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    try:
        c.request(method, path, data, h)
        r = c.getresponse()
        raw = r.read()
        try:
            return r.status, json.loads(raw or b"null"), r
        except ValueError:
            return r.status, raw.decode(errors="replace"), r
    finally:
        c.close()


def until(what, fn, secs=30, every=0.2):
    end = time.time() + secs
    while time.time() < end:
        try:
            v = fn()
        except Exception:
            v = None
        if v:
            return v
        time.sleep(every)
    step(what, False, "timed out")


# ---- minimal WebSocket client (RFC 6455), enough for the peer bridge ----
class WS:
    def __init__(self, port, path):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall(
            (f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n"
             f"Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            c = self.s.recv(1)
            if not c:
                raise IOError("closed in handshake")
            head += c
        if b" 101 " not in head.split(b"\r\n")[0]:
            raise IOError("upgrade refused: " + head.split(b"\r\n")[0].decode())

    def _read(self, n):
        b = b""
        while len(b) < n:
            c = self.s.recv(n - len(b))
            if not c:
                raise IOError("closed")
            b += c
        return b

    def send(self, text):
        d = text.encode()
        n = len(d)
        hdr = bytes([0x81]) + (bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + struct.pack(">H", n))
        mask = os.urandom(4)
        self.s.sendall(hdr + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(d)))

    def recv(self, timeout):
        """One text message, or None on timeout."""
        self.s.settimeout(timeout)
        try:
            while True:
                b0, b1 = self._read(2)
                n = b1 & 0x7F
                if n == 126:
                    n = struct.unpack(">H", self._read(2))[0]
                elif n == 127:
                    n = struct.unpack(">Q", self._read(8))[0]
                data = self._read(n)
                op = b0 & 0x0F
                if op == 1:
                    return data.decode(errors="replace")
                if op == 8:
                    raise IOError("closed by server")
                if op == 9:
                    d = data
                    mask = os.urandom(4)
                    self.s.sendall(bytes([0x8A, 0x80 | len(d)]) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(d)))
        except socket.timeout:
            return None

    def output(self, timeout):
        """Text of the next output frame, '' for other frames, None on timeout."""
        m = self.recv(timeout)
        if m is None:
            return None
        try:
            f = json.loads(m)
        except ValueError:
            return ""
        return f.get("data", "") if f.get("type") == "output" else ""

    def close(self):
        try:
            self.s.close()
        except Exception:
            pass


def browser_login(svc_port, login_url, sub):
    """The browser half of sign-in: login_url -> fake provider -> callback."""
    u = urllib.parse.urlparse(login_url)
    st, _, r = http(svc_port, "GET", u.path + ("?" + u.query if u.query else ""))
    if st != 302:
        return False
    loc = urllib.parse.urlparse(r.getheader("location"))
    q = dict(urllib.parse.parse_qsl(loc.query))
    cookie = r.getheader("set-cookie").split(";")[0]
    cb = f"/auth/google/callback?code={sub}.{q['nonce']}&state={q['state']}"
    st, page, _ = http(svc_port, "GET", cb, headers={"Cookie": cookie})
    if st != 200 or "Only continue if" not in str(page):
        return False
    # the confirmation page's Continue button
    c = hc.HTTPConnection("127.0.0.1", svc_port, timeout=20)
    try:
        c.request("POST", "/auth/confirm", urllib.parse.urlencode({"state": q["state"], "action": "continue"}),
                  {"Cookie": cookie, "Content-Type": "application/x-www-form-urlencoded"})
        return c.getresponse().status == 200
    finally:
        c.close()


def drive(port, pid, what):
    """A shell on the peer through this sidecar's peer API: echo, then keystroke latency."""
    st, v, _ = http(port, "POST", f"/api/peers/{pid}/sessions", {"harness": "shell", "name": "e2e"}, timeout=40)
    step(f"{what}: open a shell", st in (200, 201), f"{st} {str(v)[:200]}")
    sid = (v.get("session") or v).get("id")
    ws = WS(port, f"/ws/peer/{pid}/{sid}")
    time.sleep(2)  # let the shell print its prompt
    mark = "plexar-e2e-" + secrets.token_hex(4)
    ws.send(f"echo {mark}\r")
    buf, end = "", time.time() + 20
    ansi = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07")
    while time.time() < end and not re.search(rf"^{mark}\s*$", ansi.sub("", buf), re.M):
        o = ws.output(1)
        buf += o or ""
    step(f"{what}: shell echoes the typed command's output", bool(re.search(rf"^{mark}\s*$", ansi.sub("", buf), re.M)))
    times = []
    for i in range(20):
        while ws.output(0.4) is not None:  # drain until quiet
            pass
        ch = "QXZJ"[i % 4]
        t0 = time.perf_counter()
        ws.send(ch)
        got = False
        while time.perf_counter() - t0 < 5:
            o = ws.output(5 - (time.perf_counter() - t0))
            if o and ch in o:
                got = True
                break
        if not got:
            step(f"{what}: keystroke echo", False, f"no echo for round trip {i}")
        times.append((time.perf_counter() - t0) * 1000)
    p50 = statistics.median(times)
    step(f"{what}: keystroke echo p50 < 150 ms", p50 < 150, f"p50={p50:.0f}ms max={max(times):.0f}ms")
    ws.close()


def main():
    work = Path(tempfile.mkdtemp(prefix="plexar-e2e-"))
    sidecar_src = ROOT / "crates/studio-server"
    try:
        # sidecar binary
        if "--no-build" not in sys.argv:
            b = subprocess.run(["cargo", "build", "-p", "studio-server", "--bin", "plexar-studio-rust-server"], cwd=ROOT, capture_output=True, text=True)
            step("build sidecar", b.returncode == 0, (b.stderr or "")[-300:] if b.returncode else "debug")
            exe = ROOT / "target/debug" / EXE
        else:
            cands = [p for p in (ROOT / "target/debug" / EXE, ROOT / "target/release" / EXE) if p.exists()]
            step("find sidecar", bool(cands))
            exe = max(cands, key=lambda p: p.stat().st_mtime)

        # fake issuer
        issuer = spawn(["node", str(sidecar_src / "src/account/fake_issuer.mjs")], stdout=subprocess.PIPE)
        fake = f"http://127.0.0.1:{int(issuer.stdout.readline().strip())}"

        # local service
        svc_port = free_port()
        cmd = ["node", "node_modules/wrangler/bin/wrangler.js", "dev", "--local", "--ip", "127.0.0.1", "--port", str(svc_port),
               "--inspector-port", str(free_port()), "--persist-to", str(work / "svc")]
        for v in ["GOOGLE_CLIENT_ID:test-client", "GOOGLE_CLIENT_SECRET:test-secret", f"GOOGLE_AUTH_URL:{fake}/auth",
                  f"GOOGLE_TOKEN_URL:{fake}/token", f"GOOGLE_JWKS_URL:{fake}/jwks", "GOOGLE_ISSUER:https://issuer.test",
                  "ACCOUNT_ID_KEY:local-e2e-key"]:
            cmd += ["--var", v]
        env = dict(os.environ, WRANGLER_SEND_METRICS="false", CI="1")
        spawn(cmd, cwd=ROOT / "remote-service", env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        svc = f"http://127.0.0.1:{svc_port}"
        until("local service up", lambda: http(svc_port, "GET", "/health", timeout=2)[0] == 200, 120, 0.5)

        # two sidecars
        ports = {"laptop": free_port(), "desktop": free_port()}
        for name, port in ports.items():
            d = work / name
            d.mkdir()
            e = dict(os.environ, PLEXAR_STUDIO_RUST_DATA_DIR=str(d), PLEXAR_STUDIO_RUST_PORT=str(port),
                     PLEXAR_ACCOUNT_URL=svc, HOST="127.0.0.1", USERPROFILE=str(d), HOME=str(d), LOCALAPPDATA=str(d), APPDATA=str(d))
            spawn([str(exe)], env=e, cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        L, D = ports["laptop"], ports["desktop"]
        until("both sidecars up", lambda: all(http(p, "GET", "/api/account", timeout=2)[0] == 200 for p in (L, D)), 60)
        step("start service and two sidecars", True)

        # enable the account (and Studio's remote gateway, which the desktop serves through)
        for p in (L, D):
            st, v, _ = http(p, "PUT", "/api/settings", {"remote": {"enabled": True, "account": {"enabled": True}}})
            step("enable account setting", st == 200, f"{st}")

        # sign in both through the fake issuer
        for p in (L, D):
            st, v, _ = http(p, "POST", "/api/account/signin")
            step("sign-in starts", st == 200 and "login_url" in v, f"{st}")
            step("browser login via fake issuer", browser_login(svc_port, v["login_url"], "alice"))
            until("account online", lambda: http(p, "GET", "/api/account")[1].get("status") == "online")
        step("both devices online", True)

        # connect laptop -> desktop, accept on desktop
        d_id = http(D, "GET", "/api/account")[1]["device_id"]
        until("laptop lists the desktop online", lambda: any(x["device_id"] == d_id and x["online"] for x in http(L, "GET", "/api/account/devices")[1]["devices"]))
        st, v, _ = http(L, "POST", "/api/account/connect", {"device_id": d_id})
        step("connect request", st == 200, f"{st} {v}")
        rid = v["request_id"]
        inc = until("desktop sees the request", lambda: http(D, "GET", "/api/account/requests")[1]["incoming"])
        step("accept on desktop", http(D, "POST", f"/api/account/requests/{inc[0]['request_id']}", {"accept": True})[0] == 200)
        # both screens show the same short code; each user clicks "Codes match"
        lc = until("laptop shows the code", lambda: next((o["code"] for o in http(L, "GET", "/api/account/requests")[1]["outgoing"] if o["request_id"] == rid and o["code"]), None))
        dc = until("desktop shows the code", lambda: next((i["code"] for i in http(D, "GET", "/api/account/requests")[1]["incoming"] if i["request_id"] == rid and i["code"]), None))
        step("both screens show the same code", lc == dc and len(lc) == 6, f"{lc} / {dc}")
        for p in (D, L):
            step("codes match", http(p, "POST", f"/api/account/requests/{rid}", {"confirm": True})[0] == 200)
        lp = until("laptop lists the desktop as a peer", lambda: http(L, "GET", "/api/peers")[1]["peers"])
        dp = until("desktop lists the laptop as a peer", lambda: http(D, "GET", "/api/peers")[1]["peers"])
        step("accepted pair appears as a peer on both sides", True)

        # a shell on each machine, driven from the other one
        drive(L, lp[0]["id"], "laptop -> desktop")
        drive(D, dp[0]["id"], "desktop -> laptop")

        # revoke: each side drops the other's device, and both directions are refused
        for src, dst, pid, what in ((L, D, lp[0]["id"], "laptop -> desktop"), (D, L, dp[0]["id"], "desktop -> laptop")):
            devs = http(dst, "GET", "/api/remote/status")[1]["devices"]
            step(f"{what}: target lists the caller's device", len(devs) == 1, f"{len(devs)}")
            assert http(src, "GET", f"/api/peers/{pid}/sessions")[0] == 200
            step(f"{what}: revoke", http(dst, "DELETE", f"/api/remote/devices/{devs[0]['id']}")[0] == 200)
        for src, pid, what in ((L, lp[0]["id"], "laptop -> desktop"), (D, dp[0]["id"], "desktop -> laptop")):
            st = http(src, "GET", f"/api/peers/{pid}/sessions")[0]
            step(f"{what}: next call after revoke is refused", st != 200, f"status {st}")
        print("BOTH DIRECTIONS PASS", flush=True)
    except StepFailed:
        pass
    except Exception as e:
        print(f"FAIL unexpected: {type(e).__name__}: {e}")
        failures.append("unexpected")
    finally:
        kill_all()
        shutil.rmtree(work, ignore_errors=True)
    print("ALL PASS" if not failures else f"FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
