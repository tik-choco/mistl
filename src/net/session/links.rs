//! Session state, without a clock, a lock or a transport of its own.
//!
//! Everything arriving here is attributed to a node id that the sender states
//! itself. Until a handshake completes, such a message may use up limits and
//! abort the one handshake whose random id it names, nothing more. It never
//! ends an established session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rand::{RngCore, rngs::OsRng};

use super::Purpose;
use super::peer::AuthenticatedPeer;
use crate::identity::Identity;
use crate::net::noise::{self, Binding, DatagramCipher, Handshake, Role};

/// No JSON message starts with a zero byte, so older nodes ignore these frames.
pub const MAGIC: [u8; 4] = [0, b'm', b's', 1];
const INIT: u8 = 1;
const RESPONSE: u8 = 2;
const FINISH: u8 = 3;
const ACCEPT: u8 = 4;
const DATA: u8 = 5;
pub(super) const RESET: u8 = 6;

const HEADER: usize = MAGIC.len() + 1 + 16;
const MAX_HANDSHAKE_FRAME: usize = 2048;
/// Noise message sizes of XX with empty payloads.
const FINISH_NOISE: usize = 64;

const WHOLE: u8 = 0;
const PART: u8 = 1;
const PART_HEADER: usize = 9;
/// Plaintext per frame. Larger messages are split.
const MAX_CHUNK: usize = 32 * 1024;
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const MAX_PARTIAL_MESSAGES: usize = 4;

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// After this, the next message also starts a new handshake.
const REKEY_AFTER: Duration = Duration::from_secs(30 * 60);
const REKEY_MESSAGES: u64 = 1 << 30;
/// Sessions this old neither send nor receive.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Both sides started at once if their sessions are this close together.
const SIMULTANEOUS: Duration = Duration::from_secs(10);

const MAX_SESSIONS_PER_LINK: usize = 4;
const MAX_RESPONSES_PER_LINK: usize = 4;
const MAX_RESPONSES_PER_ROOM: usize = 64;
const MAX_RESPONSES: usize = 256;
const MAX_LINKS_PER_ROOM: usize = 256;
const MAX_LINKS: usize = 1024;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_INITS_PER_LINK: u32 = 30;
const MAX_INITS: u32 = 1200;
const RESET_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RESET_ENTRIES: usize = 1024;
const MAX_KNOWN: usize = 4096;

/// Nothing here waits for this handshake frame.
const NO_HANDSHAKE: &str = "no such handshake";

pub enum PeerSession {}

impl noise::Domain for PeerSession {
    const PROLOGUE: &'static [u8] = b"mistl/peer-session\x00\x01";
    const BINDING: &'static str = "mistl/peer-session/v1/binding";
}

pub type Sid = [u8; 16];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LinkKey {
    pub room: String,
    pub peer: String,
    pub purpose: Purpose,
}

/// What a received frame leads to.
#[derive(Default)]
pub struct Received {
    /// Frames for the same peer, to be sent in this order.
    pub replies: Vec<Vec<u8>>,
    pub message: Option<(Purpose, AuthenticatedPeer, Vec<u8>)>,
    pub established: Option<(Purpose, AuthenticatedPeer)>,
    /// Waiting senders should look again.
    pub changed: bool,
}

pub enum Outbound {
    Frames(Vec<Vec<u8>>),
    /// No usable session; [`Links::initiate`] first.
    NoSession,
}

struct Initiating {
    sid: Sid,
    started: Instant,
    state: InitiatorState,
}

enum InitiatorState {
    AwaitResponse(Handshake<PeerSession>),
    AwaitAccept(Binding<PeerSession>),
}

struct Responding {
    sid: Sid,
    started: Instant,
    handshake: Handshake<PeerSession>,
}

struct Session {
    sid: Sid,
    peer: AuthenticatedPeer,
    cipher: DatagramCipher,
    established: Instant,
    #[cfg(test)]
    hash: [u8; 32],
    initiated: bool,
    /// False once the peer may have lost it. It still receives.
    sends: bool,
    next_part: u32,
    parts: Vec<Partial>,
}

struct Partial {
    id: u32,
    chunks: Vec<Option<Vec<u8>>>,
    bytes: usize,
}

/// A fixed-window counter.
#[derive(Default)]
struct Rate {
    since: Option<Instant>,
    count: u32,
}

