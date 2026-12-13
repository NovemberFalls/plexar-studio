//! B2: the end-to-end channel between two accepted devices (PLAN D17).
//!
//! Noise XX (X25519, ChaCha20-Poly1305, SHA-256) through the relay. Each side's
//! Noise static is bound to its Ed25519 device key: the handshake payload that
//! travels with the static is the device key's signature over
//! `BIND || static`, verified against the public key the service listed for
//! that device at Accept. The relay can neither substitute a static nor read
//! anything after the handshake.
//!
//! Short code (finding 2, ZRTP-style SAS): once the channel is up after an
//! Accept, each side sends `commit = H(nonce || its Noise static || its device
//! key)` and reveals its nonce only after it holds the peer's commitment. The
//! 6-digit code covers both nonces and both key pairs, so a relay that swapped
//! keys must fix its own nonces before seeing ours: one guess in 10^6 per try.
//!
//! Relay payload framing (the bytes after PROTOCOL.md's 16-byte device id):
//! `[1][noise handshake msg]`, `[2][noise transport msg]`, `[3]` = reset
//! ("I have no channel with you"; unauthenticated, it only drops state).

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use snow::{HandshakeState, TransportState};

pub const HS: u8 = 1;
pub const SEALED: u8 = 2;
pub const RESET: u8 = 3;
/// Largest plaintext sealed into one frame (Noise caps a message at 65535).
pub const MAX_PLAIN: usize = 65535 - 16;

const PARAMS: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
const BIND: &[u8] = b"plexar-noise-static-v1";

fn builder() -> snow::Builder<'static> {
    snow::Builder::new(PARAMS.parse().expect("noise params"))
}

/// One handshake step: the reply to send (if any), then the transport once done or the next state.
pub type Step = (Option<Vec<u8>>, Result<Done, Handshake>);

/// A fresh Noise static keypair: (private, public).
pub fn new_static() -> (Vec<u8>, Vec<u8>) {
    let k = builder().generate_keypair().expect("noise keypair");
    (k.private, k.public)
}

fn bind_sig(device: &SigningKey, static_pub: &[u8]) -> Vec<u8> {
    device.sign(&[BIND, static_pub].concat()).to_bytes().to_vec()
}

fn bound(peer_device: &VerifyingKey, static_pub: &[u8], sig: &[u8]) -> bool {
    Signature::from_slice(sig).is_ok_and(|s| peer_device.verify(&[BIND, static_pub].concat(), &s).is_ok())
}

/// One handshake in progress.
pub struct Handshake {
    state: HandshakeState,
    my_sig: Vec<u8>,
    peer_device: VerifyingKey,
    pinned: Option<Vec<u8>>,
    verified: bool,
}

pub struct Done {
    pub transport: TransportState,
    /// The peer's verified Noise static (to pin).
    pub remote_static: Vec<u8>,
}

impl Handshake {
    fn new(initiator: bool, static_priv: &[u8], device: &SigningKey, peer_device: VerifyingKey, pinned: Option<Vec<u8>>) -> Result<Handshake, &'static str> {
        let b = builder().local_private_key(static_priv).map_err(|_| "bad static key")?;
        let state = if initiator { b.build_initiator() } else { b.build_responder() }.map_err(|_| "noise init")?;
        let my_pub = x25519_public(static_priv);
        Ok(Handshake { state, my_sig: bind_sig(device, &my_pub), peer_device, pinned, verified: false })
    }

    /// Initiator: the handshake and its first message.
    pub fn initiate(static_priv: &[u8], device: &SigningKey, peer_device: VerifyingKey, pinned: Option<Vec<u8>>) -> Result<(Handshake, Vec<u8>), &'static str> {
        let mut h = Self::new(true, static_priv, device, peer_device, pinned)?;
        let mut out = vec![0u8; 1024];
        let n = h.state.write_message(&[], &mut out).map_err(|_| "noise write")?;
        out.truncate(n);
        Ok((h, out))
    }

    pub fn respond(static_priv: &[u8], device: &SigningKey, peer_device: VerifyingKey, pinned: Option<Vec<u8>>) -> Result<Handshake, &'static str> {
        Self::new(false, static_priv, device, peer_device, pinned)
    }

    /// Feed one peer message. Returns the reply to send (if any) and, once the
    /// handshake is complete, the transport.
    pub fn step(mut self, msg: &[u8]) -> Result<Step, &'static str> {
        let mut payload = vec![0u8; 1024];
        let n = self.state.read_message(msg, &mut payload).map_err(|_| "noise read")?;
        if let Some(rs) = self.state.get_remote_static().map(<[u8]>::to_vec) {
            if !self.verified {
                if !bound(&self.peer_device, &rs, &payload[..n]) {
                    return Err("peer static is not signed by its device key");
                }
                if self.pinned.as_ref().is_some_and(|p| *p != rs) {
                    return Err("peer static differs from the pinned one");
                }
                self.verified = true;
            }
        }
        let mut reply = None;
        if !self.state.is_handshake_finished() && self.state.is_my_turn() {
            let mut out = vec![0u8; 1024];
            let n = self.state.write_message(&self.my_sig, &mut out).map_err(|_| "noise write")?;
            out.truncate(n);
            reply = Some(out);
        }
        if !self.state.is_handshake_finished() {
            return Ok((reply, Err(self)));
        }
        if !self.verified {
            return Err("handshake finished unverified");
        }
        let remote_static = self.state.get_remote_static().map(<[u8]>::to_vec).unwrap_or_default();
        let transport = self.state.into_transport_mode().map_err(|_| "noise transport")?;
        Ok((reply, Ok(Done { transport, remote_static })))
    }
}

