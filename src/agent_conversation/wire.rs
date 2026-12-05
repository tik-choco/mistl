//! The conversation object carried inside a signed `mistl-dm-agent-v1` frame
//! (the frame itself is built and verified in [`crate::dm::wire`]).
//!
//! `body` and `result` are untrusted peer data: plain text to show or pass on
//! as data, never something to execute.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dm::wire::{MAX_SKEW_MS, has_forbidden_control, is_valid_id};

/// The only conversation object version this build understands.
pub const VERSION: u32 = 1;
/// Largest request `body` and reply `result`, in UTF-8 bytes (each).
pub const MAX_TEXT_BYTES: usize = 8 * 1024;
/// Lifetime of a request unless the requester picks another one.
pub const DEFAULT_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// Longest lifetime a request may ask for.
pub const MAX_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    #[serde(rename = "agent-request")]
    Request,
    #[serde(rename = "agent-status")]
    Status,
    #[serde(rename = "agent-reply")]
    Reply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentStatus {
    Requested,
    Accepted,
    Rejected,
    InProgress,
    Done,
    Failed,
}

impl AgentStatus {
    /// The only legal moves; `rejected`, `done` and `failed` are final.
    pub fn can_become(self, next: Self) -> bool {
        use AgentStatus::*;
        matches!(
            (self, next),
            (Requested, Accepted | Rejected) | (Accepted, InProgress) | (InProgress, Done | Failed)
        )
    }

    /// The kind of message that reports this status.
    fn kind(self) -> AgentKind {
        match self {
            Self::Requested => AgentKind::Request,
            Self::Accepted | Self::Rejected | Self::InProgress => AgentKind::Status,
            Self::Done | Self::Failed => AgentKind::Reply,
        }
    }
}

/// One message of an agent conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentObject {
    pub version: u32,
    pub kind: AgentKind,
    pub request_id: String,
    pub thread_id: String,
    /// Position within one request: 0 for the request, then +1 per message.
    pub seq: u32,
    pub status: AgentStatus,
    /// When the request was created (ms); repeated by every follow-up.
    pub created_at: u64,
    /// When the request expires (ms); repeated by every follow-up.
    pub expires_at: u64,
    /// Request text (`agent-request` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Outcome text (`agent-reply` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// Why a conversation object is not acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ObjectError {
    #[error("unsupported conversation version")]
    UnsupportedVersion,
    #[error("the request has expired")]
    Expired,
    #[error("invalid conversation object: {0}")]
    Invalid(&'static str),
}

fn check_text(text: &str) -> Result<(), ObjectError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(ObjectError::Invalid("text is longer than 8 KiB"));
    }
    if has_forbidden_control(text, true) {
        return Err(ObjectError::Invalid("text contains control characters"));
    }
    Ok(())
}

impl AgentObject {
    /// A new request with the default lifetime.
    pub fn request(request_id: &str, thread_id: &str, body: &str, created_at: u64) -> Self {
        Self {
            version: VERSION,
            kind: AgentKind::Request,
            request_id: request_id.to_string(),
            thread_id: thread_id.to_string(),
            seq: 0,
            status: AgentStatus::Requested,
            created_at,
            expires_at: created_at.saturating_add(DEFAULT_TTL_MS),
            body: Some(body.to_string()),
            result: None,
        }
    }

    /// The message that follows this one in the same request. Whether the
    /// move is legal is checked by [`super::Exchange::apply`].
    pub fn next(&self, status: AgentStatus, result: Option<&str>) -> Self {
        Self {
            version: VERSION,
            kind: status.kind(),
            request_id: self.request_id.clone(),
            thread_id: self.thread_id.clone(),
            seq: self.seq.saturating_add(1),
            status,
            created_at: self.created_at,
            expires_at: self.expires_at,
            body: None,
            result: result.map(str::to_string),
        }
    }

    /// Parses and validates a received object. The version is checked first,
    /// so a newer format is reported as such whatever else it changed.
    pub fn parse(value: &Value, now_ms: u64) -> Result<Self, ObjectError> {
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .ok_or(ObjectError::Invalid("missing version"))?;
        if version != u64::from(VERSION) {
            return Err(ObjectError::UnsupportedVersion);
        }
        let object =
            Self::deserialize(value).map_err(|_| ObjectError::Invalid("unexpected shape"))?;
        object.validate(now_ms)?;
        Ok(object)
    }

