//! `escrow_changed` hints for recent clients of a room. Clients still poll.
use super::{REPLY_WAIT, Service};
use crate::net::session::{self, Purpose, Sender};
use serde_json::json;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

pub(super) const MAX_RECIPIENTS: usize = 256;
pub(super) const MAX_ACTIVE_SLOTS: usize = 256;
const MAX_SENDS: usize = 32;
const IDLE: Duration = Duration::from_secs(600);
/// How often recipients of all rooms are checked for [`IDLE`].
const SWEEP: Duration = Duration::from_secs(60);
const GAP: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct Recipient {
    sender: Sender,
    seen: Instant,
}

/// A change not yet announced, and the node that wrote it.
#[derive(Default)]
struct Change {
    dirty: bool,
    writer: Option<String>,
}

#[derive(Default)]
struct Rooms {
    clients: HashMap<String, HashMap<String, Recipient>>,
    /// A task is removing idle recipients. It ends when none are left.
    sweeping: bool,
}

impl Rooms {
    fn sweep(&mut self) {
        let now = Instant::now();
        self.clients.retain(|_, clients| {
            clients.retain(|_, c| now.duration_since(c.seen) < IDLE);
            !clients.is_empty()
        });
        // Rooms come and go: give the memory of many back too.
        self.clients.shrink_to_fit();
    }
}

pub(super) struct Notifier {
    service: OnceLock<Weak<Service>>,
    rooms: Mutex<Rooms>,
    /// One sending task per entry.
    active: Mutex<HashMap<(String, String), Change>>,
    sends: Arc<Semaphore>,
}

impl Default for Notifier {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
            rooms: Mutex::default(),
            active: Mutex::default(),
            sends: Arc::new(Semaphore::new(MAX_SENDS)),
        }
    }
}

impl Notifier {
    /// Sending tasks need an owner of the service; commit paths only borrow it.
    pub(super) fn attach(&self, service: &Arc<Service>) {
        self.service.get_or_init(|| Arc::downgrade(service));
    }

    /// `sender` just made an authorised request in `room`.
    pub(super) fn seen(&self, room: &str, sender: &Sender) {
        let now = Instant::now();
        let mut rooms = self.rooms.lock().unwrap();
        let clients = rooms.clients.entry(room.into()).or_default();
        let node = sender.node();
        if let Some(old) = clients.get(node) {
            // A claimed node id must not replace a session.
            if old.sender.authenticated().is_some()
                && sender.authenticated().is_none()
                && now.duration_since(old.seen) < IDLE
            {
                return;
            }
        } else if clients.len() >= MAX_RECIPIENTS {
            clients.retain(|_, c| now.duration_since(c.seen) < IDLE);
            if clients.len() >= MAX_RECIPIENTS {
                let oldest = clients
                    .iter()
                    .min_by_key(|(_, c)| (c.sender.authenticated().is_some(), c.seen))
                    .map(|(node, _)| node.clone());
                if let Some(oldest) = oldest {
                    clients.remove(&oldest);
                }
            }
        }
        let recipient = Recipient {
            sender: sender.clone(),
            seen: now,
        };
        clients.insert(node.into(), recipient);
        if !rooms.sweeping
            && let Some(service) = self.service.get()
        {
            rooms.sweeping = true;
            tokio::spawn(sweep(service.clone()));
        }
    }

    /// `room` is not served any more.
    pub(super) fn release(&self, room: &str) {
        self.rooms.lock().unwrap().clients.remove(room);
    }

    fn recipients(&self, room: &str) -> Vec<Sender> {
        let now = Instant::now();
        let mut rooms = self.rooms.lock().unwrap();
        let Some(clients) = rooms.clients.get_mut(room) else {
            return Vec::new();
        };
        clients.retain(|_, c| now.duration_since(c.seen) < IDLE);
        clients.values().map(|c| c.sender.clone()).collect()
    }

    /// Rooms with recipients, and whether idle ones are being looked for.
    #[cfg(test)]
    pub(super) fn rooms(&self) -> (usize, bool) {
        let rooms = self.rooms.lock().unwrap();
        (rooms.clients.len(), rooms.sweeping)
    }

