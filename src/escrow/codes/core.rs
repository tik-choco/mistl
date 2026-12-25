//! What the root keeps about its vault codes, and what each message and the
//! passing of time change. Every change is saved before anyone hears of it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::set::{self, CodeSet};
use super::wire::{Body, SlotHead};
use crate::escrow::Service;
use crate::escrow::vault::{auto_room, generate_code};

/// How long a vault stays after every device has moved out of it.
const KEEP_MS: i64 = 30 * 86_400_000;
/// Same limit as `escrow.rooms`, which counts towards it.
const MAX_ROOMS: usize = 64;

/// What the root's state record says about its devices.
#[derive(Clone, Default)]
pub(crate) struct Standing {
    /// Listed and not revoked.
    pub devices: Vec<String>,
    /// Digest of the revoked devices.
    pub revoked: String,
    /// No device was ever revoked, and this root follows no other.
    pub clean: bool,
}

/// One code of the set, by its room.
#[derive(Clone, Serialize, Deserialize)]
struct Info {
    room: String,
    /// The room was open here while it could still be written. Without that,
    /// a slot missing here may well exist elsewhere.
    served: bool,
    /// `at` of the first set with this code as it is now, sealed or not.
    told: i64,
    /// Slots whose content devices have moved to the current vault.
    #[serde(default)]
    moved: BTreeSet<String>,
    /// Since when nothing keeps this vault but [`KEEP_MS`].
    #[serde(default)]
    unused_since: Option<i64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct File {
    v: u8,
    /// Grows with every write; tells the newer of two files.
    pub rev: u64,
    pub root: String,
    set: Option<CodeSet>,
    codes: BTreeMap<String, Info>,
    /// `at` of the newest set each device confirmed.
    received: BTreeMap<String, i64>,
    /// [`Standing::revoked`] when the current code was made.
    revoked: String,
    /// Rooms of single items, with the devices that asked for them.
    hosted: BTreeMap<String, BTreeSet<String>>,
}

impl File {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let file: Self = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("the vault codes are damaged"))?;
        ensure!(file.v == 1, "the vault codes are from a newer version");
        Ok(file)
    }

    pub fn new(root: &str) -> Self {
        Self {
            v: 1,
            root: root.to_owned(),
            ..Self::default()
        }
    }
}

type Save = Box<dyn Fn(&File) -> Result<()> + Send>;

pub(super) struct Core {
    file: File,
    save: Save,
    service: Arc<Service>,
    pub warning: Option<&'static str>,
}

/// What follows from a message or a tick.
#[derive(Default)]
pub(super) struct Todo {
    pub replies: Vec<Body>,
    /// The set changed: tell every connected device.
    pub announce: bool,
    /// Rooms whose state the sender asked for, and whether each was accepted.
    pub host: Vec<(String, bool)>,
}

impl Core {
    pub fn new(file: File, service: Arc<Service>, save: Save) -> Self {
        Self {
            file,
            save,
            service,
            warning: None,
        }
    }

    #[cfg(test)]
    pub fn service(&self) -> &Service {
        &self.service
    }

    pub fn set(&self) -> Option<&CodeSet> {
        self.file.set.as_ref()
    }

    /// Every room to keep open.
    pub fn rooms(&self) -> BTreeSet<String> {
        let vaults = self.file.codes.values().map(|info| info.room.clone());
        vaults.chain(self.file.hosted.keys().cloned()).collect()
    }

    pub fn hosted(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.file.hosted
    }

    fn store(&mut self, mut next: File) -> Result<()> {
        next.rev = self.file.rev + 1;
        (self.save)(&next).context("saving the vault codes")?;
        self.file = next;
        Ok(())
    }

    /// Replaces the set. Vaults it seals are read-only before it is saved.
    fn change(&mut self, set: CodeSet, revoked: Option<&str>) -> Result<()> {
        let mut next = self.file.clone();
        let old = next.set.take();
        let was_sealed = |code: &str| {
            old.iter()
                .flat_map(|set| &set.previous)
                .any(|p| p.code == code && p.sealed)
        };
        let mut sealing = Vec::new();
        for previous in set.previous.iter().filter(|p| p.sealed) {
            if !was_sealed(&previous.code)
                && let Some(info) = next.codes.get_mut(&previous.code)
            {
                info.told = set.at;
                sealing.push(info.room.clone());
            }
        }
        self.service.repo.freeze(&sealing)?;
        for code in set.codes() {
            next.codes.entry(code.to_owned()).or_insert_with(|| Info {
                room: auto_room(code),
                served: false,
                told: set.at,
                moved: BTreeSet::new(),
                unused_since: None,
            });
        }
        next.codes
            .retain(|known, _| set.codes().any(|code| code == known));
        if let Some(revoked) = revoked {
            next.revoked = revoked.to_owned();
        }
        next.set = Some(set);
        self.store(next)
    }

