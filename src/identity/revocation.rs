//! Revocation documents for delegations this identity issued as root, in
//! the mistsign CLI's `tc-sign:revocation` v1 format (tik-choco/tc-sign
//! `docs/DESIGN.md` §7.2; policy: tcr TCR-75 "委任の失効").
//!
//! A mistsign key linked with `mistl key link-mistsign` carries a delegation
//! from this identity, so only this identity can sign the document that
//! revokes it. The daemon signs it, so the root key never leaves mistl.
//! Verifiers apply the document offline with `mistl verify --revocations
//! FILE` (= `mistsign verify`), the mistsign library or the verification
//! page: signatures with a delegation from this root to a revoked leaf stay
//! valid only when a verified RFC 3161 timestamp shows they predate
//! `revokedAt`.
//!
//! The document is a signed wire (same signing payload as
//! [`crate::wiresign`]):
//!
//! ```json
//! {"type":"tc-sign:revocation","v":1,"fromId":"<root did>",
//!  "issuedAt":"…Z","revoked":[{"leaf":"<did>","revokedAt":"…Z","reason":"…"}],
//!  "signature":"…"}
//! ```
//!
//! Revocations only grow: each new document carries every earlier entry
//! (keeping the earlier `revokedAt` of a leaf), so handing a verifier an
//! older document never un-revokes anything. The daemon keeps the latest one
//! and builds on it.
//!
//! DelegationV1 in P2P messages (`protocol/docs/data-contracts/docs/
//! did-delegation.md`) does not read these documents; those delegations end
//! at `exp` only.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use super::Identity;

pub const TYPE: &str = "tc-sign:revocation";
/// Entries per document (§7.2).
const MAX_ENTRIES: usize = 10_000;
/// Characters in `reason` (§7.2).
const MAX_REASON_CHARS: usize = 1000;
/// Size of a document (§7.2).
const MAX_BYTES: usize = 1 << 20;

/// How far `revokedAt` may lie after `issuedAt` (§7.2).
fn max_future() -> Duration {
    Duration::minutes(5)
}

/// RFC 3339 with milliseconds and `Z`, as `Date#toISOString()`.
pub fn format_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parse a time that is already in [`format_time`]'s exact form.
fn strict_time(value: Option<&Value>) -> Result<DateTime<Utc>> {
    let text = value.and_then(Value::as_str).unwrap_or_default();
    let parsed = DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .filter(|t| format_time(*t) == text);
    parsed.context("times must be RFC 3339 with milliseconds and Z (2026-01-02T03:04:05.000Z)")
}

/// Parse a user-supplied `--at`: any RFC 3339 time, truncated to
/// milliseconds.
pub fn parse_at(text: &str) -> Result<DateTime<Utc>> {
    let parsed = DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("--at must be an RFC 3339 time, got {text:?}"))?
        .with_timezone(&Utc);
    Ok(DateTime::parse_from_rfc3339(&format_time(parsed))?.with_timezone(&Utc))
}

/// One revoked leaf, with the entry exactly as signed.
#[derive(Debug, Clone)]
pub struct Entry {
    pub leaf: String,
    pub revoked_at: DateTime<Utc>,
    wire: Value,
}

/// A verified revocation document.
#[derive(Debug, Clone)]
pub struct Document {
    pub issuer: String,
    pub entries: Vec<Entry>,
}

fn entries(wire: &Map<String, Value>, issuer: &str) -> Result<Vec<Entry>> {
    let issued_at = strict_time(wire.get("issuedAt")).context("issuedAt")?;
    let items = wire
        .get("revoked")
        .and_then(Value::as_array)
        .filter(|items| (1..=MAX_ENTRIES).contains(&items.len()))
        .with_context(|| format!("revoked must list 1 to {MAX_ENTRIES} entries"))?;
    let mut out: Vec<Entry> = Vec::with_capacity(items.len());
    for item in items {
        let fields = item
            .as_object()
            .context("revoked entries must be objects")?;
        let leaf = fields
            .get("leaf")
            .and_then(Value::as_str)
            .context("revoked entry without leaf")?;
        super::pubkey_from_did(leaf).context("leaf is not an Ed25519 did:key")?;
        ensure!(
            leaf != issuer && out.iter().all(|e| e.leaf != leaf),
            "a leaf must differ from fromId and appear once"
        );
        let revoked_at = strict_time(fields.get("revokedAt")).context("revokedAt")?;
        ensure!(
            revoked_at <= issued_at + max_future(),
            "revokedAt may be at most 5 minutes after issuedAt"
        );
        if let Some(reason) = fields.get("reason") {
            let ok = reason
                .as_str()
                .is_some_and(|r| r.chars().count() <= MAX_REASON_CHARS);
            ensure!(
                ok,
                "reason must be a string of at most {MAX_REASON_CHARS} characters"
            );
        }
        out.push(Entry {
            leaf: leaf.to_string(),
            revoked_at,
            wire: item.clone(),
        });
    }
    Ok(out)
}

