//! Detached file signatures in tc-sign's `.tcsig` v1 format
//! (`type: "tc-sign:signature"`), shared with the tc-sign CLI and the
//! mistsign library. `mistl sign` signs with this instance's root identity, so
//! its signatures carry no delegation; `mistl verify` accepts delegated ones.
//!
//! Spec: tc-sign `docs/DESIGN.md` §1-2. Verification follows mistsign's
//! `verify.ts` step for step (same error codes and result shape), except that
//! RFC 3161 timestamps, revocation documents and allowed-signer lists are not
//! implemented; use tc-sign for those. The shared test vectors live in
//! `fixtures/vectors.json`.

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;

use crate::identity::Identity;
use crate::wiresign::stable_stringify;

pub const SIGNATURE_TYPE: &str = "tc-sign:signature";
/// Signature files larger than this are rejected without parsing.
pub const MAX_SIGNATURE_SIZE: usize = 1 << 20;
const NS_PER_MS: i128 = 1_000_000;
const CLOCK_SKEW: i128 = 300_000 * NS_PER_MS;
const MAX_DELEGATION_DURATION: i128 = 400 * 24 * 60 * 60 * 1000 * NS_PER_MS;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Builds and signs a `.tcsig` document for a file already hashed by the
/// caller. Only this fixed document type is ever signed.
pub fn sign_document(
    identity: &Identity,
    name: &str,
    size: u64,
    sha256: &str,
    comment: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Value> {
    let mut doc = unsigned_document(identity.did(), name, size, sha256, comment, now)?;
    crate::wiresign::sign_wire(&mut doc, identity)?;
    Ok(doc)
}

/// The fields `sign_document` signs, before the `signature` is added.
fn unsigned_document(
    did: &str,
    name: &str,
    size: u64,
    sha256: &str,
    comment: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Value> {
    if name.is_empty() || name.contains(['/', '\\']) {
        bail!("file name must be a base name without directories");
    }
    if size > MAX_SAFE_INTEGER {
        bail!("file is too large to sign");
    }
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("sha256 must be 64 lowercase hex digits");
    }
    let mut doc = json!({
        "type": SIGNATURE_TYPE,
        "v": 1,
        "fromId": did,
        "file": { "name": name, "size": size, "sha256": sha256 },
        "signedAt": now.to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    if let Some(comment) = comment {
        doc["comment"] = json!(comment);
    }
    Ok(doc)
}

/// The file form: sorted keys, two-space indent and a final newline, as tc-sign
/// writes it. Verification re-serializes, so the layout is not significant.
pub fn pretty(doc: &Value) -> String {
    // serde_json's map is a BTreeMap, which orders keys bytewise like
    // `stable_stringify`; documents built here hold only integers.
    let mut text = serde_json::to_string_pretty(doc).expect("JSON values always serialize");
    text.push('\n');
    text
}

/// Size and lowercase hex SHA-256 of a stream.
pub fn hash_reader(reader: &mut dyn Read) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, hex::encode(hasher.finalize())))
}

#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    /// DID the verifier expects: the attributed signer (root when delegated)
    /// or the signing leaf key.
    pub expect: Option<String>,
}

#[derive(Debug)]
pub enum Outcome {
    /// Exit 0. `confirmed` is false when nothing said who should have signed.
    Valid { result: Value, confirmed: bool },
    /// Exit 2, with the partial result and its `errors`.
    Invalid { result: Value },
    /// Exit 1: the inputs could not be checked (a mistsign diagnostic code).
    Error { diagnostic: &'static str },
}

impl Outcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::Valid { .. } => 0,
            Outcome::Invalid { .. } => 2,
            Outcome::Error { .. } => 1,
        }
    }

    pub fn status(&self) -> &'static str {
        match self {
            Outcome::Valid {
                confirmed: true, ..
            } => "verified",
            Outcome::Valid { .. } => "signer-unconfirmed",
            Outcome::Invalid { .. } => "invalid",
            Outcome::Error { .. } => "error",
        }
    }
}

