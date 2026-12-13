import { afterEach, describe, expect, it } from "vitest";
import { setClock } from "../src/util";
import { frame, idBytes, open, signed, signIn, type Dev, type Sock } from "./helpers";

afterEach(() => setClock(() => Date.now()));

async function pairUp(a: Dev, b: Dev, sa: Sock, sb: Sock) {
  const req = (await (await signed(a, "POST", "/v1/connect", { to_device_id: b.device_id })).json()) as any;
  const incoming = await sb.next((m) => m.type === "connect_request");
  expect(incoming.from).toMatchObject({ device_id: a.device_id, pubkey: a.pubkey });
  sb.ws.send(JSON.stringify({ type: "accept", request_id: req.request_id }));
  const ra = await sa.next((m) => m.type === "connect_result");
  expect(ra).toMatchObject({ result: "accepted", peer: { device_id: b.device_id, pubkey: b.pubkey } });
  await sb.next((m) => m.type === "connect_result");
}

const payload = (n: number) => Uint8Array.from({ length: n }, (_, i) => (i * 7) & 255);

describe("relay", () => {
  it("bytes flow only after accept, byte-for-byte, tagged with the source", async () => {
    const a = await signIn("rel-1", "computer", "laptop");
    const b = await signIn("rel-1", "computer", "desktop");
    const [sa, sb] = [await open(a), await open(b)];
    sa.ws.send(frame(b.device_id, payload(10)));
    expect((await sa.next((m) => m.type === "error")).error).toBe("not_paired");
    expect((await sb.idle()).filter((m) => m instanceof Uint8Array)).toHaveLength(0);

    await pairUp(a, b, sa, sb);
    const p = payload(300);
    sa.ws.send(frame(b.device_id, p));
    const got = await sb.nextBinary();
    expect([...got.subarray(0, 16)]).toEqual([...idBytes(a.device_id)]);
    expect([...got.subarray(16)]).toEqual([...p]);
    sb.ws.send(frame(a.device_id, payload(5)));
    expect([...(await sa.nextBinary()).subarray(16)]).toEqual([...payload(5)]);
  });

  it("refuses a device on another account", async () => {
    const a = await signIn("rel-2a");
    const x = await signIn("rel-2b");
    const r = await signed(a, "POST", "/v1/connect", { to_device_id: x.device_id });
    expect(r.status).toBe(404);
    expect(((await r.json()) as any).error).toBe("device_not_found");
    const sa = await open(a);
    const sx = await open(x);
    sa.ws.send(frame(x.device_id, payload(4)));
    expect((await sa.next((m) => m.type === "error")).error).toBe("not_paired");
    expect((await sx.idle()).filter((m) => m instanceof Uint8Array || m.type === "connect_request")).toHaveLength(0);
  });

  it("refuses an unaccepted third device", async () => {
    const [a, b, c] = [await signIn("rel-3"), await signIn("rel-3"), await signIn("rel-3")];
    const [sa, sb, sc] = [await open(a), await open(b), await open(c)];
    await pairUp(a, b, sa, sb);
    sc.ws.send(frame(a.device_id, payload(4)));
    expect((await sc.next((m) => m.type === "error")).error).toBe("not_paired");
    expect((await sa.idle()).filter((m) => m instanceof Uint8Array)).toHaveLength(0);
  });

  it("a rejected request leaves no pair", async () => {
    const [a, b] = [await signIn("rel-4"), await signIn("rel-4")];
    const [sa, sb] = [await open(a), await open(b)];
    const req = (await (await signed(a, "POST", "/v1/connect", { to_device_id: b.device_id })).json()) as any;
    await sb.next((m) => m.type === "connect_request");
    sb.ws.send(JSON.stringify({ type: "reject", request_id: req.request_id }));
    expect(await sa.next((m) => m.type === "connect_result")).toMatchObject({ result: "rejected" });
    sa.ws.send(frame(b.device_id, payload(4)));
    expect((await sa.next((m) => m.type === "error")).error).toBe("not_paired");
    // the request is gone too: a late accept is refused
    sb.ws.send(JSON.stringify({ type: "accept", request_id: req.request_id }));
    expect((await sb.next((m) => m.type === "error")).error).toBe("request_not_found");
  });

  it("a pending request expires after 2 minutes", async () => {
    const [a, b] = [await signIn("rel-5"), await signIn("rel-5")];
    const req = (await (await signed(a, "POST", "/v1/connect", { to_device_id: b.device_id })).json()) as any;
    const sb = await open(b); // delivered on connect while live
    await sb.next((m) => m.type === "connect_request");
    const t = Date.now() + 3 * 60 * 1000;
    setClock(() => t);
    sb.ws.send(JSON.stringify({ type: "accept", request_id: req.request_id }));
    expect((await sb.next((m) => m.type === "error")).error).toBe("request_expired");
  });

  it("either side can remove the pair", async () => {
    const [a, b] = [await signIn("rel-6"), await signIn("rel-6")];
    const [sa, sb] = [await open(a), await open(b)];
    await pairUp(a, b, sa, sb);
    expect((await signed(b, "DELETE", `/v1/pairs/${a.device_id}`)).status).toBe(200);
    await sa.next((m) => m.type === "pair_removed");
    sa.ws.send(frame(b.device_id, payload(4)));
    expect((await sa.next((m) => m.type === "error")).error).toBe("not_paired");
  });

  it("the traffic cap trips (cap 4096 bytes in tests)", async () => {
    const [a, b] = [await signIn("rel-7"), await signIn("rel-7")];
    const [sa, sb] = [await open(a), await open(b)];
    await pairUp(a, b, sa, sb);
    sa.ws.send(frame(b.device_id, payload(4000)));
    await sb.nextBinary();
    sa.ws.send(frame(b.device_id, payload(200)));
    expect(await sa.next((m) => m.type === "error")).toMatchObject({ error: "traffic_cap" });
    expect((await sb.idle()).filter((m) => m instanceof Uint8Array)).toHaveLength(0);
    // a rolling day later the budget is back
    const t = Date.now() + 25 * 3600e3;
    setClock(() => t);
    sa.ws.send(frame(b.device_id, payload(200)));
    expect((await sb.nextBinary()).length).toBe(216);
  });
});
