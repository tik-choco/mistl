//! Noise channels whose static keys are bound to DIDs, shared by the MCP
//! gateway (`crate::mcp::secure`) and the peer sessions (`super::session`).
//!
//! A [`Domain`] keeps the users apart: it sets the prologue and the text that
//! binding signatures cover, so a transcript of one cannot be used in another.
//! A failed handshake or binding consumes the state.

use std::marker::PhantomData;

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};

const XX: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
pub const PAIR: &str = "Noise_XXpsk3_25519_ChaChaPoly_SHA256";
const IK: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
const MAX_PLAIN: usize = 12800;
const HANDSHAKE_LIMIT: usize = 1024;
pub const TAG: usize = 16;
/// The highest nonce is reserved by Noise.
const MAX_NONCE: u64 = u64::MAX;

pub trait Domain {
    /// Start of the prologue, including a version.
    const PROLOGUE: &'static [u8];
    /// Start of the text signed by the DID key.
    const BINDING: &'static str;
}

/// Length-prefixed, so different fields never give the same bytes.
pub fn prologue<D: Domain>(fields: &[&str]) -> Result<Vec<u8>> {
    let mut out = D::PROLOGUE.to_vec();
    for field in fields {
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

pub struct Handshake<D> {
    state: Option<HandshakeState>,
    role: Role,
    domain: PhantomData<fn() -> D>,
}

impl<D: Domain> Handshake<D> {
    /// XX without a pre-shared key: neither side knows the other's static key,
    /// so the result means nothing until [`Binding`] ties it to a DID.
    pub fn mutual(role: Role, prologue: &[u8], private: &[u8; 32]) -> Result<Self> {
        let b = Builder::new(XX.parse()?)
            .prologue(prologue)
            .local_private_key(private);
        Self::build(role, b)
    }
    /// [`Self::mutual`] with a known ephemeral key, to compare whole frames
    /// with test vectors.
    #[cfg(test)]
    pub fn mutual_with_ephemeral(
        role: Role,
        prologue: &[u8],
        private: &[u8; 32],
        ephemeral: &[u8; 32],
    ) -> Result<Self> {
        let b = Builder::new(XX.parse()?)
            .prologue(prologue)
            .local_private_key(private)
            .fixed_ephemeral_key_for_testing_only(ephemeral);
        Self::build(role, b)
    }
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
            domain: PhantomData,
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
        let n = state
            .read_message(message, &mut payload)
            .context("handshake message refused")?;
        ensure!(n <= 512, "handshake payload limit");
        self.state = Some(state);
        Ok(())
    }
    pub fn finish(mut self) -> Result<Binding<D>> {
        let state = self.state.take().context("handshake closed")?;
        ensure!(state.is_handshake_finished(), "handshake incomplete");
        let hash = state.get_handshake_hash().try_into()?;
        let static_key = state
            .get_remote_static()
            .context("missing remote static key")?
            .try_into()?;
        Ok(Binding {
            cipher: Cipher::new(state.into_stateless_transport_mode()?),
            hash,
            static_key,
            role: self.role,
            sent: false,
            peer_did: None,
            domain: PhantomData,
        })
    }
}

/// In-order transport: each side counts nonces implicitly, and any failure
/// closes the channel.
pub struct Cipher {
    state: Option<StatelessTransportState>,
    send: u64,
    receive: u64,
}

impl Cipher {
    fn new(state: StatelessTransportState) -> Self {
        Self {
            state: Some(state),
            send: 0,
            receive: 0,
        }
    }
    pub fn close(&mut self) {
        self.state = None;
    }
    pub fn is_closed(&self) -> bool {
        self.state.is_none()
    }
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let state = self.state.take().context("channel closed")?;
        ensure!(plaintext.len() <= MAX_PLAIN, "plaintext limit");
        let out = seal_at(&state, self.send, plaintext)?;
        self.send += 1;
        self.state = Some(state);
        Ok(out)
    }
    pub fn open(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let state = self.state.take().context("channel closed")?;
        ensure!(
            (TAG..=MAX_PLAIN + TAG).contains(&ciphertext.len()),
            "ciphertext limit"
        );
        let out = open_at(&state, self.receive, ciphertext)?;
        self.receive += 1;
        self.state = Some(state);
        Ok(out)
    }
    /// Switches to explicit nonces for a transport that may lose messages.
    /// Counting continues, so no nonce is used twice.
    pub fn into_datagram(self) -> Result<DatagramCipher> {
        Ok(DatagramCipher {
            state: self.state.context("channel closed")?,
            send: self.send,
            highest: self.receive,
            first: self.receive,
            seen: [0; WINDOW_WORDS],
        })
    }
}

fn seal_at(state: &StatelessTransportState, nonce: u64, plaintext: &[u8]) -> Result<Vec<u8>> {
    ensure!(nonce < MAX_NONCE, "nonces exhausted");
    let mut out = vec![0; plaintext.len() + TAG];
    let n = state.write_message(nonce, plaintext, &mut out)?;
    out.truncate(n);
    Ok(out)
}

