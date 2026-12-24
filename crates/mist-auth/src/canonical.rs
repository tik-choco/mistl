use crate::Result;
use serde_json::{Map, Value};

pub const MAX_INTEGER: i64 = (1 << 53) - 1;
const MAX_DEPTH: usize = 128;

/// Parse strict JSON with safe integers and at most 128 nested containers.
pub fn parse(bytes: &[u8]) -> Result<Value> {
    let text = std::str::from_utf8(bytes).map_err(|_| "utf8")?;
    if bytes.starts_with(b"\xef\xbb\xbf") {
        return Err("bom");
    }
    let mut parser = Parser { text, pos: 0 };
    let value = parser.value(1)?;
    if parser.token().is_some() {
        return Err("syntax");
    }
    Ok(value)
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn token(&mut self) -> Option<u8> {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
        self.peek()
    }

    fn take(&mut self, bytes: &str) -> bool {
        if self.text.as_bytes()[self.pos..].starts_with(bytes.as_bytes()) {
            self.pos += bytes.len();
            return true;
        }
        false
    }

    fn value(&mut self, depth: usize) -> Result<Value> {
        match self.token() {
            Some(b'{' | b'[') if depth > MAX_DEPTH => Err("depth"),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Value::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') if self.take("true") => Ok(Value::Bool(true)),
            Some(b'f') if self.take("false") => Ok(Value::Bool(false)),
            Some(b'n') if self.take("null") => Ok(Value::Null),
            _ => Err("syntax"),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value> {
        self.pos += 1;
        let mut map = Map::new();
        if self.token() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            if self.token() != Some(b'"') {
                return Err("syntax");
            }
            let key = self.string()?;
            if map.contains_key(&key) {
                return Err("duplicate-key");
            }
            if self.token() != Some(b':') {
                return Err("syntax");
            }
            self.pos += 1;
            map.insert(key, self.value(depth + 1)?);
            match self.token() {
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                Some(b',') => self.pos += 1,
                _ => return Err("syntax"),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value> {
        self.pos += 1;
        let mut array = Vec::new();
        if self.token() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(array));
        }
        loop {
            array.push(self.value(depth + 1)?);
            match self.token() {
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(array));
                }
                Some(b',') => self.pos += 1,
                _ => return Err("syntax"),
            }
        }
    }

    fn string(&mut self) -> Result<String> {
        self.pos += 1;
        let mut start = self.pos;
        let mut output = String::new();
        loop {
            match self.peek() {
                Some(b'"') => {
                    output.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    return Ok(output);
                }
                Some(b'\\') => {
                    output.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    let escape = self.peek().ok_or("syntax")?;
                    self.pos += 1;
                    output.push(match escape {
                        b'"' | b'\\' | b'/' => char::from(escape),
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode_escape()?,
                        _ => return Err("syntax"),
                    });
                    start = self.pos;
                }
                Some(0..=31) | None => return Err("syntax"),
                _ => self.pos += 1,
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char> {
        let first = u32::from(self.hex_unit()?);
        let code = match first {
            0xd800..=0xdbff => {
                if !self.take("\\u") {
                    return Err("surrogate");
                }
                let second = u32::from(self.hex_unit()?);
                if !(0xdc00..=0xdfff).contains(&second) {
                    return Err("surrogate");
                }
                0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
            }
            0xdc00..=0xdfff => return Err("surrogate"),
            _ => first,
        };
        char::from_u32(code).ok_or("surrogate")
    }

    fn hex_unit(&mut self) -> Result<u16> {
        let start = self.pos;
        self.pos += 4;
        let unit = self.text.get(start..self.pos).ok_or("syntax")?;
        if !unit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("syntax");
        }
        u16::from_str_radix(unit, 16).map_err(|_| "syntax")
    }

    fn digits(&mut self) -> Result<()> {
        let start = self.pos;
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.pos += 1;
        }
        (self.pos != start).then_some(()).ok_or("syntax")
    }

    fn number(&mut self) -> Result<Value> {
        let start = self.pos;
        self.take("-");
        if self.take("0") {
            if self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                return Err("syntax");
            }
        } else {
            self.digits()?;
        }
        let fraction = self.take(".");
        if fraction {
            self.digits()?;
        }
        let exponent = self.take("e") || self.take("E");
        if exponent {
            if !self.take("+") {
                self.take("-");
            }
            self.digits()?;
        }
        if self
            .peek()
            .is_some_and(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}'))
        {
            return Err("syntax");
        }
        let token = &self.text[start..self.pos];
        if fraction || exponent || token == "-0" {
            return Err("number");
        }
        let n = token.parse::<i64>().map_err(|_| "number")?;
        if !(-MAX_INTEGER..=MAX_INTEGER).contains(&n) {
            return Err("number");
        }
        Ok(Value::from(n))
    }
}

/// Serialize with minimal escaping and UTF-16 object key ordering.
pub fn serialize(value: &Value) -> Result<String> {
    let mut output = String::new();
    write(value, &mut output, 1, None)?;
    Ok(output)
}

pub(crate) fn signing_string(prefix: &str, value: &Value, signature: &str) -> Result<String> {
    if !value.is_object() {
        return Err("schema");
    }
    let mut output = String::from(prefix);
    write(value, &mut output, 1, Some(signature))?;
    Ok(output)
}

fn write(value: &Value, output: &mut String, depth: usize, omit: Option<&str>) -> Result<()> {
    if depth > MAX_DEPTH && (value.is_array() || value.is_object()) {
        return Err("depth");
    }
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map
                .iter()
                .filter(|(key, _)| Some(key.as_str()) != omit)
                .collect();
            entries.sort_unstable_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            output.push('{');
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i != 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).map_err(|_| "syntax")?);
                output.push(':');
                write(value, output, depth + 1, None)?;
            }
            output.push('}');
        }
        Value::Array(array) => {
            output.push('[');
            for (i, value) in array.iter().enumerate() {
                if i != 0 {
                    output.push(',');
                }
                write(value, output, depth + 1, None)?;
            }
            output.push(']');
        }
        Value::Number(number) => {
            let integer = number
                .as_i64()
                .filter(|n| (-MAX_INTEGER..=MAX_INTEGER).contains(n))
                .ok_or("number")?;
            output.push_str(&integer.to_string());
        }
        _ => output.push_str(&value.to_string()),
    }
    Ok(())
}
