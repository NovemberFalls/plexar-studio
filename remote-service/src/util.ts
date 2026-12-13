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

export async function readJson(req: Request): Promise<Record<string, unknown> | null> {
  try {
    const v = await req.json();
    return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

export const isHexId = (s: unknown, len: number): s is string => typeof s === "string" && s.length === len && /^[0-9a-f]+$/.test(s);
