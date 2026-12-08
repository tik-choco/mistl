//! Bounded daemon-side queues for subscribed topics.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;

pub(super) const MAX_TOPICS: usize = 32;
const MAX_TOPIC_BYTES: usize = 128;
const QUEUE: usize = 16;
const IDLE: Duration = Duration::from_secs(600);
pub(crate) const MAX_WAIT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publication {
    pub topic: String,
    pub data: Value,
}

pub(crate) fn valid_topic(topic: &str) -> bool {
    !topic.trim().is_empty() && topic.len() <= MAX_TOPIC_BYTES && !topic.contains('*')
}

pub(crate) fn valid_subscription(pattern: &str) -> bool {
    pattern.len() <= MAX_TOPIC_BYTES
        && match wildcard(pattern) {
            Some((prefix, _)) => valid_topic(prefix) && !prefix.ends_with('/'),
            None => valid_topic(pattern),
        }
}

fn wildcard(pattern: &str) -> Option<(&str, bool)> {
    pattern
        .strip_suffix("/**")
        .map(|prefix| (prefix, true))
        .or_else(|| pattern.strip_suffix("/*").map(|prefix| (prefix, false)))
}

pub(super) fn matches_topic(pattern: &str, topic: &str) -> bool {
    let Some((prefix, any_depth)) = wildcard(pattern) else {
        return topic == pattern;
    };
    topic
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| {
            (any_depth || !rest.contains('/')) && rest.split('/').all(|part| !part.is_empty())
        })
}

#[derive(Default)]
pub(super) struct Subscriptions {
    topics: HashMap<String, Subscription>,
    last_issued: u64,
}

struct Subscription {
    expires: Instant,
    queue: VecDeque<Publication>,
}

impl Subscriptions {
    pub fn subscribe(&mut self, topic: &str) -> Result<bool> {
        ensure!(valid_subscription(topic), "invalid agentnet subscription");
        let now = Instant::now();
        if let Some(subscription) = self.topics.get_mut(topic)
            && subscription.expires > now
        {
            subscription.expires = now + IDLE;
            return Ok(false);
        }
        self.prune(now);
        ensure!(self.topics.len() < MAX_TOPICS, "too many agentnet topics");
        self.topics.insert(
            topic.into(),
            Subscription {
                expires: now + IDLE,
                queue: VecDeque::new(),
            },
        );
        Ok(true)
    }

    pub fn prune(&mut self, now: Instant) -> bool {
        let before = self.topics.len();
        self.topics
            .retain(|_, subscription| subscription.expires > now);
        self.topics.len() != before
    }

    pub fn advertisement(&mut self, now: u64) -> (Vec<String>, u64) {
        self.prune(Instant::now());
        let mut topics: Vec<_> = self.topics.keys().cloned().collect();
        topics.sort();
        self.last_issued = now.max(self.last_issued + 1);
        (topics, self.last_issued)
    }

    pub fn poll(&mut self, topic: &str) -> Result<Option<Publication>> {
        let now = Instant::now();
        let subscription = self
            .topics
            .get_mut(topic)
            .filter(|subscription| subscription.expires > now)
            .context("agentnet topic is not subscribed")?;
        subscription.expires = now + IDLE;
        Ok(subscription.queue.pop_front())
    }

    pub fn deliver(&mut self, publication: &Publication) -> bool {
        let now = Instant::now();
        let mut delivered = false;
        for (pattern, subscription) in &mut self.topics {
            if subscription.expires <= now || !matches_topic(pattern, &publication.topic) {
                continue;
            }
            if subscription.queue.len() == QUEUE {
                subscription.queue.pop_front();
            }
            subscription.queue.push_back(publication.clone());
            delivered = true;
        }
        delivered
    }
}
