//! The four stored `tc-chat:*` wires (post, reaction, post-edit, post-delete)
//! in both of their signed forms, read into one flat shape with the v1 field
//! names. The mapping is tc-chat's `docs/wire-formats.md` /
//! `src/lib/postEnvelope.ts`:
//!
//! - **v1**: a flat wire signed per [`crate::wiresign`]. `roomId` was added
//!   later, so wires without it are still accepted; one naming another room is
//!   not.
//! - **v2**: a Signed Envelope v2 record. `collection` is
//!   `tc-chat:room:<room id>`, `recordId` the id, `ts` the timestamp, and
//!   `body` the remaining fields. Edits and deletes are records of their own,
//!   so `rev` is always 1 and `op` always `put`.

use serde_json::{Map, Value};

use super::{WIRE_POST, WIRE_POST_DELETE, WIRE_POST_EDIT, WIRE_REACTION};
use crate::identity::{ResolvedSender, resolve_verified_sender};
use crate::signed_envelope::{Record, claims_v2};

const COLLECTION_PREFIX: &str = "tc-chat:room:";
/// Fields taken from the envelope itself; a v2 body must not restate them.
const ENVELOPE_FIELDS: [&str; 6] = ["type", "id", "roomId", "fromId", "timestamp", "signature"];

/// A wire of one room whose signature may not have been checked yet.
pub(crate) struct ChatWire {
    /// The wire's fields under their v1 names.
    pub fields: Map<String, Value>,
    /// The signed original, when it is v2.
    record: Option<Record>,
}

impl ChatWire {
    /// Reads a wire that arrived in `room`: `value` is `raw` parsed. `None`
    /// when it is malformed or names another room. A malformed v2 wire is
    /// never read as v1. Call [`ChatWire::verify`] before trusting it.
    pub fn read(raw: &[u8], value: &Value, room: &str, now_ms: i64) -> Option<Self> {
        let wire = Self::decode(raw, value, now_ms)?;
        let in_room = wire
            .fields
            .get("roomId")
            .is_none_or(|named| named.as_str() == Some(room));
        (in_room && is_stored_type(wire.str("type"))).then_some(wire)
    }

    /// Reads a wire back from the log, where only wires that passed
    /// [`ChatWire::read`] and [`ChatWire::verify`] are stored.
    pub fn stored(value: &Value) -> Option<Self> {
        Self::decode(value.to_string().as_bytes(), value, i64::MAX)
    }

    fn decode(raw: &[u8], value: &Value, now_ms: i64) -> Option<Self> {
        if !claims_v2(value) {
            return Some(Self {
                fields: value.as_object()?.clone(),
                record: None,
            });
        }
        // Parsed again from the bytes: `value` hides duplicate keys.
        let record = Record::parse(raw, now_ms).ok()?;
        Some(Self {
            fields: flatten(&record)?,
            record: Some(record),
        })
    }

    /// Whether the author's signature (and, for v2, any grant or delegation) is valid.
    pub fn verify(&self) -> bool {
        match &self.record {
            Some(record) => record.verify().is_ok(),
            None => super::verify_wire(&self.fields),
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }

    /// Who sent this already verified wire. Only a v2 grant names a person
    /// other than the signer, and only while it still verifies (a later
    /// revocation also covers stored wires).
    pub fn sender(&self) -> Option<ResolvedSender> {
        let leaf = self.str("fromId")?;
        match &self.record {
            Some(record) => {
                let root = (record.get("grant").is_some() && record.verify().is_ok())
                    .then(|| record.person().to_string());
                Some(ResolvedSender {
                    id: root.clone().unwrap_or_else(|| leaf.to_string()),
                    leaf: leaf.to_string(),
                    root,
                    legacy_delegation: record.get("delegation").is_some(),
                })
            }
            None => Some(resolve_verified_sender(
                &Value::Object(self.fields.clone()),
                leaf,
                chrono::Utc::now(),
            )),
        }
    }
}

fn is_stored_type(wire_type: Option<&str>) -> bool {
    matches!(
        wire_type,
        Some(WIRE_POST | WIRE_REACTION | WIRE_POST_EDIT | WIRE_POST_DELETE)
    )
}

fn flatten(record: &Record) -> Option<Map<String, Value>> {
    let room = record.str("collection").strip_prefix(COLLECTION_PREFIX)?;
    let mut fields = record.get("body")?.as_object()?.clone();
    if record.str("op") != "put"
        || record.get("rev")?.as_u64() != Some(1)
        || ENVELOPE_FIELDS.iter().any(|key| fields.contains_key(*key))
    {
        return None;
    }
    for (name, value) in [
        ("type", record.get("type")?.clone()),
        ("id", record.get("recordId")?.clone()),
        ("roomId", Value::from(room)),
        ("fromId", record.get("fromId")?.clone()),
        ("timestamp", record.get("ts")?.clone()),
        ("signature", record.get("signature")?.clone()),
    ] {
        fields.insert(name.to_string(), value);
    }
    Some(fields)
}

/// The id used to deduplicate a wire: `recordId` for v2, `id` for v1.
pub(super) fn wire_id(value: &Value) -> Option<&str> {
    let key = if claims_v2(value) { "recordId" } else { "id" };
    value.get(key)?.as_str()
}
