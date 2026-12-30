/**
 * AccountCard: the "Plexar account" card at the top of Settings > Remote.
 *
 * There is no switch: "Sign in with Google/GitHub" saves `remote.account.enabled`
 * = true at once (its own PUT /api/settings, no Save step) and starts sign-in;
 * Sign out turns it off. Live state comes from the sidecar's /api/account
 * routes, polled every 3 s while the card is mounted and the account is on.
 * With it off nothing is fetched (the sidecar makes no network call either).
 *
 * Connecting is two steps on each computer: Accept (on the computer asked),
 * then both screens show the same 6-digit code and each person clicks
 * "Codes match" (or Cancel). Nothing is shared until both have.
 */
import { useCallback, useEffect, useState, type ReactNode } from "react";
import type { SettingsPageProps } from "./SettingsNav.tsx";

interface Account {
  status: "off" | "signed_out" | "signing_in" | "online" | "offline";
  device_name?: string;
  error?: string | null;
}
interface AccountDevice {
  device_id: string;
  name: string;
  kind: string;
  online: boolean;
  this_device: boolean;
  paired: boolean;
}
interface Incoming {
  request_id: string;
  from_name: string;
  state: string;
  code: string;
}
interface Outgoing {
  request_id: string;
  to_device_id: string;
  to_name: string;
  code: string;
  state: string;
}

const POLL_MS = 3000;
const CARD = { borderRadius: 12, background: "var(--cc-surface)", border: "1px solid var(--cc-border)", padding: 16 };

/** Open a URL in the system browser (Tauri-safe), falling back to a new tab. */
function openExternal(url: string) {
  fetch("/api/open-url", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ url }) })
    .catch(() => window.open(url, "_blank"));
}