const SAS_COMMIT: &[u8] = b"plexar-sas-commit-v1";
const SAS_CODE: &[u8] = b"plexar-sas-v1";

fn sha(parts: &[&[u8]]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    parts.iter().for_each(|p| h.update(p));
    h.finalize().to_vec()
}

pub fn sas_commit(nonce: &[u8], static_pub: &[u8], device_pub: &[u8]) -> Vec<u8> {
    sha(&[SAS_COMMIT, nonce, static_pub, device_pub])
}

/// One side's (device key, Noise static, nonce); the code is the same whichever side computes it.
pub fn sas_code(a: [&[u8]; 3], b: [&[u8]; 3]) -> String {
    let (mut x, mut y) = (a.concat(), b.concat());
    if x > y {
        std::mem::swap(&mut x, &mut y);
    }
    let d = sha(&[SAS_CODE, &x, &y]);
    format!("{:06}", u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000)
}

pub fn x25519_public(private: &[u8]) -> Vec<u8> {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let Some(mut dh) = DefaultResolver.resolve_dh(&snow::params::DHChoice::Curve25519) else { return Vec::new() };
    dh.set(private);
    dh.pubkey().to_vec()
}

pub fn seal(t: &mut TransportState, plain: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![0u8; plain.len() + 17];
    out[0] = SEALED;
    let n = t.write_message(plain, &mut out[1..]).ok()?;
    out.truncate(n + 1);
    Some(out)
}

pub fn open(t: &mut TransportState, sealed: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![0u8; sealed.len()];
    let n = t.read_message(sealed, &mut out).ok()?;
    out.truncate(n);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev() -> SigningKey {
        SigningKey::from_bytes(&rand::random())
    }

    /// Run a full XX handshake; `tamper` may rewrite the responder's message 2 in flight.
    fn run(i_priv: &[u8], r_priv: &[u8], i_dev: &SigningKey, r_dev: &SigningKey, r_sig_dev: &SigningKey) -> Result<(Done, Done), &'static str> {
        let (hi, m1) = Handshake::initiate(i_priv, i_dev, r_dev.verifying_key(), None)?;
        let hr = Handshake::respond(r_priv, r_sig_dev, i_dev.verifying_key(), None)?;
        let (m2, hr) = hr.step(&m1)?;
        let (m3, hi) = hi.step(&m2.unwrap())?;
        let di = hi.ok().expect("initiator done after m2");
        let (none, dr) = hr.err().expect("responder waits for m3").step(&m3.unwrap())?;
        assert!(none.is_none());
        Ok((di, dr.ok().expect("responder done")))
    }

    #[test]
    fn handshake_binds_statics_and_seals() {
        let (i, r) = (new_static(), new_static());
        let (id, rd) = (dev(), dev());
        let (mut a, mut b) = run(&i.0, &r.0, &id, &rd, &rd).unwrap();
        assert_eq!(a.remote_static, r.1);
        assert_eq!(b.remote_static, i.1);
        let c = seal(&mut a.transport, b"hello").unwrap();
        assert!(!c.windows(5).any(|w| w == b"hello"));
        assert_eq!(open(&mut b.transport, &c[1..]).unwrap(), b"hello");
    }

    #[test]
    fn sas_code_is_symmetric_and_covers_every_input() {
        let (a, b) = ([[1u8; 32]; 3], [[2u8; 32]; 3]);
        let c = sas_code([&a[0], &a[1], &a[2]], [&b[0], &b[1], &b[2]]);
        assert_eq!(c.len(), 6);
        assert_eq!(c, sas_code([&b[0], &b[1], &b[2]], [&a[0], &a[1], &a[2]]));
        for i in 0..3 {
            let mut m = b;
            m[i] = [3u8; 32];
            assert_ne!(c, sas_code([&a[0], &a[1], &a[2]], [&m[0], &m[1], &m[2]]), "input {i} changes the code");
        }
        let commit = sas_commit(&a[2], &a[1], &a[0]);
        assert_ne!(commit, sas_commit(&[9u8; 32], &a[1], &a[0]), "a different nonce does not open the commitment");
    }

    #[test]
    fn substituted_static_fails_the_handshake() {
        // The relay swaps in its own static and signs it with its own key:
        // the initiator checks against the responder's listed device key.
        let (i, r) = (new_static(), new_static());
        let (id, rd, mitm) = (dev(), dev(), dev());
        assert_eq!(run(&i.0, &r.0, &id, &rd, &mitm).err(), Some("peer static is not signed by its device key"));

        // A genuine signature replayed next to a different static also fails.
        let real = run(&i.0, &r.0, &id, &rd, &rd).unwrap();
        let other = new_static();
        let (hi, m1) = Handshake::initiate(&i.0, &id, rd.verifying_key(), None).unwrap();
        let mut hr = Handshake::respond(&other.0, &rd, id.verifying_key(), None).unwrap();
        hr.my_sig = bind_sig(&rd, &real.0.remote_static); // signature over the real static
        let (m2, _) = hr.step(&m1).unwrap();
        assert_eq!(hi.step(&m2.unwrap()).err(), Some("peer static is not signed by its device key"));

        // A validly bound but different static is refused once one is pinned.
        let (hi, m1) = Handshake::initiate(&i.0, &id, rd.verifying_key(), Some(r.1.clone())).unwrap();
        let hr = Handshake::respond(&other.0, &rd, id.verifying_key(), None).unwrap();
        let (m2, _) = hr.step(&m1).unwrap();
        assert_eq!(hi.step(&m2.unwrap()).err(), Some("peer static differs from the pinned one"));
    }
}
