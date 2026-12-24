//! Authenticated peer sessions.
//!
//! The sender node id of a room message is a claim by the sender. A session
//! replaces it for access decisions: a Noise XX handshake whose transcript both
//! sides sign with their DID key, bound to the room, both node ids and one
//! [`Purpose`]. A message that decrypts comes with an [`AuthenticatedPeer`];
//! everything else is a [`Sender::Unverified`]. See `docs/peer-session.md`.

mod links;
mod peer;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::Notify;
use tracing::debug;

use crate::identity::Identity;
use links::{LinkKey, Links, MAGIC, Outbound};
pub use peer::{AuthenticatedPeer, Sender};

/// What a session is for. Part of the handshake, so one cannot stand in for
/// another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Tunnel connections, proposals, approval notices and stdio.
    Tunnel,
    /// AI requests, their answers and the announcements to one peer.
    Ai,
    /// Escrow requests and replies.
    Escrow,
    /// Capabilities handed to a holder or presented to a provider.
    Capability,
}

impl Purpose {
    pub const ALL: [Self; 4] = [Self::Tunnel, Self::Ai, Self::Escrow, Self::Capability];

    /// The name on the wire.
    pub fn id(self) -> &'static str {
        match self {
            Self::Tunnel => "tunnel",
            Self::Ai => "ai",
            Self::Escrow => "escrow",
            Self::Capability => "capability",
        }
    }
    /// Whether nothing is sent or accepted outside a session. The others also
    /// serve web apps without sessions in open mode, and wait for a peer to
    /// announce sessions before they try a handshake.
    fn required(self) -> bool {
        self == Self::Tunnel
    }
    fn from_id(id: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id().as_bytes() == id)
    }
}

/// How long one handshake attempt may take before the next one.
const ATTEMPT: Duration = Duration::from_secs(3);
const ATTEMPTS: usize = 3;
/// An older peer does not answer. Do not make every message wait for that.
const RETRY_UNKNOWN: Duration = Duration::from_secs(60);
/// The same for a peer that should answer but does not.
const RETRY_KNOWN: Duration = Duration::from_secs(5);
const MAX_UNANSWERED: usize = 1024;

type KnownHandler = Box<dyn Fn(&str, &str) + Send + Sync>;
type Handler = Box<dyn Fn(&AuthenticatedPeer, &[u8]) + Send + Sync>;

struct Service {
    links: Mutex<Links>,
    changed: Notify,
    unanswered: Mutex<HashMap<LinkKey, Instant>>,
}

static SERVICE: OnceLock<Service> = OnceLock::new();
static HANDLERS: LazyLock<RwLock<Vec<(Purpose, Handler)>>> = LazyLock::new(Default::default);

static KNOWN_HANDLERS: LazyLock<RwLock<Vec<(Purpose, KnownHandler)>>> =
    LazyLock::new(Default::default);

impl Service {
    fn links(&self) -> MutexGuard<'_, Links> {
        self.links.lock().expect("peer sessions poisoned")
    }
    fn unanswered(&self) -> MutexGuard<'_, HashMap<LinkKey, Instant>> {
        self.unanswered.lock().expect("peer sessions poisoned")
    }
}

pub(super) fn start(identity: Arc<Identity>) -> Result<()> {
    let _ = SERVICE.set(Service {
        links: Mutex::new(Links::new(identity)),
        changed: Notify::new(),
        unanswered: Mutex::default(),
    });
    Ok(())
}

/// Receives every decrypted message for `purpose`, in order. Runs on mistlib's
/// dispatch thread like [`super::register_room_handler`].
pub fn register_handler(
    purpose: Purpose,
    handler: impl Fn(&AuthenticatedPeer, &[u8]) + Send + Sync + 'static,
) {
    HANDLERS
        .write()
        .expect("peer session handlers poisoned")
        .push((purpose, Box::new(handler)));
}

/// Called with room and node when a peer first turns out to use sessions for
/// `purpose`. Whatever it got from us in plain text before that is lost.
pub fn register_known_handler(
    purpose: Purpose,
    handler: impl Fn(&str, &str) + Send + Sync + 'static,
) {
    KNOWN_HANDLERS
        .write()
        .expect("peer session handlers poisoned")
        .push((purpose, Box::new(handler)));
}

