//! Caller-side discovery and task agreement. A call waits for authenticated
//! application replies and retries the same offer with fresh envelope ids.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior, timeout_at};

use crate::identity::pubkey_from_did;

use super::agreement::Outcome;
use super::task::{CallOutcome, Key, MAX_OUTBOUND, Offer, Outbound, Reply, Terms};
use super::wire::{self, BROADCAST, Envelope, Op};
use super::{CallPath, Engine, now_ms, policy};

const RETRY: Duration = Duration::from_secs(5);

pub(crate) fn valid_cap(cap: &str) -> bool {
    !cap.trim().is_empty() && cap.len() <= 128
}

#[derive(Debug, Serialize)]
pub(super) struct CallResult {
    task: String,
    from: String,
    pub output: Value,
}

struct PendingCall<'a> {
    engine: &'a Arc<Engine>,
    key: Key,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        let call = self.engine.tasks().outbound.remove(&self.key);
        let Some(call) = call else { return };
        let body = json!({ "task": self.key.task });
        let bytes = self.engine.encode(Op::Cancel, &self.key.peer, &body).ok();
        if let Some(mut agreement) = call.agreement {
            let signed = bytes.as_deref().map(wire::decode_local);
            agreement.finish(Outcome::cancelled("cancelled", signed.as_ref()));
            self.engine.record(&agreement);
        }
        if let Some(bytes) = bytes {
            self.engine.reply_encoded(Op::Cancel, &self.key.peer, bytes);
        }
    }
}

impl Engine {
    pub(super) async fn call(
        self: &Arc<Self>,
        cap: &str,
        input: Value,
        to: Option<&str>,
        timeout: u64,
    ) -> Result<CallResult> {
        self.ensure_active()?;
        ensure!(
            (1..=policy::MAX_TIMEOUT_SECS).contains(&timeout),
            "agentnet timeout must be between 1 and {} seconds",
            policy::MAX_TIMEOUT_SECS
        );
        let now = now_ms();
        let mut terms = Terms::ceilings(now);
        terms.deadline_ms = now + timeout * 1000;
        self.call_on_path(
            cap,
            input,
            to,
            CallPath {
                hop: self.config.max_hops,
                chain: vec![self.identity.did().to_owned()],
                terms,
                deadline: Instant::now() + Duration::from_secs(timeout),
            },
        )
        .await
    }

    pub(super) async fn call_on_path(
        self: &Arc<Self>,
        cap: &str,
        input: Value,
        to: Option<&str>,
        path: CallPath,
    ) -> Result<CallResult> {
        ensure!(valid_cap(cap), "invalid agentnet capability");
        let offer = Offer {
            task: wire::fresh_id(),
            cap: cap.into(),
            input,
            terms: path.terms,
            hop: path.hop,
            chain: path.chain,
        };
        let input_bytes = offer.input_bytes();
        ensure!(
            input_bytes <= super::card::MAX_INPUT,
            "agentnet input exceeds {} bytes",
            super::card::MAX_INPUT
        );
        let call = timeout_at(path.deadline, async {
            let peer = match to {
                Some(did) => {
                    pubkey_from_did(did).context("invalid provider DID")?;
                    ensure!(
                        !offer.chain.iter().any(|visited| visited == did),
                        "agentnet delegation chain loop"
                    );
                    did.into()
                }
                None => self.find_provider(cap, input_bytes, &offer.chain).await?,
            };
            self.send_offer(peer, offer).await
        });
        tokio::select! {
            result = call => result.context("agentnet call deadline elapsed")?,
            _ = self.stopped.cancelled() => bail!("agentnet network has been left"),
        }
    }

