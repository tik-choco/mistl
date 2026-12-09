//! Signed agentnet envelopes. Stateless checks precede the replay, rate and
//! membership gates. The signature covers the original JSON object in full.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hkdf::Hkdf;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use zeroize::Zeroize;

use crate::identity::{ED25519_DID_KEY_LEN, Identity, node_id_for_did};
use crate::wiresign::{sign_wire_from, verify_wire_from};

pub(super) const TAG: &str = "mistl-agentnet-v1";
pub(super) const MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_SKEW_MS: u64 = 10 * 60 * 1000;
pub(super) const BROADCAST: &str = "*";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Op {
    Hello,
    Revoke,
    Announce,
    Query,
    Publish,
    Board,
    Offer,
    Accept,
    Reject,
    Progress,
    Result,
    Error,
    Cancel,
    Ack,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reject {
    Oversized,
    NotOurs,
    UnknownOp,
    Malformed,
    Stale,
    NodeMismatch,
    DidMismatch,
    WrongRecipient,
    WrongNetwork,
    BadSignature,
}

#[derive(Debug)]
pub(super) struct Envelope<'a> {
    pub op: Op,
    pub from: &'a str,
    pub to: &'a str,
    pub id: &'a str,
    pub ts: u64,
    pub body: &'a Value,
}

pub(super) struct Prechecked {
    value: Value,
    op: Op,
}

impl Prechecked {
    pub fn signed(&self) -> &Value {
        &self.value
    }

    fn fields(&self) -> Envelope<'_> {
        Envelope {
            op: self.op,
            from: self.value["from"].as_str().expect("checked sender"),
            to: self.value["to"].as_str().expect("checked recipient"),
            id: self.value["id"].as_str().expect("checked id"),
            ts: self.value["ts"].as_u64().expect("checked timestamp"),
            body: &self.value["body"],
        }
    }

    pub fn replay_key(&self) -> (&str, &str) {
        let fields = self.fields();
        (fields.from, fields.id)
    }

    pub fn op(&self) -> Op {
        self.op
    }

    pub fn open(&self, cipher: &BodyCipher) -> Result<Value> {
        cipher.open(&self.value)
    }

    pub fn verify(&self) -> Result<Envelope<'_>, Reject> {
        if verify_wire_from(&self.value, "from").unwrap_or(false) {
            Ok(self.fields())
        } else {
            Err(Reject::BadSignature)
        }
    }
}

pub(super) fn fresh_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub(super) fn decode_local(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("locally encoded agentnet envelope")
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn did_shape(did: &str) -> bool {
    did.len() == ED25519_DID_KEY_LEN && did.starts_with("did:key:z")
}

/// Cheap tag prefilter for the process-wide transport handler.
pub(super) fn looks_like_agentnet(data: &[u8]) -> bool {
    data.len() <= MAX_BYTES && data.windows(TAG.len()).any(|part| part == TAG.as_bytes())
}

pub(super) fn build(
    identity: &Identity,
    op: Op,
    net: &str,
    to: &str,
    ts: u64,
    body: &impl Serialize,
) -> Result<Vec<u8>> {
    build_with_cipher(identity, op, net, to, ts, body, None)
}

pub(super) fn build_with_cipher(
    identity: &Identity,
    op: Op,
    net: &str,
    to: &str,
    ts: u64,
    body: &impl Serialize,
    cipher: Option<&BodyCipher>,
) -> Result<Vec<u8>> {
    let mut wire = json!({
        "t": TAG, "op": op, "net": net, "node": identity.node_id(),
        "from": identity.did(), "to": to, "id": fresh_id(), "ts": ts,
        "body": serde_json::to_value(body)?,
    });
    if let Some(cipher) = cipher {
        wire["body"] = cipher.seal(&wire)?;
    }
    sign_wire_from(&mut wire, identity, "from")?;
    let bytes = serde_json::to_vec(&wire)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "agentnet message exceeds {MAX_BYTES} bytes"
    );
    Ok(bytes)
}

pub(super) struct BodyCipher(Aes256Gcm);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sealed<'a> {
    nonce: &'a str,
    ciphertext: &'a str,
}

impl Sealed<'_> {
    fn decode(body: &Value) -> Result<([u8; 12], Vec<u8>)> {
        let sealed = Sealed::deserialize(body)?;
        let nonce = B64
            .decode(sealed.nonce)?
            .try_into()
            .ok()
            .context("invalid agentnet nonce")?;
        let ciphertext = B64.decode(sealed.ciphertext)?;
        ensure!(ciphertext.len() >= 16, "invalid agentnet ciphertext");
        Ok((nonce, ciphertext))
    }
}

