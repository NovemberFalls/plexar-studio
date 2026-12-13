import { SELF } from "cloudflare:test";
import { vi } from "vitest";
import { b64u, hex, now, sha256 } from "../src/util";

const enc = new TextEncoder();
export const ORIGIN = "https://svc.test";

// ---- fake OIDC issuer ----
const rsa = (await crypto.subtle.generateKey(
  { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
  true,
  ["sign", "verify"],
)) as CryptoKeyPair;
const jwk = { ...((await crypto.subtle.exportKey("jwk", rsa.publicKey)) as JsonWebKey), kid: "k1", alg: "RS256", use: "sig" };

export async function idToken(claims: Record<string, unknown>, key: CryptoKey = rsa.privateKey): Promise<string> {
  const h = b64u(enc.encode(JSON.stringify({ alg: "RS256", kid: "k1", typ: "JWT" })));
  const p = b64u(enc.encode(JSON.stringify(claims)));
  const s = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", key, enc.encode(`${h}.${p}`));
  return `${h}.${p}.${b64u(s)}`;
}

// What the fake token endpoint answers next.
export const issuer = { nextIdToken: "" };
// Fake GitHub: code -> access token -> user id. tokenFails makes the code exchange answer an OAuth error.
export const github = { id: 1 as number, tokenFails: false, lastTokenBody: "", revoked: [] as string[], down: false };
const realFetch = globalThis.fetch;
vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
  const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
  if (url === "https://issuer.test/jwks") return Response.json({ keys: [jwk] });
  if (url === "https://issuer.test/token") return Response.json({ id_token: issuer.nextIdToken });
  if (github.down && url.startsWith("https://github.test/")) throw new TypeError("network down");
  if (url === "https://github.test/applications/gh-client/token" && init?.method === "DELETE") {
    github.revoked.push(JSON.parse(String(init.body)).access_token);
    return new Response(null, { status: 204 });
  }
  if (url === "https://github.test/login/oauth/access_token") {
    github.lastTokenBody = String(init?.body ?? "");
    return Response.json(github.tokenFails ? { error: "bad_verification_code" } : { access_token: `gho_${github.id}` });
  }
  if (url === "https://github.test/user") {
    const auth = new Headers(init?.headers).get("Authorization");
    return auth?.startsWith("Bearer gho_") ? Response.json({ id: Number(auth.slice(11)), login: "octo" }) : new Response("", { status: 401 });
  }
  return realFetch(input, init);
});

export const claimsFor = (sub: string, nonce: string) => ({
  iss: "https://issuer.test",
  aud: "test-client",
  sub,
  nonce,
  exp: Math.floor(now() / 1000) + 300,
});

// ---- devices ----
export interface Dev {
  keys: CryptoKeyPair;
  pubkey: string;
  account_id: string;
  device_id: string;
  lastTs: number;
}