/// Verify a revocation document's shape and signature (§7.2, rule 1).
pub fn parse(doc: &Value) -> Result<Document> {
    let wire = doc
        .as_object()
        .context("a revocation document is a JSON object")?;
    ensure!(
        wire.get("type").and_then(Value::as_str) == Some(TYPE) && wire.get("v") == Some(&json!(1)),
        "not a {TYPE} v1 document"
    );
    ensure!(
        crate::wiresign::verify_wire(doc)?,
        "the revocation document's signature does not verify"
    );
    let issuer = wire
        .get("fromId")
        .and_then(Value::as_str)
        .context("fromId")?
        .to_string();
    let entries = entries(wire, &issuer)?;
    Ok(Document { issuer, entries })
}

/// Issue a document revoking every delegation from `identity` to `leaf`
/// from `at` on. Entries of `previous` (documents this identity issued) are
/// carried over; a leaf already revoked keeps the earlier `revokedAt`.
pub fn issue(
    identity: &Identity,
    leaf: &str,
    at: DateTime<Utc>,
    reason: Option<&str>,
    previous: &[Document],
    now: DateTime<Utc>,
) -> Result<Value> {
    let root = identity.did();
    super::pubkey_from_did(leaf).context("leaf is not an Ed25519 did:key")?;
    if leaf == root {
        bail!("cannot revoke the root identity itself");
    }
    if at > now + max_future() {
        bail!("--at may be at most 5 minutes in the future");
    }
    let mut entry = json!({ "leaf": leaf, "revokedAt": format_time(at) });
    if let Some(reason) = reason {
        entry["reason"] = json!(reason);
    }

    let mut merged: Vec<Entry> = Vec::new();
    for doc in previous {
        ensure!(
            doc.issuer == root,
            "can only carry over revocations issued by this identity ({root}), not {}",
            doc.issuer
        );
        for earlier in &doc.entries {
            match merged.iter_mut().find(|e| e.leaf == earlier.leaf) {
                Some(kept) if earlier.revoked_at < kept.revoked_at => *kept = earlier.clone(),
                Some(_) => {}
                None => merged.push(earlier.clone()),
            }
        }
    }
    match merged.iter_mut().find(|e| e.leaf == leaf) {
        Some(kept) if at < kept.revoked_at => kept.wire = entry,
        Some(_) => {}
        None => merged.push(Entry {
            leaf: leaf.to_string(),
            revoked_at: at,
            wire: entry,
        }),
    }

    let mut wire = json!({
        "type": TYPE,
        "v": 1,
        "fromId": root,
        "issuedAt": format_time(now),
        "revoked": merged.into_iter().map(|e| e.wire).collect::<Vec<_>>(),
    });
    entries(wire.as_object().expect("object"), root)?;
    crate::wiresign::sign_wire(&mut wire, identity)?;
    ensure!(
        to_pretty(&wire).len() <= MAX_BYTES,
        "the revocation document would exceed 1 MiB"
    );
    Ok(wire)
}

/// The file form mistsign writes: keys sorted, two-space indent, final LF.
pub fn to_pretty(doc: &Value) -> String {
    let sorted: Value = serde_json::from_str(&crate::wiresign::stable_stringify(doc))
        .expect("stable_stringify yields JSON");
    let mut text = serde_json::to_string_pretty(&sorted).expect("JSON value serializes");
    text.push('\n');
    text
}

fn stored_path() -> Result<PathBuf> {
    Ok(crate::config::data_dir()?
        .join("identity")
        .join("revocations.json"))
}

/// The latest document this daemon issued for `root`, if any. One of another
/// identity (after `key import`) is ignored rather than carried over. One that
/// is damaged or from a newer version is an error: replacing it would drop the
/// revocations it holds.
pub fn load_latest(root: &str) -> Result<Option<Document>> {
    load_from(&stored_path()?, root)
}

fn load_from(path: &Path, root: &str) -> Result<Option<Document>> {
    let doc = crate::statefile::read_optional_json(path)
        .and_then(|wire| wire.as_ref().map(parse).transpose())
        .context(
            "identity/revocations.json is damaged or from a newer version; install that \
             version again, or put back the newest document you handed out",
        )?;
    Ok(doc.filter(|doc| doc.issuer == root))
}