/// Takes a transport event. True for a session frame, which no other handler
/// should see.
pub(super) fn observe(event: u32, room: &str, from: &str, data: &[u8]) -> bool {
    if event == super::EVENT_PEER_CONNECTED {
        if let Some(service) = SERVICE.get() {
            service.links().reconnected(room, from);
            service
                .unanswered()
                .retain(|key, _| key.room != room || key.peer != from);
        }
        return false;
    }
    if event != super::EVENT_RAW || !data.starts_with(&MAGIC) {
        return false;
    }
    let Some(service) = SERVICE.get() else {
        return true;
    };
    let received = service.links().receive(room, from, data, Instant::now());
    for reply in &received.replies {
        if let Err(error) = super::queue_direct(room, from, reply) {
            debug!(%room, node = %from, %error, "peer session: reply not sent");
        }
    }
    if received.changed {
        service.changed.notify_waiters();
    }
    if let Some((purpose, peer, data)) = received.message {
        for (wanted, handler) in HANDLERS
            .read()
            .expect("peer session handlers poisoned")
            .iter()
        {
            if *wanted == purpose {
                handler(&peer, &data);
            }
        }
    }
    true
}

pub(super) fn forget_room(room: &str) {
    if let Some(service) = SERVICE.get() {
        service.links().forget_room(room);
    }
}

/// The purposes a signed DID hello announces.
pub(super) fn announced() -> Vec<&'static str> {
    Purpose::ALL.into_iter().map(Purpose::id).collect()
}

/// `node` announced `purposes` in a hello signed with its DID key.
pub(super) fn note_announced<'a>(room: &str, node: &str, purposes: impl Iterator<Item = &'a str>) {
    let Some(service) = SERVICE.get() else {
        return;
    };
    for purpose in purposes
        .take(16)
        .filter_map(|p| Purpose::from_id(p.as_bytes()))
    {
        if !service.links().remember(node, purpose) {
            continue;
        }
        service
            .unanswered()
            .retain(|key, _| key.peer != node || key.purpose != purpose);
        for (wanted, handler) in KNOWN_HANDLERS
            .read()
            .expect("peer session handlers poisoned")
            .iter()
        {
            if *wanted == purpose {
                handler(room, node);
            }
        }
    }
}

/// The sender of a message that arrived outside a session. `None` means drop
/// it: `purpose` requires sessions, or `node` proved earlier that it uses them,
/// so somebody else sent this, or it is a downgrade.
pub fn plaintext_sender(node: &str, purpose: Purpose) -> Option<Sender> {
    let known = SERVICE
        .get()
        .is_some_and(|service| service.links().is_known(node, purpose));
    (!known && !purpose.required()).then(|| node.into())
}

/// Sends `data` to `node` in a session, setting one up if needed. Without a
/// session, this is an error, unless `purpose` works without one and the node
/// never proved to use them: it gets the plain message and treats it as
/// unverified.
pub async fn send(room: &str, node: &str, purpose: Purpose, data: Vec<u8>) -> Result<()> {
    match seal(room, node, purpose, &data, true).await? {
        Sealed::Queued => Ok(()),
        Sealed::Frames(_) => unreachable!("queued above"),
        Sealed::Plain => super::send_direct(room, node, data).await,
    }
}

/// [`send`] that waits for the transport like [`super::send_direct_wait`].
pub async fn send_wait(room: &str, node: &str, purpose: Purpose, data: Vec<u8>) -> Result<()> {
    match seal(room, node, purpose, &data, false).await? {
        Sealed::Queued => Ok(()),
        Sealed::Frames(frames) => {
            for frame in frames {
                super::send_direct_wait(room, node, frame).await?;
            }
            Ok(())
        }
        Sealed::Plain => super::send_direct_wait(room, node, data).await,
    }
}

