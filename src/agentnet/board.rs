//! Sync of shared board channels between the members of a private network.
//!
//! Every daemon numbers its own posts per channel without gaps, so a map from
//! log to last number (`have`) describes what it holds. Daemons push their new
//! posts to the room and regularly compare maps with a few peers, which also
//! passes on posts whose author is offline. The members also keep the channels
//! in the distributed vault, for when nobody who has them is online. Claims go
//! to the daemon that created the task.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};

use super::Engine;
use super::wire::{BROADCAST, Op};
use crate::board::vault::Place;
use crate::board::{Author, Heads, Scope, Service, TaskRequest, Who, fresh_id, now_ms};

// Receivers accept 30 envelopes a minute from one sender, for everything.
const COMPARE_EVERY: Duration = Duration::from_secs(30);
const COMPARE_PEERS: usize = 3;
const COMPARE_CHANNELS: usize = 4;
const PUSH_DELAY: Duration = Duration::from_millis(200);
const PUSH_INTERVAL: Duration = Duration::from_secs(5);
const TASK_TIMEOUT: Duration = Duration::from_secs(15);
const QUEUE: usize = 32;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
enum Message {
    Have {
        channel: String,
        have: Heads,
        /// Asks only for posts, not for a comparison in return.
        pull: bool,
    },
    Posts {
        channel: String,
        posts: Vec<Value>,
        more: bool,
        /// Sent without being asked, so earlier posts may be missing.
        push: bool,
    },
    Task {
        req: String,
        agent: Author,
        session: String,
        request: TaskRequest,
    },
    Answer {
        req: String,
        until_ms: Option<u64>,
        error: Option<String>,
    },
}

type Answer = Result<Option<u64>, String>;

pub(super) struct Link {
    inbox: mpsc::Sender<(String, Value)>,
    /// Request id to the daemon asked and whoever waits for its answer.
    pending: Mutex<HashMap<String, (String, oneshot::Sender<Answer>)>>,
}

impl Link {
    pub fn receive(&self, from: &str, body: &Value) {
        // Dropped messages are made up for by the next comparison.
        let _ = self.inbox.try_send((from.into(), body.clone()));
    }
}

/// Sync `board` over `engine` until the network is left.
pub(super) fn attach(engine: &Arc<Engine>, board: Arc<Service>) {
    let (inbox, mut rx) = mpsc::channel(QUEUE);
    let link = Link {
        inbox,
        pending: Mutex::default(),
    };
    if engine.private.is_none() || engine.board.set(link).is_err() {
        return;
    }
    let weak = Arc::downgrade(engine);
    let stopped = engine.stopped.clone();
    tokio::spawn(async move {
        let mut changes = board.changes();
        let mut compare = tokio::time::interval(COMPARE_EVERY);
        compare.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut push_at: Option<Instant> = None;
        let mut last_push = None;
        let mut sync = Sync {
            board,
            pushed: None,
            channels: Vec::new(),
            turn: 0,
        };
        loop {
            let result = tokio::select! {
                _ = stopped.cancelled() => break,
                message = rx.recv() => {
                    let (Some(engine), Some((from, body))) = (weak.upgrade(), message) else { break };
                    sync.receive(&engine, &from, body).await
                }
                _ = compare.tick() => {
                    let Some(engine) = weak.upgrade() else { break };
                    sync.compare(&engine).await
                }
                changed = changes.changed() => {
                    if changed.is_err() { break }
                    let soon = Instant::now() + PUSH_DELAY;
                    push_at = Some(last_push.map_or(soon, |last: Instant| soon.max(last + PUSH_INTERVAL)));
                    Ok(())
                }
                _ = tokio::time::sleep_until(push_at.unwrap_or_else(Instant::now)), if push_at.is_some() => {
                    let Some(engine) = weak.upgrade() else { break };
                    push_at = None;
                    last_push = Some(Instant::now());
                    sync.push(&engine).await
                }
            };
            if let Err(error) = result {
                tracing::debug!(%error, "board sync failed");
            }
        }
    });
}