export async function newKeys(): Promise<{ keys: CryptoKeyPair; pubkey: string }> {
  const keys = (await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"])) as CryptoKeyPair;
  return { keys, pubkey: b64u((await crypto.subtle.exportKey("raw", keys.publicKey)) as ArrayBuffer) };
}

export const sign = async (k: CryptoKey, msg: string) => b64u(await crypto.subtle.sign("Ed25519", k, enc.encode(msg)));

// Each call a different client IP, so the per-IP sign-in limit only trips where a test means it to.
export const ip = () => `10.${(Math.random() * 255) | 0}.${(Math.random() * 255) | 0}.${(Math.random() * 255) | 0}`;
export const post = (path: string, body: unknown, headers: Record<string, string> = {}) =>
  SELF.fetch(ORIGIN + path, { method: "POST", body: JSON.stringify(body), headers: { "Content-Type": "application/json", "CF-Connecting-IP": ip(), ...headers } });

export async function poll(pollId: string, key: CryptoKey) {
  const ts = now();
  return post("/v1/signin/poll", { poll_id: pollId, ts, sig: await sign(key, `plexar-poll-v1\n${pollId}\n${ts}`) });
}

// start -> /auth/google/start; returns what the browser holds before the provider redirect back.
export async function beginLogin(kind = "computer", name = "box", provider?: string) {
  const { keys, pubkey } = await newKeys();
  const start = (await (await post("/v1/signin/start", { device_pubkey: pubkey, device_name: name, kind, provider })).json()) as {
    login_url: string;
    poll_id: string;
  };
  const redirect = await SELF.fetch(start.login_url, { redirect: "manual", headers: { "CF-Connecting-IP": ip() } });
  const loc = new URL(redirect.headers.get("Location")!);
  const cookie = redirect.headers.get("Set-Cookie")!.split(";")[0];
  return { keys, pubkey, poll_id: start.poll_id, state: loc.searchParams.get("state")!, nonce: loc.searchParams.get("nonce")!, cookie, loc };
}

export const callback = (state: string, cookie?: string, code = "c0de", provider = "google") =>
  SELF.fetch(`${ORIGIN}/auth/${provider}/callback?code=${code}&state=${encodeURIComponent(state)}`, {
    headers: { "CF-Connecting-IP": ip(), ...(cookie ? { Cookie: cookie } : {}) },
  });

// The Continue / Cancel form on the callback's confirmation page.
export const confirmLogin = (state: string, cookie?: string, action = "continue") =>
  SELF.fetch(`${ORIGIN}/auth/confirm`, {
    method: "POST",
    body: new URLSearchParams({ state, action }).toString(),
    headers: { "Content-Type": "application/x-www-form-urlencoded", "CF-Connecting-IP": ip(), ...(cookie ? { Cookie: cookie } : {}) },
  });

export async function signIn(sub: string, kind = "computer", name = "box"): Promise<Dev> {
  const l = await beginLogin(kind, name);
  issuer.nextIdToken = await idToken(claimsFor(sub, l.nonce));
  const cb = await callback(l.state, l.cookie);
  if (cb.status !== 200) throw new Error(`callback ${cb.status} ${await cb.text()}`);
  const ok = await confirmLogin(l.state, l.cookie);
  if (ok.status !== 200) throw new Error(`confirm ${ok.status} ${await ok.text()}`);
  const r = (await (await poll(l.poll_id, l.keys.privateKey)).json()) as { account_id: string; device_id: string };
  return { keys: l.keys, pubkey: l.pubkey, account_id: r.account_id, device_id: r.device_id, lastTs: 0 };
}

export async function signed(dev: Dev, method: string, path: string, body?: unknown, extra: Record<string, string> = {}) {
  const raw = body === undefined ? "" : JSON.stringify(body);
  const ts = Math.max(now(), dev.lastTs + 1);
  dev.lastTs = ts;
  const sig = await sign(dev.keys.privateKey, `plexar-v1\n${dev.account_id}\n${dev.device_id}\n${method}\n${path}\n${ts}\n${hex(await sha256(raw))}`);
  return SELF.fetch(ORIGIN + path, {
    method,
    body: body === undefined ? undefined : raw,
    headers: { "X-Plexar-Account": dev.account_id, "X-Plexar-Device": dev.device_id, "X-Plexar-Timestamp": String(ts), "X-Plexar-Signature": sig, ...extra },
  });
}

// ---- sockets ----
export interface Sock {
  ws: WebSocket;
  next(pred?: (m: any) => boolean): Promise<any>; // next JSON message (matching pred)
  nextBinary(): Promise<Uint8Array>;
  idle(ms?: number): Promise<any[]>; // whatever arrives within ms
}

export async function open(dev: Dev): Promise<Sock> {
  const res = await signed(dev, "GET", "/v1/socket", undefined, { Upgrade: "websocket" });
  if (res.status !== 101) throw new Error(`socket ${res.status} ${await res.text()}`);
  const ws = res.webSocket!;
  const queue: any[] = [];
  let wake: (() => void) | null = null;
  ws.addEventListener("message", async (e) => {
    const d = e.data as string | ArrayBuffer | Blob;
    queue.push(typeof d === "string" ? JSON.parse(d) : new Uint8Array(d instanceof Blob ? await d.arrayBuffer() : d));
    wake?.();
  });
  ws.accept();
  const take = async (match: (m: any) => boolean) => {
    for (let i = 0; i < 200; i++) {
      const idx = queue.findIndex(match);
      if (idx >= 0) return queue.splice(idx, 1)[0];
      await new Promise<void>((r) => ((wake = r), setTimeout(r, 10)));
    }
    throw new Error("timed out waiting for a socket message");
  };
  return {
    ws,
    next: (pred = () => true) => take((m) => !(m instanceof Uint8Array) && pred(m)),
    nextBinary: () => take((m) => m instanceof Uint8Array),
    idle: async (ms = 100) => {
      await new Promise((r) => setTimeout(r, ms));
      return queue.splice(0);
    },
  };
}

export const idBytes = (id: string) => Uint8Array.from(id.match(/../g)!.map((b) => parseInt(b, 16)));
export function frame(to: string, payload: Uint8Array): Uint8Array {
  const f = new Uint8Array(16 + payload.length);
  f.set(idBytes(to));
  f.set(payload, 16);
  return f;
}
