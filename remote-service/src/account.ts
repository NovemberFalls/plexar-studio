import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";
import type { Kind, Refusal } from "./login";
import { ed25519Verify, fail, hex, isHexId, now, randomBytes, readBody, sha256, SIG_WINDOW_MS } from "./util";

// One Durable Object per account (SQLite-backed). Holds only what PLAN 5 / D20 allow:
// device names, kinds, public keys, last seen; pending requests; accepted pairs; byte counters.
interface Device {
  device_id: string;
  name: string;
  kind: Kind;
  pubkey: string;
  last_seen: number;
  last_ts: number; // replay guard: signed timestamps must strictly increase
}
interface ConnectRequest {
  request_id: string;
  from: string;
  to: string;
  expires_at: number;
}

export const MAX_PER_KIND = 10;
export const UNSEEN_MS = 30 * 24 * 3600 * 1000;
export const REQUEST_TTL_MS = 2 * 60 * 1000;
export const MAX_PENDING = 5; // live connect requests one device may have out (finding 11)
const HOUR = 3600 * 1000;

const pairKey = (a: string, b: string) => `pair:${[a, b].sort().join(":")}`;
const pub = (d: Device) => ({ device_id: d.device_id, name: d.name, kind: d.kind, pubkey: d.pubkey });

export class Account extends DurableObject<Env> {
  private get store() {
    return this.ctx.storage;
  }

  private async devices(): Promise<Map<string, Device>> {
    const m = await this.store.list<Device>({ prefix: "dev:" });
    return new Map([...m.values()].map((d) => [d.device_id, d]));
  }

  private send(deviceId: string, msg: unknown): boolean {
    const socks = this.ctx.getWebSockets(deviceId);
    for (const ws of socks) ws.send(JSON.stringify(msg));
    return socks.length > 0;
  }

  private async scheduleExpiry(): Promise<void> {
    const devs = [...(await this.devices()).values()];
    if (devs.length === 0) return;
    const oldest = Math.min(...devs.map((d) => d.last_seen));
    // Alarms run on real time; the comparison inside alarm() uses the injectable clock.
    await this.store.setAlarm(Date.now() + Math.max(0, oldest + UNSEEN_MS - now()));
  }

  // Called by the Worker after a verified sign-in.
  async register(pubkey: string, name: string, kind: Kind): Promise<{ device_id: string } | Refusal> {
    const devs = [...(await this.devices()).values()];
    const same = devs.find((d) => d.pubkey === pubkey);
    if (same) {
      await this.store.put(`dev:${same.device_id}`, { ...same, name, last_seen: now() });
      return { device_id: same.device_id };
    }
    if (devs.filter((d) => d.kind === kind).length >= MAX_PER_KIND)
      return { status: 409, error: "device_limit", message: `This account already has ${MAX_PER_KIND} ${kind}s; remove one first.` };
    const device_id = hex(randomBytes(16));
    await this.store.put(`dev:${device_id}`, { device_id, name, kind, pubkey, last_seen: now(), last_ts: 0 } satisfies Device);
    if ((await this.store.getAlarm()) === null) await this.scheduleExpiry();
    return { device_id };
  }

  private async authenticate(req: Request, body: Uint8Array<ArrayBuffer>): Promise<Device | null> {
    const acct = req.headers.get("X-Plexar-Account");
    const id = req.headers.get("X-Plexar-Device");
    const ts = Number(req.headers.get("X-Plexar-Timestamp"));
    const sig = req.headers.get("X-Plexar-Signature");
    if (!isHexId(acct, 64) || !isHexId(id, 32) || !Number.isSafeInteger(ts) || !sig) return null;
    const msg = `plexar-v1\n${acct}\n${id}\n${req.method}\n${new URL(req.url).pathname}\n${ts}\n${hex(await sha256(body))}`;
    // Finding 7: check, verify and record the timestamp with no other request in between.
    return this.ctx.blockConcurrencyWhile(async () => {
      const dev = await this.store.get<Device>(`dev:${id}`);
      if (!dev || ts <= dev.last_ts || Math.abs(now() - ts) > SIG_WINDOW_MS) return null;
      if (!(await ed25519Verify(dev.pubkey, sig, msg))) return null;
      const seen = { ...dev, last_ts: ts, last_seen: now() };
      await this.store.put(`dev:${id}`, seen);
      return seen;
    });
  }