impl Rate {
    fn allow(&mut self, now: Instant, max: u32) -> bool {
        if self
            .since
            .is_none_or(|at| now.saturating_duration_since(at) >= RATE_WINDOW)
        {
            *self = Self {
                since: Some(now),
                count: 0,
            };
        }
        self.count += 1;
        self.count <= max
    }
}

#[derive(Default)]
struct Link {
    initiating: Option<Initiating>,
    responding: Vec<Responding>,
    sessions: Vec<Session>,
    inits: Rate,
}

pub struct Links {
    identity: Arc<Identity>,
    node: String,
    private: zeroize::Zeroizing<[u8; 32]>,
    #[cfg(test)]
    ephemeral: Option<[u8; 32]>,
    links: HashMap<LinkKey, Link>,
    inits: Rate,
    resets: HashMap<(String, String), Instant>,
    /// Peers that proved with their DID key that they use sessions.
    known: HashSet<(String, Purpose)>,
    known_order: VecDeque<(String, Purpose)>,
}

fn frame(kind: u8, sid: &Sid, body: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + body.iter().map(|part| part.len()).sum::<usize>());
    out.extend_from_slice(&MAGIC);
    out.push(kind);
    out.extend_from_slice(sid);
    for part in body {
        out.extend_from_slice(part);
    }
    out
}

fn parse(data: &[u8]) -> Option<(u8, Sid, &[u8])> {
    let rest = data.strip_prefix(&MAGIC)?;
    let (kind, rest) = rest.split_first()?;
    let (sid, body) = rest.split_first_chunk::<16>()?;
    Some((*kind, *sid, body))
}

/// Room, both nodes, purpose and session id: a frame relayed to any other
/// place fails the handshake.
pub fn prologue(
    room: &str,
    initiator: &str,
    responder: &str,
    purpose: Purpose,
    sid: &Sid,
) -> Result<Vec<u8>> {
    ensure!(
        initiator != responder,
        "invalid prologue field: both nodes are the same"
    );
    noise::prologue::<PeerSession>(&[room, initiator, responder, purpose.id(), &hex::encode(sid)])
}

fn live(started: Instant, now: Instant, max: Duration) -> bool {
    now.saturating_duration_since(started) < max
}

impl Links {
    pub fn new(identity: Arc<Identity>) -> Self {
        // Only the DID identifies a peer, so this key need not outlive us.
        let mut private = zeroize::Zeroizing::new([0; 32]);
        OsRng.fill_bytes(private.as_mut());
        Self {
            node: identity.node_id(),
            identity,
            private,
            #[cfg(test)]
            ephemeral: None,
            links: HashMap::new(),
            inits: Rate::default(),
            resets: HashMap::new(),
            known: HashSet::new(),
            known_order: VecDeque::new(),
        }
    }

    /// Someone who states a node id that its key does not have.
    #[cfg(test)]
    pub fn claiming(identity: Arc<Identity>, node: &str) -> Self {
        Self {
            node: node.to_owned(),
            ..Self::new(identity)
        }
    }

    /// DID and handshake hash of the session established last.
    #[cfg(test)]
    pub fn newest_session(&self, room: &str, peer: &str) -> Option<(String, [u8; 32])> {
        self.links
            .iter()
            .filter(|(key, _)| key.room == room && key.peer == peer)
            .flat_map(|(_, link)| &link.sessions)
            .max_by_key(|session| session.established)
            .map(|session| (session.peer.did().to_owned(), session.hash))
    }

    /// Fixed Noise keys, to compare whole frames with test vectors.
    #[cfg(test)]
    pub fn with_noise_keys(
        identity: Arc<Identity>,
        node: &str,
        private: [u8; 32],
        ephemeral: [u8; 32],
    ) -> Self {
        Self {
            node: node.to_owned(),
            private: zeroize::Zeroizing::new(private),
            ephemeral: Some(ephemeral),
            ..Self::new(identity)
        }
    }

    fn handshake(&self, role: Role, prologue: &[u8]) -> Result<Handshake<PeerSession>> {
        #[cfg(test)]
        if let Some(ephemeral) = &self.ephemeral {
            return Handshake::mutual_with_ephemeral(role, prologue, &self.private, ephemeral);
        }
        Handshake::mutual(role, prologue, &self.private)
    }

