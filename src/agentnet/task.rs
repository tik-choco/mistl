//! Task bodies, signed terms digests and the in-memory agreement lifecycle.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::agreement::{Outcome, Record, Role};
use super::policy;
use super::wire::{self, Op};
use crate::wiresign::stable_stringify;

pub(super) const RETENTION: Duration = Duration::from_secs(10 * 60);
pub(super) const MAX_INBOUND: usize = 4096;
pub(super) const MAX_OUTBOUND: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Terms {
    pub deadline_ms: u64,
    pub max_rounds: u32,
    pub max_tool_calls: u32,
    pub max_output_chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Offer {
    pub task: String,
    pub cap: String,
    pub input: Value,
    pub terms: Terms,
    pub hop: u8,
    pub chain: Vec<String>,
}

pub(super) fn digest(value: &Value) -> String {
    hex::encode(Sha256::digest(stable_stringify(value)))
}

impl Offer {
    pub fn terms_digest(&self) -> String {
        digest(&json!({
            "task": self.task, "cap": self.cap,
            "input_digest": digest(&self.input), "terms": self.terms,
        }))
    }

    pub fn fingerprint(&self) -> String {
        digest(&json!(self))
    }

    pub fn input_bytes(&self) -> usize {
        self.input.to_string().len()
    }

    pub fn check_path(
        &self,
        from: &str,
        provider: &str,
        max_hops: u8,
    ) -> Result<(), policy::Reject> {
        let mut seen = std::collections::HashSet::new();
        if self.chain.last().is_none_or(|last| last != from)
            || self
                .chain
                .iter()
                .any(|did| did == provider || !wire::did_shape(did) || !seen.insert(did))
        {
            return Err(policy::Reject::Chain);
        }
        if self.chain.len() - 1 + usize::from(self.hop) > usize::from(max_hops) {
            return Err(policy::Reject::Hop);
        }
        Ok(())
    }

    pub fn delegate_path(&self, provider: &str) -> Option<(u8, Vec<String>)> {
        let hop = self.hop.checked_sub(1)?;
        let mut chain = self.chain.clone();
        chain.push(provider.to_owned());
        Some((hop, chain))
    }
}

#[derive(Debug, Clone)]
pub(super) struct Reply {
    pub op: Op,
    pub body: Value,
}

impl Reply {
    pub fn new(op: Op, body: Value) -> Self {
        Self { op, body }
    }

    pub fn accept(task: &str, digest: &str) -> Self {
        Self::new(Op::Accept, json!({ "task": task, "terms_digest": digest }))
    }

    pub fn reject(task: &str, reason: policy::Reject) -> Self {
        Self::new(Op::Reject, json!({ "task": task, "reason": reason }))
    }

    pub fn error(task: &str, code: &str) -> Self {
        Self::new(Op::Error, json!({ "task": task, "code": code }))
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub peer: String,
    pub task: String,
}

impl Key {
    pub fn new(peer: &str, task: &str) -> Self {
        Self {
            peer: peer.into(),
            task: task.into(),
        }
    }
}

pub(super) enum Inbound {
    Running(Arc<CancellationToken>),
    Finished {
        reply: Reply,
        expires: Instant,
        acknowledged: bool,
    },
}

pub(super) struct Agreement {
    pub fingerprint: String,
    pub digest: String,
    pub state: Inbound,
    pub record: Option<Record>,
}

impl Agreement {
    pub fn replies(&self, task: &str) -> Vec<Reply> {
        let mut replies = vec![Reply::accept(task, &self.digest)];
        if let Inbound::Finished { reply, .. } = &self.state {
            replies.push(reply.clone());
        }
        replies
    }

    pub fn finish(&mut self, task: &str, mut reply: Reply, now: Instant) -> Reply {
        if let Inbound::Running(token) = &self.state
            && token.is_cancelled()
        {
            reply = Reply::error(task, "cancelled");
        }
        self.state = Inbound::Finished {
            reply: reply.clone(),
            expires: now + RETENTION,
            acknowledged: false,
        };
        reply
    }
}

pub(super) enum CallOutcome {
    Output(Value),
    Rejected(String),
    Failed(String),
}

/// Text results use Unicode scalar counts. Other JSON results use their
/// serialized length, including JSON punctuation.
pub(super) fn output_chars(output: &Value) -> usize {
    match output.as_str() {
        Some(text) => text.chars().count(),
        None => output.to_string().chars().count(),
    }
}

pub(super) struct Outbound {
    pub digest: String,
    pub terms: Terms,
    pub offer_wire: Value,
    pub agreement: Option<Record>,
    pub terminal: Option<(CallOutcome, Outcome)>,
    pub result: oneshot::Sender<CallOutcome>,
}

impl Outbound {
    /// An authenticated result may overtake its accept. Deliver it only
    /// after the caller sees consent over the original terms.
    pub fn response(
        &mut self,
        op: Op,
        body: &Value,
        signed: &Value,
    ) -> Option<(CallOutcome, Option<Outcome>)> {
        match op {
            Op::Accept
                if self.agreement.is_none()
                    && body["terms_digest"].as_str() == Some(&self.digest) =>
            {
                self.agreement = Some(Record::new(
                    Role::Caller,
                    body["task"].as_str()?,
                    &self.terms,
                    std::mem::take(&mut self.offer_wire),
                    signed.clone(),
                ));
            }
            Op::Reject if self.agreement.is_none() => {
                return Some((CallOutcome::Rejected(body["reason"].as_str()?.into()), None));
            }
            Op::Result if self.terminal.is_none() => {
                let output = body.get("output")?;
                if output_chars(output) <= self.terms.max_output_chars {
                    self.terminal = Some((
                        CallOutcome::Output(output.clone()),
                        Outcome::from_reply(op, body, signed),
                    ));
                }
            }
            Op::Error if self.terminal.is_none() => {
                self.terminal = Some((
                    CallOutcome::Failed(body["code"].as_str()?.into()),
                    Outcome::from_reply(op, body, signed),
                ));
            }
            Op::Progress if self.agreement.is_some() => {
                if let Some(note) = body["note"].as_str() {
                    tracing::debug!(task = body["task"].as_str(), %note, "agentnet task progress");
                }
            }
            _ => {}
        }
        if self.agreement.is_some() {
            self.terminal
                .take()
                .map(|(result, outcome)| (result, Some(outcome)))
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct Tasks {
    pub inbound: HashMap<Key, Agreement>,
    pub outbound: HashMap<Key, Outbound>,
    /// Completed outbound tasks, so fresh envelopes replaying a result can
    /// receive another ACK after the original call has returned.
    pub completed: HashMap<Key, Instant>,
}

impl Tasks {
    pub fn invalidate(
        &mut self,
        banned: impl Fn(&str) -> bool,
        reason: &str,
        record: impl Fn(&Record),
    ) {
        self.inbound.retain(|key, agreement| {
            if !banned(&key.peer) {
                return true;
            }
            if let Inbound::Running(token) = &agreement.state {
                token.cancel();
                if let Some(mut agreement) = agreement.record.take() {
                    agreement.finish(Outcome::cancelled(reason, None));
                    record(&agreement);
                }
            }
            false
        });
        for (_, call) in self.outbound.extract_if(|key, _| banned(&key.peer)) {
            if let Some(mut agreement) = call.agreement {
                agreement.finish(Outcome::cancelled(reason, None));
                record(&agreement);
            }
            let _ = call.result.send(CallOutcome::Failed(reason.into()));
        }
        self.completed.retain(|key, _| !banned(&key.peer));
    }

    pub fn prune(&mut self, now: Instant) {
        self.inbound.retain(|_, agreement| match &agreement.state {
            Inbound::Running(_) => true,
            Inbound::Finished { expires, .. } => *expires > now,
        });
        self.completed.retain(|_, expiry| *expiry > now);
    }

    pub fn remember_completion(&mut self, key: Key, now: Instant) {
        if self.completed.len() == MAX_INBOUND
            && let Some(oldest) = self.completed.iter().min_by_key(|(_, expiry)| *expiry)
        {
            let oldest = oldest.0.clone();
            self.completed.remove(&oldest);
        }
        self.completed.insert(key, now + RETENTION);
    }
}