pub fn save_latest(doc: &Value) -> Result<()> {
    let path = stored_path()?;
    crate::statefile::write_private(&path, to_pretty(doc).as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// The mistsign CLI's shared vector `revocation.json`, case `valid`
    /// (tik-choco/tc-sign `testdata/vectors`, version 1): root = Ed25519 seed
    /// SHA-256("mistsign-vector/alice"), leaf = seed
    /// SHA-256("mistsign-vector/bob"); public test keys.
    const VECTOR_VALID: &str = "{\n  \"fromId\": \"did:key:z6MkncsjaAQjrNLFjqnbAPAEk3Eqy1BH54T1hxCrn3DTwKYH\",\n  \"issuedAt\": \"2026-11-30T14:00:00.123Z\",\n  \"revoked\": [\n    {\n      \"leaf\": \"did:key:z6MkomQfNpdiDe4CJNDKZ5aHqbexP4rqtb2TzohYkxkAzsXT\",\n      \"reason\": \"test revocation\",\n      \"revokedAt\": \"2026-11-30T12:10:00.123Z\"\n    }\n  ],\n  \"signature\": \"Ias2qdFmLhQvCCBw6KKxq0n77aR9BxxGH8l1JxNAO3jTxFoj3fuLq8f3o-aSfezeTqKVAgs9Y_N0MIi_MkScBQ\",\n  \"type\": \"tc-sign:revocation\",\n  \"v\": 1\n}\n";

    fn vector_identity(label: &str) -> Identity {
        super::super::identity_from_seed(Sha256::digest(label.as_bytes()).into())
    }

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn issues_the_mistsign_vector_byte_for_byte() {
        let root = vector_identity("mistsign-vector/alice");
        let leaf = vector_identity("mistsign-vector/bob");
        let doc = issue(
            &root,
            leaf.did(),
            t("2026-11-30T12:10:00.123Z"),
            Some("test revocation"),
            &[],
            t("2026-11-30T14:00:00.123Z"),
        )
        .unwrap();
        assert_eq!(to_pretty(&doc), VECTOR_VALID);
    }

    #[test]
    fn parses_the_vector_and_rejects_tampering() {
        let doc: Value = serde_json::from_str(VECTOR_VALID).unwrap();
        assert_eq!(parse(&doc).unwrap().entries.len(), 1);
        let tampered: Value =
            serde_json::from_str(&VECTOR_VALID.replace("test revocation", "tampered")).unwrap();
        assert!(parse(&tampered).is_err());
    }

    #[test]
    fn carries_earlier_entries_and_keeps_the_earlier_time() {
        let root = super::super::for_test();
        let (a, b) = (super::super::did_for_seed(1), super::super::did_for_seed(2));
        let now = t("2026-12-01T00:00:00.000Z");
        let first = issue(&root, &a, t("2026-11-01T00:00:00.000Z"), None, &[], now).unwrap();
        let first = parse(&first).unwrap();
        // A later time for the same leaf: the earlier entry stays.
        let second = issue(
            &root,
            &a,
            t("2026-11-20T00:00:00.000Z"),
            None,
            &[first],
            now,
        )
        .unwrap();
        let second = parse(&second).unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].revoked_at, t("2026-11-01T00:00:00.000Z"));
        // Another leaf is appended; an earlier time replaces the entry.
        let third = parse(&issue(&root, &b, now, None, &[second], now).unwrap()).unwrap();
        assert_eq!(
            third
                .entries
                .iter()
                .map(|e| e.leaf.as_str())
                .collect::<Vec<_>>(),
            [a.as_str(), b.as_str()]
        );
        let fourth = issue(
            &root,
            &a,
            t("2026-10-01T00:00:00.000Z"),
            None,
            &[third],
            now,
        )
        .unwrap();
        assert_eq!(
            parse(&fourth).unwrap().entries[0].revoked_at,
            t("2026-10-01T00:00:00.000Z")
        );
    }

    #[test]
    fn refuses_self_future_foreign_and_long_reasons() {
        let root = super::super::for_test();
        let now = t("2026-12-01T00:00:00.000Z");
        assert!(issue(&root, root.did(), now, None, &[], now).is_err());
        let leaf = super::super::did_for_seed(3);
        assert!(issue(&root, &leaf, now + Duration::minutes(6), None, &[], now).is_err());
        assert!(issue(&root, &leaf, now + Duration::minutes(5), None, &[], now).is_ok());
        let other = super::super::for_test();
        let foreign = parse(&issue(&other, &leaf, now, None, &[], now).unwrap()).unwrap();
        assert!(issue(&root, &leaf, now, None, &[foreign], now).is_err());
        let long = "x".repeat(MAX_REASON_CHARS + 1);
        assert!(issue(&root, &leaf, now, Some(&long), &[], now).is_err());
    }

    #[test]
    fn a_stored_document_that_cannot_be_read_is_not_taken_for_none() {
        let dir =
            std::env::temp_dir().join(format!("mistl-revoked-{:016x}", rand::random::<u64>()));
        let path = dir.join("revocations.json");
        let root = vector_identity("mistsign-vector/alice");
        assert!(load_from(&path, root.did()).unwrap().is_none());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&path, VECTOR_VALID).unwrap();
        assert!(load_from(&path, root.did()).unwrap().is_some());
        let other = super::super::for_test();
        assert!(load_from(&path, other.did()).unwrap().is_none());
        for unreadable in ["", "{", &VECTOR_VALID.replace("\"v\": 1", "\"v\": 2")] {
            std::fs::write(&path, unreadable).unwrap();
            assert!(load_from(&path, root.did()).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_at_truncates_to_milliseconds() {
        assert_eq!(
            format_time(parse_at("2026-11-30T21:10:00.123456+09:00").unwrap()),
            "2026-11-30T12:10:00.123Z"
        );
        assert!(parse_at("yesterday").is_err());
    }
}
