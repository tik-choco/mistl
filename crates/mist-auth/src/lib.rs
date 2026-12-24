//! Grant v1 delegation and State v1 signed device and revocation records.

#![forbid(unsafe_code)]

pub mod canonical;
pub mod did;
pub mod grant;
pub mod state;

#[cfg(test)]
mod tests;

use serde_json::Value;

pub type Reject = &'static str;
pub type Result<T> = std::result::Result<T, Reject>;

const DAY: i64 = 86_400_000;
const FIVE_MINUTES: i64 = 300_000;

fn fields(value: &Value, required: &[&str], optional: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        required.iter().all(|key| object.contains_key(*key))
            && object
                .keys()
                .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str()))
    })
}

fn valid_time(time: i64) -> bool {
    (0..=canonical::MAX_INTEGER).contains(&time)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