pub(super) fn check_sealed(body: &Value) -> Result<()> {
    Sealed::decode(body).map(|_| ())
}

impl BodyCipher {
    pub fn new(secret: &[u8; 32]) -> Self {
        let mut key = [0; 32];
        Hkdf::<Sha256>::new(None, secret)
            .expand(b"agentnet/1 body", &mut key)
            .expect("32-byte HKDF output");
        let cipher = Aes256Gcm::new((&key).into());
        key.zeroize();
        Self(cipher)
    }

    fn aad(wire: &Value) -> Result<Vec<u8>> {
        serde_json::to_vec(&[
            &wire["net"],
            &wire["from"],
            &wire["to"],
            &wire["id"],
            &wire["ts"],
            &wire["op"],
        ])
        .context("encoding agentnet AAD")
    }

    fn seal(&self, wire: &Value) -> Result<Value> {
        let mut nonce = [0; 12];
        OsRng.fill_bytes(&mut nonce);
        let plaintext = serde_json::to_vec(&wire["body"])?;
        let ciphertext = self
            .0
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: &Self::aad(wire)?,
                },
            )
            .map_err(|_| anyhow!("encrypting agentnet body"))?;
        Ok(json!({ "nonce": B64.encode(nonce), "ciphertext": B64.encode(ciphertext) }))
    }

    fn open(&self, wire: &Value) -> Result<Value> {
        let (nonce, ciphertext) = Sealed::decode(&wire["body"])?;
        let plaintext = self
            .0
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &Self::aad(wire)?,
                },
            )
            .map_err(|_| anyhow!("invalid agentnet ciphertext"))?;
        let body: Value = serde_json::from_slice(&plaintext)?;
        ensure!(body.is_object(), "invalid agentnet body");
        Ok(body)
    }
}

pub(super) fn precheck(
    data: &[u8],
    sender: &str,
    ours: &str,
    joined: &str,
    now: u64,
) -> Result<Prechecked, Reject> {
    if data.len() > MAX_BYTES {
        return Err(Reject::Oversized);
    }
    if !looks_like_agentnet(data) {
        return Err(Reject::NotOurs);
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| Reject::Malformed)?;
    check_fields(&value, sender, ours, joined, Some(now)).map(|op| Prechecked { value, op })
}

pub(super) fn recorded(value: &Value, net: &str) -> Result<Prechecked> {
    ensure!(
        serde_json::to_vec(value)?.len() <= MAX_BYTES,
        "oversized signed envelope"
    );
    let node = value["node"].as_str().context("missing signed node ID")?;
    let to = value["to"]
        .as_str()
        .filter(|did| did_shape(did))
        .context("missing signed recipient DID")?;
    let op = check_fields(value, node, to, net, None)
        .map_err(|error| anyhow!("invalid signed envelope: {error:?}"))?;
    Ok(Prechecked {
        value: value.clone(),
        op,
    })
}

fn check_fields(
    value: &Value,
    sender: &str,
    ours: &str,
    joined: &str,
    now: Option<u64>,
) -> Result<Op, Reject> {
    if value["t"].as_str() != Some(TAG) {
        return Err(Reject::NotOurs);
    }
    let op = Op::deserialize(&value["op"]).map_err(|_| Reject::UnknownOp)?;
    let ts = value["ts"].as_u64().ok_or(Reject::Malformed)?;
    if now.is_some_and(|now| ts.abs_diff(now) > MAX_SKEW_MS) {
        return Err(Reject::Stale);
    }
    let node = value["node"].as_str().ok_or(Reject::Malformed)?;
    if node != sender {
        return Err(Reject::NodeMismatch);
    }
    let from = value["from"].as_str().ok_or(Reject::Malformed)?;
    if !did_shape(from) || node_id_for_did(from) != node {
        return Err(Reject::DidMismatch);
    }
    let to = value["to"].as_str().ok_or(Reject::Malformed)?;
    if to != ours && to != BROADCAST {
        return Err(Reject::WrongRecipient);
    }
    if value["net"].as_str() != Some(joined) {
        return Err(Reject::WrongNetwork);
    }
    if !value["id"].as_str().is_some_and(valid_id) || !value["body"].is_object() {
        return Err(Reject::Malformed);
    }
    Ok(op)
}
