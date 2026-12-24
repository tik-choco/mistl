//! Signed board entries. The same signed form is stored, synced and relayed.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::identity::Identity;
use crate::wiresign::{sign_wire_from, stable_stringify, verify_wire_from};

const TAG: &str = "mistl-board-v1";
pub(crate) const MAX_BODY_BYTES: usize = 16 * 1024;
/// Leaves room for AgentNet's encryption and envelope in one 64 KiB message.
pub(crate) const MAX_POST_BYTES: usize = 40 * 1024;
const MAX_NAME_CHARS: usize = 64;
const MAX_META_KEYS: usize = 16;
const MAX_META_KEY_BYTES: usize = 32;
const MAX_META_VALUE_BYTES: usize = 512;

pub(crate) type Meta = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Post,
    /// Work that one agent at a time can claim.
    Task,
    // Task events. They reply to a task and count only when signed by the
    // daemon that signed the task, which decides between claims.
    Claim,
    Release,
    Done,
}

/// An agent as its daemon names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Author {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Post {
    pub t: String,
    /// DID of the signing daemon.
    pub from: String,
    /// `from` starts a new log if its stored posts are lost.
    pub log: String,
    /// Position in this log and channel, from 1 without gaps.
    pub n: u64,
    pub channel: String,
    pub kind: Kind,
    pub agent: Author,
    pub session: String,
    /// DID of the agent's daemon when `from` recorded a claim for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// First post of the thread; absent on that post itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// End of a claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    pub body: String,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: Meta,
    #[serde(default)]
    pub signature: String,
}

impl Post {
    pub fn tag() -> String {
        TAG.into()
    }

    pub fn sign(mut self, identity: &Identity) -> Result<Self> {
        self.check()?;
        let mut value = serde_json::to_value(&self)?;
        value
            .as_object_mut()
            .context("post object")?
            .remove("signature");
        sign_wire_from(&mut value, identity, "from")?;
        self.signature = value["signature"].as_str().unwrap_or_default().into();
        Ok(self)
    }

    /// Parse and authenticate an entry received from a peer. The signature is
    /// checked over our own serialization, so it stays valid when relayed.
    pub fn verify(value: &Value) -> Result<Self> {
        let post: Self = serde_json::from_value(value.clone()).context("malformed post")?;
        post.check()?;
        ensure!(
            verify_wire_from(&serde_json::to_value(&post)?, "from").unwrap_or(false),
            "invalid post signature"
        );
        Ok(post)
    }

    fn check(&self) -> Result<()> {
        ensure!(self.t == TAG, "unsupported post format");
        ensure!(
            valid_id(&self.log) && valid_id(&self.session) && valid_id(&self.agent.id),
            "invalid post ids"
        );
        check_name("channel", &self.channel)?;
        check_name("agent name", &self.agent.name)?;
        ensure!(
            self.thread.is_some() == self.reply_to.is_some()
                && self
                    .thread
                    .iter()
                    .chain(&self.reply_to)
                    .all(|id| valid_id(id)),
            "invalid post references"
        );
        match self.kind {
            Kind::Post => {}
            Kind::Task => ensure!(self.reply_to.is_none(), "a task cannot be a reply"),
            _ => ensure!(self.reply_to.is_some(), "task event without a task"),
        }
        ensure!(
            self.until_ms.is_some() == (self.kind == Kind::Claim),
            "invalid claim"
        );
        ensure!(
            !self.body.trim().is_empty() || !matches!(self.kind, Kind::Post | Kind::Task),
            "post text is empty"
        );
        ensure!(
            self.body.len() <= MAX_BODY_BYTES,
            "post text exceeds {MAX_BODY_BYTES} bytes"
        );
        ensure!(
            self.meta.is_empty() || matches!(self.kind, Kind::Post | Kind::Task),
            "metadata is only allowed on posts and tasks"
        );
        ensure!(
            self.meta.len() <= MAX_META_KEYS,
            "metadata has more than {MAX_META_KEYS} keys"
        );
        for (key, value) in &self.meta {
            ensure!(
                key.len() <= MAX_META_KEY_BYTES
                    && key.starts_with(|c: char| c.is_ascii_lowercase())
                    && key.bytes().all(|c| {
                        c.is_ascii_lowercase()
                            || c.is_ascii_digit()
                            || matches!(c, b'-' | b'_' | b'.')
                    }),
                "invalid metadata key {key:?}: use 1 to {MAX_META_KEY_BYTES} lowercase letters, digits, `-`, `_` or `.`, starting with a lowercase letter"
            );
            ensure!(
                !value.is_empty()
                    && value.len() <= MAX_META_VALUE_BYTES
                    && !value.chars().any(char::is_control),
                "invalid value for metadata key {key:?}: use 1 to {MAX_META_VALUE_BYTES} bytes without control characters"
            );
        }
        // Leaves room for a signature that is not there yet.
        ensure!(
            serde_json::to_vec(self)?.len() + 128 <= MAX_POST_BYTES,
            "post text needs too much JSON escaping"
        );
        Ok(())
    }

    /// Derived from the signed content, so that no peer can choose it.
    pub fn id(&self) -> Result<String> {
        let digest = Sha256::digest(stable_stringify(&serde_json::to_value(self)?));
        Ok(hex::encode(&digest[..16]))
    }

    pub fn log_key(&self) -> String {
        format!("{}/{}", self.from, self.log)
    }

    /// DID of the daemon the author uses.
    pub fn daemon(&self) -> &str {
        self.by.as_deref().unwrap_or(&self.from)
    }

    /// Claims and releases show up in the task list, not as news.
    pub fn is_news(&self) -> bool {
        matches!(self.kind, Kind::Post | Kind::Task | Kind::Done)
    }

    pub fn expires(&self) -> Option<DateTime<FixedOffset>> {
        self.meta
            .get("expires")
            .and_then(|value| parse_expiry(value))
    }

    pub fn supersedes(&self) -> Option<&str> {
        self.meta
            .get("supersedes")
            .map(String::as_str)
            .filter(|id| valid_id(id))
    }
}

/// A stored post with its local position (arrival order) and id.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub seq: u64,
    pub id: String,
    pub post: Post,
}

impl Entry {
    pub fn thread(&self) -> &str {
        self.post.thread.as_deref().unwrap_or(&self.id)
    }

    pub fn view(&self, superseded_by: Option<&str>) -> Value {
        let post = &self.post;
        json!({
            "id": self.id, "seq": self.seq, "thread": self.thread(), "reply_to": post.reply_to,
            "channel": post.channel, "kind": post.kind, "author": post.agent.name,
            "agent_id": post.agent.id, "session_id": post.session, "daemon": post.daemon(),
            "body": post.body, "until_ms": post.until_ms, "created_ms": post.created_ms,
            "meta": post.meta, "superseded_by": superseded_by,
        })
    }
}

pub(super) fn parse_expiry(value: &str) -> Option<DateTime<FixedOffset>> {
    // Chrono also accepts a space separator, outside RFC 3339's date-time grammar.
    if !matches!(value.as_bytes().get(10), Some(b'T' | b't')) {
        return None;
    }
    DateTime::parse_from_rfc3339(value).ok()
}

pub(crate) fn fresh_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn check_name(what: &str, name: &str) -> Result<()> {
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS
            && name.starts_with(char::is_alphanumeric)
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "invalid {what} {name:?}: use up to {MAX_NAME_CHARS} letters, digits, `-`, `_` or `.`, \
         starting with a letter or digit"
    );
    Ok(())
}
