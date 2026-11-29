//! Strict JSON, canonical headers, protected control records and bounded framing.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use super::channel::Cipher;

pub const CHUNK: usize = 12288;
pub const MAX_FRAME: usize = 18432;
pub const MAX_CONTROL: usize = 8192;
pub const MAX_MESSAGE: usize = 524288;
const MAX_CHUNKS: usize = 43;
const MAX_MIDS: usize = 4096;
const MAX_REASSEMBLY: usize = 16 * 1024 * 1024;

pub fn id() -> String {
    use rand::{RngCore, rngs::OsRng};
    let mut bytes = [0; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}
pub fn is_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn limits() -> Value {
    json!({"chunkSize":CHUNK,"messageSize":MAX_MESSAGE,"frameSize":MAX_FRAME,"maxChunks":MAX_CHUNKS})
}
pub fn exact_keys(v: &Value, keys: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k)))
}
pub fn decode_base64(s: &str) -> Result<Vec<u8>> {
    let bytes = B64.decode(s)?;
    ensure!(
        !bytes.is_empty() && B64.encode(&bytes) == s,
        "invalid base64url"
    );
    Ok(bytes)
}

struct Strict(Value);
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Strict;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON value without duplicate members")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Strict, E> {
                if v.fract() == 0.0 && v.abs() <= 9_007_199_254_740_991.0 {
                    return Ok(Strict((v as i64).into()));
                }
                serde_json::Number::from_f64(v)
                    .map(|n| Strict(n.into()))
                    .ok_or_else(|| E::custom("nonfinite number"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Strict, A::Error> {
                let mut out = Vec::new();
                while let Some(Strict(value)) = a.next_element()? {
                    out.push(value);
                }
                Ok(Strict(out.into()))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Strict, A::Error> {
                let mut out = Map::new();
                while let Some((k, Strict(v))) = a.next_entry::<String, Strict>()? {
                    if out.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate JSON member"));
                    }
                }
                Ok(Strict(out.into()))
            }
        }
        d.deserialize_any(V)
    }
}

pub fn parse(bytes: &[u8]) -> Result<Value> {
    ensure!(bytes.len() <= MAX_MESSAGE, "JSON limit");
    let Strict(v) = serde_json::from_slice(bytes)?;
    fn check(v: &Value, depth: usize) -> bool {
        depth <= 32
            && match v {
                Value::Object(o) => o.values().all(|x| check(x, depth + 1)),
                Value::Array(a) => a.iter().all(|x| check(x, depth + 1)),
                _ => true,
            }
    }
    ensure!(check(&v, 0), "JSON nesting limit");
    Ok(v)
}

// The wire domain uses binary64 numbers and ECMAScript exponent thresholds.
fn number(n: &serde_json::Number) -> Result<String> {
    let f = n.as_f64().context("invalid number")?;
    ensure!(f.is_finite(), "nonfinite number");
    if f == 0.0 {
        return Ok("0".into());
    }
    // Ryu provides shortest round-tripping binary64 digits; apply the
    // ECMAScript decimal-point and exponent placement rules separately.
    let mut buf = ryu::Buffer::new();
    let s = buf.format_finite(f.abs());
    let (mantissa, exponent) = match s.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>()?),
        None => (s, 0),
    };
    let dot = mantissa.find('.').unwrap_or(mantissa.len());
    let digits: String = mantissa
        .bytes()
        .filter(|&b| b != b'.')
        .map(char::from)
        .collect();
    let first = digits.find(|c| c != '0').context("invalid decimal")?;
    let exp = exponent + dot as i32 - first as i32 - 1;
    let digits = digits[first..].trim_end_matches('0');
    let mut out = if f < 0.0 {
        "-".to_owned()
    } else {
        String::new()
    };
    if (-6..21).contains(&exp) {
        let point = exp + 1;
        if point <= 0 {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-point) as usize));
            out.push_str(digits);
        } else if point as usize >= digits.len() {
            out.push_str(digits);
            out.extend(std::iter::repeat_n('0', point as usize - digits.len()));
        } else {
            out.push_str(&digits[..point as usize]);
            out.push('.');
            out.push_str(&digits[point as usize..]);
        }
        return Ok(out);
    }
    out.push_str(&digits[..1]);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    out.push_str(&format!("e{exp:+}"));
    Ok(out)
}

