// Finding 7. workerd's crypto resolves at once, so the race window the review
// describes (an await that lets another request in) is made real here by a slow verify.
import { SELF } from "cloudflare:test";
import { describe, expect, it, vi } from "vitest";
import { hex, now, sha256 } from "../src/util";
import { ORIGIN, sign, signIn } from "./helpers";

vi.mock("../src/util", async (orig) => {
  const m = (await orig()) as typeof import("../src/util");
  return { ...m, ed25519Verify: async (...a: Parameters<typeof m.ed25519Verify>) => (await new Promise((r) => setTimeout(r, 20)), m.ed25519Verify(...a)) };
});

describe("finding 7: replay check is atomic", () => {
  it("concurrent copies of one signed request: only one runs", async () => {
    const [a, b] = [await signIn("f7"), await signIn("f7")];
    const body = JSON.stringify({ to_device_id: b.device_id });
    const ts = now();
    const sig = await sign(a.keys.privateKey, `plexar-v1\n${a.account_id}\n${a.device_id}\nPOST\n/v1/connect\n${ts}\n${hex(await sha256(body))}`);
    const headers = { "X-Plexar-Account": a.account_id, "X-Plexar-Device": a.device_id, "X-Plexar-Timestamp": String(ts), "X-Plexar-Signature": sig };
    const rs = await Promise.all([1, 2, 3, 4].map(() => SELF.fetch(ORIGIN + "/v1/connect", { method: "POST", body, headers })));
    expect(rs.map((r) => r.status).sort()).toEqual([201, 401, 401, 401]);
  });
});
