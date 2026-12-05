//! Conversations between agents: message format and validation only (see
//! `docs/agent-conversations.md`). Nothing here stores, resends, approves or
//! runs anything, and the daemon does not consume these messages yet.

// Format and validation come first; the daemon has no caller for them yet.
#![allow(dead_code)]

pub mod wire;

use wire::{AgentKind, AgentObject, AgentStatus, ObjectError};

/// Why a message cannot open or advance an [`Exchange`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    #[error(transparent)]
    Object(#[from] ObjectError),
    #[error("sender or recipient is not the expected participant")]
    WrongParticipant,
    #[error("the message belongs to a different request")]
    WrongRequest,
    #[error("unexpected seq")]
    OutOfOrder,
    #[error("illegal status transition")]
    IllegalTransition,
}

/// The state of one request between two DIDs. The DIDs passed in must come
/// from a verified frame (its signed `fromId` and `to`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
    requester: String,
    responder: String,
    last: AgentObject,
}

impl Exchange {
    /// Starts tracking an `agent-request` sent by `from` to `to`.
    pub fn open(
        from: &str,
        to: &str,
        request: &AgentObject,
        now_ms: u64,
    ) -> Result<Self, TransitionError> {
        request.validate(now_ms)?;
        if request.kind != AgentKind::Request {
            return Err(TransitionError::IllegalTransition);
        }
        if from == to {
            return Err(TransitionError::WrongParticipant);
        }
        Ok(Self {
            requester: from.to_string(),
            responder: to.to_string(),
            last: request.clone(),
        })
    }

    pub fn status(&self) -> AgentStatus {
        self.last.status
    }

    /// Applies a follow-up. Only the recipient of the request may send one,
    /// and only back to the requester. A refused message changes nothing.
    pub fn apply(
        &mut self,
        from: &str,
        to: &str,
        next: &AgentObject,
        now_ms: u64,
    ) -> Result<(), TransitionError> {
        next.validate(now_ms)?;
        if from != self.responder || to != self.requester {
            return Err(TransitionError::WrongParticipant);
        }
        if next.request_id != self.last.request_id
            || next.thread_id != self.last.thread_id
            || next.created_at != self.last.created_at
            || next.expires_at != self.last.expires_at
        {
            return Err(TransitionError::WrongRequest);
        }
        if !self.last.status.can_become(next.status) {
            return Err(TransitionError::IllegalTransition);
        }
        if self.last.seq.checked_add(1) != Some(next.seq) {
            return Err(TransitionError::OutOfOrder);
        }
        self.last = next.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::wire::AgentStatus::*;
    use super::*;

    const NOW: u64 = 1_700_000_000_000;
    const A: &str = "did:key:requester";
    const B: &str = "did:key:responder";

    fn request() -> AgentObject {
        AgentObject::request(&"a".repeat(32), &"b".repeat(32), "do it", NOW)
    }

    fn result_for(status: AgentStatus) -> Option<&'static str> {
        matches!(status, Done | Failed).then_some("out")
    }

    #[test]
    fn legal_paths_run_to_a_final_status() {
        let paths: [&[AgentStatus]; 3] = [
            &[Rejected],
            &[Accepted, InProgress, Done],
            &[Accepted, InProgress, Failed],
        ];
        for path in paths {
            let mut last = request();
            let mut exchange = Exchange::open(A, B, &last, NOW).unwrap();
            for &status in path {
                last = last.next(status, result_for(status));
                exchange.apply(B, A, &last, NOW).unwrap();
                assert_eq!(exchange.status(), status);
            }
        }
    }

    #[test]
    fn only_the_listed_transitions_are_legal() {
        let all = [Requested, Accepted, Rejected, InProgress, Done, Failed];
        let legal = [
            (Requested, Accepted),
            (Requested, Rejected),
            (Accepted, InProgress),
            (InProgress, Done),
            (InProgress, Failed),
        ];
        for from in all {
            for to in all {
                assert_eq!(
                    from.can_become(to),
                    legal.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn refused_follow_ups_change_nothing() {
        let request = request();
        let mut exchange = Exchange::open(A, B, &request, NOW).unwrap();
        let before = exchange.clone();
        let accepted = request.next(Accepted, None);

        for (from, to) in [(A, B), ("did:key:other", A), (B, "did:key:other")] {
            assert_eq!(
                exchange.apply(from, to, &accepted, NOW),
                Err(TransitionError::WrongParticipant)
            );
        }
        let mut other = accepted.clone();
        other.request_id = "c".repeat(32);
        let mut extended = accepted.clone();
        extended.expires_at += 1;
        for wrong in [other, extended] {
            assert_eq!(
                exchange.apply(B, A, &wrong, NOW),
                Err(TransitionError::WrongRequest)
            );
        }
        let mut skipped = accepted.clone();
        skipped.seq = 2;
        assert_eq!(
            exchange.apply(B, A, &skipped, NOW),
            Err(TransitionError::OutOfOrder)
        );
        assert_eq!(
            exchange.apply(B, A, &request.next(Done, Some("x")), NOW),
            Err(TransitionError::IllegalTransition)
        );
        assert_eq!(
            exchange.apply(B, A, &accepted, accepted.expires_at),
            Err(TransitionError::Object(ObjectError::Expired))
        );
        assert_eq!(exchange, before);
    }

    #[test]
    fn only_a_request_between_two_parties_opens_an_exchange() {
        assert_eq!(
            Exchange::open(A, B, &request().next(Accepted, None), NOW),
            Err(TransitionError::IllegalTransition)
        );
        assert_eq!(
            Exchange::open(A, A, &request(), NOW),
            Err(TransitionError::WrongParticipant)
        );
    }
}