  // Live connect requests; expired ones are deleted on the way (finding 11).
  private async liveRequests(): Promise<ConnectRequest[]> {
    const all = [...(await this.store.list<ConnectRequest>({ prefix: "req:" })).entries()];
    const t = now();
    const dead = all.filter(([, r]) => r.expires_at < t).map(([k]) => k);
    if (dead.length) await this.store.delete(dead);
    return all.filter(([, r]) => r.expires_at >= t).map(([, r]) => r);
  }

  async fetch(req: Request): Promise<Response> {
    const body = await readBody(req);
    if (!body) return fail(413, "too_large", "Request body too large.");
    const me = await this.authenticate(req, body);
    if (!me) return fail(401, "unauthorized", "Missing, invalid, stale or replayed device signature.");
    const path = new URL(req.url).pathname;
    const parts = path.split("/"); // ["", "v1", ...]

    if (req.method === "GET" && path === "/v1/devices") {
      const devices = [...(await this.devices()).values()].map(({ device_id, name, kind, last_seen }) => ({ device_id, name, kind, last_seen }));
      return Response.json({ devices });
    }
    if (req.method === "DELETE" && parts.length === 4 && parts[2] === "devices") {
      if (!(await this.store.get(`dev:${parts[3]}`))) return fail(404, "device_not_found", "No such device on your account.");
      await this.removeDevice(parts[3]);
      return Response.json({ ok: true });
    }
    if (req.method === "DELETE" && parts.length === 4 && parts[2] === "pairs") {
      const key = pairKey(me.device_id, parts[3]);
      if (!(await this.store.get(key))) return fail(404, "device_not_found", "No such paired device.");
      await this.store.delete(key);
      this.send(me.device_id, { type: "pair_removed", peer_device_id: parts[3] });
      this.send(parts[3], { type: "pair_removed", peer_device_id: me.device_id });
      return Response.json({ ok: true });
    }
    if (req.method === "POST" && path === "/v1/connect") {
      let json: Record<string, unknown> | null = null;
      try {
        json = JSON.parse(new TextDecoder().decode(body));
      } catch {}
      const to = json?.to_device_id;
      if (!isHexId(to, 32)) return fail(400, "bad_request", "to_device_id must be a device id.");
      if (to === me.device_id) return fail(400, "self_connect", "A device cannot connect to itself.");
      const target = await this.store.get<Device>(`dev:${to}`);
      if (!target) return fail(404, "device_not_found", "No such device on your account.");
      if (await this.store.get(pairKey(me.device_id, to))) return fail(409, "already_paired", "These devices are already paired.");
      if ((await this.liveRequests()).filter((r) => r.from === me.device_id).length >= MAX_PENDING)
        return fail(429, "too_many_requests", `At most ${MAX_PENDING} connect requests may wait at once.`);
      const r: ConnectRequest = { request_id: hex(randomBytes(16)), from: me.device_id, to, expires_at: now() + REQUEST_TTL_MS };
      await this.store.put(`req:${r.request_id}`, r);
      this.send(to, { type: "connect_request", request_id: r.request_id, from: pub(me), expires_at: r.expires_at });
      return Response.json({ request_id: r.request_id, expires_in: REQUEST_TTL_MS / 1000 }, { status: 201 });
    }
    if (req.method === "GET" && path === "/v1/socket") {
      if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") return fail(400, "bad_request", "Expected a WebSocket upgrade.");
      for (const old of this.ctx.getWebSockets(me.device_id)) old.close(4000, "replaced by a newer socket");
      const [client, server] = Object.values(new WebSocketPair());
      this.ctx.acceptWebSocket(server, [me.device_id]);
      const online = [...new Set(this.ctx.getWebSockets().flatMap((w) => this.ctx.getTags(w)))];
      server.send(JSON.stringify({ type: "hello", device_id: me.device_id, online }));
      for (const r of await this.liveRequests()) {
        if (r.to !== me.device_id) continue;
        const from = await this.store.get<Device>(`dev:${r.from}`);
        if (from) server.send(JSON.stringify({ type: "connect_request", request_id: r.request_id, from: pub(from), expires_at: r.expires_at }));
      }
      this.broadcast(me.device_id, { type: "presence", device_id: me.device_id, online: true });
      return new Response(null, { status: 101, webSocket: client });
    }
    return fail(404, "not_found", "Unknown route.");
  }

  private broadcast(except: string, msg: unknown) {
    const s = JSON.stringify(msg);
    for (const ws of this.ctx.getWebSockets()) if (!this.ctx.getTags(ws).includes(except)) ws.send(s);
  }

