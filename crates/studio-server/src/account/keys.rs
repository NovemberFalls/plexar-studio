//! The device identity: one Ed25519 keypair plus the ids the service gave it,
//! kept in `<data dir>/account.json` (0600). Never logged.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Stored {
    /// b64u of the 32-byte Ed25519 seed.
    pub private_key: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    /// Accepted peers: device_id -> b64u public key (D17 key exchange).
    #[serde(default)]
    pub peers: BTreeMap<String, String>,
    /// B2: b64u of this device's Noise static private key (X25519).
    #[serde(default)]
    pub noise_private: Option<String>,
    /// B2/B3: per accepted peer device_id, the channel's remembered state.
    #[serde(default)]
    pub tunnels: BTreeMap<String, TunnelRec>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct TunnelRec {
    /// The peer's name as the service listed it at Accept.
    #[serde(default)]
    pub name: String,
    /// b64u of the peer's verified Noise static, pinned after the first handshake.
    #[serde(default)]
    pub static_key: Option<String>,
    /// Requester side: the loopback listener port (fresh each start) and the peers.rs peer id.
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub peer_id: Option<String>,
    /// Requester side: the secret the peer client sends on every request to the listener.
    #[serde(default)]
    pub secret: Option<String>,
    /// Target side: one pairing may be issued, after this user confirmed the code.
    #[serde(default)]
    pub pair_allowed: bool,
    /// An Accept is waiting for its short code.
    #[serde(default)]
    pub sas_pending: bool,
    /// The short code both screens showed.
    #[serde(default)]
    pub sas_code: Option<String>,
    /// This side's user clicked "Codes match".
    #[serde(default)]
    pub confirmed: bool,
    /// The peer's kind as the service listed it at Accept ("computer" | "phone").
    #[serde(default)]
    pub kind: String,
    /// Target side: the remote/devices.rs device this side minted for the peer; revoked on remove.
    #[serde(default)]
    pub issued_device: Option<String>,
}

pub struct Keys {
    pub key: SigningKey,
    pub stored: Stored,
}

impl Keys {
    pub fn generate() -> Keys {
        let seed: [u8; 32] = rand::random();
        Keys { key: SigningKey::from_bytes(&seed), stored: Stored { private_key: B64.encode(seed), ..Default::default() } }
    }

    pub fn load(path: &Path) -> Option<Keys> {
        let stored: Stored = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let seed: [u8; 32] = B64.decode(&stored.private_key).ok()?.try_into().ok()?;
        Some(Keys { key: SigningKey::from_bytes(&seed), stored })
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let v = serde_json::to_value(&self.stored).map_err(std::io::Error::other)?;
        crate::remote::util::write_json_atomic(path, &v, "account_", 3, Duration::from_millis(50))
    }

    pub fn pubkey(&self) -> String {
        B64.encode(self.key.verifying_key().as_bytes())
    }

    pub fn sign(&self, msg: &str) -> String {
        B64.encode(self.key.sign(msg.as_bytes()).to_bytes())
    }
}

/// PROTOCOL.md "Signed string".
pub fn signed_string(account_id: &str, device_id: &str, method: &str, path: &str, ts: u64, body: &[u8]) -> String {
    let h: String = Sha256::digest(body).iter().map(|b| format!("{b:02x}")).collect();
    format!("plexar-v1\n{account_id}\n{device_id}\n{method}\n{path}\n{ts}\n{h}")
}
