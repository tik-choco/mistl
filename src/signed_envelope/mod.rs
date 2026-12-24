//! Receive side of TC Signed Envelope v2 persistent records (`kind:
//! "record"`), per the protocol repository's
//! `docs/data-contracts/docs/signed-envelope-v2.md`. The test vectors in
//! `fixtures/` are copied from there. Room messages (`kind: "peer"`) are not
//! implemented: nothing in mistl receives them yet.
//!
//! v2 has its own signature domain and canonical JSON, unrelated to
//! [`crate::wiresign`]. Input that claims `v: 2` but fails here must never be
//! retried under the v1 rules.

mod json;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::DateTime;
use serde_json::{Map, Value};

use crate::identity::delegation::{self, DelegationV1};

const DOMAIN: &str = "tc-signed-envelope/v2\n";
/// Whole record as received, whitespace included.
const MAX_RECORD_BYTES: usize = 56 * 1024;
/// `type` / `collection` / `recordId`, in UTF-8 bytes.
const MAX_ID_BYTES: usize = 128;
const MAX_DELEGATION_BYTES: usize = 1024;
const MAX_FUTURE_MS: i64 = 300_000;

/// Why an envelope was rejected, using the reason codes of the shared vectors.
pub(crate) type Reject = &'static str;

/// Whether `wire` claims to be a v2 envelope. `2.0` counts too, as in JS.
pub(crate) fn claims_v2(wire: &Value) -> bool {
    wire.get("v").and_then(Value::as_f64) == Some(2.0)
}

/// A well-formed record whose signature may not have been checked yet.
#[derive(Debug)]
pub(crate) struct Record(Map<String, Value>);

impl Record {
    /// Checks everything that needs no cryptography: size, strict JSON, schema
    /// and the clock. Call [`Record::verify`] before trusting any field.
    pub(crate) fn parse(raw: &[u8], now_ms: i64) -> Result<Self, Reject> {
        if raw.len() > MAX_RECORD_BYTES {
            return Err("size");
        }
        let Value::Object(fields) = json::parse(raw)? else {
            return Err("schema");
        };
        if !valid_schema(&fields) {
            return Err("schema");
        }
        let record = Self(fields);
        if record.ts() > now_ms.saturating_add(MAX_FUTURE_MS) {
            return Err("future-ts");
        }
        Ok(record)
    }