fn open_at(state: &StatelessTransportState, nonce: u64, ciphertext: &[u8]) -> Result<Vec<u8>> {
    ensure!(nonce < MAX_NONCE, "nonces exhausted");
    let mut out = vec![0; ciphertext.len()];
    let n = state
        .read_message(nonce, ciphertext, &mut out)
        .context("message does not decrypt")?;
    out.truncate(n);
    Ok(out)
}

const WINDOW_WORDS: usize = 32;
/// Messages this far behind the newest one are refused.
pub const REPLAY_WINDOW: u64 = 64 * WINDOW_WORDS as u64;

/// Transport with the nonce sent along. A message that does not verify changes
/// nothing: anyone in the room can send one, so it must not end the session.
pub struct DatagramCipher {
    state: StatelessTransportState,
    send: u64,
    /// One past the highest nonce accepted so far.
    highest: u64,
    /// Nonces below this were used before the switch.
    first: u64,
    seen: [u64; WINDOW_WORDS],
}

impl DatagramCipher {
    pub fn sent(&self) -> u64 {
        self.send
    }
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<(u64, Vec<u8>)> {
        let nonce = self.send;
        let out = seal_at(&self.state, nonce, plaintext)?;
        self.send += 1;
        Ok((nonce, out))
    }
    pub fn open(&mut self, nonce: u64, ciphertext: &[u8]) -> Result<Vec<u8>> {
        ensure!(ciphertext.len() >= TAG, "ciphertext limit");
        ensure!(self.is_fresh(nonce), "replayed message");
        let out = open_at(&self.state, nonce, ciphertext)?;
        self.mark(nonce);
        Ok(out)
    }
    fn is_fresh(&self, nonce: u64) -> bool {
        if nonce < self.first {
            return false;
        }
        if nonce >= self.highest {
            return true;
        }
        self.highest - nonce <= REPLAY_WINDOW && self.word(nonce) & (1 << (nonce % 64)) == 0
    }
    fn word(&self, nonce: u64) -> u64 {
        self.seen[(nonce / 64) as usize % WINDOW_WORDS]
    }
    fn mark(&mut self, nonce: u64) {
        if nonce >= self.highest {
            // Forget old nonces whose slots the newly covered ones take over.
            if nonce - self.highest >= REPLAY_WINDOW {
                self.seen = [0; WINDOW_WORDS];
            } else {
                for n in self.highest..=nonce {
                    self.seen[(n / 64) as usize % WINDOW_WORDS] &= !(1 << (n % 64));
                }
            }
            self.highest = nonce + 1;
        }
        self.seen[(nonce / 64) as usize % WINDOW_WORDS] |= 1 << (nonce % 64);
    }
}

fn binding_bytes<D: Domain>(hash: &[u8; 32], role: Role) -> Vec<u8> {
    let mut out = format!("{}|{}\0", D::BINDING, role.label()).into_bytes();
    out.extend_from_slice(hash);
    out
}

/// The transport cannot be extracted until both identity bindings succeed.
pub struct Binding<D> {
    cipher: Cipher,
    hash: [u8; 32],
    static_key: [u8; 32],
    role: Role,
    sent: bool,
    peer_did: Option<String>,
    domain: PhantomData<fn() -> D>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    v: u8,
    did: String,
    sig: String,
}

impl<D: Domain> Binding<D> {
    pub fn local(&mut self, did: &str, sign: impl FnOnce(&[u8]) -> Vec<u8>) -> Result<Vec<u8>> {
        let result = (|| {
            ensure!(!self.sent, "binding already sent");
            let sig = sign(&binding_bytes::<D>(&self.hash, self.role));
            ensure!(sig.len() == 64, "invalid binding signature");
            let data = serde_json::to_vec(&Proof {
                v: 1,
                did: did.to_owned(),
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
            ensure!(self.peer_did.is_none(), "binding already accepted");
            ensure!(sealed.len() <= 1024 + TAG, "binding limit");
            let plain = self.cipher.open(sealed)?;
            let proof: Proof = serde_json::from_slice(&plain).context("invalid binding shape")?;
            // The engine rejects padding and non-canonical trailing bits.
            let sig = B64.decode(&proof.sig).context("invalid binding shape")?;
            ensure!(proof.v == 1 && sig.len() == 64, "invalid binding shape");
            let did = proof.did.as_str();
            ensure!(expected.is_none_or(|e| e == did), "unexpected DID");
            let signed = binding_bytes::<D>(&self.hash, self.role.peer());
            ensure!(
                crate::identity::verify(did, &signed, &sig).context("invalid binding DID")?,
                "invalid binding signature"
            );
            self.peer_did = Some(did.to_owned());
            Ok(())
        })();
        if result.is_err() {
            self.cipher.close();
        }
        result
    }
    #[cfg(test)]
    pub fn hash(&self) -> [u8; 32] {
        self.hash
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
