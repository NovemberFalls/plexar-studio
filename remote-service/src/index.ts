import { accountStub } from "./account";
import type { Kind, Login, Refusal } from "./login";
import { b64u, escapeHtml, fail, fromB64u, hmacHex, isHexId, LOGIN_TTL_MS, MAX_BODY, now, readBody, readJson, sha256 } from "./util";

export { Account } from "./account";
export { Login } from "./login";

export interface Env {
  ACCOUNT: DurableObjectNamespace<import("./account").Account>;
  LOGIN: DurableObjectNamespace<Login>;
  GOOGLE_CLIENT_ID: string;
  GOOGLE_CLIENT_SECRET: string;
  GOOGLE_AUTH_URL: string;
  GOOGLE_TOKEN_URL: string;
  GOOGLE_JWKS_URL: string;
  GOOGLE_ISSUER: string;
  GITHUB_CLIENT_ID: string;
  GITHUB_CLIENT_SECRET: string;
  GITHUB_AUTH_URL: string;
  GITHUB_TOKEN_URL: string;
  GITHUB_USER_URL: string;
  TRAFFIC_CAP_BYTES?: string;
  /** Secret key for account ids (finding 10): account_id = HMAC-SHA256(key, provider + ":" + id). */
  ACCOUNT_ID_KEY: string;
  /** Workers rate-limit binding: sign-in start and OAuth routes, per client IP (finding 8). */
  SIGNIN_LIMIT?: RateLimit;
}

const SERVICE = "plexar-studio-remote";
const COOKIE = "plexar_login";
const POLL_ID = /^[A-Za-z0-9_-]{43}$/;

type Handler = (req: Request, env: Env) => Response | Promise<Response>;

const refuse = (r: Refusal) => fail(r.status, r.error, r.message);
const isRefusal = <T extends object>(r: T | Refusal): r is Refusal => "error" in r && "status" in r && typeof (r as Refusal).status === "number";
const login = (env: Env, pollId: string) => env.LOGIN.get(env.LOGIN.idFromName(pollId));

async function signinStart(req: Request, env: Env): Promise<Response> {
  const b = await readJson(req);
  const pk = typeof b?.device_pubkey === "string" ? fromB64u(b.device_pubkey) : null;
  const name = b?.device_name;
  const kind = b?.kind;
  if (!pk || pk.length !== 32 || typeof name !== "string" || !name.trim() || name.length > 64 || (kind !== "computer" && kind !== "phone"))
    return fail(400, "bad_request", "Need device_pubkey (32-byte Ed25519, base64url), device_name (1..64) and kind computer|phone.");
  const provider = b?.provider ?? "google";
  if (provider !== "google" && provider !== "github") return fail(400, "bad_request", "provider must be google or github.");
  const poll_id = b64u(crypto.getRandomValues(new Uint8Array(32)));
  await login(env, poll_id).create(b!.device_pubkey as string, name.trim(), kind as Kind);
  const login_url = `${new URL(req.url).origin}/auth/${provider}/start?poll=${poll_id}`;
  return Response.json({ login_url, poll_id, expires_in: LOGIN_TTL_MS / 1000 });
}

type Provider = "google" | "github";

// Browser hit /auth/<provider>/start: same login attempt, state cookie and PKCE for both providers.
const startFor = (provider: Provider) => async (req: Request, env: Env): Promise<Response> => {
  const url = new URL(req.url);
  const poll = url.searchParams.get("poll") ?? "";
  if (!POLL_ID.test(poll)) return fail(400, "bad_request", "Missing poll id.");
  const r = await login(env, poll).begin(poll);
  if (isRefusal(r)) return refuse(r);
  const common = {
    redirect_uri: `${url.origin}/auth/${provider}/callback`,
    response_type: "code",
    state: r.state,
    code_challenge: b64u(await sha256(r.verifier)),
    code_challenge_method: "S256",
  };
  const to = new URL(provider === "google" ? env.GOOGLE_AUTH_URL : env.GITHUB_AUTH_URL);
  to.search = new URLSearchParams(
    provider === "google"
      ? { client_id: env.GOOGLE_CLIENT_ID, scope: "openid", nonce: r.nonce, ...common }
      : { client_id: env.GITHUB_CLIENT_ID, scope: "", ...common }, // no scopes: public profile only, no email
  ).toString();
  return new Response(null, {
    status: 302,
    headers: { Location: to.toString(), "Set-Cookie": `${COOKIE}=${r.state}; Path=/auth; HttpOnly; Secure; SameSite=Lax; Max-Age=${LOGIN_TTL_MS / 1000}` },
  });
};