    /// Replaces the code if a device was removed since it was made. Until this
    /// succeeds, no code may be sent. Also finishes what a crash interrupted.
    pub fn after_removals(&mut self, standing: &Standing, now: i64) -> Result<bool> {
        let Some(set) = &self.file.set else {
            return Ok(false);
        };
        if self.file.revoked == standing.revoked {
            return Ok(false);
        }
        // Before anything slow or fallible: the removed device knows them all.
        let rooms: Vec<_> = self.file.codes.values().map(|i| i.room.clone()).collect();
        self.service.repo.freeze(&rooms)?;
        let next = set.after_removal(now, generate_code());
        if next.previous.len() <= set.previous.len() {
            self.warning = Some("the oldest vault code was dropped; its data stays on this disk");
        }
        self.change(next, Some(&standing.revoked))?;
        tracing::info!("a device was removed: new vault code, earlier vaults are read-only");
        Ok(true)
    }

    /// Answers a message of `device`, which may have the codes.
    pub fn receive(
        &mut self,
        device: &str,
        body: Body,
        standing: &Standing,
        now: i64,
    ) -> Result<Todo> {
        let mut todo = Todo {
            announce: self.after_removals(standing, now)?,
            ..Todo::default()
        };
        match body {
            Body::Hello { at, code } => {
                let old = self.file.set.as_ref();
                let Ok(out) =
                    set::hello(old, standing.clean, now, generate_code, at, code.as_deref())
                else {
                    return Ok(todo);
                };
                if out.full {
                    self.warning =
                        Some("a device uses a vault code that was not taken in: too many codes");
                    tracing::warn!("too many vault codes; a device keeps one of its own");
                }
                if let Some(set) = out.set {
                    let first = old.is_none().then_some(standing.revoked.as_str());
                    self.change(set, first)?;
                    todo.announce = true;
                }
                if let Some(set) = &self.file.set {
                    if at == Some(set.at)
                        && code.as_ref() == Some(&set.code)
                        && self.file.received.get(device) != at.as_ref()
                    {
                        let mut next = self.file.clone();
                        next.received.insert(device.to_owned(), set.at);
                        next.received
                            .retain(|did, _| standing.devices.contains(did));
                        self.store(next)?;
                    }
                    if out.reply
                        && let Some(set) = &self.file.set
                    {
                        todo.replies.push(Body::codes(set));
                    }
                }
            }
            Body::Check { room, slots } => {
                let vault = self.file.codes.values().find(|info| info.room == room);
                if vault.map_or(self.file.hosted.contains_key(&room), |info| info.served) {
                    let frozen = self.service.repo.frozen_heads(&room);
                    let head = |slot: &String| match &frozen {
                        Some(heads) => heads.get(slot).cloned(),
                        None => self.service.repo.head(&room, slot).map(|head| head.hash()),
                    };
                    let heads = slots
                        .into_iter()
                        .map(|slot| SlotHead {
                            head: head(&slot),
                            slot,
                        })
                        .collect();
                    todo.replies.push(Body::Heads { room, heads });
                }
            }
            Body::Moved { room, slots } => {
                let known = self.service.repo.frozen_heads(&room).unwrap_or_default();
                let mut next = self.file.clone();
                let mut new = false;
                if let Some(info) = next.codes.values_mut().find(|info| info.room == room) {
                    for slot in slots.into_iter().filter(|slot| known.contains_key(slot)) {
                        new |= info.moved.insert(slot);
                    }
                }
                if new {
                    self.store(next)?;
                }
            }
            Body::Host { rooms } => {
                let mut next = self.file.clone();
                let mut new = false;
                for room in rooms {
                    let own = next.codes.values().any(|info| info.room == room);
                    let configured = !self.service.configured_off && self.service.configured(&room);
                    let count = next.hosted.len() + self.service.cfg.rooms.len();
                    let accepted =
                        own || configured || next.hosted.contains_key(&room) || count < MAX_ROOMS;
                    if accepted && !own && !configured {
                        let devices = next.hosted.entry(room.clone()).or_default();
                        devices.retain(|did| standing.devices.contains(did));
                        new |= devices.insert(device.to_owned());
                    }
                    todo.host.push((room, accepted));
                }
                if new {
                    self.store(next)?;
                }
            }
            // Only a root sends these, and this is the root.
            Body::Codes { .. } | Body::Heads { .. } | Body::Hosted { .. } => {}
        }
        Ok(todo)
    }

