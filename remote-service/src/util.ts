// Shared helpers. Nothing here logs; callers never log bodies, keys, tokens or frames (D12).

// Injectable clock: tests replace it with setClock.
let clock = () => Date.now();
export const now = () => clock();
export function setClock(f: () => number): void {
  clock = f;
}

export const LOGIN_TTL_MS = 10 * 60 * 1000;
export const SIG_WINDOW_MS = 60 * 1000;

export function fail(status: number, error: string, message: string): Response {
  return Response.json({ error, message }, { status });
}

export function b64u(bytes: ArrayBuffer | Uint8Array): string {
  const u = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  let s = "";
  for (const b of u) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function fromB64u(s: string): Uint8Array<ArrayBuffer> | null {
  if (!/^[A-Za-z0-9_-]*$/.test(s)) return null;
  try {
    const bin = atob(s.replace(/-/g, "+").replace(/_/g, "/"));
    return Uint8Array.from(bin, (c) => c.charCodeAt(0));
  } catch {
    return null;
  }
}

export const hex = (bytes: ArrayBuffer | Uint8Array) =>
  [...(bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes))].map((b) => b.toString(16).padStart(2, "0")).join("");

export const randomBytes = (n: number) => crypto.getRandomValues(new Uint8Array(n));

export async function sha256(data: string | ArrayBuffer | Uint8Array<ArrayBuffer>): Promise<ArrayBuffer> {
  return crypto.subtle.digest("SHA-256", typeof data === "string" ? new TextEncoder().encode(data) : data);
}

export async function ed25519Verify(pubkeyB64u: string, sigB64u: string, message: string): Promise<boolean> {
  const pub = fromB64u(pubkeyB64u);
  const sig = fromB64u(sigB64u);
  if (!pub || pub.length !== 32 || !sig || sig.length !== 64) return false;
  try {
    const key = await crypto.subtle.importKey("raw", pub, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify("Ed25519", key, sig, new TextEncoder().encode(message));
  } catch {
    return false;
  }
}

// Finding 8: no body is read past this many bytes, whatever Content-Length claims.
export const MAX_BODY = 4096;

// The body, or null when it is larger than `max` (stops reading at the limit).
export async function readBody(req: Request, max = MAX_BODY): Promise<Uint8Array<ArrayBuffer> | null> {
  if (Number(req.headers.get("Content-Length") ?? 0) > max) return null;
  if (!req.body) return new Uint8Array(0);
  const reader = req.body.getReader();
  const parts: Uint8Array[] = [];
  let n = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    n += value.length;
    if (n > max) {
      await reader.cancel().catch(() => {});
      return null;
    }
    parts.push(value);
  }
  const out = new Uint8Array(n);
  let at = 0;
  for (const p of parts) (out.set(p, at), (at += p.length));
  return out;
}

export async function hmacHex(key: string, msg: string): Promise<string> {
  const k = await crypto.subtle.importKey("raw", new TextEncoder().encode(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return hex(await crypto.subtle.sign("HMAC", k, new TextEncoder().encode(msg)));
}

export const escapeHtml = (s: string) => s.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);

export async function readJson(req: Request): Promise<Record<string, unknown> | null> {
  try {
    const b = await readBody(req);
    if (!b) return null;
    const v = JSON.parse(new TextDecoder().decode(b));
    return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

export const isHexId = (s: unknown, len: number): s is string => typeof s === "string" && s.length === len && /^[0-9a-f]+$/.test(s);
