//! Provider admission order and local resource ceilings.

use serde::Serialize;

use crate::config::{AgentNetAccept, AgentNetConfig};

use super::card::MAX_INPUT;
use super::task::{Offer, Terms};

pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 60;
pub(super) const MAX_ACTIVE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reject {
    Membership,
    Deny,
    Allowlist,
    Off,
    Capability,
    Busy,
    Terms,
    Hop,
    Chain,
    TaskConflict,
}

impl Terms {
    pub fn ceilings(now: u64) -> Self {
        Self {
            deadline_ms: now + MAX_TIMEOUT_SECS * 1000,
            max_rounds: 4,
            max_tool_calls: 8,
            max_output_chars: 8192,
        }
    }

    pub fn clamp(&self, ceilings: &Self) -> Self {
        Self {
            deadline_ms: self.deadline_ms.min(ceilings.deadline_ms),
            max_rounds: self.max_rounds.min(ceilings.max_rounds),
            max_tool_calls: self.max_tool_calls.min(ceilings.max_tool_calls),
            max_output_chars: self.max_output_chars.min(ceilings.max_output_chars),
        }
    }
}

pub(super) struct Admission<'a> {
    pub from: &'a str,
    pub admitted: bool,
    pub private_member: bool,
    pub peer_active: bool,
    pub active: usize,
    pub now: u64,
}

pub(super) fn check(
    config: &AgentNetConfig,
    offer: &Offer,
    ctx: Admission<'_>,
) -> Result<Terms, Reject> {
    check_access(
        config,
        offer,
        ctx,
        config.accept,
        &config.allow,
        &config.deny,
    )
}

pub(super) fn check_access(
    config: &AgentNetConfig,
    offer: &Offer,
    ctx: Admission<'_>,
    accept: AgentNetAccept,
    allow: &[String],
    deny: &[String],
) -> Result<Terms, Reject> {
    if !ctx.admitted {
        return Err(Reject::Membership);
    }
    if deny.iter().any(|rule| rule == ctx.from || rule == "*") {
        return Err(Reject::Deny);
    }
    match accept {
        AgentNetAccept::Off => return Err(Reject::Off),
        AgentNetAccept::Allowlist
            if !allow
                .iter()
                .any(|rule| rule == ctx.from || (ctx.private_member && rule == "*")) =>
        {
            return Err(Reject::Allowlist);
        }
        AgentNetAccept::Members | AgentNetAccept::Allowlist => {}
    }
    if !config.caps.iter().any(|cap| cap.id == offer.cap) || offer.input_bytes() > MAX_INPUT {
        return Err(Reject::Capability);
    }
    if ctx.peer_active || ctx.active >= MAX_ACTIVE {
        return Err(Reject::Busy);
    }
    let clamped = offer.terms.clamp(&Terms::ceilings(ctx.now));
    if clamped != offer.terms || clamped.deadline_ms <= ctx.now {
        return Err(Reject::Terms);
    }
    Ok(clamped)
}