    /// The room of a vault that can still be written is now open here.
    pub fn opened(&mut self, room: &str) -> Result<()> {
        if self.service.repo.frozen_heads(room).is_some() {
            return Ok(());
        }
        let mut next = self.file.clone();
        let info = next.codes.values_mut().find(|info| info.room == room);
        if let Some(info) = info.filter(|info| !info.served) {
            info.served = true;
            self.store(next)?;
        }
        Ok(())
    }

    /// Seals codes that devices brought in, and drops vaults nobody needs.
    /// `settled` tells whether the other providers of a room were heard.
    /// Returns whether the set changed.
    pub fn tick(
        &mut self,
        standing: &Standing,
        now: i64,
        settled: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        let mut changed = self.after_removals(standing, now)?;
        let Some(set) = self.file.set.clone() else {
            return Ok(changed);
        };
        for previous in &set.previous {
            let Some(info) = self.file.codes.get(&previous.code) else {
                continue;
            };
            let told = info.served
                && standing.devices.iter().all(|did| {
                    self.file
                        .received
                        .get(did)
                        .is_some_and(|at| *at >= info.told)
                });
            let Some(current) = self.file.set.clone() else {
                break;
            };
            if !previous.sealed {
                if told && !standing.devices.is_empty() && settled(&info.room) {
                    self.change(current.sealing(now, &previous.code), None)?;
                    changed = true;
                }
                continue;
            }
            let room = info.room.clone();
            let heads = self.service.repo.frozen_heads(&room);
            let unused = told
                && heads.is_some_and(|heads| heads.keys().all(|slot| info.moved.contains(slot)));
            // A clock that was set back starts the time again.
            let since = info.unused_since.filter(|since| unused && *since <= now);
            if since.is_some_and(|since| now - since >= KEEP_MS) {
                self.change(current.without(now, &previous.code), None)?;
                self.service.repo.empty_frozen(&room)?;
                tracing::info!(room, "removed an earlier vault that all devices have left");
                changed = true;
                continue;
            }
            let since = since.or(unused.then_some(now));
            if since != info.unused_since {
                let mut next = self.file.clone();
                if let Some(info) = next.codes.get_mut(&previous.code) {
                    info.unused_since = since;
                }
                self.store(next)?;
            }
        }
        Ok(changed)
    }

    /// Stops hosting the room of an item. Its data stays.
    pub fn release(&mut self, room: &str) -> Result<()> {
        let mut next = self.file.clone();
        ensure!(
            next.hosted.remove(room).is_some(),
            "no device asked to host this room"
        );
        self.store(next)
    }

    /// For the user; without any code.
    pub fn status(&self) -> serde_json::Value {
        use serde_json::json;
        let set = self.file.set.as_ref();
        let info = |code: &str| self.file.codes.get(code);
        let previous: Vec<_> = set
            .iter()
            .flat_map(|set| &set.previous)
            .filter_map(|p| {
                let info = info(&p.code)?;
                let slots = self.service.repo.status(&info.room).0;
                Some(json!({
                    "room": info.room, "sealed": p.sealed, "slots": slots,
                    "moved": info.moved.len(), "unused_since": info.unused_since,
                }))
            })
            .collect();
        json!({
            "at": set.map(|set| set.at),
            "room": set.and_then(|set| info(&set.code)).map(|info| &info.room),
            "previous": previous,
            "received": self.file.received.iter().map(|(did, at)| json!({
                "did": did, "current": set.is_some_and(|set| set.at == *at),
            })).collect::<Vec<_>>(),
            "warning": self.warning,
        })
    }
}
