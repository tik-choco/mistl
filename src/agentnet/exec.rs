//! Async execution contract for accepted tasks.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::AgentNetCapability;

use super::task::Offer;
#[cfg(test)]
use super::wire::Op;
use super::{CallPath, Engine, Publication, now_ms};

pub(crate) struct Execution {
    offer: Offer,
    caller: String,
    deadline: Instant,
    engine: Arc<Engine>,
    cancel: CancellationToken,
}

impl Execution {
    pub(super) fn new(
        offer: Offer,
        caller: String,
        deadline: Instant,
        engine: Arc<Engine>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            offer,
            caller,
            deadline,
            engine,
            cancel,
        }
    }

    pub(super) fn offer(&self) -> &Offer {
        &self.offer
    }

    pub(super) fn caller(&self) -> &str {
        &self.caller
    }

    pub(crate) fn network(&self) -> &str {
        &self.engine.network
    }

    pub(super) fn capability(&self) -> Result<&AgentNetCapability> {
        self.engine
            .config
            .caps
            .iter()
            .find(|cap| cap.id == self.offer.cap)
            .context("accepted agentnet capability is unavailable")
    }

    pub(super) fn cancel(&self) -> CancellationToken {
        self.cancel.child_token()
    }

    #[cfg(test)]
    pub(super) async fn progress(&self, note: &str) -> Result<()> {
        self.engine
            .send(
                Op::Progress,
                &self.caller,
                &json!({ "task": self.offer.task, "note": note }),
            )
            .await
    }

    pub(crate) async fn delegate(
        &self,
        cap: &str,
        input: Value,
        to: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Result<Value> {
        let (hop, chain) = self
            .offer
            .delegate_path(self.engine.identity.did())
            .context("agentnet delegation hop budget exhausted")?;
        let mut terms = self.offer.terms.clone();
        let mut deadline = self.deadline;
        if let Some(seconds) = timeout_secs {
            terms.deadline_ms = terms.deadline_ms.min(now_ms() + seconds * 1000);
            deadline = deadline.min(Instant::now() + Duration::from_secs(seconds));
        }
        self.engine
            .call_on_path(
                cap,
                input,
                to,
                CallPath {
                    hop,
                    chain,
                    terms,
                    deadline,
                },
            )
            .await
            .map(|result| result.output)
    }

    pub(crate) fn discover(&self, cap: Option<&str>) -> Result<Value> {
        Ok(json!(self.engine.discover(cap)?))
    }

    pub(crate) async fn publish(&self, publication: Publication) -> Result<()> {
        self.engine.publish(publication).await
    }

    pub(crate) async fn subscribe(&self, topic: &str, wait_secs: u64) -> Result<Value> {
        self.engine.subscribe(topic)?;
        Ok(json!(self.engine.poll(topic, wait_secs).await?))
    }
}

#[async_trait]
pub(super) trait Executor: Send + Sync {
    async fn execute(&self, task: Execution) -> Result<Value>;
}

pub(super) struct EchoExecutor;

#[async_trait]
impl Executor for EchoExecutor {
    async fn execute(&self, task: Execution) -> Result<Value> {
        Ok(task.offer().input.clone())
    }
}
