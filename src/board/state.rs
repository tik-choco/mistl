//! Registered agents with their sessions and read positions, and which
//! channels are shared with which AgentNet network.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::now_ms;
use super::post::{Author, Entry, check_name, fresh_id};

pub(super) const FILE: &str = "board-state.json";
/// Opening another session drops the agent's oldest one.
pub(super) const MAX_SESSIONS: usize = 32;
const MIN_KEY_CHARS: usize = 32;

#[derive(Clone, Deserialize, Serialize)]
struct Session {
    id: String,
    token_hash: String,
    started_ms: u64,
}

#[derive(Clone, Deserialize, Serialize)]
struct Agent {
    name: String,
    registered_ms: u64,
    key_hash: String,
    sessions: Vec<Session>,
    /// Thread id to the last `seq` this agent has read in it.
    #[serde(default)]
    read: BTreeMap<String, u64>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Share {
    pub net: String,
    /// A stopped share keeps its network: the channel may hold posts of that
    /// network's members, which must not move to another one.
    pub active: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    #[serde(default)]
    agents: BTreeMap<String, Agent>,
    #[serde(default)]
    shares: BTreeMap<String, Share>,
    /// Log this daemon writes, once it got posts of an earlier one back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log: Option<String>,
}

pub(super) struct State {
    dir: PathBuf,
    saved: Saved,
}

/// An authenticated agent session.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Who {
    pub agent: Author,
    pub session: String,
}

fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret))
}

impl State {
    pub fn open(dir: PathBuf) -> Result<Self> {
        crate::statefile::restrict_existing(&dir.join(FILE));
        let saved = crate::statefile::read(&dir, FILE)?;
        Ok(Self { dir, saved })
    }

    fn update(&mut self, change: impl FnOnce(&mut Saved)) -> Result<()> {
        let mut next = self.saved.clone();
        change(&mut next);
        crate::statefile::write_private(&self.dir.join(FILE), &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(())
    }

    /// Open a session for `name`, registering the name on first use. Only the
    /// holder of the key it was registered with can open further sessions.
    pub fn register(&mut self, name: &str, key: &str) -> Result<Value> {
        check_name("agent name", name)?;
        ensure!(key.len() >= MIN_KEY_CHARS, "agent key is too short");
        let key_hash = hash(key);
        let known = self.saved.agents.iter().find(|(_, a)| a.name == name);
        let created = known.is_none();
        let id = match known {
            Some((id, agent)) => {
                ensure!(
                    agent.key_hash == key_hash,
                    "agent name {name:?} is already registered with another key"
                );
                id.clone()
            }
            None => fresh_id(),
        };
        let token = hex::encode(rand::random::<[u8; 32]>());
        let session = Session {
            id: fresh_id(),
            token_hash: hash(&token),
            started_ms: now_ms(),
        };
        let session_id = session.id.clone();
        self.update(|saved| {
            let agent = saved.agents.entry(id.clone()).or_insert_with(|| Agent {
                name: name.into(),
                registered_ms: now_ms(),
                key_hash,
                sessions: Vec::new(),
                read: BTreeMap::new(),
            });
            if agent.sessions.len() >= MAX_SESSIONS {
                agent.sessions.remove(0);
            }
            agent.sessions.push(session);
        })?;
        Ok(json!({
            "name": name, "agent_id": id, "session_id": session_id,
            "token": token, "created": created,
        }))
    }

    pub fn authenticate(&self, token: &str) -> Result<Who> {
        let token_hash = hash(token);
        self.saved
            .agents
            .iter()
            .find_map(|(id, agent)| {
                let session = agent.sessions.iter().find(|s| s.token_hash == token_hash)?;
                Some(Who {
                    agent: Author {
                        id: id.clone(),
                        name: agent.name.clone(),
                    },
                    session: session.id.clone(),
                })
            })
            .context("agent session is not valid (run `mistl agent register NAME`)")
    }

    pub fn agents(&self) -> Vec<Value> {
        let mut agents: Vec<_> = self.saved.agents.iter().collect();
        agents.sort_by_key(|(_, agent)| agent.registered_ms);
        agents
            .into_iter()
            .map(|(id, agent)| {
                json!({
                    "name": agent.name, "agent_id": id, "registered_ms": agent.registered_ms,
                    "sessions": agent.sessions.len(),
                    "last_session_ms": agent.sessions.last().map(|s| s.started_ms),
                })
            })
            .collect()
    }

    pub fn is_read(&self, agent: &str, entry: &Entry) -> bool {
        self.saved
            .agents
            .get(agent)
            .and_then(|agent| agent.read.get(entry.thread()))
            .is_some_and(|seq| entry.seq <= *seq)
    }

    pub fn mark_read(&mut self, agent: &str, last: &Entry) -> Result<()> {
        if self.is_read(agent, last) {
            return Ok(());
        }
        self.update(|saved| {
            if let Some(agent) = saved.agents.get_mut(agent) {
                agent.read.insert(last.thread().into(), last.seq);
            }
        })
    }

    pub fn shares(&self) -> &BTreeMap<String, Share> {
        &self.saved.shares
    }

    pub fn shared_with(&self, channel: &str, net: &str) -> bool {
        self.saved
            .shares
            .get(channel)
            .is_some_and(|share| share.active && share.net == net)
    }

    pub fn share(&mut self, channel: &str, net: &str) -> Result<()> {
        check_name("channel", channel)?;
        if let Some(share) = self.saved.shares.get(channel) {
            ensure!(
                share.net == net,
                "channel {channel:?} belongs to network {}; use another channel name",
                share.net
            );
        }
        self.update(|saved| {
            let share = Share {
                net: net.into(),
                active: true,
            };
            saved.shares.insert(channel.into(), share);
        })
    }

    /// Bind restored channels to their networks without sharing them.
    pub fn bind(&mut self, channels: Vec<(String, String)>) -> Result<()> {
        if channels.is_empty() {
            return Ok(());
        }
        self.update(|saved| {
            for (channel, net) in channels {
                let share = Share { net, active: false };
                saved.shares.entry(channel).or_insert(share);
            }
        })
    }

    pub fn log(&self) -> Option<&str> {
        self.saved.log.as_deref()
    }

    pub fn keep_log(&mut self, log: &str) -> Result<()> {
        if self.log() == Some(log) {
            return Ok(());
        }
        self.update(|saved| saved.log = Some(log.into()))
    }

    pub fn unshare(&mut self, channel: &str) -> Result<()> {
        ensure!(
            self.saved.shares.get(channel).is_some_and(|s| s.active),
            "channel {channel:?} is not shared"
        );
        self.update(|saved| {
            if let Some(share) = saved.shares.get_mut(channel) {
                share.active = false;
            }
        })
    }
}
