//! `mist-vault` messages of the protocol repository's `docs/plans/auth/vault.md`.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

use super::set::{CodeSet, MAX_PREVIOUS, Previous};
use crate::escrow::protocol::hex_string;
use crate::escrow::vault::parse_code;

pub(super) const MAX_BYTES: usize = 16 * 1024;
const MAX_ITEMS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
pub(super) enum Tag {
    #[serde(rename = "mist-vault")]
    Vault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum HostState {
    Ready,
    RoomsFull,
    StorageFull,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct SlotHead {
    pub slot: String,
    #[serde(deserialize_with = "required")]
    pub head: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct Hosted {
    pub room: String,
    pub state: HostState,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Body {
    Hello {
        #[serde(deserialize_with = "required")]
        at: Option<i64>,
        #[serde(deserialize_with = "required")]
        code: Option<String>,
    },
    Check {
        room: String,
        slots: Vec<String>,
    },
    Moved {
        room: String,
        slots: Vec<String>,
    },
    Host {
        rooms: Vec<String>,
    },
    Codes {
        at: i64,
        code: String,
        previous: Vec<Previous>,
    },
    Heads {
        room: String,
        heads: Vec<SlotHead>,
    },
    Hosted {
        rooms: Vec<Hosted>,
    },
}

/// Null is a value here; a missing field is an error.
fn required<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

fn valid_code(code: &str) -> bool {
    parse_code(code).as_deref() == Some(code)
}

/// The rooms that vault codes yield. Other room names are not taken here.
fn valid_room(room: &str) -> bool {
    room.strip_prefix("tce-")
        .is_some_and(|hex| hex_string(hex, 24))
}

fn list<'a>(items: impl ExactSizeIterator<Item = &'a str>, valid: fn(&str) -> bool) -> bool {
    let len = items.len();
    let distinct: BTreeSet<_> = items.filter(|item| valid(item)).collect();
    (1..=MAX_ITEMS).contains(&len) && distinct.len() == len
}

fn valid_slot(slot: &str) -> bool {
    hex_string(slot, 32)
}

impl Body {
    fn valid(&self) -> bool {
        match self {
            Self::Hello { at, code } => {
                at.is_none_or(|at| at >= 0 && code.is_some())
                    && code.as_deref().is_none_or(valid_code)
            }
            Self::Check { room, slots } | Self::Moved { room, slots } => {
                valid_room(room) && list(slots.iter().map(String::as_str), valid_slot)
            }
            Self::Host { rooms } => list(rooms.iter().map(String::as_str), valid_room),
            Self::Codes { at, code, previous } => {
                let codes: BTreeSet<_> = std::iter::once(code)
                    .chain(previous.iter().map(|p| &p.code))
                    .filter(|code| valid_code(code))
                    .collect();
                *at >= 0 && previous.len() <= MAX_PREVIOUS && codes.len() == previous.len() + 1
            }
            Self::Heads { room, heads } => {
                valid_room(room)
                    && list(heads.iter().map(|h| h.slot.as_str()), valid_slot)
                    && heads
                        .iter()
                        .all(|h| h.head.as_deref().is_none_or(|head| hex_string(head, 64)))
            }
            Self::Hosted { rooms } => list(rooms.iter().map(|r| r.room.as_str()), valid_room),
        }
    }

    pub fn codes(set: &CodeSet) -> Self {
        Self::Codes {
            at: set.at,
            code: set.code.clone(),
            previous: set.previous.clone(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut value = serde_json::to_value(self).expect("vault message");
        value["t"] = serde_json::json!(Tag::Vault);
        value["v"] = 1.into();
        serde_json::to_vec(&value).expect("vault message")
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<Body, &'static str> {
    if bytes.len() > MAX_BYTES {
        return Err("size");
    }
    let mut doc = mist_auth::canonical::parse(bytes)?;
    let fields = doc.as_object_mut().ok_or("schema")?;
    let tag = fields.remove("t").map(serde_json::from_value::<Tag>);
    if !matches!(tag, Some(Ok(Tag::Vault))) || fields.remove("v") != Some(1.into()) {
        return Err("schema");
    }
    serde_json::from_value(doc)
        .ok()
        .filter(Body::valid)
        .ok_or("schema")
}
