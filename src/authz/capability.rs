//! Adapters between the local policy and the shared Grant format.

use std::fmt::Write;

use base64::Engine;
use mist_auth::grant::{Grant, Purpose, UsageLimit};
use mist_auth::state::StateStore;

use super::{Action, Limits, Period, Service};

impl Service {
    pub(super) fn purpose(self) -> Purpose {
        match self {
            Self::Ai => Purpose::Ai,
            Self::Escrow => Purpose::Escrow,
        }
    }
}

impl Action {
    pub(super) fn grant_action(self) -> &'static str {
        match self {
            Self::Infer => "infer",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

impl From<UsageLimit> for Limits {
    fn from(limit: UsageLimit) -> Self {
        use mist_auth::grant::Period as GrantPeriod;
        Self {
            period: match limit.period {
                GrantPeriod::Day => Period::Day,
                GrantPeriod::Month => Period::Month,
                GrantPeriod::Total => Period::Total,
            },
            max_requests: limit.max_requests.map(|n| n as u64),
            max_output_chars: limit.max_output_chars.map(|n| n as u64),
            max_stored_bytes: limit.max_stored_bytes.map(|n| n as u64),
        }
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Escapes a room name, or any literal resource segment, as one Grant segment.
pub fn room_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || b"._~:-".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("String writes are infallible");
        }
    }
    encoded
}

pub(super) fn exact_slot(resource: &str) -> bool {
    resource
        .split_once('/')
        .is_some_and(|(room, slot)| !room.is_empty() && valid_id(slot))
}

/// Escrow heads store the raw Ed25519 writer key as base64url.
pub fn writer_did(writer: &str) -> Option<String> {
    if writer.len() != 43 {
        return None;
    }
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(writer)
        .ok()?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key.try_into().ok()?).ok()?;
    mist_auth::did::from_key(&key).ok()
}

pub(super) fn signed_for(grant: &Grant, holder: &str) -> mist_auth::Result<()> {
    // Verify the chain at its start for structural admission and deny evidence.
    // Current time, verifier, and live state are checked separately for access.
    StateStore::default().track_presented_grant(grant, holder, &[], grant.links()[0].nbf)
}

pub(super) fn stopped(states: &StateStore, did: &str, purpose: Purpose) -> bool {
    states.retired_at(did).is_some()
        || (matches!(
            purpose,
            Purpose::Tunnel | Purpose::FileSign | Purpose::Agreement
        ) && states
            .root(did)
            .is_some_and(|r| r.conflict_evidence().is_some()))
}