    /// Everything that can be checked on one message alone.
    pub fn validate(&self, now_ms: u64) -> Result<(), ObjectError> {
        if self.version != VERSION {
            return Err(ObjectError::UnsupportedVersion);
        }
        if !is_valid_id(&self.request_id) || !is_valid_id(&self.thread_id) {
            return Err(ObjectError::Invalid("bad requestId or threadId"));
        }
        if self.status.kind() != self.kind {
            return Err(ObjectError::Invalid("status does not fit the kind"));
        }
        if (self.kind == AgentKind::Request) != (self.seq == 0) {
            return Err(ObjectError::Invalid("bad seq"));
        }
        match self.expires_at.checked_sub(self.created_at) {
            Some(ttl) if ttl > 0 && ttl <= MAX_TTL_MS => {}
            _ => return Err(ObjectError::Invalid("bad lifetime")),
        }
        // A creation time in the future would stretch the maximum lifetime.
        if self.created_at > now_ms.saturating_add(MAX_SKEW_MS) {
            return Err(ObjectError::Invalid("created in the future"));
        }
        if now_ms >= self.expires_at {
            return Err(ObjectError::Expired);
        }
        if self.body.is_some() != (self.kind == AgentKind::Request) {
            return Err(ObjectError::Invalid("body belongs to a request only"));
        }
        if self.result.is_some() != (self.kind == AgentKind::Reply) {
            return Err(ObjectError::Invalid("result belongs to a reply only"));
        }
        if let Some(body) = &self.body {
            if body.is_empty() {
                return Err(ObjectError::Invalid("empty body"));
            }
            check_text(body)?;
        }
        if let Some(result) = &self.result {
            check_text(result)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_700_000_000_000;

    fn request() -> AgentObject {
        AgentObject::request(&"a".repeat(32), &"b".repeat(32), "do it", NOW)
    }

    #[test]
    fn serializes_with_the_documented_names() {
        let progress = request()
            .next(AgentStatus::Accepted, None)
            .next(AgentStatus::InProgress, None);
        assert_eq!(
            serde_json::to_value(&progress).unwrap(),
            json!({
                "version": 1, "kind": "agent-status",
                "requestId": "a".repeat(32), "threadId": "b".repeat(32),
                "seq": 2, "status": "in-progress",
                "createdAt": NOW, "expiresAt": NOW + DEFAULT_TTL_MS,
            })
        );
    }

    #[test]
    fn unsupported_versions_and_unknown_shapes_are_refused() {
        let good = serde_json::to_value(request()).unwrap();
        assert_eq!(AgentObject::parse(&good, NOW), Ok(request()));
        for version in [0u64, 2, u64::from(u32::MAX) + 1] {
            let mut v = good.clone();
            v["version"] = json!(version);
            v["addedLater"] = json!(true);
            assert_eq!(
                AgentObject::parse(&v, NOW),
                Err(ObjectError::UnsupportedVersion)
            );
        }
        for (key, value) in [
            ("version", json!("1")),
            ("kind", json!("agent-command")),
            ("status", json!("cancelled")),
            ("file", json!({"cid": "x"})),
            ("requestId", json!("../etc")),
            ("threadId", json!("")),
            ("seq", json!(1)),
            ("status", json!("done")),
            ("result", json!("early")),
            ("body", json!("")),
            ("body", json!(null)),
            ("body", json!("a\u{0}b")),
        ] {
            let mut v = good.clone();
            v[key] = value.clone();
            assert!(
                matches!(AgentObject::parse(&v, NOW), Err(ObjectError::Invalid(_))),
                "{key} = {value}"
            );
        }
    }

    #[test]
    fn text_limit_counts_utf8_bytes() {
        let mut object = request();
        // 2730 three-byte characters plus two bytes is exactly 8 KiB.
        let exact = format!("{}aa", "あ".repeat(2730));
        assert_eq!(exact.len(), MAX_TEXT_BYTES);
        object.body = Some(exact.clone());
        assert!(object.validate(NOW).is_ok());
        object.body = Some(format!("{exact}a"));
        assert!(object.validate(NOW).is_err());

        let mut reply = request().next(AgentStatus::Done, Some(&exact));
        assert!(reply.validate(NOW).is_ok());
        reply.result = Some(format!("{exact}a"));
        assert!(reply.validate(NOW).is_err());
    }

    #[test]
    fn lifetime_and_expiry_boundaries() {
        let mut object = request();
        assert_eq!(object.expires_at - object.created_at, DEFAULT_TTL_MS);
        object.expires_at = NOW + MAX_TTL_MS;
        assert!(object.validate(NOW).is_ok());
        assert!(object.validate(NOW + MAX_TTL_MS - 1).is_ok());
        assert_eq!(object.validate(NOW + MAX_TTL_MS), Err(ObjectError::Expired));
        for expires_at in [NOW + MAX_TTL_MS + 1, NOW, NOW - 1] {
            object.expires_at = expires_at;
            assert!(object.validate(NOW).is_err(), "{expires_at}");
        }
        let object = request();
        assert!(object.validate(NOW - MAX_SKEW_MS).is_ok());
        assert!(object.validate(NOW - MAX_SKEW_MS - 1).is_err());
    }
}
