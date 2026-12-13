var __defProp = Object.defineProperty;
var __name = (target, value) => __defProp(target, "name", { value, configurable: true });

// src/account.ts
import { DurableObject } from "cloudflare:workers";

// src/util.ts
var clock = /* @__PURE__ */ __name(() => Date.now(), "clock");
var now = /* @__PURE__ */ __name(() => clock(), "now");
var LOGIN_TTL_MS = 10 * 60 * 1e3;
var SIG_WINDOW_MS = 60 * 1e3;
function fail(status, error, message) {
  return Response.json({ error, message }, { status });
}
__name(fail, "fail");
function b64u(bytes) {
  const u = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  let s = "";
  for (const b of u) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
__name(b64u, "b64u");
function fromB64u(s) {
  if (!/^[A-Za-z0-9_-]*$/.test(s)) return null;
  try {
    const bin = atob(s.replace(/-/g, "+").replace(/_/g, "/"));
    return Uint8Array.from(bin, (c) => c.charCodeAt(0));
  } catch {
    return null;
  }
}
__name(fromB64u, "fromB64u");
var hex = /* @__PURE__ */ __name((bytes) => [...bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join(""), "hex");
var randomBytes = /* @__PURE__ */ __name((n) => crypto.getRandomValues(new Uint8Array(n)), "randomBytes");
async function sha256(data) {
  return crypto.subtle.digest("SHA-256", typeof data === "string" ? new TextEncoder().encode(data) : data);
}
__name(sha256, "sha256");
async function ed25519Verify(pubkeyB64u, sigB64u, message) {
  const pub2 = fromB64u(pubkeyB64u);
  const sig = fromB64u(sigB64u);
  if (!pub2 || pub2.length !== 32 || !sig || sig.length !== 64) return false;
  try {
    const key = await crypto.subtle.importKey("raw", pub2, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify("Ed25519", key, sig, new TextEncoder().encode(message));
  } catch {
    return false;
  }
}
__name(ed25519Verify, "ed25519Verify");
async function readJson(req) {
  try {
    const v = await req.json();
    return v && typeof v === "object" && !Array.isArray(v) ? v : null;
  } catch {
    return null;
  }
}
__name(readJson, "readJson");
var isHexId = /* @__PURE__ */ __name((s, len) => typeof s === "string" && s.length === len && /^[0-9a-f]+$/.test(s), "isHexId");

// src/account.ts
var MAX_PER_KIND = 10;
var UNSEEN_MS = 30 * 24 * 3600 * 1e3;
var REQUEST_TTL_MS = 2 * 60 * 1e3;
var HOUR = 3600 * 1e3;
var pairKey = /* @__PURE__ */ __name((a, b) => `pair:${[a, b].sort().join(":")}`, "pairKey");
var pub = /* @__PURE__ */ __name((d) => ({ device_id: d.device_id, name: d.name, kind: d.kind, pubkey: d.pubkey }), "pub");
var Account = class extends DurableObject {
  static {
    __name(this, "Account");
  }
  get store() {
    return this.ctx.storage;
  }
  async devices() {
    const m = await this.store.list({ prefix: "dev:" });
    return new Map([...m.values()].map((d) => [d.device_id, d]));
  }
  send(deviceId, msg) {
    const socks = this.ctx.getWebSockets(deviceId);
    for (const ws of socks) ws.send(JSON.stringify(msg));
    return socks.length > 0;
  }
  async scheduleExpiry() {
    const devs = [...(await this.devices()).values()];
    if (devs.length === 0) return;
    const oldest = Math.min(...devs.map((d) => d.last_seen));
    await this.store.setAlarm(Date.now() + Math.max(0, oldest + UNSEEN_MS - now()));
  }
  // Called by the Worker after a verified sign-in.
  async register(pubkey, name, kind) {
    const devs = [...(await this.devices()).values()];
    const same = devs.find((d) => d.pubkey === pubkey);
    if (same) {
      await this.store.put(`dev:${same.device_id}`, { ...same, name, last_seen: now() });
      return { device_id: same.device_id };
    }
    if (devs.filter((d) => d.kind === kind).length >= MAX_PER_KIND)
      return { status: 409, error: "device_limit", message: `This account already has ${MAX_PER_KIND} ${kind}s; remove one first.` };
    const device_id = hex(randomBytes(16));
    await this.store.put(`dev:${device_id}`, { device_id, name, kind, pubkey, last_seen: now(), last_ts: 0 });
    if (await this.store.getAlarm() === null) await this.scheduleExpiry();
    return { device_id };
  }
  async authenticate(req, body) {
    const id = req.headers.get("X-Plexar-Device");
    const ts = Number(req.headers.get("X-Plexar-Timestamp"));
    const sig = req.headers.get("X-Plexar-Signature");
    if (!isHexId(id, 32) || !Number.isSafeInteger(ts) || !sig) return null;
    const dev = await this.store.get(`dev:${id}`);
    if (!dev || ts <= dev.last_ts || Math.abs(now() - ts) > SIG_WINDOW_MS) return null;
    const msg = `plexar-v1
${req.method}
${new URL(req.url).pathname}
${ts}
${hex(await sha256(body))}`;
    if (!await ed25519Verify(dev.pubkey, sig, msg)) return null;
    const seen = { ...dev, last_ts: ts, last_seen: now() };
    await this.store.put(`dev:${id}`, seen);
    return seen;
  }
  async fetch(req) {
    const body = await req.arrayBuffer();
    const me = await this.authenticate(req, body);
    if (!me) return fail(401, "unauthorized", "Missing, invalid, stale or replayed device signature.");
    const path = new URL(req.url).pathname;
    const parts = path.split("/");
    if (req.method === "GET" && path === "/v1/devices") {
      const devices = [...(await this.devices()).values()].map(({ device_id, name, kind, last_seen }) => ({ device_id, name, kind, last_seen }));
      return Response.json({ devices });
    }
    if (req.method === "DELETE" && parts.length === 4 && parts[2] === "devices") {
      if (!await this.store.get(`dev:${parts[3]}`)) return fail(404, "device_not_found", "No such device on your account.");
      await this.removeDevice(parts[3]);
      return Response.json({ ok: true });
    }
    if (req.method === "DELETE" && parts.length === 4 && parts[2] === "pairs") {
      const key = pairKey(me.device_id, parts[3]);
      if (!await this.store.get(key)) return fail(404, "device_not_found", "No such paired device.");
      await this.store.delete(key);
      this.send(me.device_id, { type: "pair_removed", peer_device_id: parts[3] });
      this.send(parts[3], { type: "pair_removed", peer_device_id: me.device_id });
      return Response.json({ ok: true });
    }
    if (req.method === "POST" && path === "/v1/connect") {
      let json = null;
      try {
        json = JSON.parse(new TextDecoder().decode(body));
      } catch {
      }
      const to = json?.to_device_id;
      if (!isHexId(to, 32)) return fail(400, "bad_request", "to_device_id must be a device id.");
      if (to === me.device_id) return fail(400, "self_connect", "A device cannot connect to itself.");
      const target = await this.store.get(`dev:${to}`);
      if (!target) return fail(404, "device_not_found", "No such device on your account.");
      if (await this.store.get(pairKey(me.device_id, to))) return fail(409, "already_paired", "These devices are already paired.");
      const r = { request_id: hex(randomBytes(16)), from: me.device_id, to, expires_at: now() + REQUEST_TTL_MS };
      await this.store.put(`req:${r.request_id}`, r);
      this.send(to, { type: "connect_request", request_id: r.request_id, from: pub(me), expires_at: r.expires_at });
      return Response.json({ request_id: r.request_id, expires_in: REQUEST_TTL_MS / 1e3 }, { status: 201 });
    }
    if (req.method === "GET" && path === "/v1/socket") {
      if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") return fail(400, "bad_request", "Expected a WebSocket upgrade.");
      for (const old of this.ctx.getWebSockets(me.device_id)) old.close(4e3, "replaced by a newer socket");
      const [client, server] = Object.values(new WebSocketPair());
      this.ctx.acceptWebSocket(server, [me.device_id]);
      const online = [...new Set(this.ctx.getWebSockets().flatMap((w) => this.ctx.getTags(w)))];
      server.send(JSON.stringify({ type: "hello", device_id: me.device_id, online }));
      for (const r of (await this.store.list({ prefix: "req:" })).values()) {
        if (r.to !== me.device_id || r.expires_at < now()) continue;
        const from = await this.store.get(`dev:${r.from}`);
        if (from) server.send(JSON.stringify({ type: "connect_request", request_id: r.request_id, from: pub(from), expires_at: r.expires_at }));
      }
      this.broadcast(me.device_id, { type: "presence", device_id: me.device_id, online: true });
      return new Response(null, { status: 101, webSocket: client });
    }
    return fail(404, "not_found", "Unknown route.");
  }
  broadcast(except, msg) {
    const s = JSON.stringify(msg);
    for (const ws of this.ctx.getWebSockets()) if (!this.ctx.getTags(ws).includes(except)) ws.send(s);
  }
  async removeDevice(id) {
    for (const ws of this.ctx.getWebSockets(id)) ws.close(4001, "device removed");
    const keys = [...(await this.store.list({ prefix: "pair:" })).keys()].filter((k) => k.split(":").includes(id));
    for (const k of keys) {
      const peer = k.split(":").slice(1).find((x) => x !== id);
      this.send(peer, { type: "pair_removed", peer_device_id: id });
    }
    const reqs = [...(await this.store.list({ prefix: "req:" })).entries()].filter(([, r]) => r.from === id || r.to === id);
    await this.store.delete([`dev:${id}`, ...keys, ...reqs.map(([k]) => k)]);
    if ((await this.devices()).size === 0) {
      for (const ws of this.ctx.getWebSockets()) ws.close(4001, "account deleted");
      await this.store.deleteAlarm();
      await this.store.deleteAll();
    }
  }
  async alarm() {
    const t = now();
    const online = new Set(this.ctx.getWebSockets().flatMap((w) => this.ctx.getTags(w)));
    for (const d of (await this.devices()).values()) {
      if (online.has(d.device_id)) await this.store.put(`dev:${d.device_id}`, { ...d, last_seen: t });
      else if (t - d.last_seen > UNSEEN_MS) await this.removeDevice(d.device_id);
    }
    const stale = [...(await this.store.list({ prefix: "req:" })).entries()].filter(([, r]) => r.expires_at < t);
    if (stale.length) await this.store.delete(stale.map(([k]) => k));
    await this.scheduleExpiry();
  }
  async webSocketMessage(ws, msg) {
    const me = this.ctx.getTags(ws)[0];
    const err = /* @__PURE__ */ __name((error, message, extra = {}) => ws.send(JSON.stringify({ type: "error", error, message, ...extra })), "err");
    if (typeof msg !== "string") return this.relay(me, new Uint8Array(msg), err);
    let m = null;
    try {
      m = JSON.parse(msg);
    } catch {
    }
    if (!m || m.type !== "accept" && m.type !== "reject" || typeof m.request_id !== "string")
      return err("bad_request", "Expected {type: accept|reject, request_id}.");
    const key = `req:${m.request_id}`;
    const r = await this.store.get(key);
    if (!r || r.to !== me) return err("request_not_found", "No such pending request for you.", { request_id: m.request_id });
    await this.store.delete(key);
    if (r.expires_at < now()) return err("request_expired", "The request expired.", { request_id: r.request_id });
    const [from, to] = [await this.store.get(`dev:${r.from}`), await this.store.get(`dev:${r.to}`)];
    if (!from || !to) return err("device_not_found", "The requesting device is gone.", { request_id: r.request_id });
    if (m.type === "accept") {
      await this.store.put(pairKey(r.from, r.to), true);
      this.send(r.from, { type: "connect_result", request_id: r.request_id, result: "accepted", peer: pub(to) });
      this.send(r.to, { type: "connect_result", request_id: r.request_id, result: "accepted", peer: pub(from) });
    } else {
      this.send(r.from, { type: "connect_result", request_id: r.request_id, result: "rejected", peer: pub(to) });
    }
  }
  // Opaque relay (D12): payload is copied, never parsed, stored or logged.
  async relay(me, frame, err) {
    if (frame.length < 16) return err("bad_request", "Binary frames start with a 16-byte destination device id.");
    const to = hex(frame.subarray(0, 16));
    const peers = await this.store.get(pairKey(me, to)) ? this.ctx.getWebSockets(to) : [];
    if (peers.length === 0) return err("not_paired", "Destination is not an accepted, online peer.", { to });
    const payload = frame.length - 16;
    const cap = Number(this.env.TRAFFIC_CAP_BYTES ?? 1024 ** 3);
    const hour = Math.floor(now() / HOUR);
    const traffic = await this.store.get("traffic") ?? {};
    for (const h of Object.keys(traffic)) if (Number(h) <= hour - 24) delete traffic[h];
    const used = Object.values(traffic).reduce((a, b) => a + b, 0);
    if (used + payload > cap) return err("traffic_cap", "This account reached its relay limit for the last 24 hours.", { to });
    traffic[hour] = (traffic[hour] ?? 0) + payload;
    await this.store.put("traffic", traffic);
    const out = new Uint8Array(frame.length);
    out.set(Uint8Array.from(me.match(/../g).map((b) => parseInt(b, 16))), 0);
    out.set(frame.subarray(16), 16);
    for (const ws of peers) ws.send(out);
  }
  async webSocketClose(ws, code, reason) {
    const me = this.ctx.getTags(ws)[0];
    try {
      ws.close(code === 1005 ? 1e3 : code, reason);
    } catch {
    }
    if (this.ctx.getWebSockets(me).filter((w) => w !== ws).length === 0) this.broadcast(me, { type: "presence", device_id: me, online: false });
  }
};
function accountStub(env, accountId) {
  return env.ACCOUNT.get(env.ACCOUNT.idFromName(accountId));
}
__name(accountStub, "accountStub");

// src/login.ts
import { DurableObject as DurableObject2 } from "cloudflare:workers";
var unknown = { status: 404, error: "login_unknown", message: "No such login attempt." };
var expired = { status: 410, error: "login_expired", message: "This login attempt expired; start again." };
var Login = class extends DurableObject2 {
  static {
    __name(this, "Login");
  }
  async live() {
    const rec = await this.ctx.storage.get("login");
    if (!rec) return unknown;
    if (now() - rec.created > LOGIN_TTL_MS) return expired;
    return rec;
  }
  async create(pubkey, name, kind) {
    await this.ctx.storage.put("login", { pubkey, name, kind, created: now() });
    await this.ctx.storage.setAlarm(Date.now() + LOGIN_TTL_MS + 6e4);
  }
  // Browser hit /auth/google/start: mint state, nonce and PKCE verifier.
  async begin(pollId) {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (rec.used) return { status: 409, error: "login_used", message: "This login was already completed." };
    rec.state = `${pollId}.${b64u(randomBytes(24))}`;
    rec.nonce = b64u(randomBytes(24));
    rec.verifier = b64u(randomBytes(32));
    await this.ctx.storage.put("login", rec);
    return { state: rec.state, nonce: rec.nonce, verifier: rec.verifier };
  }
  // Callback: state must match; burns the attempt so the callback completes once.
  async claim(state) {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (!rec.state || rec.state !== state) return { status: 400, error: "bad_state", message: "OAuth state does not match." };
    if (rec.used) return { status: 409, error: "login_used", message: "This login was already completed." };
    rec.used = true;
    await this.ctx.storage.put("login", rec);
    return { nonce: rec.nonce, verifier: rec.verifier, pubkey: rec.pubkey, name: rec.name, kind: rec.kind };
  }
  async finish(result) {
    const rec = await this.ctx.storage.get("login");
    if (rec) await this.ctx.storage.put("login", { ...rec, result });
  }
  async poll(pollId, ts, sig) {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (Math.abs(now() - ts) > SIG_WINDOW_MS || !await ed25519Verify(rec.pubkey, sig, `plexar-poll-v1
${pollId}
${ts}`))
      return { status: 401, error: "unauthorized", message: "Poll must be signed by the device key that started the login." };
    if (!rec.result) return { body: { status: "pending" } };
    await this.wipe();
    return { body: "error" in rec.result ? { status: "failed", ...rec.result } : { status: "done", ...rec.result } };
  }
  async wipe() {
    await this.ctx.storage.deleteAlarm();
    await this.ctx.storage.deleteAll();
  }
  async alarm() {
    await this.wipe();
  }
};

// src/index.ts
var SERVICE = "plexar-studio-remote";
var COOKIE = "plexar_login";
var POLL_ID = /^[A-Za-z0-9_-]{43}$/;
var refuse = /* @__PURE__ */ __name((r) => fail(r.status, r.error, r.message), "refuse");
var isRefusal = /* @__PURE__ */ __name((r) => "error" in r && "status" in r && typeof r.status === "number", "isRefusal");
var login = /* @__PURE__ */ __name((env, pollId) => env.LOGIN.get(env.LOGIN.idFromName(pollId)), "login");
async function signinStart(req, env) {
  const b = await readJson(req);
  const pk = typeof b?.device_pubkey === "string" ? fromB64u(b.device_pubkey) : null;
  const name = b?.device_name;
  const kind = b?.kind;
  if (!pk || pk.length !== 32 || typeof name !== "string" || !name.trim() || name.length > 64 || kind !== "computer" && kind !== "phone")
    return fail(400, "bad_request", "Need device_pubkey (32-byte Ed25519, base64url), device_name (1..64) and kind computer|phone.");
  const poll_id = b64u(crypto.getRandomValues(new Uint8Array(32)));
  await login(env, poll_id).create(b.device_pubkey, name.trim(), kind);
  const login_url = `${new URL(req.url).origin}/auth/google/start?poll=${poll_id}`;
  return Response.json({ login_url, poll_id, expires_in: LOGIN_TTL_MS / 1e3 });
}
__name(signinStart, "signinStart");
async function googleStart(req, env) {
  const url = new URL(req.url);
  const poll = url.searchParams.get("poll") ?? "";
  if (!POLL_ID.test(poll)) return fail(400, "bad_request", "Missing poll id.");
  const r = await login(env, poll).begin(poll);
  if (isRefusal(r)) return refuse(r);
  const to = new URL(env.GOOGLE_AUTH_URL);
  to.search = new URLSearchParams({
    client_id: env.GOOGLE_CLIENT_ID,
    redirect_uri: `${url.origin}/auth/google/callback`,
    response_type: "code",
    scope: "openid",
    state: r.state,
    nonce: r.nonce,
    code_challenge: b64u(await sha256(r.verifier)),
    code_challenge_method: "S256"
  }).toString();
  return new Response(null, {
    status: 302,
    headers: { Location: to.toString(), "Set-Cookie": `${COOKIE}=${r.state}; Path=/auth; HttpOnly; Secure; SameSite=Lax; Max-Age=${LOGIN_TTL_MS / 1e3}` }
  });
}
__name(googleStart, "googleStart");
function jsonPart(s) {
  const b = fromB64u(s);
  try {
    return b ? JSON.parse(new TextDecoder().decode(b)) : null;
  } catch {
    return null;
  }
}
__name(jsonPart, "jsonPart");
async function verifyIdToken(env, token, nonce) {
  const [h, p, s] = token.split(".");
  const head = jsonPart(h ?? "");
  const claims = jsonPart(p ?? "");
  const sig = fromB64u(s ?? "");
  if (!head || !claims || !sig || head.alg !== "RS256") return null;
  const jwks = await (await fetch(env.GOOGLE_JWKS_URL)).json();
  const jwk = jwks.keys?.find((k) => k.kid === head.kid);
  if (!jwk) return null;
  try {
    const key = await crypto.subtle.importKey("jwk", jwk, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"]);
    if (!await crypto.subtle.verify("RSASSA-PKCS1-v1_5", key, sig, new TextEncoder().encode(`${h}.${p}`))) return null;
  } catch {
    return null;
  }
  const aud = Array.isArray(claims.aud) ? claims.aud : [claims.aud];
  const ok = claims.iss === env.GOOGLE_ISSUER && aud.includes(env.GOOGLE_CLIENT_ID) && typeof claims.exp === "number" && claims.exp * 1e3 > now() && claims.nonce === nonce && typeof claims.sub === "string" && claims.sub.length > 0;
  return ok ? claims.sub : null;
}
__name(verifyIdToken, "verifyIdToken");
async function googleCallback(req, env) {
  const url = new URL(req.url);
  const state = url.searchParams.get("state") ?? "";
  const code = url.searchParams.get("code") ?? "";
  const cookie = (req.headers.get("Cookie") ?? "").split(/;\s*/).find((c2) => c2.startsWith(`${COOKIE}=`))?.slice(COOKIE.length + 1);
  const poll = state.split(".")[0];
  if (!state || !POLL_ID.test(poll) || cookie !== state) return fail(400, "bad_state", "OAuth state is missing or does not match this browser.");
  if (!code) return fail(400, "bad_request", "Missing code.");
  const lg = login(env, poll);
  const c = await lg.claim(state);
  if (isRefusal(c)) return refuse(c);
  const finish = /* @__PURE__ */ __name(async (r) => (await lg.finish({ error: r.error, message: r.message }), refuse(r)), "finish");
  const tok = await fetch(env.GOOGLE_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code,
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      redirect_uri: `${url.origin}/auth/google/callback`,
      code_verifier: c.verifier
    })
  });
  const idToken = tok.ok ? (await tok.json()).id_token : void 0;
  if (typeof idToken !== "string") return finish({ status: 502, error: "provider_error", message: "Could not exchange the sign-in code." });
  const sub = await verifyIdToken(env, idToken, c.nonce);
  if (!sub) return finish({ status: 401, error: "bad_id_token", message: "The provider's identity token did not verify." });
  const account_id = hex(await sha256(`google:${sub}`));
  const reg = await accountStub(env, account_id).register(c.pubkey, c.name, c.kind);
  if (isRefusal(reg)) return finish(reg);
  await lg.finish({ account_id, device_id: reg.device_id });
  return new Response("<!doctype html><title>Signed in</title><p>Signed in. You can close this window and return to Plexar Studio.</p>", {
    headers: { "Content-Type": "text/html; charset=utf-8", "Set-Cookie": `${COOKIE}=; Path=/auth; Max-Age=0` }
  });
}
__name(googleCallback, "googleCallback");
async function signinPoll(req, env) {
  const b = await readJson(req);
  if (typeof b?.poll_id !== "string" || !POLL_ID.test(b.poll_id) || !Number.isSafeInteger(b.ts) || typeof b.sig !== "string")
    return fail(400, "bad_request", "Need poll_id, ts and sig.");
  const r = await login(env, b.poll_id).poll(b.poll_id, b.ts, b.sig);
  return "body" in r ? Response.json(r.body) : refuse(r);
}
__name(signinPoll, "signinPoll");
function signed(req, env) {
  const acct = req.headers.get("X-Plexar-Account");
  if (!isHexId(acct, 64)) return fail(401, "unauthorized", "Missing X-Plexar-Account.");
  return accountStub(env, acct).fetch(req);
}
__name(signed, "signed");
var routes = {
  "GET /health": /* @__PURE__ */ __name(() => Response.json({ ok: true, service: SERVICE }), "GET /health"),
  "POST /v1/signin/start": signinStart,
  "POST /v1/signin/poll": signinPoll,
  "GET /auth/google/start": googleStart,
  "GET /auth/google/callback": googleCallback,
  "GET /v1/devices": signed,
  "POST /v1/connect": signed,
  "GET /v1/socket": signed
};
var src_default = {
  fetch(req, env) {
    const path = new URL(req.url).pathname;
    const handler = routes[`${req.method} ${path}`] ?? (req.method === "DELETE" && /^\/v1\/(devices|pairs)\/[0-9a-f]{32}$/.test(path) ? signed : void 0);
    return handler ? handler(req, env) : Response.json({ error: "not_found" }, { status: 404 });
  }
};

// node_modules/wrangler/templates/middleware/middleware-ensure-req-body-drained.ts
var drainBody = /* @__PURE__ */ __name(async (request, env, _ctx, middlewareCtx) => {
  try {
    return await middlewareCtx.next(request, env);
  } finally {
    try {
      if (request.body !== null && !request.bodyUsed) {
        const reader = request.body.getReader();
        while (!(await reader.read()).done) {
        }
      }
    } catch (e) {
      console.error("Failed to drain the unused request body.", e);
    }
  }
}, "drainBody");
var middleware_ensure_req_body_drained_default = drainBody;

// node_modules/wrangler/templates/middleware/middleware-miniflare3-json-error.ts
function reduceError(e) {
  return {
    name: e?.name,
    message: e?.message ?? String(e),
    stack: e?.stack,
    cause: e?.cause === void 0 ? void 0 : reduceError(e.cause)
  };
}
__name(reduceError, "reduceError");
var jsonError = /* @__PURE__ */ __name(async (request, env, _ctx, middlewareCtx) => {
  try {
    return await middlewareCtx.next(request, env);
  } catch (e) {
    const error = reduceError(e);
    const body = JSON.stringify(error);
    const headers = {
      "Content-Type": "application/json",
      "MF-Experimental-Error-Stack": "true"
    };
    const encoded = encodeURIComponent(body);
    if (encoded.length <= 8192) {
      headers["MF-Experimental-Error-Stack-Payload"] = encoded;
    }
    return new Response(body, { status: 500, headers });
  }
}, "jsonError");
var middleware_miniflare3_json_error_default = jsonError;

// .wrangler/tmp/bundle-c3yEgR/middleware-insertion-facade.js
var __INTERNAL_WRANGLER_MIDDLEWARE__ = [
  middleware_ensure_req_body_drained_default,
  middleware_miniflare3_json_error_default
];
var middleware_insertion_facade_default = src_default;

// node_modules/wrangler/templates/middleware/common.ts
var __facade_middleware__ = [];
function __facade_register__(...args) {
  __facade_middleware__.push(...args.flat());
}
__name(__facade_register__, "__facade_register__");
function __facade_invokeChain__(request, env, ctx, dispatch, middlewareChain) {
  const [head, ...tail] = middlewareChain;
  const middlewareCtx = {
    dispatch,
    next(newRequest, newEnv) {
      return __facade_invokeChain__(newRequest, newEnv, ctx, dispatch, tail);
    }
  };
  return head(request, env, ctx, middlewareCtx);
}
__name(__facade_invokeChain__, "__facade_invokeChain__");
function __facade_invoke__(request, env, ctx, dispatch, finalMiddleware) {
  return __facade_invokeChain__(request, env, ctx, dispatch, [
    ...__facade_middleware__,
    finalMiddleware
  ]);
}
__name(__facade_invoke__, "__facade_invoke__");

// .wrangler/tmp/bundle-c3yEgR/middleware-loader.entry.ts
var __Facade_ScheduledController__ = class ___Facade_ScheduledController__ {
  constructor(scheduledTime, cron, noRetry) {
    this.scheduledTime = scheduledTime;
    this.cron = cron;
    this.#noRetry = noRetry;
  }
  scheduledTime;
  cron;
  static {
    __name(this, "__Facade_ScheduledController__");
  }
  #noRetry;
  noRetry() {
    if (!(this instanceof ___Facade_ScheduledController__)) {
      throw new TypeError("Illegal invocation");
    }
    this.#noRetry();
  }
};
function wrapExportedHandler(worker) {
  if (__INTERNAL_WRANGLER_MIDDLEWARE__ === void 0 || __INTERNAL_WRANGLER_MIDDLEWARE__.length === 0) {
    return worker;
  }
  for (const middleware of __INTERNAL_WRANGLER_MIDDLEWARE__) {
    __facade_register__(middleware);
  }
  const fetchDispatcher = /* @__PURE__ */ __name(function(request, env, ctx) {
    if (worker.fetch === void 0) {
      throw new Error("Handler does not export a fetch() function.");
    }
    return worker.fetch(request, env, ctx);
  }, "fetchDispatcher");
  return {
    ...worker,
    fetch(request, env, ctx) {
      const dispatcher = /* @__PURE__ */ __name(function(type, init) {
        if (type === "scheduled" && worker.scheduled !== void 0) {
          const controller = new __Facade_ScheduledController__(
            Date.now(),
            init.cron ?? "",
            () => {
            }
          );
          return worker.scheduled(controller, env, ctx);
        }
      }, "dispatcher");
      return __facade_invoke__(request, env, ctx, dispatcher, fetchDispatcher);
    }
  };
}
__name(wrapExportedHandler, "wrapExportedHandler");
function wrapWorkerEntrypoint(klass) {
  if (__INTERNAL_WRANGLER_MIDDLEWARE__ === void 0 || __INTERNAL_WRANGLER_MIDDLEWARE__.length === 0) {
    return klass;
  }
  for (const middleware of __INTERNAL_WRANGLER_MIDDLEWARE__) {
    __facade_register__(middleware);
  }
  return class extends klass {
    #fetchDispatcher = /* @__PURE__ */ __name((request, env, ctx) => {
      this.env = env;
      this.ctx = ctx;
      if (super.fetch === void 0) {
        throw new Error("Entrypoint class does not define a fetch() function.");
      }
      return super.fetch(request);
    }, "#fetchDispatcher");
    #dispatcher = /* @__PURE__ */ __name((type, init) => {
      if (type === "scheduled" && super.scheduled !== void 0) {
        const controller = new __Facade_ScheduledController__(
          Date.now(),
          init.cron ?? "",
          () => {
          }
        );
        return super.scheduled(controller);
      }
    }, "#dispatcher");
    fetch(request) {
      return __facade_invoke__(
        request,
        this.env,
        this.ctx,
        this.#dispatcher,
        this.#fetchDispatcher
      );
    }
  };
}
__name(wrapWorkerEntrypoint, "wrapWorkerEntrypoint");
var WRAPPED_ENTRY;
if (typeof middleware_insertion_facade_default === "object") {
  WRAPPED_ENTRY = wrapExportedHandler(middleware_insertion_facade_default);
} else if (typeof middleware_insertion_facade_default === "function") {
  WRAPPED_ENTRY = wrapWorkerEntrypoint(middleware_insertion_facade_default);
}
var middleware_loader_entry_default = WRAPPED_ENTRY;
export {
  Account,
  Login,
  __INTERNAL_WRANGLER_MIDDLEWARE__,
  middleware_loader_entry_default as default
};
//# sourceMappingURL=index.js.map
