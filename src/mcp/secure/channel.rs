//! Noise handshakes and DID bindings. All failures consume the state.

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hkdf::Hkdf;
use rand::{RngCore, rngs::OsRng};
use serde::Serialize;
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, TransportState};
use zeroize::Zeroizing;

use super::wire::{decode_base64, exact_keys, parse};

const PAIR: &str = "Noise_XXpsk3_25519_ChaChaPoly_SHA256";
const IK: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const MAX_PLAIN: usize = 12800;
const HANDSHAKE_LIMIT: usize = 1024;
const TAG: usize = 16;

pub fn generate_code() -> String {
    // Each of the 26 symbols contains five independent bits (130 bits).
    let mut bytes = Zeroizing::new([0u8; 26]);
    OsRng.fill_bytes(bytes.as_mut());
    bytes
        .iter()
        .map(|b| ALPHABET[(b & 31) as usize] as char)
        .collect()
}

pub fn normalize_code(code: &str) -> Result<String> {
    let n: String = code
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        })
        .collect();
    ensure!(
        (26..=64).contains(&n.len()) && n.bytes().all(|b| ALPHABET.contains(&b)),
        "invalid pairing code"
    );
    Ok(n)
}

pub fn pairing_room(code: &str) -> Result<String> {
    let code = Zeroizing::new(normalize_code(code)?);
    let mut hash = Sha256::new();
    hash.update(b"mist-mcp/v1/pair-room|");
    hash.update(code.as_bytes());
    Ok(format!(
        "mcp-pair-v1-{}",
        hex::encode(&hash.finalize()[..16])
    ))
}

pub fn psk(code: &str) -> Result<Zeroizing<[u8; 32]>> {
    let code = Zeroizing::new(normalize_code(code)?);
    let hk = Hkdf::<Sha256>::new(
        Some(b"mist-mcp/secure-channel/v1/pair-psk-salt"),
        code.as_bytes(),
    );
    let mut out = Zeroizing::new([0u8; 32]);
    hk.expand(
        format!("mist-mcp/secure-channel/v1/pair-psk|{PAIR}").as_bytes(),
        out.as_mut(),
    )
    .map_err(|_| anyhow::anyhow!("PSK derivation failed"))?;
    Ok(out)
}

pub fn prologue(room: &str, initiator: &str, responder: &str) -> Result<Vec<u8>> {
    let mut out = b"mist-mcp/secure-channel\x00\x01".to_vec();
    for field in [room, initiator, responder] {
        ensure!((1..=512).contains(&field.len()), "invalid prologue field");
        out.extend_from_slice(&(field.len() as u16).to_be_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    Ok(out)
}

#[derive(Clone, Copy)]
pub enum Role {
    Initiator,
    Responder,
}

impl Role {
    fn label(self) -> &'static str {
        match self {
            Self::Initiator => "initiator",
            Self::Responder => "responder",
        }
    }
    fn peer(self) -> Self {
        match self {
            Self::Initiator => Self::Responder,
            Self::Responder => Self::Initiator,
        }
    }
}

pub struct Handshake {
    state: Option<HandshakeState>,
    role: Role,
}

impl Handshake {
    pub fn pair(role: Role, prologue: &[u8], private: &[u8; 32], psk: &[u8; 32]) -> Result<Self> {
        let b = Builder::new(PAIR.parse()?)
            .prologue(prologue)
            .local_private_key(private)
            .psk(3, psk);
        Self::build(role, b)
    }
    /// IK: the initiator (provider) pins the responder's static key from
    /// pairing; the responder (gateway) learns the initiator's static key
    /// from message one and must authorize it with a ticket afterwards.
    pub fn reconnect(
        role: Role,
        prologue: &[u8],
        private: &[u8; 32],
        peer: Option<&[u8; 32]>,
    ) -> Result<Self> {
        let b = Builder::new(IK.parse()?)
            .prologue(prologue)
            .local_private_key(private);
        let b = match (role, peer) {
            (Role::Initiator, Some(peer)) => b.remote_public_key(peer),
            (Role::Responder, None) => b,
            _ => anyhow::bail!("invalid reconnect parameters"),
        };
        Self::build(role, b)
    }
    fn build(role: Role, b: Builder<'_>) -> Result<Self> {
        let state = match role {
            Role::Initiator => b.build_initiator()?,
            Role::Responder => b.build_responder()?,
        };
        Ok(Self {
            state: Some(state),
            role,
        })
    }
    pub fn write(&mut self) -> Result<Vec<u8>> {
        let mut state = self.state.take().context("handshake closed")?;
        let mut output = vec![0; HANDSHAKE_LIMIT];
        let n = state.write_message(&[], &mut output)?;
        output.truncate(n);
        self.state = Some(state);
        Ok(output)
    }
    pub fn read(&mut self, message: &[u8]) -> Result<()> {
        let mut state = self.state.take().context("handshake closed")?;
        ensure!(message.len() <= HANDSHAKE_LIMIT, "handshake message limit");
        let mut payload = [0; HANDSHAKE_LIMIT];
        let n = state.read_message(message, &mut payload)?;
        ensure!(n <= 512, "handshake payload limit");
        self.state = Some(state);
        Ok(())
    }
    pub fn finish(mut self) -> Result<Binding> {
        let state = self.state.take().context("handshake closed")?;
        ensure!(state.is_handshake_finished(), "handshake incomplete");
        let hash = state.get_handshake_hash().try_into()?;
        let static_key = state
            .get_remote_static()
            .context("missing remote static key")?
            .try_into()?;
        Ok(Binding {
            cipher: Cipher(Some(state.into_transport_mode()?)),
            hash,
            static_key,
            role: self.role,
            sent: false,
            peer_did: None,
        })
    }
}

pub struct Cipher(Option<TransportState>);

impl Cipher {
    pub fn close(&mut self) {
        self.0 = None;
    }
    pub fn is_closed(&self) -> bool {
        self.0.is_none()
    }
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut state = self.0.take().context("channel closed")?;
        ensure!(plaintext.len() <= MAX_PLAIN, "plaintext limit");
        let mut out = vec![0; plaintext.len() + TAG];
        let n = state.write_message(plaintext, &mut out)?;
        out.truncate(n);
        self.0 = Some(state);
        Ok(out)
    }
    pub fn open(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let mut state = self.0.take().context("channel closed")?;
        ensure!(
            (TAG..=MAX_PLAIN + TAG).contains(&ciphertext.len()),
            "ciphertext limit"
        );
        let mut out = vec![0; ciphertext.len()];
        let n = state.read_message(ciphertext, &mut out)?;
        out.truncate(n);
        self.0 = Some(state);
        Ok(out)
    }
}

