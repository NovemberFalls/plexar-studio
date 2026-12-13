import { SELF } from "cloudflare:test";
import { describe, expect, it } from "vitest";

describe("worker", () => {
  it("answers /health", async () => {
    const res = await SELF.fetch("https://x.test/health");
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ ok: true, service: "plexar-studio-remote" });
  });

  it("404s unknown routes with JSON", async () => {
    const res = await SELF.fetch("https://x.test/nope");
    expect(res.status).toBe(404);
    expect(await res.json()).toEqual({ error: "not_found" });
  });
});