/// Verifies a detached signature against `content`, whose local name is
/// `content_name` (compared with the signed name for a notice only). `now_ms`
/// is the verifier's clock in Unix milliseconds.
pub fn verify(
    signature: &[u8],
    content: &mut dyn Read,
    content_name: &str,
    opts: &VerifyOptions,
    now_ms: i64,
) -> Outcome {
    let now = now_ms as i128 * NS_PER_MS;
    let mut result = json!({
        "valid": false,
        "signer": { "id": "", "leaf": "", "delegated": false },
        "identity": { "checked": false, "by": [] },
        "signedAt": "",
        "time": { "source": "self-declared", "at": "", "timestamp": { "status": "none", "digest": "" } },
        "file": { "name": "", "size": 0, "sha256": "", "nameMatches": false },
        "notices": [],
        "errors": [],
        "revocationNotices": [],
    });
    macro_rules! invalid {
        ($code:expr) => {{
            result["errors"] = json!([$code]);
            return Outcome::Invalid { result };
        }};
    }

    if signature.len() > MAX_SIGNATURE_SIZE {
        return Outcome::Error {
            diagnostic: "document-too-large",
        };
    }
    let wire = match parse_strict(signature) {
        Some(Value::Object(map)) => map,
        _ => invalid!("invalid-json"),
    };
    if wire.get("type").and_then(Value::as_str) != Some(SIGNATURE_TYPE) || !is_one(wire.get("v")) {
        invalid!("invalid-format");
    }
    let leaf = match wire.get("fromId").and_then(Value::as_str) {
        Some(did) if is_ed25519_did_key(did) => did.to_string(),
        _ => invalid!("invalid-did"),
    };
    result["signer"] = json!({ "id": leaf, "leaf": leaf, "delegated": false });
    if !wire.get("signature").is_some_and(Value::is_string) {
        invalid!("missing-signature");
    }
    let Some(file) = wire.get("file").and_then(Value::as_object) else {
        invalid!("invalid-file-info");
    };
    let size = match file.get("size").and_then(Value::as_u64) {
        Some(size) if size <= MAX_SAFE_INTEGER => size,
        // `-0` parses as a float zero, which JS accepts as the integer 0.
        _ if file.get("size").and_then(Value::as_f64) == Some(0.0) => 0,
        _ => invalid!("invalid-file-size"),
    };
    let digest = match file.get("sha256").and_then(Value::as_str) {
        Some(d) if d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()) => d.to_string(),
        _ => invalid!("invalid-sha256"),
    };
    let recorded_name = file
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    result["file"] = json!({
        "name": recorded_name,
        "size": size,
        "sha256": digest,
        "nameMatches": !content_name.is_empty() && recorded_name == content_name,
    });
    let signed_at = match wire.get("signedAt").and_then(Value::as_str) {
        Some(text) => match parse_time(text) {
            Some(at) => {
                result["signedAt"] = json!(text);
                at
            }
            None => invalid!("invalid-time"),
        },
        None => invalid!("invalid-time"),
    };
    result["time"]["at"] = json!(format_time(signed_at));
    if let Some(comment) = wire.get("comment").and_then(Value::as_str) {
        result["comment"] = json!(comment);
    }
    let whole = Value::Object(wire.clone());
    match crate::wiresign::verify_wire(&whole) {
        Ok(true) => {}
        Ok(false) => invalid!("signature-mismatch"),
        Err(_) => {
            return Outcome::Error {
                diagnostic: "crypto-error",
            };
        }
    }
    result["time"]["timestamp"]["digest"] = json!(hex::encode(Sha256::digest(
        stable_stringify(&whole).as_bytes()
    )));
    result["file"]["nameMatches"] = json!(recorded_name == content_name);
    match hash_reader(content) {
        Ok((actual_size, actual)) => {
            if actual_size != size || actual != digest.to_ascii_lowercase() {
                invalid!("file-mismatch");
            }
        }
        Err(_) => {
            return Outcome::Error {
                diagnostic: "content-read-error",
            };
        }
    }
    if signed_at > now + CLOCK_SKEW {
        invalid!("future-signed-at");
    }
    // Without a verified timestamp, the delegation is judged at the
    // self-declared signing time (DESIGN §7.0).
    let judge_time = signed_at;

    if let Some(delegation) = wire.get("delegation") {
        let mut summary = json!({ "valid": false, "iat": "", "exp": "" });
        if let Some(d) = delegation.as_object() {
            let text = |key: &str| d.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            summary["iat"] = json!(text("iat"));
            summary["exp"] = json!(text("exp"));
            if verify_delegation_at(delegation, judge_time, &leaf) {
                let root = text("root");
                summary["valid"] = json!(true);
                result["signer"] =
                    json!({ "id": root, "root": root, "leaf": leaf, "delegated": true });
            }
        }
        result["delegation"] = summary;
    }
    if let Some(expect) = opts.expect.as_deref().filter(|e| !e.is_empty()) {
        if result["signer"]["id"] != expect && leaf != expect {
            invalid!("expect-mismatch");
        }
        result["identity"] = json!({ "checked": true, "by": ["expect"] });
    }
    result["valid"] = json!(true);
    let confirmed = result["identity"]["checked"] == true;
    Outcome::Valid { result, confirmed }
}

