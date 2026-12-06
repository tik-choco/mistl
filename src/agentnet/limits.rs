//! The bounded DM replay cache and fixed-window limits, scoped to agentnet.

use std::time::Instant;

use crate::dm::limits::{Dedupe, RateLimiter};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reject {
    Duplicate,
    RateLimited,
}

pub(super) struct Inbox {
    dedupe: Dedupe,
    rate: RateLimiter,
}

impl Inbox {
    pub fn new(now: Instant) -> Self {
        Self {
            dedupe: Dedupe::default(),
            rate: RateLimiter::new(now),
        }
    }

    pub fn check(&mut self, node: &str, did: &str, id: &str, now: Instant) -> Result<(), Reject> {
        if self.dedupe.contains(did, id) {
            return Err(Reject::Duplicate);
        }
        if !self.rate.allow(node, now) {
            return Err(Reject::RateLimited);
        }
        Ok(())
    }

    /// Remember only authenticated envelopes. A forged id cannot preempt a
    /// signed envelope, and a transport replay does not spend rate budget.
    pub fn remember(&mut self, did: &str, id: &str, now: Instant) -> bool {
        self.dedupe.insert(did, id, now)
    }
}
