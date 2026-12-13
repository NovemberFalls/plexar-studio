import { env, runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, describe, expect, it } from "vitest";
import { setClock } from "../src/util";
import { beginLogin, callback, claimsFor, confirmLogin, idToken, issuer, poll, signed, signIn } from "./helpers";

afterEach(() => setClock(() => Date.now()));
const stub = (account: string) => env.ACCOUNT.get(env.ACCOUNT.idFromName(account));

describe("registry", () => {
  it("lists the account's devices with only name, kind, last_seen", async () => {
    const a = await signIn("reg-list", "computer", "desk");
    await signIn("reg-list", "phone", "pixel");
    const r = (await (await signed(a, "GET", "/v1/devices")).json()) as any;
    expect(r.devices).toHaveLength(2);
    expect(Object.keys(r.devices[0]).sort()).toEqual(["device_id", "kind", "last_seen", "name"]);
  });

  it("refuses unsigned, wrongly signed and replayed calls", async () => {
    const a = await signIn("reg-auth");
    const { SELF } = await import("cloudflare:test");
    expect((await SELF.fetch("https://svc.test/v1/devices")).status).toBe(401);
    const t = Date.now() + 1000;
    setClock(() => t);
    const ok = await signed(a, "GET", "/v1/devices");
    expect(ok.status).toBe(200);
    a.lastTs -= 1; // same timestamp again = replay
    expect((await signed(a, "GET", "/v1/devices")).status).toBe(401);
    const b = await signIn("reg-auth-other");
    expect((await signed({ ...a, keys: b.keys }, "GET", "/v1/devices")).status).toBe(401);
  });

  it("refuses the 11th computer with 409 at sign-in completion; phones count separately", async () => {
    for (let i = 0; i < 10; i++) await signIn("reg-limit", "computer", `c${i}`);
    await signIn("reg-limit", "phone", "p");
    const l = await beginLogin("computer", "c11");
    issuer.nextIdToken = await idToken(claimsFor("reg-limit", l.nonce));
    expect((await callback(l.state, l.cookie)).status).toBe(200);
    const r = await confirmLogin(l.state, l.cookie);
    expect(r.status).toBe(409);
    expect(((await r.json()) as any).error).toBe("device_limit");
    expect(await (await poll(l.poll_id, l.keys.privateKey)).json()).toMatchObject({ status: "failed", error: "device_limit" });
  });

  it("removes devices unseen for 30 days (clock + alarm)", async () => {
    const a = await signIn("reg-expiry", "computer", "old");
    const b0 = Date.now();
    setClock(() => b0 + 20 * 86400e3);
    const b = await signIn("reg-expiry", "phone", "new");
    setClock(() => b0 + 31 * 86400e3);
    expect(await runDurableObjectAlarm(stub(a.account_id))).toBe(true);
    const r = (await (await signed(b, "GET", "/v1/devices")).json()) as any;
    expect(r.devices.map((d: any) => d.device_id)).toEqual([b.device_id]);
  });

  it("deleting the last device leaves the account storage empty", async () => {
    const a = await signIn("reg-delete", "computer");
    const b = await signIn("reg-delete", "phone");
    expect((await signed(a, "DELETE", `/v1/devices/${b.device_id}`)).status).toBe(200);
    expect(await runInDurableObject(stub(a.account_id), async (_o, s) => (await s.storage.list()).size)).toBeGreaterThan(0);
    expect((await signed(a, "DELETE", `/v1/devices/${a.device_id}`)).status).toBe(200);
    const left = await runInDurableObject(stub(a.account_id), async (_o, s) => [(await s.storage.list()).size, await s.storage.getAlarm()]);
    expect(left).toEqual([0, null]);
  });

  it("expiry of the last device also empties the account", async () => {
    const a = await signIn("reg-expire-all");
    const t = Date.now() + 31 * 86400e3;
    setClock(() => t);
    await runDurableObjectAlarm(stub(a.account_id));
    expect(await runInDurableObject(stub(a.account_id), async (_o, s) => (await s.storage.list()).size)).toBe(0);
  });

  it("cannot delete another account's device", async () => {
    const a = await signIn("reg-own");
    const x = await signIn("reg-other");
    const r = await signed(a, "DELETE", `/v1/devices/${x.device_id}`);
    expect(r.status).toBe(404);
    expect(((await r.json()) as any).error).toBe("device_not_found");
  });
});