    /// Recipients kept for `room`, and slots being announced.
    #[cfg(test)]
    pub(super) fn sizes(&self, room: &str) -> (usize, usize) {
        let rooms = self.rooms.lock().unwrap();
        let clients = rooms.clients.get(room).map_or(0, |c| c.len());
        (clients, self.active.lock().unwrap().len())
    }
}

async fn sweep(service: Weak<Service>) {
    loop {
        tokio::time::sleep(SWEEP).await;
        let Some(service) = service.upgrade() else {
            return;
        };
        let mut rooms = service.notifier.rooms.lock().unwrap();
        rooms.sweep();
        if rooms.clients.is_empty() {
            rooms.sweeping = false;
            return;
        }
    }
}

impl Service {
    /// A head or tombstone was committed here. Never waits for any send.
    pub(super) fn changed(&self, room: &str, slot: &str, writer: Option<&str>) {
        if self.cluster(room).is_some() {
            return;
        }
        let Some(service) = self.notifier.service.get().and_then(Weak::upgrade) else {
            return;
        };
        let key = (room.to_owned(), slot.to_owned());
        {
            let mut active = self.notifier.active.lock().unwrap();
            let full = active.len() >= MAX_ACTIVE_SLOTS;
            match active.entry(key.clone()) {
                Entry::Occupied(mut entry) => {
                    let change = entry.get_mut();
                    change.dirty = true;
                    change.writer = writer.map(str::to_owned);
                    return;
                }
                // Dropped hints are picked up by polling.
                Entry::Vacant(_) if full => return,
                Entry::Vacant(entry) => {
                    entry.insert(Change::default());
                }
            }
        }
        let mut writer = writer.map(str::to_owned);
        tokio::spawn(async move {
            loop {
                service.announce(&key.0, &key.1, writer.as_deref()).await;
                tokio::time::sleep(GAP).await;
                let mut active = service.notifier.active.lock().unwrap();
                match active.get_mut(&key) {
                    Some(change) if change.dirty => {
                        change.dirty = false;
                        writer = change.writer.take();
                    }
                    _ => {
                        active.remove(&key);
                        break;
                    }
                }
            }
        });
    }

    async fn announce(&self, room: &str, slot: &str, writer: Option<&str>) {
        for sender in self.notifier.recipients(room) {
            if Some(sender.node()) == writer {
                continue;
            }
            let Ok(permit) = self.notifier.sends.clone().acquire_owned().await else {
                return;
            };
            // Checked after waiting: access and the head may have changed.
            if !self.may_hear(room, slot, &sender) {
                continue;
            }
            let head = self.repo.head(room, slot).map(|head| head.hash());
            let message = json!({"v":1,"type":"escrow_changed","slot":slot,"head":head});
            let bytes = serde_json::to_vec(&message).unwrap();
            let send = (self.send_reply)(room.into(), sender.node().into(), bytes);
            tokio::spawn(async move {
                let _permit = permit;
                let _ = tokio::time::timeout(REPLY_WAIT, send).await;
            });
        }
    }

    fn may_hear(&self, room: &str, slot: &str, sender: &Sender) -> bool {
        let node = sender.node();
        if !self.serves(room, node) {
            return false;
        }
        match sender.authenticated() {
            // Never fall back to plain text, or follow the node id to another key.
            Some(peer) => match session::authenticated_peer(room, node, Purpose::Escrow) {
                Some(current) if current != *peer => return false,
                // Unit tests have no handshake to make the node known.
                None if !cfg!(test)
                    && session::plaintext_sender(node, Purpose::Escrow).is_some() =>
                {
                    return false;
                }
                _ => {}
            },
            None if self.limits_nodes(room) => return false,
            None => {}
        }
        let resource = format!("{}/{slot}", crate::authz::room_segment(room));
        let owner = self
            .repo
            .latest(room, slot)
            .and_then(|(head, _)| crate::authz::escrow_writer_did(&head.writer));
        crate::authz::peer_allowed(
            crate::authz::Service::Escrow,
            crate::authz::Action::Read,
            sender,
            Some(&resource),
            owner.as_deref(),
        )
    }
}
