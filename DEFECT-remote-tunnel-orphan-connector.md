# DEFECT: the tunnel orphan sweep does not reap a connector left by a crashed sidecar

**Found:** 2026-12-11, on the owner's machine (DESKTOP-HVSJIDN), Studio 3.0.4
**Area:** `crates/studio-server/src/remote/tunnel.rs`
**Severity:** moderate — two connectors serve one hostname indefinitely; user-visible as
remote flakiness that looks like a Studio bug
**Status:** observed in the field, not yet reproduced in a test

---

## What CLAUDE.md promises

> An orphan connector is swept at startup only after identity is PROVEN (owner Studio gone,
> live process is cloudflared, argv hash equal); a foreign `cloudflared` is never adopted or
> killed.

The caution is right. The sweep is what did not happen.

## What was observed

The sidecar crashed repeatedly in the early hours of 2026-12-07 with
`STATUS_DLL_NOT_FOUND` (`0xC0000135`, reported by the supervisor as exit `-1073741515`):

```
[epoch 1796631952] server ready in 1.5134ms
[epoch 1796631955] sidecar terminated ... code: Some(-1073741515)
[epoch 1796645468] sidecar had run 13325.4993838s; fresh failure, restart budget reset
[epoch 1796648538] sidecar terminated ... code: Some(-1073741515)
[epoch 1796648556] server ready in 2.0826ms
[epoch 1796648556] watchdog started
```

Crash times: `03:25:52`, `07:11:08`, several in between; last restart `08:02:36`.

Four and a half days later, two `cloudflared` processes were running the SAME managed tunnel:

```
PID  2676  "cloudflared.exe" tunnel run --token ***   started 2026-12-07 03:25:38
PID 62984  "cloudflared.exe" tunnel run --token ***   started 2026-12-07 08:02:39
```

The owner marker names only the second:

```json
{"connector_pid":62984,
 "argv_sha256":"9229fb119d65ca09e4a407b21e301eca0ae2fe036873695801217a4ea400defd",
 "owner_pid":66708,
 "owner_exe":"plexar-studio-rust-server.exe",
 "started_at":"2026-12-07T13:02:39.842525+00:00"}
```

PID 2676 was spawned at `03:25:38`, fourteen seconds before the `03:25:52` crash. Its owning
sidecar is long gone. It is a managed connector of ours, not a foreign one: same executable,
same `tunnel run --token` argv shape.

**All three identity conditions were satisfiable at the 08:02:36 startup, and it was not
reaped.** It has been serving the hostname alongside the live connector ever since.

## Why it matters

Cloudflare load-balances requests across every registered connector for a tunnel. Half the
remote traffic has been landing on a connector belonging to a dead sidecar generation. On the
same box we observed eleven `TimeWait` sockets in a contiguous port range against `:8520`,
consistent with connect/drop/reconnect churn.

The user-visible symptom is remote sessions that intermittently stall or drop, which reads as
a Studio or network fault and sends you looking in the wrong place. In this case it cost
several hours of misdiagnosis.

## Suspected cause (not yet confirmed)

Ordering. The marker file is rewritten when the NEW connector is spawned. If the sweep reads
the marker *after* that rewrite, it sees only the live PID and has nothing to compare the
orphan against — the orphan's own argv hash was never persisted anywhere it can still be read.

Candidate fixes, in preference order:

1. **Sweep before spawning**, and before the marker is rewritten, so the previous generation's
   marker is still on disk to prove identity against.
2. **Enumerate rather than remember**: at startup, list every live `cloudflared` whose argv
   hash equals the one we are about to use, and reap any whose recorded owner PID is dead.
   This survives a marker lost to a crash, which the current design does not.
3. Keep the previous marker as `connector-owner.prev.json` so a crashed generation leaves
   provable evidence behind.

Whichever is chosen, keep the existing rule intact: **a `cloudflared` we cannot prove is ours
is never killed.** The bug is a missed reap, and the fix must not become an over-eager one.

## Reproduction sketch

1. Start Studio with a managed tunnel; note the connector PID and the marker.
2. Kill the sidecar process (do not stop it gracefully) so the marker is left behind.
3. Let the supervisor restart it.
4. Expected: exactly one `cloudflared` for that tunnel. Observed: two.

A test should assert that the second startup reaps the first connector, and a paired negative
test that a `cloudflared` with a different argv hash is left untouched.

---

# Second finding, same subsystem: the 2.x -> 3.x importer silently destroys remote pairings

Logged here because it was found the same evening and lives in `remote/`'s data.

`crates/studio-server/src/importer.rs` copies exactly four things — `usage.sqlite3`,
`pricing.sqlite3`, `settings.json`, `remote_locations.json` — and a test pins that
`config.json` is never copied. That contract is defensible: `config.json` holds secrets.

But `crates/studio-server/src/remote/peers.rs` keeps the peer token and the Cloudflare Access
credentials (`remote_peer_access`) in `config.json`, with the non-secret half in
`remote_peers.json`. Neither file is imported, and `IMPORTABLE_KEYS` in
`settings_keys/mod.rs` covers only:

```rust
openrouter, anthropic, plexar, harness, cloudflare_tunnel
```

So on a 2.x -> 3.x upgrade:

| State | Imported | Recoverable |
|---|---|---|
| tunnel token, provider/harness keys | no | **yes** — Settings > Keys > Import |
| **`remote_peer_access`** | **no** | **no route** |
| **`remote_peers.json`** | **no** | **no route** |
| `remote_devices.json` | no | no route |

Observed on a second machine: a 3.x data directory containing exactly
`settings.json`, `remote_locations.json`, `usage.sqlite3`, `pricing.sqlite3` and nothing else —
the importer's copy set precisely — with no `config.json`, no `remote_peers.json`, and
Settings > Remote showing "No machines paired yet".

**Cloudflare shows a service-token secret only once, at creation.** A credential that cannot be
re-fetched is not reset by dropping it; it is destroyed. The neighbouring secrets in the same
file all have a recovery path and these do not.

Suggested, in order of value:

1. Put a notice on the Remote page when a migration ran and pairings were not carried over.
   Silence is the real defect; the contract is arguable.
2. Add `remote_peer_access` to `IMPORTABLE_KEYS`, and `remote_peers.json` /
   `remote_devices.json` to the importer.
3. Let the pairing form reuse credentials already stored rather than requiring them retyped.

Longer term, this class of bug disappears if secrets move out of `config.json` into OS
credential storage (Windows Credential Manager / macOS Keychain / libsecret), where a data-dir
migration cannot drop them.
