import { afterEach, describe, expect, it } from "vitest";
import { now, setClock } from "../src/util";
import { beginLogin, callback, claimsFor, confirmLogin, idToken, issuer, newKeys, poll, signIn } from "./helpers";

afterEach(() => setClock(() => Date.now()));

describe("signin", () => {
  it("completes: start -> provider -> callback -> poll gives account and device", async () => {
    const d = await signIn("alice");
    expect(d.account_id).toMatch(/^[0-9a-f]{64}$/);
    expect(d.device_id).toMatch(/^[0-9a-f]{32}$/);
  });

  it("redirects to the provider with state, nonce and S256 PKCE", async () => {
    const l = await beginLogin();
    expect(l.loc.origin + l.loc.pathname).toBe("https://issuer.test/auth");
    expect(l.loc.searchParams.get("code_challenge_method")).toBe("S256");
    expect(l.state.startsWith(l.poll_id + ".")).toBe(true);
    expect(l.nonce.length).toBeGreaterThan(20);
  });

  it("refuses a missing state", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    const r = await callback("", l.cookie);
    expect(r.status).toBe(400);
    expect(((await r.json()) as any).error).toBe("bad_state");
  });

  it("refuses a wrong state, and a state without the matching browser cookie", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    const wrong = `${l.poll_id}.forged`;
    expect(((await (await callback(wrong, `plexar_login=${wrong}`)).json()) as any).error).toBe("bad_state");
    expect(((await (await callback(l.state)).json()) as any).error).toBe("bad_state");
  });

  it("refuses a nonce mismatch", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", "other-nonce"));
    const r = await callback(l.state, l.cookie);
    expect(r.status).toBe(401);
    expect(((await r.json()) as any).error).toBe("bad_id_token");
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("failed");
  });

  it("refuses an id_token signed by another key", async () => {
    const l = await beginLogin();
    const other = (await crypto.subtle.generateKey(
      { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
      true,
      ["sign", "verify"],
    )) as CryptoKeyPair;
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce), other.privateKey);
    const r = await callback(l.state, l.cookie);
    expect(((await r.json()) as any).error).toBe("bad_id_token");
  });

  it("refuses wrong aud / iss / expired id_token", async () => {
    for (const bad of [{ aud: "someone-else" }, { iss: "https://evil.test" }, { exp: Math.floor(now() / 1000) - 10 }]) {
      const l = await beginLogin();
      issuer.nextIdToken = await idToken({ ...claimsFor("s", l.nonce), ...bad });
      expect(((await (await callback(l.state, l.cookie)).json()) as any).error).toBe("bad_id_token");
    }
  });

  it("refuses an expired login", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    const t = Date.now() + 11 * 60 * 1000;
    setClock(() => t);
    const r = await callback(l.state, l.cookie);
    expect(r.status).toBe(410);
    expect(((await r.json()) as any).error).toBe("login_expired");
    expect((await poll(l.poll_id, l.keys.privateKey)).status).toBe(410);
  });

  it("completes the callback once (reused code refused)", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    expect((await callback(l.state, l.cookie)).status).toBe(200);
    const again = await callback(l.state, l.cookie);
    expect(again.status).toBe(409);
    expect(((await again.json()) as any).error).toBe("login_used");
  });

  it("refuses a reused poll", async () => {
    const l = await beginLogin();
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("pending");
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    await callback(l.state, l.cookie);
    await confirmLogin(l.state, l.cookie);
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("done");
    const again = await poll(l.poll_id, l.keys.privateKey);
    expect(again.status).toBe(404);
    expect(((await again.json()) as any).error).toBe("login_unknown");
  });

  it("refuses a poll signed by another key", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("s", l.nonce));
    await callback(l.state, l.cookie);
    await confirmLogin(l.state, l.cookie);
    const r = await poll(l.poll_id, (await newKeys()).keys.privateKey);
    expect(r.status).toBe(401);
    expect(((await r.json()) as any).error).toBe("unauthorized");
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("done"); // still collectable by the real device
  });

  it("validates start input", async () => {
    const { post } = await import("./helpers");
    const r = await post("/v1/signin/start", { device_pubkey: "x", device_name: "a", kind: "tablet" });
    expect(r.status).toBe(400);
    expect(await r.json()).toMatchObject({ error: "bad_request" });
  });
});