    async fn find_provider(
        &self,
        cap: &str,
        input_bytes: usize,
        chain: &[String],
    ) -> Result<String> {
        let mut query = tokio::time::interval(RETRY);
        query.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            self.ensure_active()?;
            let changed = self.card_changed.notified();
            let now = now_ms();
            if let Some(did) =
                self.with_cards(now, |cards| cards.provider(cap, input_bytes, chain, now))
            {
                return Ok(did);
            }
            tokio::select! {
                _ = changed => {}
                _ = query.tick() => {
                    if let Some(private) = &self.private {
                        self.send(Op::Hello, BROADCAST, &private.hello(true)).await?;
                    }
                    self.send(Op::Query, BROADCAST, &json!({ "cap": cap })).await?;
                }
            }
        }
    }

    async fn send_offer(self: &Arc<Self>, peer: String, offer: Offer) -> Result<CallResult> {
        let key = Key::new(&peer, &offer.task);
        let (result, mut response) = oneshot::channel();
        let first_offer = self.encode(Op::Offer, &peer, &offer)?;
        {
            let _processing = self.processing();
            self.ensure_active()?;
            if let Some(private) = &self.private {
                ensure!(
                    !private.state().did_revoked(&peer),
                    "agentnet peer is revoked"
                );
            }
            let mut tasks = self.tasks();
            ensure!(
                tasks.outbound.len() < MAX_OUTBOUND,
                "too many outgoing agentnet calls"
            );
            ensure!(
                !tasks.outbound.contains_key(&key) && !tasks.completed.contains_key(&key),
                "duplicate local task id"
            );
            tasks.outbound.insert(
                key.clone(),
                Outbound {
                    digest: offer.terms_digest(),
                    terms: offer.terms.clone(),
                    offer_wire: wire::decode_local(&first_offer),
                    agreement: None,
                    terminal: None,
                    result,
                },
            );
        }
        let _pending = PendingCall { engine: self, key };
        let sender = async {
            let mut retry = tokio::time::interval(RETRY);
            retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut retrying = false;
            loop {
                retry.tick().await;
                let handshake = self.private.as_ref().filter(|private| {
                    retrying || !private.state().admits(&private.network, &peer, now_ms())
                });
                if let Some(private) = handshake
                    && let Err(error) = self.send(Op::Hello, &peer, &private.hello(true)).await
                {
                    tracing::debug!(%peer, %error, "agentnet hello delivery failed");
                }
                let sent = if retrying {
                    self.send(Op::Offer, &peer, &offer).await
                } else {
                    self.transmit(Op::Offer, &peer, first_offer.clone()).await
                };
                if let Err(error) = sent {
                    tracing::debug!(%peer, %error, "agentnet offer delivery failed");
                }
                retrying = true;
            }
        };
        let outcome = tokio::select! {
            outcome = &mut response => outcome.context("agentnet call closed")?,
            () = sender => unreachable!("offer retry loop"),
        };
        match outcome {
            CallOutcome::Output(output) => Ok(CallResult {
                task: offer.task,
                from: peer,
                output,
            }),
            CallOutcome::Rejected(reason) => bail!("agentnet task rejected: {reason}"),
            CallOutcome::Failed(code) => bail!("agentnet task failed: {code}"),
        }
    }

    pub(super) fn call_response(self: &Arc<Self>, envelope: Envelope<'_>, signed: &Value) {
        let Some(task) = envelope.body["task"]
            .as_str()
            .filter(|id| wire::valid_id(id))
        else {
            return;
        };
        let key = Key::new(envelope.from, task);
        let ack = {
            let now = Instant::now();
            let mut tasks = self.tasks();
            match tasks.outbound.get_mut(&key) {
                Some(call) => {
                    let accepted = call.agreement.is_some();
                    let response = call.response(envelope.op, envelope.body, signed);
                    if !accepted && let Some(agreement) = &call.agreement {
                        self.record(agreement);
                    }
                    let Some((outcome, terminal)) = response else {
                        return;
                    };
                    let mut call = tasks.outbound.remove(&key).expect("matched outbound call");
                    let ack = terminal.is_some();
                    if let Some(terminal) = terminal {
                        let agreement = call.agreement.as_mut().expect("accepted call");
                        agreement.finish(terminal);
                        self.record(agreement);
                        tasks.remember_completion(key, now);
                    }
                    let _ = call.result.send(outcome);
                    ack
                }
                None => {
                    matches!(envelope.op, Op::Result | Op::Error)
                        && tasks
                            .completed
                            .get(&key)
                            .is_some_and(|expiry| *expiry > now)
                }
            }
        };
        if ack {
            self.reply(
                envelope.from,
                vec![Reply::new(Op::Ack, json!({ "task": task }))],
            );
        }
    }
}
