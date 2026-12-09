//! Signed agent discovery, publications and task agreements.

mod agreement;
mod board;
mod call;
mod card;
mod exec;
mod hooks;
mod journal;
mod limits;
mod membership;
mod policy;
mod private;
mod provider;
mod pubsub;
mod runner;
mod service;
mod store;
mod task;
mod transport;
mod wire;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant as StdInstant};

use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::config::AgentNetConfig;
use crate::dm::limits::RateLimiter;
use crate::identity::{Identity, node_id_for_did};
use crate::net::peer_auth::now_ms;

use card::{Cache, Card, PeerCard};
use exec::Executor;
use limits::Inbox;
use private::{Hello, PrivateNetwork};
use pubsub::Subscriptions;
use task::{Reply, Tasks, Terms};
use transport::{Event, Transport};
use wire::{BROADCAST, Envelope, Op};

pub(crate) use agreement::verify_file;
pub(crate) use call::valid_cap;
pub(crate) use card::MAX_INPUT;
pub(crate) use exec::Execution;
pub(crate) use policy::{DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS};
pub(crate) use pubsub::{MAX_WAIT_SECS, Publication, valid_subscription, valid_topic};
pub(crate) use service::{board_task, handle, has_private_network, spawn_background, valid_net};

pub(crate) const GLOBAL: &str = "global";
const GLOBAL_ROOM: &str = "mistl-agentnet-global-v1";
const INBOX_CAPACITY: usize = 128;
const MAX_REPLY_JOBS: usize = 32;
const CONNECT_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(5);

struct Engine {
    identity: Arc<Identity>,
    network: String,
    config: AgentNetConfig,
    transport: Arc<dyn Transport>,
    executor: Arc<dyn Executor>,
    private: Option<PrivateNetwork>,
    journal: Option<Arc<journal::Journal>>,
    hooks: Option<Arc<hooks::Hooks>>,
    board: OnceLock<board::Link>,
    processing: Mutex<()>,
    stopped: CancellationToken,
    inbox: Mutex<Inbox>,
    cards: Mutex<Cache>,
    card_changed: Notify,
    tasks: Mutex<Tasks>,
    subscriptions: Mutex<Subscriptions>,
    publish_rate: Mutex<RateLimiter>,
    publication_ready: Notify,
    reply_slots: Arc<Semaphore>,
}

struct CallPath {
    hop: u8,
    chain: Vec<String>,
    terms: Terms,
    deadline: Instant,
}

impl Engine {
    fn start(
        identity: Arc<Identity>,
        config: AgentNetConfig,
        transport: Arc<dyn Transport>,
        executor: Arc<dyn Executor>,
        private: Option<PrivateNetwork>,
        journal: Option<Arc<journal::Journal>>,
        hooks: Option<Arc<hooks::Hooks>>,
    ) -> Arc<Self> {
        let engine = Arc::new(Self {
            identity,
            network: private.as_ref().map_or_else(
                || GLOBAL.into(),
                |private| private.network.network_id.clone(),
            ),
            config,
            transport,
            executor,
            private,
            journal,
            hooks,
            board: OnceLock::new(),
            processing: Mutex::new(()),
            stopped: CancellationToken::new(),
            inbox: Mutex::new(Inbox::new(StdInstant::now())),
            cards: Mutex::default(),
            card_changed: Notify::new(),
            tasks: Mutex::default(),
            subscriptions: Mutex::default(),
            publish_rate: Mutex::new(RateLimiter::new(StdInstant::now())),
            publication_ready: Notify::new(),
            reply_slots: Arc::new(Semaphore::new(MAX_REPLY_JOBS)),
        });
        let (tx, mut rx) = mpsc::channel(INBOX_CAPACITY);
        engine.transport.register(tx);

        let weak = Arc::downgrade(&engine);
        let stopped = engine.stopped.clone();
        tokio::spawn(async move {
            let mut announce = tokio::time::interval(card::REFRESH);
            announce.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut cleanup = tokio::time::interval(Duration::from_secs(30));
            cleanup.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut last_connect_announce = None;
            let mut first_announce = true;
            loop {
                tokio::select! {
                    _ = stopped.cancelled() => break,
                    _ = announce.tick() => {
                        let Some(engine) = weak.upgrade() else { break };
                        engine.send_card(BROADCAST, first_announce);
                        first_announce = false;
                    }
                    _ = cleanup.tick() => {
                        let Some(engine) = weak.upgrade() else { break };
                        let _processing = engine.processing();
                        engine.tasks().prune(Instant::now());
                        engine.cards.lock().expect("agentnet cards").prune(now_ms());
                        engine.reconcile_membership(now_ms());
                        let changed = engine.subscriptions.lock().expect("agentnet topics").prune(Instant::now());
                        if changed {
                            engine.send_card(BROADCAST, false);
                        }
                    }
                    event = rx.recv() => {
                        let (Some(engine), Some(event)) = (weak.upgrade(), event) else { break };
                        match event {
                            Event::Message { node, bytes } => engine.receive(&node, &bytes),
                            Event::PeerConnected => {
                                let now = Instant::now();
                                if last_connect_announce.is_none_or(|last| now - last >= CONNECT_ANNOUNCE_INTERVAL) {
                                    last_connect_announce = Some(now);
                                    engine.send_card(BROADCAST, true);
                                }
                            }
                        }
                    }
                }
            }
        });
        engine
    }

