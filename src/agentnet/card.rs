//! Signed discovery cards and the per-network, expiring provider cache.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::AgentNetConfig;

use super::hooks::MAX_HOOKS;
use super::pubsub::{MAX_TOPICS, matches_topic, valid_subscription};

pub(super) const REFRESH: Duration = Duration::from_secs(5 * 60);
pub(super) const TTL_MS: u64 = 15 * 60 * 1000;
pub(super) const CACHE_CAPACITY: usize = 1024;
pub(crate) const MAX_INPUT: usize = 8000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Capability {
    pub id: String,
    pub desc: String,
    pub input: String,
    pub max_input: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Card {
    pub name: String,
    pub agent: String,
    pub proto: Vec<u8>,
    pub caps: Vec<Capability>,
    pub topics: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_topics: Vec<String>,
    pub exp: u64,
}

impl Card {
    pub fn local(config: &AgentNetConfig, topics: Vec<String>, now: u64) -> Self {
        Self {
            name: config.name.clone(),
            agent: concat!("mistl/", env!("CARGO_PKG_VERSION")).into(),
            proto: vec![1],
            caps: config
                .caps
                .iter()
                .map(|cap| Capability {
                    id: cap.id.clone(),
                    desc: cap.desc.clone(),
                    input: "json".into(),
                    max_input: MAX_INPUT,
                })
                .collect(),
            topics,
            hook_topics: Vec::new(),
            exp: now + TTL_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct PeerCard {
    pub did: String,
    #[serde(flatten)]
    pub card: Card,
}

struct Entry {
    peer: PeerCard,
    issued: u64,
    expires: u64,
}

/// The least recently used entry is at the front. Announcements update an
/// entry, and selecting a provider moves it to the back.
#[derive(Default)]
pub(super) struct Cache {
    entries: VecDeque<Entry>,
}

impl Cache {
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|entry| keep(&entry.peer.did));
    }

    pub fn prune(&mut self, now: u64) {
        self.entries.retain(|entry| entry.expires > now);
    }

    pub fn insert(&mut self, did: &str, card: Card, issued: u64, now: u64) -> bool {
        if card.exp <= now
            || card.exp <= issued
            || card.exp - issued > TTL_MS
            || !card.proto.contains(&1)
            || card.topics.len() > MAX_TOPICS
            || card.hook_topics.len() > MAX_HOOKS
            || !card
                .topics
                .iter()
                .chain(&card.hook_topics)
                .all(|topic| valid_subscription(topic))
        {
            return false;
        }
        self.prune(now);
        if let Some(index) = self.entries.iter().position(|entry| entry.peer.did == did) {
            if self.entries[index].issued > issued {
                return false;
            }
            self.entries.remove(index);
        }
        if self.entries.len() == CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            expires: card.exp.min(now + TTL_MS),
            peer: PeerCard {
                did: did.into(),
                card,
            },
            issued,
        });
        true
    }

    pub fn peers(&mut self, now: u64) -> Vec<PeerCard> {
        self.prune(now);
        self.entries
            .iter()
            .map(|entry| entry.peer.clone())
            .collect()
    }

    pub fn interested(&mut self, topic: &str, now: u64) -> impl Iterator<Item = &str> {
        self.prune(now);
        self.entries.iter().filter_map(move |entry| {
            entry
                .peer
                .card
                .topics
                .iter()
                .chain(&entry.peer.card.hook_topics)
                .any(|pattern| matches_topic(pattern, topic))
                .then_some(entry.peer.did.as_str())
        })
    }

    pub fn provider(
        &mut self,
        cap: &str,
        input_bytes: usize,
        chain: &[String],
        now: u64,
    ) -> Option<String> {
        self.prune(now);
        let index = self.entries.iter().position(|entry| {
            !chain.contains(&entry.peer.did)
                && entry
                    .peer
                    .card
                    .caps
                    .iter()
                    .any(|c| c.id == cap && c.max_input >= input_bytes)
        })?;
        let entry = self
            .entries
            .remove(index)
            .expect("selected position still exists");
        let did = entry.peer.did.clone();
        self.entries.push_back(entry);
        Some(did)
    }
}
