//! Vault hand-off (plexar-vault SPEC 9.7, PLAN Section V).
//!
//! Vault frames ride a confirmed channel as sealed tag VAULT=16, stream id 0,
//! opaque body. On this PC they cross `\\.\pipe\plexar-vault-studio` to the
//! Vault desktop app: `[u32 BE len = 16 + body][16-byte peer device id][body]`.
//!
//! The pipe is untrusted (any program of this user can connect and pose as
//! Vault); Vault signs everything itself, so nothing here is granted for "a
//! client is connected". The pipe only reaches peers whose code this user
//! confirmed, is current-user only, refuses remote clients, and holds one
//! client at a time. With no client connected, frames are dropped.

use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;

use super::tunnel::Tunnel;

pub const VAULT: u8 = 16;
pub const MAX_BODY: usize = 65_514;
pub const PIPE: &str = r"\\.\pipe\plexar-vault-studio";
#[cfg_attr(test, allow(dead_code))]
const LOG: &str = "studio.vault";

#[derive(Default)]
pub struct VaultPipe {
    client: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
}

/// `(peer 32 hex, body)` -> pipe frame. None for a bad id or an oversize body.
pub fn encode(peer: &str, body: &[u8]) -> Option<Vec<u8>> {
    if peer.len() != 32 || body.len() > MAX_BODY {
        return None;
    }
    let id = (0..32).step_by(2).map(|i| u8::from_str_radix(&peer[i..i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
    Some([&((16 + body.len()) as u32).to_be_bytes()[..], &id, body].concat())
}

/// Pipe frame payload (after the length) -> `(peer lowercase hex, body)`.
pub fn decode(payload: &[u8]) -> Option<(String, Vec<u8>)> {
    if payload.len() < 16 || payload.len() - 16 > MAX_BODY {
        return None;
    }
    Some((payload[..16].iter().map(|b| format!("{b:02x}")).collect(), payload[16..].to_vec()))
}

impl VaultPipe {
    pub(super) fn start(tunnel: Weak<Tunnel>) -> Arc<VaultPipe> {
        let me = Arc::new(VaultPipe::default());
        // Tests run many tunnels at once and must not touch the real pipe.
        #[cfg(all(windows, not(test)))]
        tokio::spawn(win::serve(tunnel, me.clone()));
        #[cfg(not(all(windows, not(test))))]
        let _ = tunnel;
        me
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<mpsc::Sender<Vec<u8>>>> {
        self.client.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Channel -> pipe. Dropped when no Vault client is connected or its queue is full.
    pub(super) fn deliver(&self, peer: &str, body: &[u8]) {
        let Some(f) = encode(&peer.to_ascii_lowercase(), body) else { return };
        if let Some(tx) = self.slot().as_ref() {
            let _ = tx.try_send(f);
        }
    }

    #[cfg(test)]
    pub(super) fn attach_test_client(&self) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(64);
        *self.slot() = Some(tx);
        rx
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// The SID of the user this process runs as, as an "S-1-5-..." string.
    fn user_sid() -> Option<String> {
        unsafe {
            let mut tok: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
                return None;
            }
            let mut buf = vec![0u8; 256];
            let mut n = 0u32;
            let ok = GetTokenInformation(tok, TokenUser, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n);
            CloseHandle(tok);
            if ok == 0 {
                return None;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut s) == 0 {
                return None;
            }
            let len = (0..).take_while(|&i| *s.add(i) != 0).count();
            let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
            LocalFree(s.cast());
            Some(out)
        }
    }

    /// One pipe instance that only this user can open. Fails if the name is
    /// already taken (another Studio, or a squatter): we never share it.
    pub(super) fn create(name: &str) -> std::io::Result<NamedPipeServer> {
        let sid = user_sid().ok_or_else(|| std::io::Error::other("no user SID"))?;
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})").encode_utf16().chain([0]).collect();
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
            let r = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .create_with_security_attributes_raw(name, (&mut sa as *mut SECURITY_ATTRIBUTES).cast());
            LocalFree(sd);
            r
        }
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(super) async fn serve(tunnel: Weak<Tunnel>, slot: Arc<VaultPipe>) {
        loop {
            let server = match create(PIPE) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(target: LOG, "vault pipe unavailable, retrying: {e}");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
            };
            if server.connect().await.is_err() {
                continue;
            }
            tracing::info!(target: LOG, "Vault client connected");
            let (mut rd, mut wr) = tokio::io::split(server);
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
            *slot.slot() = Some(tx);
            let writer = tokio::spawn(async move {
                while let Some(f) = rx.recv().await {
                    if wr.write_all(&f).await.is_err() {
                        break;
                    }
                }
            });
            loop {
                let mut len = [0u8; 4];
                if rd.read_exact(&mut len).await.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len) as usize;
                if !(16..=16 + MAX_BODY).contains(&len) {
                    break; // a broken or hostile client loses the connection
                }
                let mut buf = vec![0u8; len];
                if rd.read_exact(&mut buf).await.is_err() {
                    break;
                }
                let (Some((peer, body)), Some(t)) = (decode(&buf), tunnel.upgrade()) else { break };
                t.vault_out(peer, body);
            }
            *slot.slot() = None;
            writer.abort();
            tracing::info!(target: LOG, "Vault client gone");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_match_vault_layout() {
        let peer = "00112233445566778899aabbccddeeff";
        let f = encode(peer, b"{}").unwrap();
        assert_eq!(&f[..4], &18u32.to_be_bytes());
        assert_eq!(decode(&f[4..]), Some((peer.to_string(), b"{}".to_vec())));
        assert!(encode(peer, &vec![0; MAX_BODY + 1]).is_none());
        assert!(encode("xyz", b"").is_none());
        assert!(decode(&[0; 15]).is_none());
        assert!(decode(&vec![0; 16 + MAX_BODY + 1]).is_none());
    }

    /// The pipe opens for this user, carries bytes, and cannot be created twice (no sharing with a squatter).
    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_is_single_instance_and_opens_for_this_user() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let name = format!(r"\\.\pipe\plexar-vault-studio-test-{}", std::process::id());
        let server = win::create(&name).unwrap();
        assert!(win::create(&name).is_err(), "a second instance is refused");
        let mut client = tokio::net::windows::named_pipe::ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        let (mut rd, _wr) = tokio::io::split(server);
        client.write_all(b"ping").await.unwrap();
        let mut b = [0u8; 4];
        rd.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"ping");
    }
}
