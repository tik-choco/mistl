//! Historical agreement records and offline verification of the signed pair.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::task::{Offer, Terms, digest};
use super::wire::{self, BodyCipher, Op};
use super::{GLOBAL, now_ms, store::Store, valid_net};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    Caller,
    Provider,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum OutcomeKind {
    Result,
    Error,
    Cancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outcome {
    pub kind: OutcomeKind,
    pub code: Option<String>,
    pub envelope_digest: Option<String>,
}

impl Outcome {
    pub fn from_reply(op: Op, body: &Value, signed: &Value) -> Self {
        let code = body["code"].as_str();
        Self {
            kind: match (op, code) {
                (Op::Result, _) => OutcomeKind::Result,
                (Op::Error, Some("cancelled")) => OutcomeKind::Cancel,
                (Op::Error, _) => OutcomeKind::Error,
                _ => unreachable!("terminal reply"),
            },
            code: code.map(str::to_owned),
            envelope_digest: Some(digest(signed)),
        }
    }

    pub fn cancelled(code: &str, signed: Option<&Value>) -> Self {
        Self {
            kind: OutcomeKind::Cancel,
            code: Some(code.into()),
            envelope_digest: signed.map(digest),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    v: u8,
    pub net: String,
    pub task: String,
    pub role: Role,
    pub recorded_ms: u64,
    pub terms: Terms,
    pub offer: Value,
    pub accept: Value,
    pub outcome: Option<Outcome>,
}

impl Record {
    pub fn new(role: Role, task: &str, terms: &Terms, offer: Value, accept: Value) -> Self {
        Self {
            v: 1,
            net: offer["net"].as_str().expect("checked offer network").into(),
            task: task.into(),
            role,
            recorded_ms: now_ms(),
            terms: terms.clone(),
            offer,
            accept,
            outcome: None,
        }
    }

    pub fn finish(&mut self, outcome: Outcome) {
        self.recorded_ms = now_ms();
        self.outcome = Some(outcome);
    }

    /// Returns whether we could validate the terms behind the two signatures.
    pub fn verify(&self, cipher: Option<&BodyCipher>) -> Result<bool> {
        ensure!(self.v == 1, "unsupported agreement record version");
        ensure!(valid_net(&self.net), "invalid agreement network");
        ensure!(wire::valid_id(&self.task), "invalid agreement task ID");
        let offer_wire = wire::recorded(&self.offer, &self.net).context("checking offer wire")?;
        let accept_wire =
            wire::recorded(&self.accept, &self.net).context("checking accept wire")?;
        let verify = |label, error| anyhow!("invalid {label} envelope signature: {error:?}");
        let offer = offer_wire.verify().map_err(|err| verify("offer", err))?;
        let accept = accept_wire.verify().map_err(|err| verify("accept", err))?;
        ensure!(
            offer.op == Op::Offer
                && accept.op == Op::Accept
                && offer.from == accept.to
                && offer.to == accept.from
                && offer.from != offer.to,
            "offer and accept must be between the same caller and provider"
        );
        let clear_offer;
        let clear_accept;
        let (offer, accept) = if self.net == GLOBAL {
            (offer.body, accept.body)
        } else if let Some(cipher) = cipher {
            clear_offer = offer_wire.open(cipher).context("decrypting offer")?;
            clear_accept = accept_wire.open(cipher).context("decrypting accept")?;
            (&clear_offer, &clear_accept)
        } else {
            wire::check_sealed(offer.body).context("checking encrypted offer")?;
            wire::check_sealed(accept.body).context("checking encrypted accept")?;
            return Ok(false);
        };
        let offer = Offer::deserialize(offer).context("invalid signed offer body")?;
        ensure!(
            offer.task == self.task && accept["task"].as_str() == Some(&self.task),
            "agreement task does not match the signed offer and accept"
        );
        ensure!(
            accept["terms_digest"].as_str() == Some(offer.terms_digest().as_str()),
            "accept terms digest does not match the signed offer"
        );
        ensure!(
            offer.terms == self.terms,
            "display terms do not match the signed offer"
        );
        Ok(true)
    }
}

pub(crate) fn verify_file(path: &Path) -> Result<Value> {
    const MAX_FILE_BYTES: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("opening agreement {}", path.display()))?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES,
        "agreement file exceeds 1 MiB"
    );
    let record: Record = serde_json::from_slice(&bytes).context("reading agreement JSON")?;
    let cipher = if record.net == GLOBAL {
        None
    } else {
        Store::saved_cipher(&crate::runtime::dir_path(false)?, &record.net)?
    };
    let terms_verified = record.verify(cipher.as_ref())?;
    Ok(json!({
        "net": record.net, "task": record.task,
        "signatures_verified": true, "terms_verified": terms_verified,
    }))
}