fn is_one(value: Option<&Value>) -> bool {
    value.and_then(Value::as_f64) == Some(1.0)
}

/// DelegationV1 rules 1-8 at time `at` (ns), mirroring mistsign's
/// `verifyDelegationAt`. Unknown fields are ignored: they are not root-signed.
pub fn verify_delegation_at(value: &Value, at: i128, expected_leaf: &str) -> bool {
    let Some(d) = value.as_object() else {
        return false;
    };
    let field = |key: &str| d.get(key).and_then(Value::as_str);
    let (Some(root), Some(leaf), Some(iat), Some(exp), Some(sig)) = (
        field("root"),
        field("leaf"),
        field("iat"),
        field("exp"),
        field("sig"),
    ) else {
        return false;
    };
    if !is_one(d.get("v"))
        || !is_ed25519_did_key(root)
        || !is_ed25519_did_key(leaf)
        || root == leaf
        || (!expected_leaf.is_empty() && leaf != expected_leaf)
    {
        return false;
    }
    let (Some(start), Some(end)) = (parse_time(iat), parse_time(exp)) else {
        return false;
    };
    if start >= end
        || end - start > MAX_DELEGATION_DURATION
        || at < start - CLOCK_SKEW
        || at > end + CLOCK_SKEW
    {
        return false;
    }
    let payload =
        stable_stringify(&json!({ "v": 1, "root": root, "leaf": leaf, "iat": iat, "exp": exp }));
    let Ok(sig) = URL_SAFE_NO_PAD.decode(sig) else {
        return false;
    };
    crate::identity::verify(root, payload.as_bytes(), &sig).unwrap_or(false)
}

/// A canonical Ed25519 `did:key` (re-encoding the key gives the same text).
pub fn is_ed25519_did_key(did: &str) -> bool {
    crate::identity::pubkey_from_did(did)
        .is_ok_and(|key| crate::identity::did_from_pubkey(&key) == did)
}

/// tc-sign's input rules before JSON parsing: valid UTF-8, no lone surrogate
/// escapes, and only integers with |n| <= 2^53-1 (fractions and exponents are
/// stringified differently across implementations). `None` = `invalid-json`.
fn parse_strict(bytes: &[u8]) -> Option<Value> {
    let source = std::str::from_utf8(bytes).ok()?;
    let b = source.as_bytes();
    let hex4 = |at: usize| -> Option<u32> {
        let digits = source.get(at..at + 4)?;
        digits
            .bytes()
            .all(|c| c.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(digits, 16).ok())?
    };
    let (mut i, mut in_string) = (0usize, false);
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            in_string = !in_string;
        } else if in_string {
            if c == b'\\' {
                i += 1;
                if b.get(i) == Some(&b'u') {
                    let high = hex4(i + 1)?;
                    i += 4;
                    if (0xdc00..=0xdfff).contains(&high) {
                        return None;
                    }
                    if (0xd800..=0xdbff).contains(&high) {
                        if source.get(i + 1..i + 3) != Some("\\u") {
                            return None;
                        }
                        let low = hex4(i + 3)?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return None;
                        }
                        i += 6;
                    }
                }
            }
        } else if c == b'-' || c.is_ascii_digit() {
            let len = number_token_len(&b[i..])?;
            let token = &source[i..i + len];
            if token.contains(['.', 'e', 'E']) {
                return None;
            }
            let magnitude = token.trim_start_matches('-').parse::<u64>().ok()?;
            if magnitude > MAX_SAFE_INTEGER {
                return None;
            }
            i += len - 1;
        }
        i += 1;
    }
    serde_json::from_str(source).ok()
}

