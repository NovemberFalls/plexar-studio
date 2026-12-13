# remote-service

Cloudflare Worker (TypeScript) behind Plexar account remote access: sign-in, device list,
connect/accept and an opaque relay. One Durable Object (`Account`) per account. See PLAN.md.

- Test: `npm ci && npm test` (runs in the local Workers runtime; `npm test -- signin` filters by file)
- Run locally: `npm run dev` (wrangler dev --local on http://localhost:8787, try `/health`)
- Never logs request bodies, tokens, keys or relayed frames.
