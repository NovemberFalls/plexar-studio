import type { Env } from "./index";
// One Durable Object per account (SQLite-backed). A1: stub only; no auth yet.
export class Account implements DurableObject {
  constructor(readonly ctx: DurableObjectState) {}

  async fetch(_req: Request): Promise<Response> {
    return Response.json({ ok: true });
  }
}

export function accountStub(env: Env, accountId: string): DurableObjectStub {
  return env.ACCOUNT.get(env.ACCOUNT.idFromName(accountId));
}