/// Length of the JSON number at the start of `b`
/// (`-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`), if any.
fn number_token_len(b: &[u8]) -> Option<usize> {
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut i = usize::from(b.first() == Some(&b'-'));
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i += digits(i),
        _ => return None,
    }
    if b.get(i) == Some(&b'.') && digits(i + 1) > 0 {
        i += 1 + digits(i + 1);
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        if digits(i + 1 + sign) > 0 {
            i += 1 + sign + digits(i + 1 + sign);
        }
    }
    Some(i)
}

/// Go's `time.Parse(time.RFC3339Nano)` as mistsign mirrors it, to
/// nanoseconds since the Unix epoch.
pub fn parse_time(value: &str) -> Option<i128> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^(\d{4})-(\d{2})-(\d{2})T(\d{1,2}):(\d{2}):(\d{2})(?:[.,](\d+))?(Z|([+-])(\d{2}):(\d{2}))$",
        )
        .expect("valid regex")
    });
    let caps = RE.captures(value)?;
    let num = |i: usize| {
        caps.get(i)
            .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0))
    };
    let (year, month, day, hour, minute, second) = (num(1), num(2), num(3), num(4), num(5), num(6));
    let (zone_hour, zone_minute) = (num(10), num(11));
    if hour > 23 || minute > 59 || second > 59 || zone_hour > 24 || zone_minute > 60 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32)?;
    let seconds =
        date.and_hms_opt(0, 0, 0)?.and_utc().timestamp() + hour * 3600 + minute * 60 + second;
    let offset = match caps.get(9).map(|m| m.as_str()) {
        Some("-") => -(zone_hour * 60 + zone_minute) * 60,
        Some(_) => (zone_hour * 60 + zone_minute) * 60,
        None => 0,
    };
    let frac = caps.get(7).map_or("", |m| m.as_str());
    let frac = &frac[..frac.len().min(9)];
    let nanos: i128 = format!("{frac:0<9}").parse().ok()?;
    Some((seconds - offset) as i128 * 1_000_000_000 + nanos)
}

/// RFC 3339 in UTC with milliseconds, rounding down like `Date#toISOString`.
pub fn format_time(at: i128) -> String {
    let millis = at.div_euclid(NS_PER_MS) as i64;
    DateTime::<Utc>::from_timestamp_millis(millis)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// Human-readable report of a verification, for the CLI.
pub fn render(outcome: &Outcome) -> String {
    let result = match outcome {
        Outcome::Valid { result, .. } | Outcome::Invalid { result } => result,
        Outcome::Error { diagnostic } => {
            return format!("error: could not verify ({diagnostic})\n");
        }
    };
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut out = String::new();
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };
    match outcome {
        Outcome::Valid { .. } => line("signature: valid".into()),
        _ => {
            let errors: Vec<String> = result["errors"]
                .as_array()
                .map(|a| a.iter().map(s).collect())
                .unwrap_or_default();
            line(format!("signature: INVALID ({})", errors.join(", ")));
        }
    }
    let signer = &result["signer"];
    if !s(&signer["id"]).is_empty() {
        line(format!("signer: {}", s(&signer["id"])));
        if signer["delegated"] == true {
            line(format!(
                "  signed with delegated key {}",
                s(&signer["leaf"])
            ));
        }
    }
    if let Some(d) = result.get("delegation") {
        let state = if d["valid"] == true {
            "valid"
        } else {
            "not valid; signer is the key itself"
        };
        line(format!(
            "delegation: {state} ({} to {})",
            s(&d["iat"]),
            s(&d["exp"])
        ));
    }
    if let Outcome::Valid { confirmed, .. } = outcome {
        line(if *confirmed {
            "identity: matches --expect".into()
        } else {
            "identity: not checked; pass --expect <DID> to confirm who signed".into()
        });
    }
    if !s(&result["time"]["at"]).is_empty() {
        line(format!(
            "signed at: {} (declared by the signer; no timestamp)",
            s(&result["time"]["at"])
        ));
    }
    let file = &result["file"];
    if !s(&file["sha256"]).is_empty() {
        line(format!(
            "file: {} ({} bytes, sha256 {})",
            s(&file["name"]),
            file["size"],
            s(&file["sha256"])
        ));
        if file["nameMatches"] == false && matches!(outcome, Outcome::Valid { .. }) {
            line("  note: the file name differs from the signed name".into());
        }
    }
    if let Some(comment) = result.get("comment").and_then(Value::as_str) {
        line(format!("comment: {comment}"));
    }
    out
}

#[cfg(test)]
mod tests;
