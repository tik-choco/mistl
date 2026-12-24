use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::Result;

const DID_PREFIX: &str = "did:key:z";
const CODEC: [u8; 2] = [0xed, 1];

/// Decode an Ed25519 did:key and check canonical encoding and point order.
pub fn verifying_key(did: &str) -> Result<VerifyingKey> {
    if did.len() != 56 {
        return Err("schema");
    }
    let mut bytes = [0; 34];
    let size = bs58::decode(did.strip_prefix(DID_PREFIX).ok_or("schema")?)
        .onto(&mut bytes)
        .map_err(|_| "schema")?;
    if size != bytes.len() || bytes[..2] != CODEC {
        return Err("schema");
    }
    let compressed: [u8; 32] = bytes[2..].try_into().map_err(|_| "schema")?;
    let mut y = compressed;
    y[31] &= 0x7f;
    let mut modulus = [0xff; 32];
    modulus[0] = 0xed;
    modulus[31] = 0x7f;
    if y.iter().rev().cmp(modulus.iter().rev()).is_ge() {
        return Err("schema");
    }
    let key = VerifyingKey::from_bytes(&compressed).map_err(|_| "schema")?;
    if key.is_weak() {
        return Err("schema");
    }
    Ok(key)
}

pub fn from_key(key: &VerifyingKey) -> Result<String> {
    let mut bytes = [0; 34];
    bytes[..2].copy_from_slice(&CODEC);
    bytes[2..].copy_from_slice(key.as_bytes());
    let did = format!("{DID_PREFIX}{}", bs58::encode(bytes).into_string());
    verifying_key(&did)?;
    Ok(did)
}

/// Verify a raw 64-byte Ed25519 signature with dalek's strict verifier.
pub fn verify(did: &str, message: &[u8], signature: &[u8]) -> Result<()> {
    let key = verifying_key(did)?;
    let signature = Signature::from_slice(signature).map_err(|_| "schema")?;
    verify_signature(&key, message, &signature)
}

pub(crate) fn signature(text: &str) -> Result<Signature> {
    if text.len() != 86 {
        return Err("schema");
    }
    let mut bytes = [0; 64];
    let length = URL_SAFE_NO_PAD
        .decode_slice(text, &mut bytes)
        .map_err(|_| "schema")?;
    if length != bytes.len() || URL_SAFE_NO_PAD.encode(bytes) != text {
        return Err("schema");
    }
    Ok(Signature::from_bytes(&bytes))
}

pub(crate) fn verify_signature(
    key: &VerifyingKey,
    message: &[u8],
    signature: &Signature,
) -> Result<()> {
    key.verify_strict(message, signature)
        .map_err(|_| "signature")
}

pub(crate) fn sign(
    key: &VerifyingKey,
    message: &[u8],
    sign: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Result<Signature> {
    let signature = Signature::from_slice(&sign(message)).map_err(|_| "schema")?;
    verify_signature(key, message, &signature)?;
    Ok(signature)
}

pub(crate) fn encode_signature(signature: &Signature) -> String {
    URL_SAFE_NO_PAD.encode(signature.to_bytes())
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
