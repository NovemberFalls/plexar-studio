import { afterEach, describe, expect, it } from "vitest";
import { beginLogin, callback, confirmLogin, github, poll, signIn } from "./helpers";

afterEach(() => Object.assign(github, { id: 1, tokenFails: false, down: false, revoked: [] }));

async function ghSignIn(id: number) {
  github.id = id;
  const l = await beginLogin("computer", "box", "github");
  const cb = await callback(l.state, l.cookie, "c0de", "github");
  expect(cb.status).toBe(200);
  expect((await confirmLogin(l.state, l.cookie)).status).toBe(200);
  return (await (await poll(l.poll_id, l.keys.privateKey)).json()) as { status: string; account_id: string; device_id: string };
}

describe("github sign-in", () => {
  it("completes: start -> GitHub (PKCE, no scopes) -> callback -> poll", async () => {
    const l = await beginLogin("computer", "box", "github");
    expect(l.loc.origin + l.loc.pathname).toBe("https://github.test/login/oauth/authorize");
    expect(l.loc.searchParams.get("client_id")).toBe("gh-client");
    expect(l.loc.searchParams.get("code_challenge_method")).toBe("S256");
    expect(l.loc.searchParams.get("scope")).toBe("");
    expect(l.loc.searchParams.get("redirect_uri")).toMatch(/\/auth\/github\/callback$/);
    github.id = 42;
    expect((await callback(l.state, l.cookie, "c0de", "github")).status).toBe(200);
    expect(new URLSearchParams(github.lastTokenBody).get("code_verifier")).toBeTruthy();
    expect((await confirmLogin(l.state, l.cookie)).status).toBe(200);
    const r = (await (await poll(l.poll_id, l.keys.privateKey)).json()) as any;
    expect(r.status).toBe("done");
    expect(r.account_id).toMatch(/^[0-9a-f]{64}$/);
  });

  it("refuses a wrong state", async () => {
    const l = await beginLogin("computer", "box", "github");
    const wrong = `${l.poll_id}.forged`;
    const r = await callback(wrong, `plexar_login=${wrong}`, "c0de", "github");
    expect(r.status).toBe(400);
    expect(((await r.json()) as any).error).toBe("bad_state");
  });

  it("reports a failed code exchange to the device", async () => {
    github.tokenFails = true;
    const l = await beginLogin("computer", "box", "github");
    const r = await callback(l.state, l.cookie, "c0de", "github");
    expect(r.status).toBe(502);
    expect(((await r.json()) as any).error).toBe("provider_error");
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any)).toMatchObject({ status: "failed", error: "provider_error" });
  });

  it("completes the callback once", async () => {
    const l = await beginLogin("computer", "box", "github");
    expect((await callback(l.state, l.cookie, "c0de", "github")).status).toBe(200);
    const again = await callback(l.state, l.cookie, "c0de", "github");
    expect(again.status).toBe(409);
    expect(((await again.json()) as any).error).toBe("login_used");
  });

  it("same GitHub id twice is the same account", async () => {
    const a = await ghSignIn(777);
    const b = await ghSignIn(777);
    expect(a.account_id).toBe(b.account_id);
    expect((await ghSignIn(778)).account_id).not.toBe(a.account_id);
  });

  it("Google sub 123 and GitHub id 123 are different accounts (D31)", async () => {
    const g = await signIn("123");
    const h = await ghSignIn(123);
    expect(g.account_id).not.toBe(h.account_id);
  });

  it("revokes the GitHub token after reading the id (finding 13)", async () => {
    await ghSignIn(4242);
    expect(github.revoked).toEqual(["gho_4242"]);
  });

  it("a provider network failure is provider_error, reported to the device (finding 13)", async () => {
    github.down = true;
    const l = await beginLogin("computer", "box", "github");
    const r = await callback(l.state, l.cookie, "c0de", "github");
    expect(r.status).toBe(502);
    expect(((await r.json()) as any).error).toBe("provider_error");
    expect(((await (await poll(l.poll_id, l.keys.privateKey)).json()) as any)).toMatchObject({ status: "failed", error: "provider_error" });
  });

  it("rejects an unknown provider", async () => {
    const { post, newKeys } = await import("./helpers");
    const r = await post("/v1/signin/start", { device_pubkey: (await newKeys()).pubkey, device_name: "a", kind: "computer", provider: "gitlab" });
    expect(r.status).toBe(400);
  });
});
