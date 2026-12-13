import { DurableObject } from "cloudflare:workers";
import { b64u, ed25519Verify, LOGIN_TTL_MS, now, randomBytes, SIG_WINDOW_MS } from "./util";

// One short-lived Durable Object per sign-in attempt (named by poll_id). Deleted on collection or expiry.
export type Kind = "computer" | "phone";
export interface Refusal {
  status: number;
  error: string;
  message: string;
}
export type Result = { account_id: string; device_id: string } | { error: string; message: string };

interface Rec {
  pubkey: string;
  name: string;
  kind: Kind;
  created: number;
  state?: string;
  nonce?: string;
  verifier?: string;
  used?: boolean;
  result?: Result;
}

const unknown: Refusal = { status: 404, error: "login_unknown", message: "No such login attempt." };
const expired: Refusal = { status: 410, error: "login_expired", message: "This login attempt expired; start again." };

export class Login extends DurableObject {
  private async live(): Promise<Rec | Refusal> {
    const rec = await this.ctx.storage.get<Rec>("login");
    if (!rec) return unknown;
    if (now() - rec.created > LOGIN_TTL_MS) return expired;
    return rec;
  }

  async create(pubkey: string, name: string, kind: Kind): Promise<void> {
    await this.ctx.storage.put("login", { pubkey, name, kind, created: now() } satisfies Rec);
    await this.ctx.storage.setAlarm(Date.now() + LOGIN_TTL_MS + 60_000);
  }

  // Browser hit /auth/google/start: mint state, nonce and PKCE verifier.
  async begin(pollId: string): Promise<{ state: string; nonce: string; verifier: string } | Refusal> {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (rec.used) return { status: 409, error: "login_used", message: "This login was already completed." };
    rec.state = `${pollId}.${b64u(randomBytes(24))}`;
    rec.nonce = b64u(randomBytes(24));
    rec.verifier = b64u(randomBytes(32));
    await this.ctx.storage.put("login", rec);
    return { state: rec.state, nonce: rec.nonce, verifier: rec.verifier };
  }

  // Callback: state must match; burns the attempt so the callback completes once.
  async claim(state: string): Promise<{ nonce: string; verifier: string; pubkey: string; name: string; kind: Kind } | Refusal> {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (!rec.state || rec.state !== state) return { status: 400, error: "bad_state", message: "OAuth state does not match." };
    if (rec.used) return { status: 409, error: "login_used", message: "This login was already completed." };
    rec.used = true;
    await this.ctx.storage.put("login", rec);
    return { nonce: rec.nonce!, verifier: rec.verifier!, pubkey: rec.pubkey, name: rec.name, kind: rec.kind };
  }

  async finish(result: Result): Promise<void> {
    const rec = await this.ctx.storage.get<Rec>("login");
    if (rec) await this.ctx.storage.put("login", { ...rec, result });
  }

  async poll(pollId: string, ts: number, sig: string): Promise<{ body: Record<string, unknown> } | Refusal> {
    const rec = await this.live();
    if ("error" in rec) return rec;
    if (Math.abs(now() - ts) > SIG_WINDOW_MS || !(await ed25519Verify(rec.pubkey, sig, `plexar-poll-v1\n${pollId}\n${ts}`)))
      return { status: 401, error: "unauthorized", message: "Poll must be signed by the device key that started the login." };
    if (!rec.result) return { body: { status: "pending" } };
    await this.wipe(); // the result is handed out once
    return { body: "error" in rec.result ? { status: "failed", ...rec.result } : { status: "done", ...rec.result } };
  }

  private async wipe() {
    await this.ctx.storage.deleteAlarm();
    await this.ctx.storage.deleteAll();
  }

  async alarm(): Promise<void> {
    await this.wipe();
  }
}