pub fn canonical(v: &Value) -> Result<Vec<u8>> {
    fn write(v: &Value, out: &mut String, depth: usize) -> Result<()> {
        ensure!(depth <= 32, "JSON nesting limit");
        match v {
            Value::Number(n) => out.push_str(&number(n)?),
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(x, out, depth + 1)?;
                }
                out.push(']');
            }
            Value::Object(o) => {
                let mut entries: Vec<_> = o.iter().collect();
                entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                out.push('{');
                for (i, (k, x)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k)?);
                    out.push(':');
                    write(x, out, depth + 1)?;
                }
                out.push('}');
            }
            _ => out.push_str(&serde_json::to_string(v)?),
        }
        Ok(())
    }
    let mut out = String::new();
    write(v, &mut out, 0)?;
    Ok(out.into_bytes())
}

pub fn control(kind: &str, sid: &str, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(is_id(sid) && !data.is_empty(), "invalid control");
    let bytes = canonical(&json!({"v":1,"type":kind,"sid":sid,"data":B64.encode(data)}))?;
    ensure!(bytes.len() <= MAX_CONTROL, "control limit");
    Ok(bytes)
}

pub fn control_data(v: &Value, kind: &str, sid: &str) -> Result<Vec<u8>> {
    ensure!(
        exact_keys(v, &["v", "type", "sid", "data"])
            && v["v"] == 1
            && v["type"] == kind
            && v["sid"] == sid
            && is_id(sid),
        "invalid control"
    );
    decode_base64(v["data"].as_str().context("missing data")?)
}

pub fn seal_control(cipher: &mut Cipher, kind: &str, sid: &str, body: Value) -> Result<Vec<u8>> {
    let result = (|| {
        let data = cipher.seal(&canonical(
            &json!({"v":1,"type":kind,"sid":sid,"body":body}),
        )?)?;
        control(kind, sid, &data)
    })();
    if result.is_err() {
        cipher.close();
    }
    result
}

pub fn open_control(cipher: &mut Cipher, kind: &str, sid: &str, record: &Value) -> Result<Value> {
    let result = (|| {
        let v = parse(&cipher.open(&control_data(record, kind, sid)?)?)?;
        ensure!(
            exact_keys(&v, &["v", "type", "sid", "body"])
                && v["v"] == 1
                && v["type"] == kind
                && v["sid"] == sid
                && v["body"].is_object(),
            "invalid protected control"
        );
        Ok(v["body"].clone())
    })();
    if result.is_err() {
        cipher.close();
    }
    result
}

pub fn split(cipher: &mut Cipher, sid: &str, message: &Value) -> Result<Vec<Vec<u8>>> {
    let result = (|| {
        ensure!(
            is_id(sid) && super::super::rpc::valid_message(message),
            "invalid MCP message"
        );
        let data = canonical(message)?;
        ensure!((1..=MAX_MESSAGE).contains(&data.len()), "message limit");
        let mid = id();
        let count = data.len().div_ceil(CHUNK);
        data.chunks(CHUNK).enumerate().map(|(seq,part)| {
            let mut header = json!({"v":1,"type":"mcp.frame","sid":sid,"mid":mid,"seq":seq,"count":count,"size":data.len()});
            let mut plain = canonical(&header)?;
            plain.push(b'\n'); plain.extend_from_slice(part);
            header["data"] = json!(B64.encode(cipher.seal(&plain)?));
            let raw = canonical(&header)?;
            ensure!(raw.len() <= MAX_FRAME, "frame limit");
            Ok(raw)
        }).collect()
    })();
    if result.is_err() {
        cipher.close();
    }
    result
}

#[derive(Default)]
pub struct Budget(AtomicUsize);
impl Budget {
    fn reserve(&self, bytes: usize) -> Result<()> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(bytes).filter(|&x| x <= MAX_REASSEMBLY)
            })
            .map_err(|_| anyhow::anyhow!("reassembly budget"))?;
        Ok(())
    }
    fn release(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Ordering::AcqRel);
    }
}

struct Pieces {
    size: usize,
    count: usize,
    hashes: Vec<[u8; 32]>,
}
struct Partial {
    mid: String,
    bytes: Vec<u8>,
    deadline: Instant,
}

