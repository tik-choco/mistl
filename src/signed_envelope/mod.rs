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
use mist_auth::grant::{Context, Relationship};
use serde_json::{Map, Value};

use crate::identity::delegation::{self, DelegationV1};

const DOMAIN: &str = "tc-signed-envelope/v2\n";
/// Whole record as received, whitespace included.
const MAX_RECORD_BYTES: usize = 56 * 1024;
/// `type` / `collection` / `recordId`, in UTF-8 bytes.
const MAX_ID_BYTES: usize = 128;
const MAX_DELEGATION_BYTES: usize = 1024;
const MAX_FUTURE_MS: i64 = 300_000;
const MAX_GRANT_BYTES: usize = 2048;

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

    /// The person callers may attribute a verified record to: `personId` when
    /// the signer is the person or holds a grant; an old delegation leaves it
    /// at the signer.
    pub(crate) fn person(&self) -> &str {
        if self.0.contains_key("delegation") {
            self.str("fromId")
        } else {
            self.str("personId")
        }
    }

    /// Checks the record's `grant` at the signed `ts`, against the revocations
    /// and successions known now. `room` is where a type that does not name
    /// its room was received.
    fn verify_grant(&self, grant: &Value, room: Option<&str>) -> Option<()> {
        let chat_room = || {
            self.str("collection")
                .strip_prefix("tc-chat:room:")
                .map(escape_segment)
        };
        let (purpose, action, resource) = match self.str("type") {
            "tc-chat:post" | "tc-chat:reaction" | "tc-chat:post-edit" | "tc-chat:post-delete" => {
                ("chat", "post", chat_room()?)
            }
            "tc:profile" | "mistseed:achievements" => ("profile", "publish", "*".to_string()),
            "tc:avatar" => ("profile", "publish", escape_segment(room?)),
            _ => return None,
        };
        let grant = mist_auth::grant::check_shape(json::canonical(grant).as_bytes()).ok()?;
        let [link] = grant.links() else {
            return None;
        };
        if link.relationship != Relationship::Device
            || link.issuer != self.str("personId")
            || link.audience != self.str("fromId")
            || crate::auth_state::blocked()
        {
            return None;
        }
        // Only consulted for a grant restricted to named verifiers.
        let verifier = link
            .verifiers
            .as_ref()
            .and_then(|_| crate::identity::stored_did())
            .unwrap_or_default();
        let ctx = Context {
            at: self.ts(),
            time_proven: false,
            holder: self.str("fromId"),
            verifier: &verifier,
            purpose,
            action,
            resource: &resource,
            trusted_roots: &[],
        };
        crate::auth_state::with(|states| grant.verify(&ctx, states))
            .ok()
            .map(|_| ())
    }

    /// Verifies the signature by `fromId`, then the grant or delegation (at
    /// the signed `ts`) or that the signer is the person. An invalid one
    /// rejects the whole record.
    pub(crate) fn verify(&self) -> Result<(), Reject> {
        self.verify_in(None)
    }

    /// [`Record::verify`] for a record received in `room`.
    pub(crate) fn verify_in(&self, room: Option<&str>) -> Result<(), Reject> {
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
        if let Some(grant) = self.0.get("grant") {
            return self.verify_grant(grant, room).ok_or("grant");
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
        && e.get("grant").is_none_or(|g| {
            g.is_object()
                && json::canonical(g).len() <= MAX_GRANT_BYTES
                && !e.contains_key("delegation")
        })
        && ["roomId", "peerId", "toPeerId", "nonce"]
            .iter()
            .all(|key| !e.contains_key(*key))
        && id("collection")
        && id("recordId")
        && at_least("rev", 1)
        && matches!(e.get("op").and_then(Value::as_str), Some("put" | "delete"))
}

/// `text` as one resource segment: bytes outside `A-Za-z0-9._~:-` as `%XX`.
fn escape_segment(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"._~:-".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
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
    fn a_grant_names_the_person_or_rejects_the_record() {
        crate::auth_state::init_for_test();
        use crate::identity::grants;
        use mist_auth::grant::Purpose;

        let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
        let now = 1_800_000_000_000_i64;
        let grant = |purpose| {
            grants::issue(&root, leaf.did(), purpose, 86_400_000, now)
                .unwrap()
                .as_json()
                .clone()
        };
        let check = |kind: &str, grant: Value, ts: i64| -> Result<(), Reject> {
            let envelope = serde_json::json!({
                "v": 2, "kind": "record", "type": kind, "ts": ts, "body": {},
                "fromId": leaf.did(), "personId": root.did(), "grant": grant,
                "collection": "tc-chat:room:a b", "recordId": "r", "rev": 1, "op": "put",
            });
            let record = Record::parse(&sign_for_test(envelope, &leaf), ts)?;
            record.verify()?;
            assert_eq!(record.person(), root.did());
            Ok(())
        };

        assert_eq!(check("tc-chat:post", grant(Purpose::Chat), now), Ok(()));
        assert_eq!(check("tc:profile", grant(Purpose::Profile), now), Ok(()));
        for (kind, purpose, ts) in [
            ("tc-chat:post", Purpose::Profile, now),
            ("tc-chat:post", Purpose::Chat, now + 86_400_000),
            ("tc:unknown", Purpose::Chat, now),
            ("tc:avatar", Purpose::Profile, now),
        ] {
            assert_eq!(check(kind, grant(purpose), ts), Err("grant"), "{kind}");
        }
        assert_eq!(escape_segment("a b/c"), "a%20b%2Fc");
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