fn binding_bytes(hash: &[u8; 32], role: Role) -> Vec<u8> {
    let mut out = format!("mist-mcp/secure-channel/v1/binding|{}\0", role.label()).into_bytes();
    out.extend_from_slice(hash);
    out
}

/// The transport cannot be extracted until both identity bindings succeed.
pub struct Binding {
    cipher: Cipher,
    hash: [u8; 32],
    static_key: [u8; 32],
    role: Role,
    sent: bool,
    peer_did: Option<String>,
}

impl Binding {
    pub fn local(&mut self, did: &str, sign: impl FnOnce(&[u8]) -> Vec<u8>) -> Result<Vec<u8>> {
        let result = (|| {
            ensure!(!self.sent, "binding already sent");
            let sig = sign(&binding_bytes(&self.hash, self.role));
            ensure!(sig.len() == 64, "invalid binding signature");
            #[derive(Serialize)]
            struct Proof<'a> {
                v: u8,
                did: &'a str,
                sig: String,
            }
            let data = serde_json::to_vec(&Proof {
                v: 1,
                did,
                sig: B64.encode(sig),
            })?;
            ensure!(data.len() <= 1024, "binding limit");
            self.cipher.seal(&data)
        })();
        if result.is_ok() {
            self.sent = true;
        } else {
            self.cipher.close();
        }
        result
    }
    pub fn accept(&mut self, sealed: &[u8], expected: Option<&str>) -> Result<()> {
        let result = (|| {
            ensure!(
                self.peer_did.is_none() && sealed.len() <= 1024 + TAG,
                "invalid binding"
            );
            let body = parse(&self.cipher.open(sealed)?)?;
            ensure!(
                exact_keys(&body, &["v", "did", "sig"]) && body["v"] == 1,
                "invalid binding"
            );
            let did = body["did"].as_str().context("invalid DID")?;
            ensure!(expected.is_none_or(|e| e == did), "unexpected DID");
            let sig = decode_base64(body["sig"].as_str().context("invalid signature")?)?;
            ensure!(
                sig.len() == 64
                    && crate::identity::verify(
                        did,
                        &binding_bytes(&self.hash, self.role.peer()),
                        &sig
                    )?,
                "invalid binding"
            );
            self.peer_did = Some(did.to_owned());
            Ok(())
        })();
        if result.is_err() {
            self.cipher.close();
        }
        result
    }
    pub fn finish(self) -> Result<(Cipher, String, [u8; 32])> {
        ensure!(self.sent && !self.cipher.is_closed(), "binding incomplete");
        Ok((
            self.cipher,
            self.peer_did.context("binding incomplete")?,
            self.static_key,
        ))
    }
}