    /// Verifies the signature by `fromId`, then the delegation (at the signed
    /// `ts`) or that the signer is the person. An invalid delegation rejects
    /// the whole record.
    pub(crate) fn verify(&self) -> Result<(), Reject> {
        let mut unsigned = self.0.clone();
        unsigned.remove("signature");
        let payload = format!("{DOMAIN}{}", json::canonical(&Value::Object(unsigned)));
        let signed = URL_SAFE_NO_PAD
            .decode(self.str("signature"))
            .is_ok_and(|sig| {
                crate::identity::verify(self.str("fromId"), payload.as_bytes(), &sig)
                    .unwrap_or(false)
            });
        if !signed {
            return Err("signature");
        }
        let Some(delegation) = self.0.get("delegation") else {
            return if self.str("personId") == self.str("fromId") {
                Ok(())
            } else {
                Err("person")
            };
        };
        let at = DateTime::from_timestamp_millis(self.ts()).ok_or("delegation")?;
        let delegation: DelegationV1 =
            serde_json::from_value(delegation.clone()).map_err(|_| "delegation")?;
        if delegation.root == self.str("personId")
            && delegation::verify(&delegation, at, Some(self.str("fromId")))
        {
            Ok(())
        } else {
            Err("delegation")
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    /// A string field that the schema guarantees.
    pub(crate) fn str(&self, key: &str) -> &str {
        self.0.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    pub(crate) fn ts(&self) -> i64 {
        self.0.get("ts").and_then(Value::as_i64).unwrap_or(i64::MAX)
    }
}

fn valid_schema(e: &Map<String, Value>) -> bool {
    let id = |key: &str| {
        e.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.len() <= MAX_ID_BYTES)
    };
    let did = |key: &str| {
        e.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| crate::identity::pubkey_from_did(s).is_ok())
    };
    let at_least =
        |key: &str, min: u64| e.get(key).and_then(Value::as_u64).is_some_and(|n| n >= min);
    e.get("v").and_then(Value::as_u64) == Some(2)
        && e.get("kind").and_then(Value::as_str) == Some("record")
        && id("type")
        && e.get("type")
            .and_then(Value::as_str)
            .is_some_and(valid_type)
        && at_least("ts", 0)
        && e.get("body").is_some_and(Value::is_object)
        && did("fromId")
        && did("personId")
        && e.get("signature")
            .and_then(Value::as_str)
            .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
            .is_some_and(|sig| sig.len() == 64)
        && e.get("delegation")
            .is_none_or(|d| d.is_object() && json::canonical(d).len() <= MAX_DELEGATION_BYTES)
        && ["roomId", "peerId", "toPeerId", "nonce"]
            .iter()
            .all(|key| !e.contains_key(*key))
        && id("collection")
        && id("recordId")
        && at_least("rev", 1)
        && matches!(e.get("op").and_then(Value::as_str), Some("put" | "delete"))
}

/// Lowercase segments joined by single colons, at least two of them.
fn valid_type(s: &str) -> bool {
    let lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    s.contains(':')
        && s.split(':').all(|segment| {
            segment.bytes().next().is_some_and(lower)
                && segment.bytes().all(|b| lower(b) || b == b'.' || b == b'-')
        })
}

/// Signs `envelope` (every field except `signature`) as v2, for tests.
#[cfg(test)]
pub(crate) fn sign_for_test(mut envelope: Value, identity: &crate::identity::Identity) -> Vec<u8> {
    let payload = format!("{DOMAIN}{}", json::canonical(&envelope));
    envelope["signature"] = Value::from(URL_SAFE_NO_PAD.encode(identity.sign(payload.as_bytes())));
    json::canonical(&envelope).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_shared_record_vectors() {
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/signed-envelope-v2.json")).unwrap();
        let mut checked = 0;
        for case in vectors["cases"].as_array().unwrap() {
            if case["context"]["channel"] != "record" {
                continue;
            }
            let id = &case["id"];
            let raw = case["input"].as_str().unwrap().as_bytes();
            let now = case["context"]["now"].as_i64().unwrap();
            let result = Record::parse(raw, now).and_then(|r| r.verify().map(|()| r));
            // Later steps (duplicates, rules of one `type`) belong to callers.
            let expected = case["expected"]["reason"].as_str().filter(|reason| {
                !matches!(
                    *reason,
                    "type"
                        | "duplicate-digest"
                        | "profile-authorisation"
                        | "profile-size"
                        | "avatar-authorisation"
                )
            });
            assert_eq!(result.as_ref().err().copied(), expected, "{id}");
            if let (Ok(record), Some(identity)) = (&result, case["expected"].get("identity")) {
                assert_eq!(record.str("fromId"), identity["leaf"], "{id}");
                assert_eq!(record.str("personId"), identity["person"], "{id}");
            }
            checked += 1;
        }
        assert_eq!(checked, 28);
    }

    #[test]
    fn a_peer_message_or_an_oversized_record_is_rejected() {
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/signed-envelope-v2.json")).unwrap();
        let peer = vectors["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == "valid-peer")
            .unwrap();
        let raw = peer["input"].as_str().unwrap().as_bytes();
        assert_eq!(Record::parse(raw, i64::MAX).unwrap_err(), "schema");
        assert_eq!(
            Record::parse(&vec![b' '; MAX_RECORD_BYTES + 1], 0).unwrap_err(),
            "size"
        );
    }
}
