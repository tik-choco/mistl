//! What the root keeps about its vault codes, and what each message and the
//! passing of time change. Every change is saved before anyone hears of it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::set::{self, CodeSet};
use super::wire::{Body, SlotHead};
use crate::escrow::Service;
use crate::escrow::mesh::MAX_MET;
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
    /// Other providers ever met in each room above. A room without an entry,
    /// as in files of earlier versions, may have had any.
    #[serde(default)]
    providers: BTreeMap<String, BTreeSet<String>>,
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
    /// Since when each earlier vault only waits for its providers.
    waiting: BTreeMap<String, i64>,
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
            waiting: BTreeMap::new(),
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
        let codes = &next.codes;
        next.providers.retain(|room, _| {
            next.hosted.contains_key(room) || codes.values().any(|info| info.room == *room)
        });
        next.rev = self.file.rev + 1;
        (self.save)(&next).context("saving the vault codes")?;
        self.file = next;
        Ok(())
    }

    /// Remembers who else provides the rooms, so that a provider which is away
    /// after a restart is still waited for.
    fn remember_providers(&mut self) -> Result<()> {
        let Some(mesh) = self.service.mesh.lock().unwrap().clone() else {
            return Ok(());
        };
        let mut next = self.file.clone();
        for (room, known) in &mut next.providers {
            known.extend(mesh.met(room));
        }
        next.providers.retain(|_, known| known.len() <= MAX_MET);
        if next.providers != self.file.providers {
            self.store(next)?;
        }
        Ok(())
    }

    /// Why a newer head than the ones here may exist in `room`, or in one
    /// `slot` of it. `None` if every provider was heard after `after`.
    fn unconfirmed(&self, room: &str, slot: Option<&str>, after: i64) -> Option<&'static str> {
        let Some(known) = self.file.providers.get(room) else {
            return Some("the providers of this room are not known");
        };
        let mesh = self.service.mesh.lock().unwrap().clone();
        let Some(mesh) = mesh else {
            return Some("the room is not open");
        };
        mesh.unconfirmed(room, known, slot, after.max(0) as u64)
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
            if next.codes.contains_key(code) {
                continue;
            }
            let room = auto_room(code);
            next.providers.entry(room.clone()).or_default();
            let info = Info {
                room,
                served: false,
                told: set.at,
                moved: BTreeSet::new(),
                unused_since: None,
            };
            next.codes.insert(code.to_owned(), info);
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
                    // No head means that there is none anywhere. A slot for
                    // which that is not certain is left out of the answer.
                    let heads: Vec<_> = slots
                        .into_iter()
                        .map(|slot| SlotHead {
                            head: head(&slot),
                            slot,
                        })
                        .filter(|known| {
                            known.head.is_some()
                                || self.unconfirmed(&room, Some(&known.slot), 0).is_none()
                        })
                        .collect();
                    if !heads.is_empty() {
                        todo.replies.push(Body::Heads { room, heads });
                    }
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
                        if !next.hosted.contains_key(&room) {
                            next.providers.entry(room.clone()).or_default();
                        }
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
    /// Both wait until every provider confirmed that the heads known here are
    /// the newest. Returns whether the set changed.
    pub fn tick(&mut self, standing: &Standing, now: i64) -> Result<bool> {
        let mut changed = self.after_removals(standing, now)?;
        self.remember_providers()?;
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
            let room = info.room.clone();
            let heads = self.service.repo.frozen_heads(&room);
            let unused = told
                && heads.is_some_and(|heads| heads.keys().all(|slot| info.moved.contains(slot)));
            let ready = if previous.sealed {
                unused
            } else {
                told && !standing.devices.is_empty()
            };
            // What a provider said before the devices stopped writing here may
            // be outdated, so it has to say it again.
            let confirmed = if ready {
                let after = self.waiting.entry(room.clone()).or_insert(now);
                *after = now.min(*after);
                let after = *after;
                self.unconfirmed(&room, None, after).is_none()
            } else {
                self.waiting.remove(&room);
                false
            };
            if !previous.sealed {
                if confirmed {
                    self.change(current.sealing(now, &previous.code), None)?;
                    changed = true;
                }
                continue;
            }
            // A clock that was set back starts the time again.
            let since = info.unused_since.filter(|since| unused && *since <= now);
            if confirmed && since.is_some_and(|since| now - since >= KEEP_MS) {
                self.change(current.without(now, &previous.code), None)?;
                self.service.repo.empty_frozen(&room)?;
                self.waiting.remove(&room);
                tracing::info!(room, "removed an earlier vault that all devices have left");
                changed = true;
                continue;
            }
            let since = since.or(confirmed.then_some(now));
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
                    "unconfirmed": self.unconfirmed(&info.room, None, 0),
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
