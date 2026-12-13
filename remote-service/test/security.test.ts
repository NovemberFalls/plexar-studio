// One test (at least) per security-review finding on the service side.
import { env, runInDurableObject, SELF } from "cloudflare:test";
import { afterEach, describe, expect, it } from "vitest";
import { hmacHex, hex, now, setClock, sha256 } from "../src/util";
import { beginLogin, callback, claimsFor, confirmLogin, idToken, ip, issuer, ORIGIN, poll, post, sign, signed, signIn } from "./helpers";

afterEach(() => setClock(() => Date.now()));

describe("finding 3: the callback asks before registering", () => {
  it("shows the device and registers nothing until Continue", async () => {
    const l = await beginLogin("computer", "<b>Mum's</b> phone");
    issuer.nextIdToken = await idToken(claimsFor("f3", l.nonce));
    const page = await callback(l.state, l.cookie);
    expect(page.status).toBe(200);
    const html = await page.text();
    expect(html).toContain("Add <strong>&#60;b&#62;Mum&#39;s&#60;/b&#62; phone (computer)</strong> to your account?");
    expect(html).toContain("Only continue if you just pressed Sign in in Plexar Studio on this computer.");
    expect(page.headers.get("X-Frame-Options")).toBe("DENY");
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("pending");
    // Continue needs this browser's cookie
    expect(((await (await confirmLogin(l.state)).json()) as any).error).toBe("bad_state");
    expect((await confirmLogin(l.state, l.cookie)).status).toBe(200);
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any).status).toBe("done");
  });

  it("Cancel deletes the login attempt", async () => {
    const l = await beginLogin();
    issuer.nextIdToken = await idToken(claimsFor("f3c", l.nonce));
    await callback(l.state, l.cookie);
    expect((await confirmLogin(l.state, l.cookie, "cancel")).status).toBe(200);
    expect((await poll(l.poll_id, l.keys.privateKey)).status).toBe(404);
    expect((await confirmLogin(l.state, l.cookie)).status).not.toBe(200);
  });
});

describe("finding 8: limits before work", () => {
  it("refuses a large body before reading it", async () => {
    const a = await signIn("f8");
    const r = await signed(a, "POST", "/v1/connect", { to_device_id: "x".repeat(5000) });
    expect(r.status).toBe(413);
    expect((await post("/v1/signin/start", { pad: "x".repeat(5000) })).status).toBe(413);
  });

  it("refuses malformed auth headers without waking the account", async () => {
    const r = await SELF.fetch(ORIGIN + "/v1/devices", { headers: { "X-Plexar-Account": "a".repeat(64), "X-Plexar-Device": "nope" } });
    expect(r.status).toBe(401);
  });

  it("rate-limits sign-in starts per IP (Workers rate-limit binding, 20/min)", async () => {
    const { newKeys } = await import("./helpers");
    const pk = (await newKeys()).pubkey;
    const codes: number[] = [];
    const burstIp = ip();
    for (let i = 0; i < 22; i++)
      codes.push((await post("/v1/signin/start", { device_pubkey: pk, device_name: "a", kind: "computer" }, { "CF-Connecting-IP": burstIp })).status);
    expect(codes.slice(0, 20).every((c) => c === 200)).toBe(true);
    expect(codes[21]).toBe(429);
    // another IP is unaffected
    expect((await post("/v1/signin/start", { device_pubkey: pk, device_name: "a", kind: "computer" }, { "CF-Connecting-IP": ip() })).status).toBe(200);
  });
});

describe("finding 9: the signature names the account and the device", () => {
  it("a request signed for one account does not run in another", async () => {
    // Same key registered in two accounts (as a #3-style sign-in could arrange).
    const x = await signIn("f9-x");
    const l = await beginLogin();
    // re-register x's key in account y
    const { keys, pubkey } = x;
    const start = (await (await post("/v1/signin/start", { device_pubkey: pubkey, device_name: "v", kind: "computer" })).json()) as any;
    const red = await SELF.fetch(start.login_url, { redirect: "manual" });
    const loc = new URL(red.headers.get("Location")!);
    const cookie = red.headers.get("Set-Cookie")!.split(";")[0];
    issuer.nextIdToken = await idToken(claimsFor("f9-y", loc.searchParams.get("nonce")!));
    await callback(loc.searchParams.get("state")!, cookie);
    await confirmLogin(loc.searchParams.get("state")!, cookie);
    const y = (await (await poll(start.poll_id, keys.privateKey)).json()) as any;
    void l;
    // sign for x, send with y's headers
    const ts = now();
    const sig = await sign(keys.privateKey, `plexar-v1\n${x.account_id}\n${x.device_id}\nGET\n/v1/devices\n${ts}\n${hex(await sha256(""))}`);
    const r = await SELF.fetch(ORIGIN + "/v1/devices", {
      headers: { "X-Plexar-Account": y.account_id, "X-Plexar-Device": y.device_id, "X-Plexar-Timestamp": String(ts), "X-Plexar-Signature": sig },
    });
    expect(r.status).toBe(401);
  });
});

describe("finding 10: account ids are keyed", () => {
  it("account_id = HMAC(ACCOUNT_ID_KEY, provider:id), not a plain hash", async () => {
    const d = await signIn("f10");
    expect(d.account_id).toBe(await hmacHex("test-account-id-key", "google:f10"));
    expect(d.account_id).not.toBe(hex(await sha256("google:f10")));
  });
});

describe("finding 11: connect requests are capped and cleaned", () => {
  it("at most 5 live requests per device; expired ones are deleted", async () => {
    const devs = [await signIn("f11")];
    for (let i = 0; i < 6; i++) devs.push(await signIn("f11"));
    const [a, ...others] = devs;
    const st: number[] = [];
    for (const o of others) st.push((await signed(a, "POST", "/v1/connect", { to_device_id: o.device_id })).status);
    expect(st).toEqual([201, 201, 201, 201, 201, 429]);
    const t = Date.now() + 3 * 60 * 1000;
    setClock(() => t);
    expect((await signed(a, "POST", "/v1/connect", { to_device_id: others[5].device_id })).status).toBe(201);
    const left = await runInDurableObject(env.ACCOUNT.get(env.ACCOUNT.idFromName(a.account_id)), async (_o, s) => (await s.storage.list({ prefix: "req:" })).size);
    expect(left).toBe(1);
  });
});
