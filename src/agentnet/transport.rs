//! The engine uses only this room-scoped I/O interface. The daemon adapter
//! filters the process-wide mistlib callback before enqueuing any data.

use std::collections::HashMap;
use std::sync::{LazyLock, Once, OnceLock, RwLock};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;

use super::wire;

pub(super) enum Event {
    Message { node: String, bytes: Vec<u8> },
    PeerConnected,
}

#[async_trait]
pub(super) trait Transport: Send + Sync {
    fn register(&self, inbox: mpsc::Sender<Event>);
    fn unregister(&self) {}
    async fn direct(&self, node: &str, bytes: Vec<u8>) -> Result<()>;
    async fn broadcast(&self, bytes: Vec<u8>) -> Result<()>;

    /// Operator-wide task admission. The public room, cards and topics are
    /// open, independently of an operator's task membership rules.
    fn admits_tasks(&self, _did: &str) -> bool {
        true
    }
}

pub(super) struct MistTransport {
    room: String,
    inbox: OnceLock<mpsc::Sender<Event>>,
}

static HANDLER: Once = Once::new();
static ROOMS: LazyLock<RwLock<HashMap<String, mpsc::WeakSender<Event>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

impl MistTransport {
    pub fn new(room: String) -> Self {
        Self {
            room,
            inbox: OnceLock::new(),
        }
    }
}

impl Drop for MistTransport {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[async_trait]
impl Transport for MistTransport {
    fn register(&self, inbox: mpsc::Sender<Event>) {
        self.inbox.get_or_init(|| inbox);
        let inbox = self.inbox.get().expect("agentnet transport inbox");
        ROOMS
            .write()
            .expect("agentnet rooms")
            .insert(self.room.clone(), inbox.downgrade());
        HANDLER.call_once(|| {
            crate::net::register_room_handler(|event, room, node, bytes| {
                let Some(inbox) = ROOMS
                    .read()
                    .expect("agentnet rooms")
                    .get(room)
                    .and_then(mpsc::WeakSender::upgrade)
                else {
                    return;
                };
                match event {
                    crate::net::EVENT_RAW if wire::looks_like_agentnet(bytes) => {
                        if let Ok(slot) = inbox.try_reserve() {
                            slot.send(Event::Message {
                                node: node.into(),
                                bytes: bytes.to_vec(),
                            });
                        }
                    }
                    crate::net::EVENT_PEER_CONNECTED => {
                        let _ = inbox.try_send(Event::PeerConnected);
                    }
                    _ => {}
                }
            });
        });
    }

    fn unregister(&self) {
        let Some(inbox) = self.inbox.get() else {
            return;
        };
        let mut rooms = ROOMS.write().expect("agentnet rooms");
        if rooms
            .get(&self.room)
            .and_then(mpsc::WeakSender::upgrade)
            .is_some_and(|current| current.same_channel(inbox))
        {
            rooms.remove(&self.room);
        }
    }

    async fn direct(&self, node: &str, bytes: Vec<u8>) -> Result<()> {
        crate::net::send_direct_wait(&self.room, node, bytes).await
    }

    async fn broadcast(&self, bytes: Vec<u8>) -> Result<()> {
        crate::net::send_broadcast(&self.room, bytes).await
    }

    fn admits_tasks(&self, did: &str) -> bool {
        crate::net::peer_auth::admitted(did)
    }
}