/// Sends `data` to the whole room: in plain text for the peers without
/// sessions, and once more in its session to each peer that has them, since
/// those ignore the plain copy.
pub async fn broadcast(room: &str, purpose: Purpose, data: Vec<u8>) -> Result<()> {
    let sent = super::send_broadcast(room, data.clone()).await;
    let Some(service) = SERVICE.get() else {
        return sent;
    };
    for (joined, peers) in super::room_connections().await {
        if joined != room {
            continue;
        }
        for (peer, state) in peers {
            if !state.eq_ignore_ascii_case("connected") || !service.links().is_known(&peer, purpose)
            {
                continue;
            }
            let (room, data) = (room.to_owned(), data.clone());
            tokio::spawn(async move {
                if let Err(error) = send(&room, &peer, purpose, data).await {
                    debug!(%room, node = %peer, %error, "peer session: announcement not sent");
                }
            });
        }
    }
    sent
}

enum Sealed {
    Queued,
    Frames(Vec<Vec<u8>>),
    Plain,
}

async fn seal(
    room: &str,
    node: &str,
    purpose: Purpose,
    data: &[u8],
    queue: bool,
) -> Result<Sealed> {
    let Some(service) = SERVICE.get() else {
        anyhow::ensure!(!purpose.required(), "peer sessions are not running");
        return Ok(Sealed::Plain);
    };
    let key = LinkKey {
        room: room.to_owned(),
        peer: node.to_owned(),
        purpose,
    };
    if let Some(sealed) = try_seal(service, &key, data, queue)? {
        return Ok(sealed);
    }
    let known = || service.links().is_known(node, purpose);
    let waited = service
        .unanswered()
        .get(&key)
        .is_some_and(|at| at.elapsed() < if known() { RETRY_KNOWN } else { RETRY_UNKNOWN });
    if !waited && (known() || purpose.required()) {
        for _ in 0..ATTEMPTS {
            if establish(service, &key).await?
                && let Some(sealed) = try_seal(service, &key, data, queue)?
            {
                return Ok(sealed);
            }
            // Unknown peers get one attempt: they may be too old to answer.
            if !known() {
                break;
            }
        }
        let mut unanswered = service.unanswered();
        unanswered.retain(|_, at| at.elapsed() < RETRY_UNKNOWN);
        if unanswered.len() < MAX_UNANSWERED {
            unanswered.insert(key, Instant::now());
        }
    }
    anyhow::ensure!(
        !known() && !purpose.required(),
        "no authenticated session with {node}; it may not be reachable or need a newer mistl"
    );
    Ok(Sealed::Plain)
}

/// `None` without a usable session.
fn try_seal(service: &Service, key: &LinkKey, data: &[u8], queue: bool) -> Result<Option<Sealed>> {
    let now = Instant::now();
    let mut links = service.links();
    let Outbound::Frames(frames) = links.seal(key, data, now)? else {
        return Ok(None);
    };
    if links.needs_rekey(key, now)
        && let Ok(Some(init)) = links.initiate(key, now)
    {
        let _ = super::queue_direct(&key.room, &key.peer, &init);
    }
    if !queue {
        return Ok(Some(Sealed::Frames(frames)));
    }
    // Queued under the lock, so that parallel senders keep the order.
    for frame in &frames {
        super::queue_direct(&key.room, &key.peer, frame)?;
    }
    Ok(Some(Sealed::Queued))
}

/// Runs or joins one handshake attempt. False if it did not finish in time.
async fn establish(service: &Service, key: &LinkKey) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + ATTEMPT;
    let mut changed = std::pin::pin!(service.changed.notified());
    changed.as_mut().enable();
    let init = service.links().initiate(key, Instant::now())?;
    if let Some(init) = init {
        super::queue_direct(&key.room, &key.peer, &init)?;
    }
    loop {
        if service.links().has_session(key, Instant::now()) {
            return Ok(true);
        }
        if tokio::time::timeout_at(deadline, changed.as_mut())
            .await
            .is_err()
        {
            service.links().abandon(key);
            return Ok(false);
        }
        changed.set(service.changed.notified());
        changed.as_mut().enable();
    }
}
