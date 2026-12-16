//! Provider-side admission, execution, cancellation and replay of agreements.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::agreement::{Outcome, Record, Role};
use super::exec::Execution;
use super::policy::{self, Admission, Reject};
use super::task::{Agreement, Inbound, Key, MAX_INBOUND, Offer, Reply, output_chars};
use super::wire::{self, Envelope, Op};
use super::{Engine, now_ms};
use crate::agent::session::TurnError;

impl Engine {
    pub(super) fn offer(self: &Arc<Self>, envelope: Envelope<'_>, signed: &Value, now: u64) {
        let Ok(offer) = Offer::deserialize(envelope.body) else {
            return;
        };
        if !wire::valid_id(&offer.task) {
            return;
        }
        let key = Key::new(envelope.from, &offer.task);
        let fingerprint = offer.fingerprint();
        let (token, accept) = {
            let mut tasks = self.tasks();
            tasks.prune(Instant::now());
            let admitted = self.private.is_some() || self.transport.admits_tasks(envelope.from);
            if !admitted {
                self.reply(
                    envelope.from,
                    vec![Reply::reject(&offer.task, Reject::Membership)],
                );
                return;
            }
            if let Some(agreement) = tasks.inbound.get(&key) {
                let replies = if agreement.fingerprint == fingerprint {
                    agreement.replies(&offer.task)
                } else {
                    vec![Reply::reject(&offer.task, Reject::TaskConflict)]
                };
                self.reply(envelope.from, replies);
                return;
            }
            let mut active = 0;
            let mut peer_active = false;
            for (key, agreement) in &tasks.inbound {
                if matches!(agreement.state, Inbound::Running(_)) {
                    active += 1;
                    peer_active |= key.peer == envelope.from;
                }
            }
            let admission = Admission {
                from: envelope.from,
                admitted,
                private_member: self.private.is_some(),
                peer_active,
                active,
                now,
            };
            let decision = match &self.private {
                Some(private) => {
                    let state = private.state();
                    policy::check_access(
                        &self.config,
                        &offer,
                        admission,
                        state.policy.accept,
                        &state.policy.allow,
                        &state.policy.deny,
                    )
                }
                None => policy::check(&self.config, &offer, admission),
            }
            .and_then(|_| {
                offer.check_path(envelope.from, self.identity.did(), self.config.max_hops)
            })
            .and_then(|_| {
                if tasks.inbound.len() < MAX_INBOUND {
                    Ok(())
                } else {
                    Err(Reject::Busy)
                }
            });
            if let Err(reason) = decision {
                self.reply(envelope.from, vec![Reply::reject(&offer.task, reason)]);
                return;
            }

            let digest = offer.terms_digest();
            let token = Arc::new(CancellationToken::new());
            let accept_body = Reply::accept(&offer.task, &digest).body;
            let Ok(accept) = self.encode(Op::Accept, envelope.from, &accept_body) else {
                return;
            };
            let record = Record::new(
                Role::Provider,
                &offer.task,
                &offer.terms,
                signed.clone(),
                wire::decode_local(&accept),
            );
            self.record(&record);
            tasks.inbound.insert(
                key.clone(),
                Agreement {
                    fingerprint,
                    digest,
                    state: Inbound::Running(token.clone()),
                    record: Some(record),
                },
            );
            (token, accept)
        };
        let engine = self.clone();
        let deadline = Instant::now()
            + Duration::from_millis(offer.terms.deadline_ms.saturating_sub(now_ms()));
        let work = crate::daemon::activity::begin(crate::daemon::activity::AGENT);
        tokio::spawn(async move {
            let _work = work;
            engine.run_offer(key, offer, deadline, token, accept).await;
        });
    }

    async fn run_offer(
        self: Arc<Self>,
        key: Key,
        offer: Offer,
        deadline: Instant,
        token: Arc<CancellationToken>,
        accept: Vec<u8>,
    ) {
        let job = async {
            if let Err(error) = self.transmit(Op::Accept, &key.peer, accept).await {
                tracing::debug!(peer = %key.peer, %error, "agentnet accept delivery failed");
            }
            if Instant::now() >= deadline {
                return Err("deadline");
            }
            let output_limit = offer.terms.max_output_chars;
            let output = self
                .executor
                .execute(Execution::new(
                    offer,
                    key.peer.clone(),
                    deadline,
                    self.clone(),
                    token.as_ref().clone(),
                ))
                .await
                .map_err(|error| {
                    tracing::debug!(task = %key.task, %error, "agentnet executor failed");
                    error
                        .downcast_ref::<TurnError>()
                        .map_or("executor", TurnError::code)
                })?;
            if output_chars(&output) > output_limit {
                return Err("output_limit");
            }
            Ok(Reply::new(
                Op::Result,
                json!({ "task": key.task, "output": output }),
            ))
        };
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => Err("cancelled"),
            _ = sleep_until(deadline) => Err("deadline"),
            result = job => match result {
                result if Instant::now() < deadline => result,
                _ => Err("deadline"),
            },
        };
        let reply = result.unwrap_or_else(|code| Reply::error(&key.task, code));
        let (op, bytes) = {
            let _processing = self.processing();
            let mut tasks = self.tasks();
            let Some(agreement) = tasks.inbound.get_mut(&key).filter(|agreement| {
                matches!(&agreement.state, Inbound::Running(running) if Arc::ptr_eq(running, &token))
            }) else {
                return;
            };
            let now = Instant::now();
            let mut reply = agreement.finish(&key.task, reply, now);
            let mut bytes = self.encode(reply.op, &key.peer, &reply.body);
            if bytes.is_err() && reply.op == Op::Result {
                reply =
                    agreement.finish(&key.task, Reply::error(&key.task, "result_encoding"), now);
                bytes = self.encode(reply.op, &key.peer, &reply.body);
            }
            if let Some(mut record) = agreement.record.take() {
                let outcome = match &bytes {
                    Ok(bytes) => {
                        Outcome::from_reply(reply.op, &reply.body, &wire::decode_local(bytes))
                    }
                    Err(_) => Outcome::cancelled("network_inactive", None),
                };
                record.finish(outcome);
                self.record(&record);
            }
            (reply.op, bytes)
        };
        if let Ok(bytes) = bytes {
            self.reply_encoded(op, &key.peer, bytes);
        }
    }

    pub(super) fn provider_control(&self, envelope: Envelope<'_>) {
        let Some(task) = envelope.body["task"]
            .as_str()
            .filter(|id| wire::valid_id(id))
        else {
            return;
        };
        let mut tasks = self.tasks();
        if let Some(agreement) = tasks.inbound.get_mut(&Key::new(envelope.from, task)) {
            match (&mut agreement.state, envelope.op) {
                (Inbound::Running(token), Op::Cancel) => token.cancel(),
                (Inbound::Finished { acknowledged, .. }, Op::Ack) => *acknowledged = true,
                _ => {}
            }
        }
    }
}
