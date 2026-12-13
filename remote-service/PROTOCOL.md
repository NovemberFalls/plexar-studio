# Plexar Studio Remote — service protocol v1

The contract Studio (B1) and the phone (C1) code against. Base URL: `https://studio-remote.plexar.tech`
(locally `http://localhost:8787`). All JSON is UTF-8. Binary values are **base64url without padding**
(`b64u`). Times are Unix **milliseconds**.

## Identifiers

| Name | Form |
|---|---|
| `account_id` | 64 lowercase hex = SHA-256 of `"google:" + sub` or `"github:" + <numeric GitHub user id>`. Google and GitHub sign-ins are always separate accounts (D31). The service stores no email or profile (D20). |
| `device_id` | 32 lowercase hex (16 random bytes), unique within the account. |
| `poll_id` | b64u of 32 random bytes. |
| `request_id` | 32 lowercase hex. |
| `device_pubkey` | b64u of the 32-byte raw Ed25519 public key. |

## Device keys and signed requests

Each device makes one Ed25519 keypair and keeps the private half. The service stores the public key
only. There is no bearer token: every authenticated call carries a fresh signature.

Headers on every signed request (including the WebSocket upgrade):

| Header | Value |
|---|---|
| `X-Plexar-Account` | `account_id` |
| `X-Plexar-Device` | `device_id` |
| `X-Plexar-Timestamp` | current time, ms, decimal |
| `X-Plexar-Signature` | b64u Ed25519 signature over the string below |

Signed string (lines joined by `\n`, no trailing newline):

```
plexar-v1
<METHOD>
<path, no query, e.g. /v1/devices/abc>
<timestamp>
<lowercase hex SHA-256 of the raw request body; of the empty string when there is none>
```

Replay protection: the timestamp must be within 60 s of the server clock **and strictly greater than
the last timestamp accepted from that device**. A client sending two requests in the same
millisecond must bump the second one.

## Errors

Every refusal is `{"error": "<code>", "message": "<human text>"}` with the status below.

