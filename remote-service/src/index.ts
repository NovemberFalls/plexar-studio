export { Account } from "./account";

export interface Env {
  ACCOUNT: DurableObjectNamespace;
}

const SERVICE = "plexar-studio-remote";

type Handler = (req: Request, env: Env) => Response | Promise<Response>;

// "METHOD /path" -> handler. Later nodes add routes here.
const routes: Record<string, Handler> = {
  "GET /health": () => Response.json({ ok: true, service: SERVICE }),
};

export default {
  fetch(req: Request, env: Env): Response | Promise<Response> {
    const handler = routes[`${req.method} ${new URL(req.url).pathname}`];
    return handler ? handler(req, env) : Response.json({ error: "not_found" }, { status: 404 });
  },
};