/// Where the channels shared with a private network are kept: in the
/// network's own room, by and for its current members.
pub(super) fn place(engine: &Arc<Engine>) -> Result<Place> {
    let private = engine.private.as_ref().context("not a private network")?;
    let (gate, member) = (Arc::downgrade(engine), Arc::downgrade(engine));
    Ok(Place {
        scope: Scope::Net(engine.network.clone()),
        room: private.network.room(),
        code: private.network.vault_code()?,
        access: Some(Arc::new(move |node| {
            gate.upgrade()
                .is_some_and(|engine| engine.admits_node(node))
        })),
        active: Box::new(move || {
            member
                .upgrade()
                .is_some_and(|engine| engine.ensure_active().is_ok())
        }),
    })
}

struct Sync {
    board: Arc<Service>,
    /// Local position up to which own posts were pushed.
    pushed: Option<u64>,
    channels: Vec<String>,
    turn: usize,
}

impl Sync {
    async fn compare(&mut self, engine: &Engine) -> Result<()> {
        let mut peers = engine.peers();
        peers.shuffle(&mut rand::thread_rng());
        peers.truncate(COMPARE_PEERS);
        let net = engine.network.clone();
        let turn = self.turn;
        self.turn = turn.wrapping_add(COMPARE_CHANNELS);
        let (last, channels) = self
            .board
            .with(move |board| (board.last_seq(), board.shared_channels(&net)))
            .await?;
        self.pushed.get_or_insert(last);
        for at in 0..channels.len().min(COMPARE_CHANNELS) {
            let channel = &channels[(turn.wrapping_add(at)) % channels.len()];
            for peer in &peers {
                self.send_have(engine, &peer.did, channel, false).await?;
            }
        }
        self.channels = channels;
        Ok(())
    }

    async fn send_have(&self, engine: &Engine, to: &str, channel: &str, pull: bool) -> Result<()> {
        let (net, name) = (engine.network.clone(), channel.to_owned());
        let Some(have) = self
            .board
            .with(move |board| board.have(&net, &name))
            .await?
        else {
            return Ok(());
        };
        let message = Message::Have {
            channel: channel.into(),
            have,
            pull,
        };
        // An unreachable peer must not keep the others from being asked.
        if let Err(error) = engine.send(Op::Board, to, &message).await {
            tracing::debug!(%to, %error, "board comparison not sent");
        }
        Ok(())
    }

    async fn push(&mut self, engine: &Engine) -> Result<()> {
        let net = engine.network.clone();
        let since = self.pushed;
        let (last, batches) = self
            .board
            .with(move |board| {
                let last = board.last_seq();
                let batches: Vec<_> = board
                    .shared_channels(&net)
                    .into_iter()
                    .map(|channel| {
                        let posts = board.own_since(&channel, since.unwrap_or(last));
                        (channel, posts)
                    })
                    .collect();
                (last, batches)
            })
            .await?;
        self.pushed = Some(last);
        for (channel, posts) in &batches {
            if !self.channels.contains(channel) {
                // Just shared: fetch what the others have.
                self.send_have(engine, BROADCAST, channel, false).await?;
            }
            if !posts.is_empty() {
                let message = Message::Posts {
                    channel: channel.clone(),
                    posts: values(posts)?,
                    more: false,
                    push: true,
                };
                engine.send(Op::Board, BROADCAST, &message).await?;
            }
        }
        self.channels = batches.into_iter().map(|(channel, _)| channel).collect();
        Ok(())
    }

