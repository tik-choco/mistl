//! MCP parameters of the shared Noise channel ([`crate::net::noise`]): the
//! pairing code, its room and PSK, and the MCP-only prologue and binding labels.

use anyhow::{Result, ensure};
use hkdf::Hkdf;
use rand::{RngCore, rngs::OsRng};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::net::noise::{self, PAIR};
pub use crate::net::noise::{Cipher, Role};

/// Separates MCP transcripts from every other user of the shared channel.
pub enum Mcp {}

impl noise::Domain for Mcp {
    const PROLOGUE: &'static [u8] = b"mist-mcp/secure-channel\x00\x01";
    const BINDING: &'static str = "mist-mcp/secure-channel/v1/binding";
}

pub type Handshake = noise::Handshake<Mcp>;

const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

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
    noise::prologue::<Mcp>(&[room, initiator, responder])
}
