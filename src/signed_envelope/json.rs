//! Strict JSON parsing and canonical JSON for Signed Envelope v2.
//!
//! `serde_json::Value` alone cannot do this: by the time a `Value` exists,
//! duplicate keys and number spellings such as `1.0` or `-0` are gone.

use serde_json::{Map, Value};

use super::Reject;

/// Nested arrays and objects, the outermost one included.
const MAX_DEPTH: usize = 128;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Parses `raw`, rejecting invalid UTF-8, a BOM, duplicate keys, lone
/// surrogates, deep nesting, and numbers other than safe integers in their
/// shortest form.
pub(super) fn parse(raw: &[u8]) -> Result<Value, Reject> {
    let text = std::str::from_utf8(raw).map_err(|_| "utf8")?;
    if text.starts_with('\u{feff}') {
        return Err("bom");
    }
    let mut parser = Parser { text, pos: 0 };
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.pos == text.len() {
        Ok(value)
    } else {
        Err("syntax")
    }
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn take(&mut self, byte: u8) -> bool {
        self.skip_whitespace();
        let found = self.peek() == Some(byte);
        self.pos += usize::from(found);
        found
    }

    fn expect(&mut self, byte: u8) -> Result<(), Reject> {
        self.take(byte).then_some(()).ok_or("syntax")
    }

    fn value(&mut self, depth: usize) -> Result<Value, Reject> {
        self.skip_whitespace();
        match self.peek().ok_or("syntax")? {
            b'"' => self.string().map(Value::String),
            b'{' | b'[' if depth >= MAX_DEPTH => Err("depth"),
            b'{' => {
                self.pos += 1;
                let mut out = Map::new();
                if self.take(b'}') {
                    return Ok(Value::Object(out));
                }
                loop {
                    self.skip_whitespace();
                    let key = self.string()?;
                    if out.contains_key(&key) {
                        return Err("duplicate-key");
                    }
                    self.expect(b':')?;
                    out.insert(key, self.value(depth + 1)?);
                    if !self.take(b',') {
                        break;
                    }
                }
                self.expect(b'}')?;
                Ok(Value::Object(out))
            }
            b'[' => {
                self.pos += 1;
                let mut out = Vec::new();
                if self.take(b']') {
                    return Ok(Value::Array(out));
                }
                loop {
                    out.push(self.value(depth + 1)?);
                    if !self.take(b',') {
                        break;
                    }
                }
                self.expect(b']')?;
                Ok(Value::Array(out))
            }
            _ => self.scalar(),
        }
    }

    /// Reads one string token; serde_json validates and decodes its escapes.
    fn string(&mut self) -> Result<String, Reject> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err("syntax");
        }
        self.pos += 1;
        loop {
            match self.peek().ok_or("syntax")? {
                b'"' => break,
                b'\\' => self.pos += 2,
                _ => self.pos += 1,
            }
        }
        self.pos += 1;
        // A backslash before a multi-byte character can end mid-character.
        let token = self.text.get(start..self.pos).ok_or("syntax")?;
        serde_json::from_str(token).map_err(|_| {
            // The same token with its surrogate escapes replaced tells an
            // unpaired surrogate from any other error.
            if serde_json::from_str::<String>(&without_surrogate_escapes(token)).is_ok() {
                "surrogate"
            } else {
                "syntax"
            }
        })
    }

    /// `true`, `false`, `null` or an integer.
    fn scalar(&mut self) -> Result<Value, Reject> {
        let rest = &self.text[self.pos..];
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
            .count();
        let token = &rest[..len];
        self.pos += len;
        match token {
            "true" => return Ok(Value::Bool(true)),
            "false" => return Ok(Value::Bool(false)),
            "null" => return Ok(Value::Null),
            _ => {}
        }
        // Not JSON at all, as opposed to JSON that v2 does not allow.
        if serde_json::from_str::<serde_json::Number>(token).is_err() {
            return Err("syntax");
        }
        token
            .parse::<i64>()
            .ok()
            .filter(|n| {
                (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(n) && n.to_string() == token
            })
            .map(Value::from)
            .ok_or("number")
    }
}

fn without_surrogate_escapes(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let surrogate = rest.get(..6).is_some_and(|escape| {
            escape.starts_with("\\u")
                && u16::from_str_radix(&escape[2..], 16)
                    .is_ok_and(|unit| (0xd800..=0xdfff).contains(&unit))
        });
        let len = if surrogate {
            6
        } else {
            1 + rest[1..].chars().next().map_or(0, char::len_utf8)
        };
        if !surrogate {
            out.push_str(&rest[..len]);
        }
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// Canonical JSON: no whitespace, minimal escapes, keys in UTF-16 code unit
/// order. `value` must hold integers only, as [`parse`] guarantees.
pub(super) fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write(value, &mut out);
    out
}

fn write(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let mut entries: Vec<_> = fields.iter().collect();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push('{');
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write(&Value::from(key.as_str()), out);
                out.push(':');
                write(value, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        // serde_json escapes exactly the characters v2 requires.
        scalar => out.push_str(&scalar.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_shared_canonical_json_vectors() {
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/canonical-json.json")).unwrap();
        let cases = vectors["cases"].as_array().unwrap();
        assert!(cases.len() >= 25);
        for case in cases {
            let id = &case["id"];
            let raw = match case["inputHex"].as_str() {
                Some(hex) => hex::decode(hex).unwrap(),
                None => case["input"].as_str().unwrap().as_bytes().to_vec(),
            };
            let result = parse(&raw).map(|value| canonical(&value));
            let expected = &case["expected"];
            if expected["accepted"] == true {
                assert_eq!(
                    result.as_deref(),
                    Ok(expected["canonical"].as_str().unwrap()),
                    "{id}"
                );
            } else {
                assert_eq!(result.unwrap_err(), expected["reason"], "{id}");
            }
        }
    }

    #[test]
    fn malformed_strings_are_errors_not_panics() {
        for raw in [
            "\"",
            "\"\\",
            "\"\\あ\"",
            "\"\\u12\"",
            "\"\\ud800\\",
            "{\"a\"",
            "[1",
            "",
            "-",
            "tru",
        ] {
            assert!(parse(raw.as_bytes()).is_err(), "{raw}");
        }
    }
}