function jsonPart(s: string): Record<string, unknown> | null {
  const b = fromB64u(s);
  try {
    return b ? JSON.parse(new TextDecoder().decode(b)) : null;
  } catch {
    return null;
  }
}

// Verifies an RS256 id_token against the provider JWKS; returns `sub` or null.
async function verifyIdToken(env: Env, token: string, nonce: string): Promise<string | null> {
  const [h, p, s] = token.split(".");
  const head = jsonPart(h ?? "");
  const claims = jsonPart(p ?? "");
  const sig = fromB64u(s ?? "");
  if (!head || !claims || !sig || head.alg !== "RS256") return null;
  const jwks = (await (await fetch(env.GOOGLE_JWKS_URL)).json()) as { keys?: (JsonWebKey & { kid?: string })[] };
  const jwk = jwks.keys?.find((k) => k.kid === head.kid);
  if (!jwk) return null;
  try {
    const key = await crypto.subtle.importKey("jwk", jwk, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"]);
    if (!(await crypto.subtle.verify("RSASSA-PKCS1-v1_5", key, sig, new TextEncoder().encode(`${h}.${p}`)))) return null;
  } catch {
    return null;
  }
  const aud = Array.isArray(claims.aud) ? claims.aud : [claims.aud];
  const ok =
    claims.iss === env.GOOGLE_ISSUER &&
    aud.includes(env.GOOGLE_CLIENT_ID) &&
    typeof claims.exp === "number" &&
    claims.exp * 1000 > now() &&
    claims.nonce === nonce &&
    typeof claims.sub === "string" &&
    claims.sub.length > 0;
  return ok ? (claims.sub as string) : null;
}

// Exchanges the code and returns the provider's stable user id, or a refusal.
async function googleIdentity(env: Env, origin: string, code: string, c: { verifier: string; nonce: string }): Promise<string | Refusal> {
  const tok = await fetch(env.GOOGLE_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code,
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      redirect_uri: `${origin}/auth/google/callback`,
      code_verifier: c.verifier,
    }),
  });
  const idToken = tok.ok ? ((await tok.json()) as { id_token?: unknown }).id_token : undefined;
  if (typeof idToken !== "string") return { status: 502, error: "provider_error", message: "Could not exchange the sign-in code." };
  const sub = await verifyIdToken(env, idToken, c.nonce);
  return sub ?? { status: 401, error: "bad_id_token", message: "The provider's identity token did not verify." };
}