async function api<T>(path: string, method = "GET", body?: unknown): Promise<T> {
  const res = await fetch(path, {
    method,
    ...(body === undefined ? {} : { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data?.message || data?.error || `Request failed (${res.status})`);
  return data as T;
}

function Button({ label, onClick, accent, disabled, testId }: { label: string; onClick: () => void; accent?: boolean; disabled?: boolean; testId?: string }) {
  return (
    <button
      type="button"
      data-testid={testId}
      onClick={onClick}
      disabled={disabled}
      className="rounded transition-colors hover-bg-elevated"
      style={{
        height: 26,
        padding: "0 12px",
        fontSize: 11,
        fontWeight: 600,
        borderRadius: 7,
        background: accent && !disabled ? "var(--cc-accent)" : "var(--cc-elev)",
        color: accent && !disabled ? "#0f1216" : "var(--cc-fg)",
        border: `1px solid ${accent && !disabled ? "transparent" : "var(--cc-border)"}`,
        opacity: disabled ? 0.5 : 1,
        cursor: disabled ? "not-allowed" : "pointer",
      }}
    >
      {label}
    </button>
  );
}

function Notice({ children, testId, error }: { children: ReactNode; testId?: string; error?: boolean }) {
  const token = error ? "var(--cc-error)" : "var(--cc-dim)";
  return (
    <div
      data-testid={testId}
      role={error ? "alert" : "note"}
      style={{
        marginTop: 10,
        padding: "8px 10px",
        borderRadius: 9,
        fontSize: 11,
        lineHeight: 1.5,
        color: token,
        background: `color-mix(in srgb, ${token} 8%, transparent)`,
        border: `1px solid color-mix(in srgb, ${token} 35%, transparent)`,
      }}
    >
      {children}
    </div>
  );
}

export default function AccountCard({ get, setField }: Pick<SettingsPageProps, "get" | "setField">) {
  const enabled = Boolean(get("remote.account.enabled", false));
  const [account, setAccount] = useState<Account | null>(null);
  const [devices, setDevices] = useState<AccountDevice[]>([]);
  const [incoming, setIncoming] = useState<Incoming[]>([]);
  const [outgoing, setOutgoing] = useState<Outgoing[]>([]);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const acc = await api<Account>("/api/account");
      setAccount(acc);
      if (acc.status === "online" || acc.status === "offline") {
        const [d, r] = await Promise.all([
          api<{ devices: AccountDevice[] }>("/api/account/devices"),
          api<{ incoming: Incoming[]; outgoing: Outgoing[] }>("/api/account/requests"),
        ]);
        setDevices(d.devices || []);
        setIncoming(r.incoming || []);
        setOutgoing((r.outgoing || []).filter((o) => ["pending", "accepted", "confirmed"].includes(o.state)));
      }
      setError(acc.error || null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    if (!enabled) return;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- fetch on enable, then poll; the state set is the fetched result
    refresh();
    const id = setInterval(refresh, POLL_MS);
    return () => clearInterval(id);
  }, [enabled, refresh]);

  // Run an action, then show its error (if any) and refresh at once.
  const act = async (fn: () => Promise<unknown>) => {
    try {
      await fn();
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
    refresh();
  };

  // Save remote.account.enabled right away (like the tunnel autostart toggle).
  const saveEnabled = async (on: boolean) => {
    setField("remote.account.enabled", on);
    await api("/api/settings", "PUT", { remote: { account: { enabled: on } } });
  };

  const signIn = (provider: "google" | "github") =>
    act(async () => {
      await saveEnabled(true);
      const { login_url } = await api<{ login_url: string }>("/api/account/signin", "POST", { provider });
      openExternal(login_url);
    });

  const signOut = () =>
    act(async () => {
      await api("/api/account/signout", "POST");
      await saveEnabled(false);
      setAccount(null);
      setDevices([]);
    });

  const status = enabled ? account?.status : "off";
  const online = status === "online" || status === "offline";
  const others = devices.filter((d) => !d.this_device);
  const waitingOn = (id: string) => outgoing.find((o) => o.to_device_id === id);
  const confirm = (id: string, yes: boolean) => act(() => api(`/api/account/requests/${id}`, "POST", { confirm: yes }));

  // Step 2 on either side: the code, then "Codes match" or Cancel.
  const codeCheck = (id: string, other: string, state: string, code: string) => (
    <Notice key={id} testId={`account-code-${id}`}>
      {state === "confirmed" ? (
        <div>Codes confirmed here. Waiting for {other}.</div>
      ) : !code ? (
        <div>Working out a code with {other}…</div>
      ) : (
        <>
          <div>
            Code <strong style={{ fontSize: 22, letterSpacing: 3, color: "var(--cc-fg)" }}>{code}</strong>. Check {other} shows the same code, then click Codes match there too.
          </div>
          <div style={{ display: "flex", gap: 8, marginTop: 6 }}>
            <Button label="Codes match" accent testId={`account-match-${id}`} onClick={() => confirm(id, true)} />
            <Button label="Cancel" testId={`account-cancel-${id}`} onClick={() => confirm(id, false)} />
          </div>
        </>
      )}
    </Notice>
  );

  return (
    <div style={CARD} data-testid="card-account">
      <div style={{ fontSize: 13, fontWeight: 700, color: "var(--cc-fg)" }}>Plexar account</div>
      <p style={{ margin: "6px 0 0", fontSize: 12, color: "var(--cc-dim)", lineHeight: 1.5 }}>
        Sign in with Google or GitHub to reach your own computers from anywhere. No setup, and the relay can't read your traffic.
      </p>

      {(!enabled || status === "signed_out") && (
        <div style={{ marginTop: 10, display: "flex", gap: 8, flexWrap: "wrap" }}>
          <Button label="Sign in with Google" accent testId="account-signin" onClick={() => signIn("google")} />
          <Button label="Sign in with GitHub" testId="account-signin-github" onClick={() => signIn("github")} />
        </div>
      )}

      {enabled && status === "signing_in" && (
        <div style={{ marginTop: 10 }}>
          <span data-testid="account-waiting-browser" role="status" style={{ fontSize: 12, color: "var(--cc-dim)" }}>
            Finish signing in in your browser…
          </span>
        </div>
      )}

      {enabled && online && (
        <div style={{ marginTop: 8 }} data-testid="account-online">
          <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
            <span style={{ fontSize: 12, color: "var(--cc-fg)" }}>
              This device: <strong>{account?.device_name}</strong>
              {status === "offline" && <span style={{ color: "var(--cc-muted)" }}> (offline)</span>}
            </span>
            <span style={{ flex: 1 }} />
            <Button label="Sign out" testId="account-signout" onClick={signOut} />
          </div>

          {incoming.filter((r) => r.state !== "pending").map((r) => codeCheck(r.request_id, r.from_name, r.state, r.code))}
          {outgoing.filter((o) => o.state !== "pending").map((o) => codeCheck(o.request_id, o.to_name, o.state, o.code))}

          {incoming.filter((r) => !r.state || r.state === "pending").map((r) => (
            <Notice key={r.request_id} testId={`account-incoming-${r.request_id}`}>
              <div>
                {r.from_name} wants to connect. After you accept, both screens show a code to compare.
              </div>
              <div style={{ display: "flex", gap: 8, marginTop: 6 }}>
                <Button label="Accept" accent testId={`account-accept-${r.request_id}`} onClick={() => act(() => api(`/api/account/requests/${r.request_id}`, "POST", { accept: true }))} />
                <Button label="Reject" testId={`account-reject-${r.request_id}`} onClick={() => act(() => api(`/api/account/requests/${r.request_id}`, "POST", { accept: false }))} />
              </div>
            </Notice>
          ))}

          {others.some((d) => d.paired) && (
            <div data-testid="account-two-way" style={{ marginTop: 8, fontSize: 11, color: "var(--cc-dim)" }}>
              Connected — each machine can control the other.
            </div>
          )}

          <div style={{ marginTop: 10, display: "flex", flexDirection: "column", gap: 6 }}>
            {others.length === 0 && <span style={{ fontSize: 11, color: "var(--cc-muted)" }}>No other devices yet. Sign in on another computer to see it here.</span>}
            {others.map((d) => {
              const out = waitingOn(d.device_id);
              return (
                <div key={d.device_id} data-testid={`account-device-${d.device_id}`} style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <span
                    aria-label={d.online ? "online" : "offline"}
                    style={{ width: 8, height: 8, borderRadius: "50%", background: d.online ? "var(--cc-idle)" : "var(--cc-muted)" }}
                  />
                  <span style={{ fontSize: 12, color: "var(--cc-fg)" }}>{d.name}</span>
                  <span style={{ flex: 1 }} />
                  {out ? (
                    <span style={{ fontSize: 11, color: "var(--cc-dim)" }}>
                      {out.state === "pending" ? `Waiting for ${out.to_name} to accept…` : "Comparing codes…"}
                    </span>
                  ) : d.paired ? (
                    <span style={{ fontSize: 11, color: "var(--cc-idle)" }}>Connected to {d.name}</span>
                  ) : d.kind === "phone" ? (
                    <span style={{ fontSize: 11, color: "var(--cc-dim)" }}>Connect from phone</span>
                  ) : (
                    <Button
                      label="Connect"
                      testId={`account-connect-${d.device_id}`}
                      disabled={!d.online}
                      onClick={() => act(() => api("/api/account/connect", "POST", { device_id: d.device_id }))}
                    />
                  )}
                </div>
              );
            })}
          </div>
        </div>
      )}

      {error && <Notice error testId="account-error">{error}</Notice>}
    </div>
  );
}