    async fn receive(&mut self, engine: &Arc<Engine>, from: &str, body: Value) -> Result<()> {
        let message: Message = serde_json::from_value(body).context("invalid board message")?;
        let net = engine.network.clone();
        match message {
            Message::Have {
                channel,
                have,
                pull,
            } => {
                let name = channel.clone();
                let found = self
                    .board
                    .with(move |board| {
                        let ours = board.have(&net, &name)?;
                        let behind = have
                            .iter()
                            .any(|(log, n)| ours.get(log).is_none_or(|ours| ours < n));
                        Some((board.missing(&name, &have), behind))
                    })
                    .await?;
                let Some(((posts, more), behind)) = found else {
                    return Ok(());
                };
                if !posts.is_empty() {
                    let message = Message::Posts {
                        channel: channel.clone(),
                        posts: values(&posts)?,
                        more,
                        push: false,
                    };
                    engine.send(Op::Board, from, &message).await?;
                }
                if behind && !pull {
                    self.send_have(engine, from, &channel, true).await?;
                }
            }
            Message::Posts {
                channel,
                posts,
                more,
                push,
            } => {
                let name = channel.clone();
                let result = self
                    .board
                    .with(move |board| board.ingest(&net, &name, &posts))
                    .await??;
                // Continue only after progress, or a peer could keep us asking.
                if (more && result.applied > 0) || (push && result.gap) {
                    self.send_have(engine, from, &channel, true).await?;
                }
            }
            Message::Task {
                req,
                agent,
                session,
                request,
            } => {
                let peer = from.to_owned();
                let who = Who { agent, session };
                let result = self
                    .board
                    .with(move |board| board.update_task_for_peer(&net, &peer, &who, &request))
                    .await?;
                if result.is_ok() {
                    self.board.notify();
                }
                let (until_ms, error) = match result {
                    Ok(until_ms) => (until_ms, None),
                    Err(error) => (None, Some(error.to_string())),
                };
                let answer = Message::Answer {
                    req,
                    until_ms,
                    error,
                };
                engine.send(Op::Board, from, &answer).await?;
            }
            Message::Answer {
                req,
                until_ms,
                error,
            } => {
                let link = engine.board.get().context("board link")?;
                let mut pending = link.pending.lock().expect("board requests");
                if pending.get(&req).is_some_and(|(asked, _)| asked == from)
                    && let Some((_, waiting)) = pending.remove(&req)
                {
                    let _ = waiting.send(error.map_or(Ok(until_ms), Err));
                }
            }
        }
        Ok(())
    }
}

fn values(posts: &[crate::board::Post]) -> Result<Vec<Value>> {
    posts
        .iter()
        .map(|post| Ok(serde_json::to_value(post)?))
        .collect()
}

impl Engine {
    fn admits_node(&self, node: &str) -> bool {
        self.ensure_active().is_ok()
            && self.private.as_ref().is_some_and(|private| {
                private
                    .state()
                    .admits_node(&private.network, node, now_ms())
            })
    }

    /// Ask the daemon that created a task to change it for a local agent.
    pub(super) async fn board_task(
        &self,
        owner: &str,
        who: &Who,
        request: TaskRequest,
    ) -> Result<Option<u64>> {
        let link = self.board.get().context("board sync is not running")?;
        ensure!(
            self.peers().iter().any(|peer| peer.did == owner),
            "the daemon that created the task is offline"
        );
        let req = fresh_id();
        let (tx, rx) = oneshot::channel();
        let forget = |req: &str| {
            link.pending.lock().expect("board requests").remove(req);
        };
        link.pending
            .lock()
            .expect("board requests")
            .insert(req.clone(), (owner.into(), tx));
        let message = Message::Task {
            req: req.clone(),
            agent: who.agent.clone(),
            session: who.session.clone(),
            request,
        };
        if let Err(error) = self.send(Op::Board, owner, &message).await {
            forget(&req);
            return Err(error);
        }
        let answer = tokio::time::timeout(TASK_TIMEOUT, rx).await;
        forget(&req);
        answer
            .ok()
            .and_then(Result::ok)
            .context(
                "no answer from the daemon that created the task; \
                 it may have accepted, and repeating the command is safe",
            )?
            .map_err(|error| anyhow!("{error}"))
    }
}