// GitHub is plain OAuth: token endpoint (with PKCE), then the user endpoint; only the numeric id is kept.
async function githubIdentity(env: Env, origin: string, code: string, c: { verifier: string }): Promise<string | Refusal> {
  const failed: Refusal = { status: 502, error: "provider_error", message: "Could not exchange the sign-in code." };
  const tok = await fetch(env.GITHUB_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded", Accept: "application/json" },
    body: new URLSearchParams({
      code,
      client_id: env.GITHUB_CLIENT_ID,
      client_secret: env.GITHUB_CLIENT_SECRET,
      redirect_uri: `${origin}/auth/github/callback`,
      code_verifier: c.verifier,
    }),
  });
  const access = tok.ok ? ((await tok.json().catch(() => ({}))) as { access_token?: unknown }).access_token : undefined;
  if (typeof access !== "string" || !access) return failed;
  const user = await fetch(env.GITHUB_USER_URL, {
    headers: { Authorization: `Bearer ${access}`, Accept: "application/vnd.github+json", "User-Agent": SERVICE },
  });
  const id = user.ok ? ((await user.json().catch(() => ({}))) as { id?: unknown }).id : undefined;
  // Finding 13: the token was only needed for the id; revoke it now (best effort).
  await fetch(new URL(`/applications/${env.GITHUB_CLIENT_ID}/token`, env.GITHUB_USER_URL), {
    method: "DELETE",
    headers: {
      Authorization: `Basic ${btoa(`${env.GITHUB_CLIENT_ID}:${env.GITHUB_CLIENT_SECRET}`)}`,
      Accept: "application/vnd.github+json",
      "Content-Type": "application/json",
      "User-Agent": SERVICE,
    },
    body: JSON.stringify({ access_token: access }),
  }).catch(() => {});
  return Number.isSafeInteger(id) && (id as number) > 0 ? String(id) : failed;
}

const cookieOf = (req: Request) => (req.headers.get("Cookie") ?? "").split(/;\s*/).find((c) => c.startsWith(`${COOKIE}=`))?.slice(COOKIE.length + 1);
const providerError: Refusal = { status: 502, error: "provider_error", message: "Could not reach the sign-in provider." };

const callbackFor = (provider: Provider) => async (req: Request, env: Env): Promise<Response> => {
  const url = new URL(req.url);
  const state = url.searchParams.get("state") ?? "";
  const code = url.searchParams.get("code") ?? "";
  const cookie = cookieOf(req);
  const poll = state.split(".")[0];
  if (!state || !POLL_ID.test(poll) || cookie !== state) return fail(400, "bad_state", "OAuth state is missing or does not match this browser.");
  if (!code) return fail(400, "bad_request", "Missing code.");
  const lg = login(env, poll);
  const c = await lg.claim(state);
  if (isRefusal(c)) return refuse(c);

  const finish = async (r: Refusal) => (await lg.finish({ error: r.error, message: r.message }), refuse(r));
  let who: string | Refusal;
  try {
    who = await (provider === "google" ? googleIdentity : githubIdentity)(env, url.origin, code, c);
  } catch {
    who = providerError; // network failure talking to the provider (finding 13)
  }
  if (typeof who !== "string") return finish(who);
  if (!env.ACCOUNT_ID_KEY) return finish({ status: 500, error: "server_error", message: "The service is not configured." });

  // D20: only a keyed hash of the provider id is kept; D31: providers never merge.
  await lg.identify(state, await hmacHex(env.ACCOUNT_ID_KEY, `${provider}:${who}`));
  // Finding 3: nothing is registered until the person confirms this device here.
  const what = `${escapeHtml(c.name)} (${c.kind})`;
  return page(
    "Add this device?",
    `<p>Add <strong>${what}</strong> to your account?</p>
<p>Only continue if you just pressed Sign in in Plexar Studio on this computer.</p>
<form method="post" action="/auth/confirm"><input type="hidden" name="state" value="${escapeHtml(state)}">
<button type="submit" name="action" value="continue">Continue</button> <button type="submit" name="action" value="cancel">Cancel</button></form>`,
  );
};

const page = (title: string, body: string, headers: Record<string, string> = {}) =>
  new Response(`<!doctype html><meta charset="utf-8"><title>${title}</title>${body}`, {
    headers: { "Content-Type": "text/html; charset=utf-8", "Content-Security-Policy": "default-src 'none'; form-action 'self'; frame-ancestors 'none'", "X-Frame-Options": "DENY", ...headers },
  });