    fn tasks(&self) -> MutexGuard<'_, Tasks> {
        self.tasks.lock().expect("agentnet tasks")
    }

    fn processing(&self) -> MutexGuard<'_, ()> {
        self.processing.lock().expect("agentnet dispatch")
    }

    // Called under the dispatch lock, after removing or replacing saved state.
    fn stop(&self) {
        self.stopped.cancel();
        self.transport.unregister();
        self.tasks()
            .invalidate(|_| true, "network_left", |record| self.record(record));
    }

    fn ensure_active(&self) -> Result<()> {
        ensure!(
            !self.stopped.is_cancelled(),
            "agentnet network has been left"
        );
        ensure!(
            self.private
                .as_ref()
                .is_none_or(|private| private.local_active(now_ms())),
            "local agentnet membership is inactive"
        );
        Ok(())
    }

    fn with_cards<T>(&self, now: u64, read: impl FnOnce(&mut Cache) -> T) -> T {
        let membership = self
            .private
            .as_ref()
            .map(|private| (&private.network, private.state()));
        let mut cards = self.cards.lock().expect("agentnet cards");
        if let Some((network, members)) = &membership {
            cards.retain(|did| members.admits(network, did, now));
        }
        read(&mut cards)
    }

    fn peers(&self) -> Vec<PeerCard> {
        let now = now_ms();
        self.with_cards(now, |cards| cards.peers(now))
    }

    fn discover(&self, cap: Option<&str>) -> Result<Vec<PeerCard>> {
        ensure!(cap.is_none_or(valid_cap), "invalid agentnet capability");
        let mut peers = self.peers();
        if let Some(cap) = cap {
            peers.retain(|peer| peer.card.caps.iter().any(|offered| offered.id == cap));
        }
        Ok(peers)
    }

    fn send_card(self: &Arc<Self>, to: &str, request_hello: bool) {
        let Ok(permit) = self.reply_slots.clone().try_acquire_owned() else {
            return;
        };
        let (mut card, issued) = {
            let mut subscriptions = self.subscriptions.lock().expect("agentnet topics");
            let (topics, issued) = subscriptions.advertisement(now_ms());
            let mut card = Card::local(&self.config, topics, issued);
            if let Some(hooks) = &self.hooks {
                card.hook_topics = hooks.patterns(&self.network);
            }
            (card, issued)
        };
        let engine = self.clone();
        let to = to.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            if let Some(private) = &engine.private {
                let _ = engine
                    .send(Op::Hello, &to, &private.hello(request_hello))
                    .await;
            }
            let result = async {
                let bytes = match engine.encode_at(Op::Announce, &to, issued, &card) {
                    Err(error) if !card.hook_topics.is_empty() => {
                        card.hook_topics.clear();
                        let bytes = engine.encode_at(Op::Announce, &to, issued, &card)?;
                        tracing::warn!(net = %engine.network, %error, "AgentNet hook interests could not be advertised");
                        bytes
                    }
                    result => result?,
                };
                engine.transmit(Op::Announce, &to, bytes).await
            }
            .await;
            if let Err(error) = result {
                tracing::debug!(%to, %error, "agentnet announcement failed");
            }
        });
    }

    fn subscribe(self: &Arc<Self>, topic: &str) -> Result<()> {
        self.ensure_active()?;
        let added = self
            .subscriptions
            .lock()
            .expect("agentnet topics")
            .subscribe(topic)?;
        if added {
            self.send_card(BROADCAST, false);
        }
        Ok(())
    }

    async fn poll(&self, topic: &str, wait_secs: u64) -> Result<Option<Publication>> {
        ensure!(valid_subscription(topic), "invalid agentnet subscription");
        ensure!(
            wait_secs <= MAX_WAIT_SECS,
            "agentnet wait must be at most {MAX_WAIT_SECS} seconds"
        );
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            self.ensure_active()?;
            let ready = self.publication_ready.notified();
            let publication = self
                .subscriptions
                .lock()
                .expect("agentnet topics")
                .poll(topic)?;
            if publication.is_some() || wait_secs == 0 {
                return Ok(publication);
            }
            tokio::select! {
                _ = self.stopped.cancelled() => self.ensure_active()?,
                result = tokio::time::timeout_at(deadline, ready) => {
                    if result.is_err() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn deliver(&self, publication: &Publication, from: &str, received_at_ms: u64) {
        if self
            .subscriptions
            .lock()
            .expect("agentnet topics")
            .deliver(publication)
        {
            self.publication_ready.notify_waiters();
        }
        if let Some(hooks) = &self.hooks {
            hooks.enqueue(
                &self.network,
                from,
                received_at_ms,
                publication,
                &self.stopped,
            );
        }
    }

    async fn publish(&self, publication: Publication) -> Result<()> {
        ensure!(
            pubsub::valid_topic(&publication.topic),
            "invalid agentnet topic"
        );
        self.ensure_active()?;
        ensure!(
            self.publish_rate
                .lock()
                .expect("agentnet publish rate")
                .allow(&publication.topic, StdInstant::now()),
            "agentnet publish rate limit exceeded"
        );
        let now = now_ms();
        let max = self.config.direct_publish_max;
        let mut recipients = self.with_cards(now, |cards| {
            cards
                .interested(&publication.topic, now)
                .take(max.saturating_add(1))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        if recipients.len() > max {
            recipients = vec![BROADCAST.into()];
        }
        // Validate the wire size even when nobody has advertised interest.
        let first = recipients.first().map_or(BROADCAST, String::as_str);
        let bytes = self.encode(Op::Publish, first, &publication)?;
        self.deliver(&publication, self.identity.did(), now);
        let mut sends = stream::iter(recipients.into_iter().enumerate())
            .map(|(index, to)| {
                let bytes = if index == 0 {
                    Ok(bytes.clone())
                } else {
                    self.encode(Op::Publish, &to, &publication)
                };
                async move { self.transmit(Op::Publish, &to, bytes?).await }
            })
            .buffer_unordered(8);
        let mut result = Ok(());
        while let Some(sent) = sends.next().await {
            result = result.and(sent);
        }
        result
    }

    fn receive(self: &Arc<Self>, node: &str, bytes: &[u8]) {
        let now = now_ms();
        let arrival = StdInstant::now();
        let _processing = self.processing();
        if self.stopped.is_cancelled() {
            return;
        }
        let checked = match wire::precheck(bytes, node, self.identity.did(), &self.network, now) {
            Ok(checked) => checked,
            Err(reason) => {
                tracing::trace!(%node, ?reason, "agentnet dropped envelope");
                return;
            }
        };
        let (did, id) = checked.replay_key();
        {
            let mut inbox = self.inbox.lock().expect("agentnet inbox");
            if let Err(reason) = inbox.check(node, did, id, arrival) {
                tracing::trace!(%node, ?reason, "agentnet dropped envelope");
                return;
            }
        }
        if did == self.identity.did() {
            return;
        }
        if let Some(private) = &self.private {
            let state = private.state();
            let admitted = match checked.op() {
                Op::Hello => !state.did_revoked(did),
                Op::Revoke => state.admits(&private.network, did, now),
                _ => {
                    private
                        .local
                        .active(&private.network.owner, state.revocation.as_ref(), now)
                        && state.admits(&private.network, did, now)
                }
            };
            if !admitted {
                return;
            }
        } else if matches!(checked.op(), Op::Hello | Op::Revoke) {
            return;
        }
        let Ok(envelope) = checked.verify() else {
            tracing::debug!(%node, "agentnet invalid envelope signature");
            return;
        };
        let decrypted;
        let envelope = if let Some(private) = &self.private {
            let Ok(body) = checked.open(&private.cipher) else {
                return;
            };
            decrypted = body;
            Envelope {
                body: &decrypted,
                ..envelope
            }
        } else {
            envelope
        };
        if !self
            .inbox
            .lock()
            .expect("agentnet inbox")
            .remember(did, id, arrival)
        {
            return;
        }
        self.dispatch(envelope, checked.signed(), now);
    }

    fn reconcile_membership(&self, now: u64) {
        let Some(private) = &self.private else { return };
        let members = private.state();
        let local_active =
            private
                .local
                .active(&private.network.owner, members.revocation.as_ref(), now);
        self.cards
            .lock()
            .expect("agentnet cards")
            .retain(|did| local_active && members.admits(&private.network, did, now));
        self.tasks().invalidate(
            |did| !local_active || !members.permits_reply(&private.network, did, now),
            "membership_inactive",
            |record| self.record(record),
        );
        if !local_active {
            self.publication_ready.notify_waiters();
            self.card_changed.notify_waiters();
        }
    }

    fn apply_revocation(&self, private: &PrivateNetwork, body: &Value, now: u64) -> Result<()> {
        if private.update_revocation(body, now)? {
            self.reconcile_membership(now);
        }
        Ok(())
    }

    fn receive_hello(self: &Arc<Self>, envelope: Envelope<'_>, now: u64) -> Result<()> {
        let private = self.private.as_ref().expect("private hello");
        let hello = Hello::deserialize(envelope.body)?;
        let member =
            private
                .state()
                .verify_hello(&private.network, envelope.from, hello.credential, now)?;
        if let Some(list) = &hello.revocation {
            self.apply_revocation(private, list, now)?;
        }
        let mut state = private.state();
        if let Some(member) = member
            && member.active(&private.network.owner, state.revocation.as_ref(), now)
            && let Some(evicted) = state.remember(&private.network, envelope.from, member, now)
        {
            self.cards
                .lock()
                .expect("agentnet cards")
                .retain(|did| did != evicted);
            self.tasks().invalidate(
                |did| did == evicted,
                "membership_cache_evicted",
                |record| self.record(record),
            );
        }
        let admitted = state.admits(&private.network, envelope.from, now);
        drop(state);
        if hello.request && admitted && private.local_active(now) {
            self.send_card(envelope.from, false);
        }
        Ok(())
    }

    fn dispatch(self: &Arc<Self>, envelope: Envelope<'_>, signed: &Value, now: u64) {
        match envelope.op {
            Op::Hello => {
                if let Err(error) = self.receive_hello(envelope, now) {
                    tracing::debug!(%error, "agentnet dropped private hello");
                }
            }
            Op::Revoke => {
                if envelope.to == BROADCAST
                    && envelope.body["issuer"] == envelope.from
                    && let Some(private) = &self.private
                    && let Err(error) = self.apply_revocation(private, envelope.body, now)
                {
                    tracing::warn!(%error, "agentnet could not apply revocation");
                }
            }
            Op::Announce => {
                if let Ok(card) = Card::deserialize(envelope.body)
                    && self.cards.lock().expect("agentnet cards").insert(
                        envelope.from,
                        card,
                        envelope.ts,
                        now,
                    )
                {
                    self.card_changed.notify_waiters();
                }
            }
            Op::Query => match envelope.body.get("cap") {
                None | Some(Value::Null) => self.send_card(envelope.from, false),
                Some(Value::String(cap)) if self.config.caps.iter().any(|c| &c.id == cap) => {
                    self.send_card(envelope.from, false);
                }
                _ => {}
            },
            Op::Publish => {
                if let Ok(publication) = Publication::deserialize(envelope.body)
                    && pubsub::valid_topic(&publication.topic)
                {
                    self.deliver(&publication, envelope.from, now);
                }
            }
            Op::Board => {
                if let Some(board) = self.board.get() {
                    board.receive(envelope.from, envelope.body);
                }
            }
            // Agreements are between a specific caller and provider.
            _ if envelope.to == BROADCAST => {}
            Op::Offer => self.offer(envelope, signed, now),
            Op::Cancel | Op::Ack => self.provider_control(envelope),
            Op::Accept | Op::Reject | Op::Progress | Op::Result | Op::Error => {
                self.call_response(envelope, signed)
            }
        }
    }

    fn encode(&self, op: Op, to: &str, body: &impl Serialize) -> Result<Vec<u8>> {
        self.encode_at(op, to, now_ms(), body)
    }

    fn encode_at(&self, op: Op, to: &str, now: u64, body: &impl Serialize) -> Result<Vec<u8>> {
        self.ensure_active()?;
        match &self.private {
            Some(private) => wire::build_with_cipher(
                &self.identity,
                op,
                &self.network,
                to,
                now,
                body,
                Some(&private.cipher),
            ),
            None => wire::build(&self.identity, op, &self.network, to, now, body),
        }
    }

    async fn send(&self, op: Op, to: &str, body: &impl Serialize) -> Result<()> {
        let bytes = self.encode(op, to, body)?;
        self.transmit(op, to, bytes).await
    }

    async fn transmit(&self, op: Op, to: &str, bytes: Vec<u8>) -> Result<()> {
        self.ensure_active()?;
        if to == BROADCAST {
            self.transport.broadcast(bytes).await
        } else {
            if let Some(private) = &self.private {
                let state = private.state();
                ensure!(
                    if op == Op::Hello {
                        !state.did_revoked(to)
                    } else {
                        state.permits_reply(&private.network, to, now_ms())
                    },
                    "agentnet peer membership is inactive"
                );
            }
            self.transport.direct(&node_id_for_did(to), bytes).await
        }
    }

    fn reply(self: &Arc<Self>, to: &str, replies: Vec<Reply>) {
        let Ok(permit) = self.reply_slots.clone().try_acquire_owned() else {
            tracing::debug!("agentnet reply queue is full");
            return;
        };
        let engine = self.clone();
        let to = to.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            for reply in replies {
                if let Err(error) = engine.send(reply.op, &to, &reply.body).await {
                    tracing::debug!(%to, op = ?reply.op, %error, "agentnet send failed");
                }
            }
        });
    }

    fn reply_encoded(self: &Arc<Self>, op: Op, to: &str, bytes: Vec<u8>) {
        let Ok(permit) = self.reply_slots.clone().try_acquire_owned() else {
            tracing::debug!("agentnet reply queue is full");
            return;
        };
        let engine = self.clone();
        let to = to.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = engine.transmit(op, &to, bytes).await {
                tracing::debug!(%to, ?op, %error, "agentnet send failed");
            }
        });
    }

    fn record(&self, record: &agreement::Record) {
        if let Some(journal) = &self.journal
            && let Err(error) = journal.append(record)
        {
            tracing::error!(net = %self.network, task = %record.task, %error, "agentnet agreement journal write failed");
        }
    }
}