| Code | Status | Meaning |
|---|---|---|
| `bad_request` | 400 | Malformed body, field or parameter |
| `not_found` | 404 | Unknown route (body is just `{"error": "not_found"}`, fixed by the A1 health test) |
| `unauthorized` | 401 | Missing/invalid signature headers, unknown device, stale or replayed timestamp |
| `bad_state` | 400 | OAuth `state` missing, malformed, or not matching the browser cookie / login |
| `login_unknown` | 404 | No such login attempt (never existed, or already collected by a poll) |
| `login_expired` | 410 | Login attempt older than 10 minutes |
| `login_used` | 409 | The OAuth callback for this login already ran |
| `provider_error` | 502 | The code exchange with the provider failed |
| `bad_id_token` | 401 | id_token signature, `iss`, `aud`, `exp` or `nonce` check failed |
| `device_limit` | 409 | Account already has 10 devices of that kind (D7) |
| `device_not_found` | 404 | No such device on **your** account (other accounts' devices are invisible, D23) |
| `self_connect` | 400 | Connect request to yourself |
| `already_paired` | 409 | The two devices are already an accepted pair |
| `request_not_found` | 404 | No such pending connect request for you (socket error) |
| `request_expired` | 410 | The connect request is older than 2 minutes (socket error) |
| `not_paired` | 403 | Relay frame to a device that is not an accepted peer, or not online (socket error) |
| `traffic_cap` | 429 | The account passed its relay bytes per rolling 24 h (D21) (socket error) |

## Sign-in (A2) — device-login style

1. `POST /v1/signin/start` body `{"device_pubkey": b64u, "device_name": string (1..64), "kind": "computer"|"phone", "provider"?: "google"|"github"}` (provider defaults to `google`)
   → `200 {"login_url": string, "poll_id": string, "expires_in": 600}`.
2. The device opens `login_url` (`/auth/<provider>/start?poll=<poll_id>`) in a browser. That answers `302` to
   Google with `state`, `nonce` and PKCE (`S256`), and sets an HttpOnly cookie `plexar_login` holding the state.
3. Google redirects to `/auth/google/callback?code&state`. The service checks the state against the
   login and the cookie, exchanges the code (with the PKCE verifier), verifies the id_token (RS256 against
   the JWKS, `iss`, `aud` = client id, `exp`, `nonce`), and keeps only `sub`. It registers the device on
   the account → `200` HTML "Signed in", or a JSON error (`device_limit` 409 when the 11th device of a kind).
   The callback completes once (`login_used` after).
4. The device polls `POST /v1/signin/poll` body `{"poll_id", "ts": ms, "sig": b64u}` where `sig` is the
   device key's signature over `plexar-poll-v1\n<poll_id>\n<ts>` (ts within 60 s).
   → `200 {"status": "pending"}`
   → `200 {"status": "done", "account_id", "device_id"}` — returned **once**; the attempt is then deleted
   (a further poll gets `login_unknown`).
   → `200 {"status": "failed", "error", "message"}` once, if the callback refused (e.g. `device_limit`).
   → `401 unauthorized` if signed by another key; `410 login_expired` after 10 minutes.

**GitHub** (`/auth/github/start`, `/auth/github/callback`) follows the same steps, login attempt, state
cookie and once-only rules. GitHub is OAuth, not OIDC: there is no nonce or id_token. The service uses
PKCE (`S256`, which GitHub supports for OAuth apps) plus state, requests no scopes (no email), exchanges
the code at the token endpoint, calls the user endpoint with the access token, and keeps only the numeric
`id`. A failed exchange or user lookup is `provider_error` 502 (and `failed` to the poll).

Signing in again with an already-registered public key returns the same `device_id`.

## Registry (A3)

- `GET /v1/devices` (signed) → `200 {"devices": [{"device_id", "name", "kind", "last_seen"}]}`.
- `DELETE /v1/devices/{device_id}` (signed; any device of the same account, including itself)
  → `200 {"ok": true}`. Removes its pairs, pending requests, and closes its socket.
  Removing the **last** device deletes all of the account's storage (D11).
- Limits: 10 computers + 10 phones per account.
- A device not seen for 30 days is removed (Durable Object alarm). "Seen" = any signed request, or an open socket.

## Connect (A4)

- `POST /v1/connect` (signed) body `{"to_device_id"}` → `201 {"request_id", "expires_in": 120}`.
  Errors: `device_not_found`, `self_connect`, `already_paired`.
- The target gets `connect_request` on its socket (immediately if online, otherwise when it next connects,
  while the request is live). It answers on the socket with `accept` or `reject`.
- On accept the pair is recorded and both sides get each other's public key (D17 key exchange).
- `DELETE /v1/pairs/{peer_device_id}` (signed; either side) → `200 {"ok": true}`; both sides get `pair_removed`.
  `device_not_found` if there is no such pair.

## Socket and relay (A4)

`GET /v1/socket` with `Upgrade: websocket` and the signed headers (empty body) → `101`.
One socket per device; a new one closes the old one (close code 4000).

### Text frames — JSON control messages

Server → device:

| `type` | Fields |
|---|---|
| `hello` | `device_id`, `online`: device_ids of this account's online devices |
| `presence` | `device_id`, `online`: bool |
| `connect_request` | `request_id`, `from`: `{device_id, name, kind, pubkey}`, `expires_at` |
| `connect_result` | `request_id`, `peer`: `{device_id, name, kind, pubkey}`, `result`: `"accepted"`\|`"rejected"` (sent to both sides on accept, to the requester on reject) |
| `pair_removed` | `peer_device_id` |
| `error` | `error`, `message`, plus `request_id` or `to` when relevant |

Device → server: `{"type": "accept", "request_id"}`, `{"type": "reject", "request_id"}`.
A rejected request leaves no pair.

### Binary frames — relay

Device → server: `[16 bytes: destination device_id, raw] [payload]`.
Server → peer:   `[16 bytes: source device_id, raw]      [payload]`.

The payload is forwarded byte-for-byte, only between an accepted pair that is online, never parsed,
stored or logged (D12). Otherwise the sender gets an `error` text frame (`not_paired`). Payload bytes
count toward the account's cap (env `TRAFFIC_CAP_BYTES`, default 1 GiB per rolling 24 h); over it the
frame is dropped and the sender gets `traffic_cap`.

## Configuration (env)

`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` (secret), `GOOGLE_AUTH_URL`, `GOOGLE_TOKEN_URL`,
`GOOGLE_JWKS_URL`, `GOOGLE_ISSUER`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET` (secret), `GITHUB_AUTH_URL`,
`GITHUB_TOKEN_URL`, `GITHUB_USER_URL`, `TRAFFIC_CAP_BYTES`.