// POST from the confirmation page: same state + browser cookie as the callback.
async function signinConfirm(req: Request, env: Env): Promise<Response> {
  const raw = await readBody(req);
  const form = new URLSearchParams(raw ? new TextDecoder().decode(raw) : "");
  const state = form.get("state") ?? "";
  const poll = state.split(".")[0];
  if (!state || !POLL_ID.test(poll) || cookieOf(req) !== state) return fail(400, "bad_state", "OAuth state is missing or does not match this browser.");
  const lg = login(env, poll);
  const clear = { "Set-Cookie": `${COOKIE}=; Path=/auth; Max-Age=0` };
  if (form.get("action") !== "continue") {
    await lg.cancel(state);
    return page("Cancelled", "<p>Cancelled. Nothing was added to your account.</p>", clear);
  }
  const c = await lg.confirm(state);
  if (isRefusal(c)) return refuse(c);
  const reg = await accountStub(env, c.account_id).register(c.pubkey, c.name, c.kind);
  if (isRefusal(reg)) return (await lg.finish({ error: reg.error, message: reg.message }), refuse(reg));
  await lg.finish({ account_id: c.account_id, device_id: reg.device_id });
  return page("Signed in", "<p>Signed in. You can close this window and return to Plexar Studio.</p>", clear);
}

async function signinPoll(req: Request, env: Env): Promise<Response> {
  const b = await readJson(req);
  if (typeof b?.poll_id !== "string" || !POLL_ID.test(b.poll_id) || !Number.isSafeInteger(b.ts) || typeof b.sig !== "string")
    return fail(400, "bad_request", "Need poll_id, ts and sig.");
  const r = await login(env, b.poll_id).poll(b.poll_id, b.ts as number, b.sig);
  return "body" in r ? Response.json(r.body) : refuse(r);
}

// Signed device routes are answered by the account's Durable Object, which holds the public keys.
function signed(req: Request, env: Env): Promise<Response> | Response {
  const h = (n: string) => req.headers.get(n);
  const acct = h("X-Plexar-Account");
  // Shape-check every auth header before waking a Durable Object (finding 8).
  if (!isHexId(acct, 64) || !isHexId(h("X-Plexar-Device"), 32) || !/^\d{1,16}$/.test(h("X-Plexar-Timestamp") ?? "") || !/^[A-Za-z0-9_-]{86}$/.test(h("X-Plexar-Signature") ?? ""))
    return fail(401, "unauthorized", "Missing or malformed signature headers.");
  return accountStub(env, acct).fetch(req);
}

// "METHOD /path" -> handler.
const routes: Record<string, Handler> = {
  "GET /health": () => Response.json({ ok: true, service: SERVICE }),
  "POST /v1/signin/start": signinStart,
  "POST /v1/signin/poll": signinPoll,
  "GET /auth/google/start": startFor("google"),
  "GET /auth/google/callback": callbackFor("google"),
  "GET /auth/github/start": startFor("github"),
  "GET /auth/github/callback": callbackFor("github"),
  "POST /auth/confirm": signinConfirm,
  "GET /v1/devices": signed,
  "POST /v1/connect": signed,
  "GET /v1/socket": signed,
};

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const path = new URL(req.url).pathname;
    if (Number(req.headers.get("Content-Length") ?? 0) > MAX_BODY) return fail(413, "too_large", `Bodies are at most ${MAX_BODY} bytes.`);
    // Finding 8: per-IP limit on everything that creates a login attempt or talks to a provider.
    if (env.SIGNIN_LIMIT && (path === "/v1/signin/start" || path.startsWith("/auth/"))) {
      const ip = req.headers.get("CF-Connecting-IP") ?? "unknown";
      if (!(await env.SIGNIN_LIMIT.limit({ key: ip })).success) return fail(429, "rate_limited", "Too many sign-in attempts; wait a minute.");
    }
    const handler = routes[`${req.method} ${path}`] ?? (req.method === "DELETE" && /^\/v1\/(devices|pairs)\/[0-9a-f]{32}$/.test(path) ? signed : undefined);
    return handler ? handler(req, env) : Response.json({ error: "not_found" }, { status: 404 }) // body fixed by test/health.test.ts;
  },
};