  private async removeDevice(id: string): Promise<void> {
    for (const ws of this.ctx.getWebSockets(id)) ws.close(4001, "device removed");
    const keys = [...(await this.store.list({ prefix: "pair:" })).keys()].filter((k) => k.split(":").includes(id));
    for (const k of keys) {
      const peer = k.split(":").slice(1).find((x) => x !== id)!;
      this.send(peer, { type: "pair_removed", peer_device_id: id });
    }
    const reqs = [...(await this.store.list<ConnectRequest>({ prefix: "req:" })).entries()].filter(([, r]) => r.from === id || r.to === id);
    await this.store.delete([`dev:${id}`, ...keys, ...reqs.map(([k]) => k)]);
    if ((await this.devices()).size === 0) {
      // D11: the last device takes the whole account with it.
      for (const ws of this.ctx.getWebSockets()) ws.close(4001, "account deleted");
      await this.store.deleteAlarm();
      await this.store.deleteAll();
    }
  }

  async alarm(): Promise<void> {
    const t = now();
    const online = new Set(this.ctx.getWebSockets().flatMap((w) => this.ctx.getTags(w)));
    for (const d of (await this.devices()).values()) {
      if (online.has(d.device_id)) await this.store.put(`dev:${d.device_id}`, { ...d, last_seen: t });
      else if (t - d.last_seen > UNSEEN_MS) await this.removeDevice(d.device_id);
    }
    const stale = [...(await this.store.list<ConnectRequest>({ prefix: "req:" })).entries()].filter(([, r]) => r.expires_at < t);
    if (stale.length) await this.store.delete(stale.map(([k]) => k));
    await this.scheduleExpiry();
  }

  async webSocketMessage(ws: WebSocket, msg: string | ArrayBuffer): Promise<void> {
    const me = this.ctx.getTags(ws)[0];
    const err = (error: string, message: string, extra: object = {}) => ws.send(JSON.stringify({ type: "error", error, message, ...extra }));
    if (typeof msg !== "string") return this.relay(me, new Uint8Array(msg), err);

    let m: Record<string, unknown> | null = null;
    try {
      m = JSON.parse(msg);
    } catch {}
    if (!m || (m.type !== "accept" && m.type !== "reject") || typeof m.request_id !== "string")
      return err("bad_request", "Expected {type: accept|reject, request_id}.");
    const key = `req:${m.request_id}`;
    const r = await this.store.get<ConnectRequest>(key);
    if (!r || r.to !== me) return err("request_not_found", "No such pending request for you.", { request_id: m.request_id });
    await this.store.delete(key);
    if (r.expires_at < now()) return err("request_expired", "The request expired.", { request_id: r.request_id });
    const [from, to] = [await this.store.get<Device>(`dev:${r.from}`), await this.store.get<Device>(`dev:${r.to}`)];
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
  private async relay(me: string, frame: Uint8Array, err: (e: string, m: string, x?: object) => void): Promise<void> {
    if (frame.length < 16) return err("bad_request", "Binary frames start with a 16-byte destination device id.");
    const to = hex(frame.subarray(0, 16));
    const peers = (await this.store.get(pairKey(me, to))) ? this.ctx.getWebSockets(to) : [];
    if (peers.length === 0) return err("not_paired", "Destination is not an accepted, online peer.", { to });

    const payload = frame.length - 16;
    const cap = Number(this.env.TRAFFIC_CAP_BYTES ?? 1024 ** 3);
    const hour = Math.floor(now() / HOUR);
    const traffic = (await this.store.get<Record<string, number>>("traffic")) ?? {};
    for (const h of Object.keys(traffic)) if (Number(h) <= hour - 24) delete traffic[h];
    const used = Object.values(traffic).reduce((a, b) => a + b, 0);
    if (used + payload > cap) return err("traffic_cap", "This account reached its relay limit for the last 24 hours.", { to });
    traffic[hour] = (traffic[hour] ?? 0) + payload;
    await this.store.put("traffic", traffic); // shortcut: one write per frame; batch in memory if write cost shows up

    const out = new Uint8Array(frame.length);
    out.set(Uint8Array.from(me.match(/../g)!.map((b) => parseInt(b, 16))), 0);
    out.set(frame.subarray(16), 16);
    for (const ws of peers) ws.send(out);
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    const me = this.ctx.getTags(ws)[0];
    try {
      ws.close(code === 1005 ? 1000 : code, reason);
    } catch {}
    if (this.ctx.getWebSockets(me).filter((w) => w !== ws).length === 0) this.broadcast(me, { type: "presence", device_id: me, online: false });
  }
}

export function accountStub(env: Env, accountId: string) {
  return env.ACCOUNT.get(env.ACCOUNT.idFromName(accountId));
}