/// Ordered Noise permits only one actively arriving message. The compact
/// replay ledger retains the authenticated hashes even after delivery.
pub struct Reassembler {
    budget: Arc<Budget>,
    reserved: usize,
    seen: HashMap<String, Pieces>,
    partial: Option<Partial>,
}
impl Reassembler {
    pub fn new(budget: Arc<Budget>) -> Self {
        Self {
            budget,
            reserved: 0,
            seen: HashMap::new(),
            partial: None,
        }
    }
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        self.budget.reserve(bytes)?;
        self.reserved += bytes;
        Ok(())
    }
    fn release(&mut self, bytes: usize) {
        self.budget.release(bytes);
        self.reserved -= bytes;
    }
    pub fn expired(&self) -> bool {
        self.partial
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.deadline)
    }
    pub fn clear(&mut self) {
        self.release(self.reserved);
        self.seen.clear();
        self.partial = None;
    }
    pub fn accept(
        &mut self,
        cipher: &mut Cipher,
        sid: &str,
        mut v: Value,
    ) -> Result<Option<Value>> {
        let result = self.accept_inner(cipher, sid, &mut v);
        if result.is_err() {
            cipher.close();
            self.clear();
        }
        result
    }
    fn accept_inner(
        &mut self,
        cipher: &mut Cipher,
        sid: &str,
        v: &mut Value,
    ) -> Result<Option<Value>> {
        ensure!(
            !self.expired()
                && exact_keys(
                    v,
                    &["v", "type", "sid", "mid", "seq", "count", "size", "data"]
                )
                && v["v"] == 1
                && v["type"] == "mcp.frame"
                && v["sid"] == sid
                && is_id(sid),
            "invalid frame"
        );
        let mid = v["mid"]
            .as_str()
            .filter(|s| is_id(s))
            .context("invalid message id")?
            .to_owned();
        let integer = |k: &str| -> Result<usize> {
            Ok(v[k].as_u64().context("invalid frame integer")?.try_into()?)
        };
        let (seq, count, size) = (integer("seq")?, integer("count")?, integer("size")?);
        ensure!(
            (1..=MAX_MESSAGE).contains(&size)
                && count == size.div_ceil(CHUNK)
                && seq < count
                && count <= MAX_CHUNKS,
            "invalid frame size"
        );
        let sealed = decode_base64(
            v.as_object_mut()
                .unwrap()
                .remove("data")
                .unwrap()
                .as_str()
                .context("invalid frame data")?,
        )?;
        let mut header = canonical(v)?;
        header.push(b'\n');
        let mut digest = Sha256::new();
        digest.update(&header);
        digest.update(&sealed);
        let hash: [u8; 32] = digest.finalize().into();
        if let Some(old) = self.seen.get(&mid) {
            ensure!(old.size == size && old.count == count, "frame conflict");
            if let Some(prior) = old.hashes.get(seq) {
                ensure!(prior == &hash, "frame conflict");
                return Ok(None);
            }
            ensure!(
                seq == old.hashes.len() && self.partial.as_ref().is_some_and(|p| p.mid == mid),
                "frame order"
            );
        } else {
            ensure!(
                seq == 0 && self.partial.is_none() && self.seen.len() < MAX_MIDS,
                "frame order or ledger limit"
            );
            self.reserve(size + count * 32 + 256)?;
            self.seen.insert(
                mid.clone(),
                Pieces {
                    size,
                    count,
                    hashes: Vec::with_capacity(count),
                },
            );
            self.partial = Some(Partial {
                mid: mid.clone(),
                bytes: Vec::with_capacity(size),
                deadline: Instant::now() + Duration::from_secs(10),
            });
        }
        let plain = cipher.open(&sealed)?;
        let chunk = plain
            .strip_prefix(header.as_slice())
            .context("frame header mismatch")?;
        ensure!(
            chunk.len() == CHUNK.min(size - seq * CHUNK),
            "frame chunk length"
        );
        let p = self.partial.as_mut().context("missing frame state")?;
        p.bytes.extend_from_slice(chunk);
        self.seen.get_mut(&mid).unwrap().hashes.push(hash);
        if seq + 1 != count {
            return Ok(None);
        }
        let p = self.partial.take().unwrap();
        self.release(size);
        let message = parse(&p.bytes)?;
        if !super::super::rpc::valid_message(&message) {
            bail!("invalid MCP message");
        }
        Ok(Some(message))
    }
}
impl Drop for Reassembler {
    fn drop(&mut self) {
        self.clear();
    }
}