    #[cfg(test)]
    pub fn pending_responses(&self) -> usize {
        self.links.values().map(|link| link.responding.len()).sum()
    }

    /// `node` proved that it uses sessions for `purpose`. From now on its
    /// plaintext is somebody else's, or a downgrade.
    /// True when this is new.
    pub fn remember(&mut self, node: &str, purpose: Purpose) -> bool {
        let entry = (node.to_owned(), purpose);
        if !self.known.insert(entry.clone()) {
            return false;
        }
        self.known_order.push_back(entry);
        if self.known_order.len() > MAX_KNOWN
            && let Some(old) = self.known_order.pop_front()
        {
            self.known.remove(&old);
        }
        true
    }

    /// A live session counts too, however many others pushed the entry out.
    pub fn is_known(&self, node: &str, purpose: Purpose) -> bool {
        self.known.contains(&(node.to_owned(), purpose))
            || self.links.iter().any(|(key, link)| {
                key.peer == node && key.purpose == purpose && !link.sessions.is_empty()
            })
    }

    pub fn forget_room(&mut self, room: &str) {
        self.links.retain(|key, _| key.room != room);
    }

    /// The transport to `peer` was set up again, maybe because it restarted
    /// and lost its keys. Sending needs a new handshake.
    pub fn reconnected(&mut self, room: &str, peer: &str) {
        for (key, link) in &mut self.links {
            if key.room == room && key.peer == peer {
                for session in &mut link.sessions {
                    session.sends = false;
                }
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        self.links.retain(|_, link| {
            link.sessions
                .retain(|session| live(session.established, now, MAX_AGE));
            link.responding
                .retain(|pending| live(pending.started, now, HANDSHAKE_TIMEOUT));
            if link
                .initiating
                .as_ref()
                .is_some_and(|pending| !live(pending.started, now, HANDSHAKE_TIMEOUT))
            {
                link.initiating = None;
            }
            !link.sessions.is_empty()
                || !link.responding.is_empty()
                || link.initiating.is_some()
                || link
                    .inits
                    .since
                    .is_some_and(|at| live(at, now, RATE_WINDOW))
        });
    }

    /// Makes room for `key`, at the cost of links without a session only.
    fn admit(&mut self, key: &LinkKey) -> bool {
        if self.links.contains_key(key) {
            return true;
        }
        let in_room = self.links.keys().filter(|k| k.room == key.room).count();
        let room_full = in_room >= MAX_LINKS_PER_ROOM;
        if !room_full && self.links.len() < MAX_LINKS {
            return true;
        }
        let idle = self.links.iter().find_map(|(k, link)| {
            (link.sessions.is_empty()
                && link.initiating.is_none()
                && (!room_full || k.room == key.room))
                .then(|| k.clone())
        });
        idle.is_some_and(|k| self.links.remove(&k).is_some())
    }

    /// Starts a handshake, or returns `None` while one is running.
    pub fn initiate(&mut self, key: &LinkKey, now: Instant) -> Result<Option<Vec<u8>>> {
        let mut sid = [0; 16];
        OsRng.fill_bytes(&mut sid);
        self.initiate_with(key, sid, now)
    }

    pub(super) fn initiate_with(
        &mut self,
        key: &LinkKey,
        sid: Sid,
        now: Instant,
    ) -> Result<Option<Vec<u8>>> {
        self.prune(now);
        ensure!(key.peer != self.node, "no session with ourselves");
        ensure!(self.admit(key), "too many peer sessions");
        let prologue = prologue(&key.room, &self.node, &key.peer, key.purpose, &sid)?;
        let mut handshake = self.handshake(Role::Initiator, &prologue)?;
        let link = self.links.entry(key.clone()).or_default();
        if link.initiating.is_some() {
            return Ok(None);
        }
        let message = handshake.write()?;
        link.initiating = Some(Initiating {
            sid,
            started: now,
            state: InitiatorState::AwaitResponse(handshake),
        });
        let purpose = key.purpose.id().as_bytes();
        Ok(Some(frame(
            INIT,
            &sid,
            &[&[purpose.len() as u8], purpose, &message],
        )))
    }

    /// Gives up the running handshake so that [`Self::initiate`] can retry.
    pub fn abandon(&mut self, key: &LinkKey) {
        if let Some(link) = self.links.get_mut(key) {
            link.initiating = None;
        }
    }

    pub fn has_session(&self, key: &LinkKey, now: Instant) -> bool {
        self.links
            .get(key)
            .is_some_and(|link| preferred(&link.sessions, &self.node, now).is_some())
    }

    pub fn sending_peer(&self, key: &LinkKey, now: Instant) -> Option<AuthenticatedPeer> {
        let link = self.links.get(key)?;
        let index = preferred(&link.sessions, &self.node, now)?;
        Some(link.sessions[index].peer.clone())
    }

    pub fn needs_rekey(&self, key: &LinkKey, now: Instant) -> bool {
        self.links.get(key).is_some_and(|link| {
            link.initiating.is_none()
                && preferred(&link.sessions, &self.node, now).is_some_and(|i| {
                    let session = &link.sessions[i];
                    !live(session.established, now, REKEY_AFTER)
                        || session.cipher.sent() >= REKEY_MESSAGES
                })
        })
    }

    pub fn seal(&mut self, key: &LinkKey, data: &[u8], now: Instant) -> Result<Outbound> {
        ensure!(data.len() <= MAX_MESSAGE, "message too large for a session");
        let node = &self.node;
        let Some(session) = self
            .links
            .get_mut(key)
            .and_then(|link| preferred(&link.sessions, node, now).map(|i| &mut link.sessions[i]))
        else {
            return Ok(Outbound::NoSession);
        };
        let plain: Vec<Vec<u8>> = if data.len() <= MAX_CHUNK {
            vec![[&[WHOLE], data].concat()]
        } else {
            let id = session.next_part;
            session.next_part = id.wrapping_add(1);
            let count = data.len().div_ceil(MAX_CHUNK) as u16;
            data.chunks(MAX_CHUNK)
                .zip(0u16..)
                .map(|(chunk, index)| {
                    [
                        &[PART][..],
                        &id.to_be_bytes(),
                        &index.to_be_bytes(),
                        &count.to_be_bytes(),
                        chunk,
                    ]
                    .concat()
                })
                .collect()
        };
        let mut frames = Vec::with_capacity(plain.len());
        for plain in plain {
            let (nonce, sealed) = session.cipher.seal(&plain)?;
            frames.push(frame(DATA, &session.sid, &[&nonce.to_be_bytes(), &sealed]));
        }
        Ok(Outbound::Frames(frames))
    }

    /// Handles one frame that claims to come from `from`.
    pub fn receive(&mut self, room: &str, from: &str, data: &[u8], now: Instant) -> Received {
        self.try_receive(room, from, data, now)
            .unwrap_or_else(|error| {
                tracing::debug!(%room, node = %from, %error, "peer session: frame refused");
                Received::default()
            })
    }

    /// [`Self::receive`] with the reason for refusing a frame, which the sender
    /// never learns.
    pub(super) fn try_receive(
        &mut self,
        room: &str,
        from: &str,
        data: &[u8],
        now: Instant,
    ) -> Result<Received> {
        let (kind, sid, body) = parse(data).context("invalid frame")?;
        ensure!(from != self.node, "own frame");
        match kind {
            INIT => self.on_init(room, from, sid, body, now),
            RESPONSE => self.on_response(room, from, sid, body, now),
            FINISH => self.on_finish(room, from, sid, body, now),
            ACCEPT => self.on_accept(room, from, sid, body, now),
            DATA => self.on_data(room, from, sid, body, now),
            RESET => {
                self.on_reset(room, from, sid);
                Ok(Received::default())
            }
            _ => anyhow::bail!("invalid frame"),
        }
    }

    fn on_init(
        &mut self,
        room: &str,
        from: &str,
        sid: Sid,
        body: &[u8],
        now: Instant,
    ) -> Result<Received> {
        ensure!(body.len() <= MAX_HANDSHAKE_FRAME, "handshake frame limit");
        let (len, rest) = body.split_first().context("empty handshake")?;
        let (purpose, message) = rest
            .split_at_checked(*len as usize)
            .context("truncated handshake")?;
        let purpose = Purpose::from_id(purpose).context("unknown purpose")?;
        self.prune(now);
        ensure!(self.inits.allow(now, MAX_INITS), "handshake rate limit");
        let key = LinkKey {
            room: room.to_owned(),
            peer: from.to_owned(),
            purpose,
        };
        ensure!(self.admit(&key), "too many peer sessions");
        let link = self.links.entry(key.clone()).or_default();
        ensure!(
            link.inits.allow(now, MAX_INITS_PER_LINK),
            "handshake rate limit for this peer"
        );
        ensure!(
            link.responding.iter().all(|pending| pending.sid != sid)
                && link.sessions.iter().all(|session| session.sid != sid),
            "repeated session id"
        );
        let prologue = prologue(room, from, &self.node, purpose, &sid)?;
        let mut handshake = self.handshake(Role::Responder, &prologue)?;
        handshake.read(message)?;
        let reply = handshake.write()?;
        let link = self.links.get_mut(&key).context("link disappeared")?;
        // Oldest first: whoever fills the table delays others, but cannot
        // lock them out for longer than it keeps sending.
        while link.responding.len() >= MAX_RESPONSES_PER_LINK {
            link.responding.remove(0);
        }
        self.evict_responses(room);
        self.links
            .get_mut(&key)
            .context("link disappeared")?
            .responding
            .push(Responding {
                sid,
                started: now,
                handshake,
            });
        Ok(Received {
            replies: vec![frame(RESPONSE, &sid, &[&reply])],
            ..Received::default()
        })
    }

    fn evict_responses(&mut self, room: &str) {
        for (scope, max) in [(Some(room), MAX_RESPONSES_PER_ROOM), (None, MAX_RESPONSES)] {
            let links = || {
                self.links
                    .iter()
                    .filter(|(key, _)| scope.is_none_or(|room| key.room == room))
            };
            if links()
                .map(|(_, link)| link.responding.len())
                .sum::<usize>()
                < max
            {
                continue;
            }
            let oldest = links()
                .filter_map(|(key, link)| Some((link.responding.first()?.started, key.clone())))
                .min_by_key(|(started, _)| *started);
            if let Some((_, key)) = oldest
                && let Some(link) = self.links.get_mut(&key)
            {
                link.responding.remove(0);
            }
        }
    }

    /// The link whose initiated handshake has this id.
    fn initiated(&mut self, room: &str, from: &str, sid: Sid) -> Result<(Purpose, &mut Link)> {
        Purpose::ALL
            .into_iter()
            .find(|purpose| {
                self.link(room, from, *purpose)
                    .and_then(|link| link.initiating.as_ref())
                    .is_some_and(|pending| pending.sid == sid)
            })
            .and_then(|purpose| {
                let key = LinkKey {
                    room: room.to_owned(),
                    peer: from.to_owned(),
                    purpose,
                };
                Some((purpose, self.links.get_mut(&key)?))
            })
            .context(NO_HANDSHAKE)
    }

    fn link(&self, room: &str, from: &str, purpose: Purpose) -> Option<&Link> {
        self.links.get(&LinkKey {
            room: room.to_owned(),
            peer: from.to_owned(),
            purpose,
        })
    }

    fn on_response(
        &mut self,
        room: &str,
        from: &str,
        sid: Sid,
        body: &[u8],
        now: Instant,
    ) -> Result<Received> {
        let identity = self.identity.clone();
        let (_, link) = self.initiated(room, from, sid)?;
        // A repeated response must not disturb the next step.
        let (started, mut handshake) = match link.initiating.take() {
            Some(Initiating {
                started,
                state: InitiatorState::AwaitResponse(handshake),
                ..
            }) => (started, handshake),
            other => {
                link.initiating = other;
                anyhow::bail!(NO_HANDSHAKE);
            }
        };
        ensure!(live(started, now, HANDSHAKE_TIMEOUT), "handshake timed out");
        handshake.read(body)?;
        let message = handshake.write()?;
        let mut binding = handshake.finish()?;
        let proof = binding.local(identity.did(), |bytes| identity.sign(bytes))?;
        link.initiating = Some(Initiating {
            sid,
            started,
            state: InitiatorState::AwaitAccept(binding),
        });
        Ok(Received {
            replies: vec![frame(FINISH, &sid, &[&message, &proof])],
            ..Received::default()
        })
    }

    fn on_finish(
        &mut self,
        room: &str,
        from: &str,
        sid: Sid,
        body: &[u8],
        now: Instant,
    ) -> Result<Received> {
        ensure!(body.len() <= MAX_HANDSHAKE_FRAME, "handshake frame limit");
        let (message, proof) = body
            .split_at_checked(FINISH_NOISE)
            .context("truncated handshake")?;
        let identity = self.identity.clone();
        let (purpose, pending) = Purpose::ALL
            .into_iter()
            .find_map(|purpose| {
                let link = self.links.get_mut(&LinkKey {
                    room: room.to_owned(),
                    peer: from.to_owned(),
                    purpose,
                })?;
                let index = link.responding.iter().position(|p| p.sid == sid)?;
                Some((purpose, link.responding.remove(index)))
            })
            .context(NO_HANDSHAKE)?;
        ensure!(
            live(pending.started, now, HANDSHAKE_TIMEOUT),
            "handshake timed out"
        );
        let mut handshake = pending.handshake;
        handshake.read(message)?;
        let mut binding = handshake.finish()?;
        binding.accept(proof, None)?;
        let reply = binding.local(identity.did(), |bytes| identity.sign(bytes))?;
        let peer = self.establish(room, from, purpose, sid, binding, false, now)?;
        Ok(Received {
            replies: vec![frame(ACCEPT, &sid, &[&reply])],
            established: Some((purpose, peer)),
            changed: true,
            ..Received::default()
        })
    }

    fn on_accept(
        &mut self,
        room: &str,
        from: &str,
        sid: Sid,
        body: &[u8],
        now: Instant,
    ) -> Result<Received> {
        let (purpose, link) = self.initiated(room, from, sid)?;
        let (started, mut binding) = match link.initiating.take() {
            Some(Initiating {
                started,
                state: InitiatorState::AwaitAccept(binding),
                ..
            }) => (started, binding),
            other => {
                link.initiating = other;
                anyhow::bail!(NO_HANDSHAKE);
            }
        };
        ensure!(live(started, now, HANDSHAKE_TIMEOUT), "handshake timed out");
        binding.accept(body, None)?;
        let peer = self.establish(room, from, purpose, sid, binding, true, now)?;
        Ok(Received {
            established: Some((purpose, peer)),
            changed: true,
            ..Received::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn establish(
        &mut self,
        room: &str,
        from: &str,
        purpose: Purpose,
        sid: Sid,
        binding: Binding<PeerSession>,
        initiated: bool,
        now: Instant,
    ) -> Result<AuthenticatedPeer> {
        #[cfg(test)]
        let hash = binding.hash();
        let (cipher, did, _) = binding.finish()?;
        let peer = AuthenticatedPeer::new(room, from, &did)
            .context("the peer's DID does not belong to its node id")?;
        let link = self
            .links
            .entry(LinkKey {
                room: room.to_owned(),
                peer: from.to_owned(),
                purpose,
            })
            .or_default();
        while link.sessions.len() >= MAX_SESSIONS_PER_LINK {
            link.sessions.remove(0);
        }
        link.sessions.push(Session {
            sid,
            peer: peer.clone(),
            cipher: cipher.into_datagram()?,
            established: now,
            #[cfg(test)]
            hash,
            initiated,
            sends: true,
            next_part: 0,
            parts: Vec::new(),
        });
        self.remember(from, purpose);
        Ok(peer)
    }

    fn on_data(
        &mut self,
        room: &str,
        from: &str,
        sid: Sid,
        body: &[u8],
        now: Instant,
    ) -> Result<Received> {
        let (nonce, sealed) = body.split_first_chunk::<8>().context("truncated message")?;
        let found = Purpose::ALL.into_iter().find_map(|purpose| {
            let link = self.links.get(&LinkKey {
                room: room.to_owned(),
                peer: from.to_owned(),
                purpose,
            })?;
            let index = link
                .sessions
                .iter()
                .position(|s| s.sid == sid && live(s.established, now, MAX_AGE))?;
            Some((purpose, index))
        });
        let Some((purpose, index)) = found else {
            // The sender still uses a session that we lost, e.g. in a restart.
            return Ok(Received {
                replies: self
                    .allow_reset(room, from, now)
                    .then(|| frame(RESET, &sid, &[]))
                    .into_iter()
                    .collect(),
                ..Received::default()
            });
        };
        let session = &mut self
            .links
            .get_mut(&LinkKey {
                room: room.to_owned(),
                peer: from.to_owned(),
                purpose,
            })
            .context("link disappeared")?
            .sessions[index];
        let plain = session.cipher.open(u64::from_be_bytes(*nonce), sealed)?;
        let message = session.assemble(plain)?;
        Ok(Received {
            message: message.map(|data| (purpose, session.peer.clone(), data)),
            ..Received::default()
        })
    }

    fn allow_reset(&mut self, room: &str, from: &str, now: Instant) -> bool {
        self.resets.retain(|_, at| live(*at, now, RESET_INTERVAL));
        if self.resets.len() >= MAX_RESET_ENTRIES {
            return false;
        }
        match self.resets.entry((room.to_owned(), from.to_owned())) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(now);
                true
            }
        }
    }

    /// Not authenticated, so it only makes the next send start a handshake.
    fn on_reset(&mut self, room: &str, from: &str, sid: Sid) {
        for (key, link) in &mut self.links {
            if key.room == room && key.peer == from {
                for session in &mut link.sessions {
                    session.sends &= session.sid != sid;
                }
            }
        }
    }
}

/// What decides whether a session is used for sending.
pub(super) struct Candidate {
    pub initiated: bool,
    pub established: Instant,
    pub sends: bool,
}

fn preferred(sessions: &[Session], node: &str, now: Instant) -> Option<usize> {
    let peer = sessions.first()?.peer.node();
    let candidates: Vec<_> = sessions
        .iter()
        .map(|s| Candidate {
            initiated: s.initiated,
            established: s.established,
            sends: s.sends,
        })
        .collect();
    choose(&candidates, node, peer, now)
}

/// The session both sides send on: the newest, or, when both sides started at
/// once, the one initiated by the smaller node id.
pub(super) fn choose(
    sessions: &[Candidate],
    node: &str,
    peer: &str,
    now: Instant,
) -> Option<usize> {
    let usable = |s: &Candidate| s.sends && live(s.established, now, MAX_AGE);
    let newest = sessions.iter().rposition(usable)?;
    let by_smaller = |s: &Candidate| s.initiated == (node < peer);
    if by_smaller(&sessions[newest]) {
        return Some(newest);
    }
    let rival = sessions.iter().rposition(|s| {
        usable(s)
            && by_smaller(s)
            && live(s.established, sessions[newest].established, SIMULTANEOUS)
    });
    Some(rival.unwrap_or(newest))
}

impl Session {
    /// Undoes the split in [`Links::seal`]. Only the authenticated peer gets
    /// here, and what it can make us keep is bounded.
    fn assemble(&mut self, mut plain: Vec<u8>) -> Result<Option<Vec<u8>>> {
        match plain.first() {
            Some(&WHOLE) => {
                plain.remove(0);
                return Ok(Some(plain));
            }
            Some(&PART) => {}
            _ => anyhow::bail!("unknown message form"),
        }
        let (header, chunk) = plain
            .split_first_chunk::<PART_HEADER>()
            .context("truncated part")?;
        let id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let index = u16::from_be_bytes([header[5], header[6]]) as usize;
        let count = u16::from_be_bytes([header[7], header[8]]) as usize;
        ensure!(
            index < count && count <= MAX_MESSAGE.div_ceil(MAX_CHUNK) && chunk.len() <= MAX_CHUNK,
            "invalid part"
        );
        let at = match self.parts.iter().position(|part| part.id == id) {
            Some(at) => at,
            None => {
                if self.parts.len() >= MAX_PARTIAL_MESSAGES {
                    self.parts.remove(0);
                }
                self.parts.push(Partial {
                    id,
                    chunks: vec![None; count],
                    bytes: 0,
                });
                self.parts.len() - 1
            }
        };
        let partial = &mut self.parts[at];
        ensure!(
            partial.chunks.len() == count && partial.chunks[index].is_none(),
            "inconsistent part"
        );
        partial.bytes += chunk.len();
        partial.chunks[index] = Some(chunk.to_vec());
        if partial.chunks.iter().any(Option::is_none) {
            return Ok(None);
        }
        let partial = self.parts.remove(at);
        let mut out = Vec::with_capacity(partial.bytes);
        for chunk in partial.chunks.into_iter().flatten() {
            out.extend_from_slice(&chunk);
        }
        Ok(Some(out))
    }
}
