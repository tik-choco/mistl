//! Shared p2p transport over mistlib's process-wide engine singleton.
//!
//! mistlib has exactly one engine, one raw-message handler slot, and one
//! media-track handler slot per process -- but, as of the current mistlib,
//! *many* simultaneously-joined rooms (`join_room` is additive: each call
//! opens a new session alongside any others already joined). This module
//! reflects that split: it initializes the engine, registers the single
//! `register_raw_handler` callback, and wires up media-track delivery
//! exactly once per process, while refcounting the rooms joined so far and
//! only actually joining/leaving mistlib's engine when a room's count
//! crosses 0. That lets independent daemon services (ai, chat_relay, stream
//! relay) each live in their own room concurrently, or share one, without
//! one service's [`leave_room`] call kicking another out of a room they
//! both happen to use.
//!
//! Each hold is attributed to a feature. Features can hold the same room,
//! and a feature can hold it multiple times; each release affects only that
//! feature's count.
//!
//! Modules coexist on the wire by shape: each handler parses inbound bytes
//! against its own schema and silently ignores what it can't parse
//! (tc-chat wires are JSON tagged by `type`; the ai protocol is JSON
//! with `v: 1` + `type`; mistl web uses `"mweb": 1` + `op`). This is unchanged by multi-room support, since
//! the raw handler fan-out is still global across every joined room.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};
use tracing::warn;

use crate::config::{Config, NostrConfig, valid_signaling_relay};
use crate::daemon::AppState;

pub mod noise;
pub mod peer_auth;
pub mod peer_profile;
mod rejoin;
mod relays;
pub mod session;

pub use relays::RelayLogLayer;

/// Default rendezvous room used when `[ai] room_id` is unset. Kept at its
/// historical value for wire compatibility with existing deployments.
pub const DEFAULT_ROOM: &str = "mistl-mailbox-v1";

/// Cap on any single mistlib network operation (connection lookup, send)
/// so no daemon command can hang indefinitely on an unreachable signaling
/// relay or peer.
pub const NET_TIMEOUT: Duration = Duration::from_secs(5);

/// Event-type constants re-exported for handler implementations.
pub const EVENT_RAW: u32 = mistlib::EVENT_RAW;
pub const EVENT_PEER_CONNECTED: u32 = mistlib::EVENT_PEER_CONNECTED;
pub const EVENT_PEER_DISCONNECTED: u32 = mistlib::EVENT_PEER_DISCONNECTED;

/// Nostr signaling discovery namespace, together with [`MIST_INVITE_CODE`].
/// mistlib ships a built-in default (`"nostr-sig-test-local-salt"` /
/// `"dev-invite-001"`) that its signaling spec reserves for local-relay
/// development; two peers only ever find each other when both values match,
/// so leaving the default in place on the public relays puts this daemon in
/// the same namespace as every other deployment that also never set it.
/// This pair matches every other tik-choco app -- see
/// `protocol/docs/data-contracts/reference/mistSignaling.ts`, the canonical
/// source for this family's value; keep the two in sync or cross-app rooms
/// (ai, chat_relay, stream relay, storage, the DID pairing room) silently split
/// into per-app islands where each side just sees an empty room. Not a
/// secret: it ships in public JS bundles for the browser apps already.
pub const MIST_INVITE_SALT: &str = "tik-choco-v1";
/// See [`MIST_INVITE_SALT`].
pub const MIST_INVITE_CODE: &str = "tik-choco-public-v1";

/// A per-module event handler: `(event_type, from_node_id, payload)`.
///
/// Invoked synchronously on mistlib's dispatch thread (no tokio runtime),
/// so implementations must be cheap and spawn async work onto a captured
/// runtime handle themselves.
pub type EventHandler = Box<dyn Fn(u32, &str, &[u8]) + Send + Sync>;

/// The process-wide engine: identity resolved, mistlib initialized, raw
/// handler and media-track handler registered. Exactly one of these ever
/// exists; rooms are joined and tracked independently (see [`ROOMS`]).
struct Engine {
    node_id: String,
}

/// A joined room, returned by [`ensure_started`] so callers can address
/// sends to the room they asked for.
pub struct Transport {
    /// Our node id on the mist network (16 hex chars of sha256(did)).
    pub node_id: String,
    /// The room this call joined (or already-joined room it resolved to).
    pub room: String,
}

/// The feature holding a reference to a joined room.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RoomUse {
    Vm,
    Ai,
    ChatRelay,
    Storage,
    Escrow,
    Nostr,
    Tunnel,
    Stream,
    Bot,
    Pairing,
    Mcp,
    Web,
    AgentNet,
    PeerRelay,
}

impl RoomUse {
    pub fn id(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Ai => "ai",
            Self::ChatRelay => "chat_relay",
            Self::Storage => "storage",
            Self::Escrow => "escrow",
            Self::Nostr => "nostr",
            Self::Tunnel => "tunnel",
            Self::Stream => "stream",
            Self::Bot => "bot",
            Self::Pairing => "pairing",
            Self::Mcp => "mcp",
            Self::Web => "web",
            Self::AgentNet => "agentnet",
            Self::PeerRelay => "peer_relay",
        }
    }
}

/// Counts are always positive; an empty map means the room has no holders.
#[derive(Debug, Default, PartialEq, Eq)]
struct RoomHolds {
    counts: HashMap<RoomUse, usize>,
}

impl RoomHolds {
    fn acquire(&mut self, use_: RoomUse) {
        *self.counts.entry(use_).or_default() += 1;
    }

    fn is_last(&self, use_: RoomUse) -> bool {
        self.counts.len() == 1 && self.counts.get(&use_) == Some(&1)
    }

    fn release(&mut self, use_: RoomUse) {
        if let Some(count) = self.counts.get_mut(&use_) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&use_);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    fn feature_ids(&self) -> Vec<&'static str> {
        let mut features: Vec<_> = self.counts.keys().map(|use_| use_.id()).collect();
        features.sort_unstable();
        features
    }
}

static ENGINE: OnceCell<Arc<Engine>> = OnceCell::const_new();
/// Rooms joined so far this process, refcounted by feature and caller (so
/// [`leave_room`] only actually leaves once the last holder releases it).
/// Guarded by an async mutex (rather than
/// `std::sync::RwLock`) because the check-then-join/leave-then-update
/// sequences in [`ensure_started`]/[`leave_room`] span an `.await`.
static ROOMS: LazyLock<Mutex<HashMap<String, RoomHolds>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// What mistlib last reported about a room in [`ROOMS`]. Holding a room only
/// means that joining it was requested: with no reachable signaling relay the
/// session does not start, and features keep their hold meanwhile.
#[derive(Clone, Debug, PartialEq, Eq)]
enum JoinState {
    /// Requested, no outcome yet.
    Connecting,
    /// The last reported outcome is this failure; [`rejoin`] tries again.
    Waiting(String),
    /// The session started. Losing the relay later does not change this.
    Joined,
}

/// Keyed by room, exactly the rooms being joined or held. Written from
/// mistlib's dispatch thread, so separate from the async [`ROOMS`] lock.
static JOIN_STATES: RwLock<BTreeMap<String, JoinState>> = RwLock::new(BTreeMap::new());

/// Records a room event. Rooms we no longer hold are ignored: a pending join
/// that is left still reports its cancellation. `EVENT_ROOM_LEFT` is not used
/// because it may arrive after the same room was joined again.
fn record_join_event(
    states: &mut BTreeMap<String, JoinState>,
    event_type: u32,
    room: &str,
    data: &[u8],
) {
    let state = match event_type {
        mistlib::EVENT_ROOM_JOINED => JoinState::Joined,
        mistlib::EVENT_ROOM_JOIN_FAILED => {
            JoinState::Waiting(relays::explain(&String::from_utf8_lossy(data)))
        }
        _ => return,
    };
    if let Some(entry) = states.get_mut(room) {
        match &state {
            // The only warning per failure: nothing is sent into the room
            // until it is joined (see `can_send`).
            JoinState::Waiting(error) => warn!(room, %error, "net: could not join the room"),
            _ => relays::joined(),
        }
        *entry = state;
    }
}

fn join_state_fields(state: Option<&JoinState>) -> (Value, Value) {
    match state {
        None => (Value::Null, Value::Null),
        Some(JoinState::Connecting) => (json!("connecting"), Value::Null),
        Some(JoinState::Waiting(error)) => (json!("waiting"), json!(error)),
        Some(JoinState::Joined) => (json!("joined"), Value::Null),
    }
}

/// Adds `join_state` and `join_error` for `room` to a status object:
/// `"connecting"` (no outcome yet), `"waiting"` (the last attempt failed with
/// `join_error`), `"joined"`, or `null` for a room this process does not hold.
/// The `joined` flag next to it, where there is one, only tells whether the
/// feature asked for the room.
pub fn add_join_state(value: &mut Value, room: &str) {
    let states = JOIN_STATES.read().expect("net join states poisoned");
    let (state, error) = join_state_fields(states.get(room));
    value["join_state"] = state;
    value["join_error"] = error;
}

/// `{total, joined}` over the rooms this process holds.
pub fn room_counts() -> Value {
    let states = JOIN_STATES.read().expect("net join states poisoned");
    let joined = states.values().filter(|s| **s == JoinState::Joined).count();
    json!({ "total": states.len(), "joined": joined })
}

/// Adds to `network.status` why nothing connects:
/// - `rooms`: see [`room_counts`].
/// - `relays`: `[{relay, state, reason, error, failed_at}]`, the latest outcome
///   per signaling relay tried since the daemon started (see [`relays`]).
/// - `relay_list_error`: `{reason, error, failed_at}`, or `null`.
/// - `join_errors`: `[{error, rooms}]`, the errors of the rooms that are not
///   joined with the number of rooms each. Names are left out: some are secret.
pub fn add_connection_status(value: &mut Value) {
    let (relays, list_error) = relays::status();
    value["rooms"] = room_counts();
    value["relays"] = relays;
    value["relay_list_error"] = list_error;
    let states = JOIN_STATES.read().expect("net join states poisoned");
    value["join_errors"] = join_errors(&states);
}

fn join_errors(states: &BTreeMap<String, JoinState>) -> Value {
    let mut errors: BTreeMap<&str, usize> = BTreeMap::new();
    for state in states.values() {
        if let JoinState::Waiting(error) = state {
            *errors.entry(error).or_default() += 1;
        }
    }
    errors
        .into_iter()
        .map(|(error, rooms)| json!({ "error": error, "rooms": rooms }))
        .collect()
}

static HANDLERS: RwLock<Vec<EventHandler>> = RwLock::new(Vec::new());

/// Ensure the shared transport is up and `room` is joined, then return a
/// [`Transport`] describing that room.
///
/// The one-time engine setup (identity load, mistlib init, media-track and
/// raw-handler registration) happens on the very first call across the
/// whole process, regardless of which room it names. Every successful call
/// acquires a reference for `use_`; the first reference to a room also joins
/// it in mistlib. Further references, including from other features, share the
/// existing session. Different rooms can be held at the same time.
pub async fn ensure_started(
    state: &Arc<AppState>,
    use_: RoomUse,
    room: String,
) -> Result<Arc<Transport>> {
    let engine = ensure_engine(state).await?;

    {
        let mut rooms = ROOMS.lock().await;
        if !rooms.contains_key(&room) {
            // A session mistlib runs for a page: its peers were not reported.
            let present = room_connections().await;
            // One with peers is joined already, and they are announced below.
            let running = present
                .iter()
                .any(|(joined, peers)| *joined == room && !peers.is_empty());
            let state = if running {
                JoinState::Joined
            } else {
                JoinState::Connecting
            };
            // Before the join: its outcome may be reported at any time after.
            JOIN_STATES
                .write()
                .expect("net join states poisoned")
                .insert(room.clone(), state);
            if let Err(error) = start_join(&room).await {
                JOIN_STATES
                    .write()
                    .expect("net join states poisoned")
                    .remove(&room);
                return Err(error);
            }
            for (_, peers) in present.iter().filter(|(joined, _)| *joined == room) {
                for (peer, state) in peers {
                    if state.eq_ignore_ascii_case("connected") {
                        rejoin::observe(EVENT_PEER_CONNECTED, &room, peer);
                        notify_handlers(EVENT_PEER_CONNECTED, &room, peer, b"");
                    }
                }
            }
        }
        rooms.entry(room.clone()).or_default().acquire(use_);
    }

    Ok(Arc::new(Transport {
        node_id: engine.node_id.clone(),
        room,
    }))
}

async fn ensure_engine(state: &Arc<AppState>) -> Result<&'static Arc<Engine>> {
    state.network.require_online()?;
    ENGINE
        .get_or_try_init(|| async { start_engine(state).await })
        .await
}

/// Starts the engine without joining a room, for features it serves itself.
pub async fn start(state: &Arc<AppState>) -> Result<()> {
    ensure_engine(state).await.map(drop)
}

async fn start_join(room: &str) -> Result<()> {
    let to_join = room.to_string();
    tokio::task::spawn_blocking(move || mistlib::app::join_room(to_join))
        .await
        .context("net: joining room")?;
    // join_room only schedules creation on mistlib's runtime. Do not
    // publish a joined transport or send hellos before it exists. A session that
    // failed at once (no network) may be gone before it was seen here: the room
    // is held all the same, and `rejoin` tries again.
    wait_for_join(room, NET_TIMEOUT, || async {
        if outcome_reported(room) {
            return true;
        }
        mistlib::app::get_room_connections_async()
            .await
            .iter()
            .any(|(joined, _)| joined == room)
    })
    .await
}

fn outcome_reported(room: &str) -> bool {
    let states = JOIN_STATES.read().expect("net join states poisoned");
    matches!(
        states.get(room),
        Some(JoinState::Joined | JoinState::Waiting(_))
    )
}

async fn wait_for_join<F, Fut>(room: &str, timeout: Duration, mut ready: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(timeout, async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("net: joining room {room:?} timed out"))
}

/// Release one reference to `room` held by `use_`, acquired by an earlier
/// [`ensure_started`] call. Only actually leaves the room (via
/// `mistlib::app::leave_room_id`) once every holder has released it --
/// refcounted so independent services sharing a room (e.g. ai and the chat
/// relay pointed at the same room) don't kick each other out. A no-op if
/// `use_` holds no references to the room.
pub async fn leave_room(use_: RoomUse, room: &str) -> Result<()> {
    let mut rooms = ROOMS.lock().await;
    let last = match rooms.get(room) {
        Some(holds) if holds.counts.contains_key(&use_) => holds.is_last(use_),
        _ => return Ok(()),
    };
    if last {
        // Keep the reference if the native leave fails.
        let to_leave = room.to_string();
        tokio::task::spawn_blocking(move || mistlib::app::leave_room_id(to_leave))
            .await
            .context("net: leaving room")?;
    }
    rooms
        .get_mut(room)
        .expect("room held under lock")
        .release(use_);
    if last {
        rooms.remove(room);
        JOIN_STATES
            .write()
            .expect("net join states poisoned")
            .remove(room);
        // Verifications and activity are per room; drop both once we've left.
        peer_auth::forget_room(room);
        session::forget_room(room);
        forget_room_activity(room);
    }
    Ok(())
}

/// Leave every joined room when the daemon stops, so peers see our
/// connections close now instead of keeping a stale session to our node ID
/// until their liveness checks give up. A restarted daemon reuses the same
/// node ID (it is derived from the identity), and messages sent into that
/// stale session in the meantime are lost. A no-op if the engine never
/// started; bounded so a stuck teardown cannot hold up shutdown.
pub async fn shutdown() {
    if ENGINE.get().is_none() {
        return;
    }
    rejoin::stop();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    // Off the tokio runtime, mistlib runs the teardown to completion before
    // returning (on a runtime thread it would only schedule it).
    let spawned = std::thread::Builder::new()
        .name("mistl-net-shutdown".into())
        .spawn(move || {
            mistlib::app::leave_all_rooms();
            let _ = done_tx.send(());
        });
    if let Err(error) = spawned {
        warn!(%error, "net: could not leave rooms on shutdown");
        return;
    }
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, done_rx)
        .await
        .is_err()
    {
        warn!("net: leaving rooms on shutdown timed out");
    }
}

/// Upper bound for [`shutdown`]'s room teardown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Register a module's event handler. May be called before or after
/// [`ensure_started`]; handlers receive the events of every room a
/// feature holds from registration onward, and never get unregistered.
pub fn register_handler(handler: impl Fn(u32, &str, &[u8]) + Send + Sync + 'static) {
    HANDLERS
        .write()
        .expect("net handler registry poisoned")
        .push(Box::new(handler));
}

/// A per-module event handler that also knows which room the event came
/// from: `(event_type, room_id, from_node_id, payload)`. See
/// [`register_room_handler`].
pub type RoomEventHandler = Box<dyn Fn(u32, &str, &str, &[u8]) + Send + Sync>;

static ROOM_HANDLERS: RwLock<Vec<RoomEventHandler>> = RwLock::new(Vec::new());

/// One direction's raw counters for one (room, peer) activity entry: how
/// many events, how many bytes total, and when the last one happened. `last`
/// is `None` until that direction has seen its first event.
#[derive(Debug, Clone, Copy, Default)]
struct DirectionStats {
    count: u64,
    bytes: u64,
    last: Option<Instant>,
}

/// Send/receive activity for one (room, peer) key, updated at mistl's own
/// send/receive choke points -- not derived from mistlib, which has no
/// concept of "activity" beyond connection state.
#[derive(Debug, Clone, Copy, Default)]
struct ActivityRecord {
    tx: DirectionStats,
    rx: DirectionStats,
}

/// Process-wide send/receive activity, keyed by `(room, peer)` with an empty
/// peer id meaning a room-wide broadcast (see [`send_broadcast`]). Peer ids
/// come from remote peers, so the table is bounded: entries are dropped when the peer leaves
/// (`EVENT_PEER_DISCONNECTED`) or we leave the room, and the table is capped at
/// [`MAX_ACTIVITY_ENTRIES`], evicting the least recently active entry.
static ACTIVITY: LazyLock<RwLock<HashMap<(String, String), ActivityRecord>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Cap on [`ACTIVITY`] entries (see its doc comment).
const MAX_ACTIVITY_ENTRIES: usize = 4096;

impl ActivityRecord {
    fn last_active(&self) -> Option<Instant> {
        self.tx.last.max(self.rx.last)
    }
}

/// The activity entry for `(room, peer)`, created on first use. Inserting a
/// new key into a full table first evicts the least recently active entry,
/// so a flood of forged sender ids can't grow the table without bound.
/// O(n) only on that eviction path.
fn activity_entry<'a>(
    activity: &'a mut HashMap<(String, String), ActivityRecord>,
    room: &str,
    peer: &str,
) -> &'a mut ActivityRecord {
    let key = (room.to_string(), peer.to_string());
    if !activity.contains_key(&key)
        && activity.len() >= MAX_ACTIVITY_ENTRIES
        && let Some(oldest) = activity
            .iter()
            .min_by_key(|(_, record)| record.last_active())
            .map(|(key, _)| key.clone())
    {
        activity.remove(&oldest);
    }
    activity.entry(key).or_default()
}

/// Drop `peer`'s activity entry in `room` (it left).
fn forget_peer_activity(room: &str, peer: &str) {
    ACTIVITY
        .write()
        .expect("net activity lock poisoned")
        .remove(&(room.to_string(), peer.to_string()));
}

/// Drop every activity entry for `room` (we left it).
fn forget_room_activity(room: &str) {
    ACTIVITY
        .write()
        .expect("net activity lock poisoned")
        .retain(|(r, _), _| r != room);
}

/// Record a successful send. Called from [`send_direct`] (peer = the target
/// node) and [`send_broadcast`] (peer = `""`).
fn record_tx(room: &str, peer: &str, bytes: usize) {
    let mut activity = ACTIVITY.write().expect("net activity lock poisoned");
    let entry = activity_entry(&mut activity, room, peer);
    entry.tx.count += 1;
    entry.tx.bytes += bytes as u64;
    entry.tx.last = Some(Instant::now());
}

/// Record an inbound raw event. Called from [`dispatch_room_event`] for
/// [`EVENT_RAW`] events only -- that function runs synchronously on
/// mistlib's dispatch thread, so this must stay cheap: one write-lock
/// acquisition and one hash map entry lookup/insert, no other allocation.
fn record_rx(room: &str, peer: &str, bytes: usize) {
    let mut activity = ACTIVITY.write().expect("net activity lock poisoned");
    let entry = activity_entry(&mut activity, room, peer);
    entry.rx.count += 1;
    entry.rx.bytes += bytes as u64;
    entry.rx.last = Some(Instant::now());
}

/// One direction's counters as exposed by [`activity_snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct DirectionActivity {
    pub count: u64,
    pub bytes: u64,
    /// Time elapsed since the last event in this direction, measured against
    /// the moment the snapshot was taken.
    pub age: Duration,
}

/// One (room, peer) activity entry, as exposed by [`activity_snapshot`]. An
/// empty `peer` means a room-wide broadcast rather than a specific node (see
/// [`send_broadcast`]). `tx`/`rx` are `None` until that direction has seen at
/// least one event for this key.
#[derive(Debug, Clone)]
pub struct ActivityEntry {
    pub room: String,
    pub peer: String,
    pub tx: Option<DirectionActivity>,
    pub rx: Option<DirectionActivity>,
}

/// Snapshot of every (room, peer) activity entry seen so far this process,
/// in arbitrary order (callers wanting a stable order, e.g. `topology`,
/// should sort it themselves). See [`ACTIVITY`]'s doc comment for why no
/// eviction is needed.
pub fn activity_snapshot() -> Vec<ActivityEntry> {
    let now = Instant::now();
    let activity = ACTIVITY.read().expect("net activity lock poisoned");
    activity
        .iter()
        .map(|((room, peer), record)| ActivityEntry {
            room: room.clone(),
            peer: peer.clone(),
            tx: record.tx.last.map(|last| DirectionActivity {
                count: record.tx.count,
                bytes: record.tx.bytes,
                age: now.saturating_duration_since(last),
            }),
            rx: record.rx.last.map(|last| DirectionActivity {
                count: record.rx.count,
                bytes: record.rx.bytes,
                age: now.saturating_duration_since(last),
            }),
        })
        .collect()
}

/// Register a room-aware handler: like [`register_handler`], but additionally
/// told which room each event arrived from. Needed by callers that join more
/// than one room and must tell them apart -- e.g. the tc-chat relay
/// (`crate::chat_relay`), which may join several tc-chat rooms and
/// must route an inbound wire to the right room's on-disk log.
/// [`register_handler`]'s existing event stream is a fan-out across every
/// joined room with no origin tag, so this is a second, independent
/// registration (both fire for every event) rather than a change to that
/// one's signature.
pub fn register_room_handler(handler: impl Fn(u32, &str, &str, &[u8]) + Send + Sync + 'static) {
    ROOM_HANDLERS
        .write()
        .expect("net room handler registry poisoned")
        .push(Box::new(handler));
}

/// `mistlib::app::register_event_callback_v2`'s callback: same events as the
/// plain raw handler, tagged with the room_id they occurred in. A free
/// function (not a closure) because `EventCallbackV2` is a bare
/// `extern "C" fn` pointer with no captured state -- state lives in the
/// static [`ROOM_HANDLERS`] instead, the same pattern [`HANDLERS`] uses for
/// [`register_handler`].
///
/// # Safety
/// Called only by mistlib's own event dispatch thread, which guarantees each
/// `(ptr, len)` pair is valid for `len` bytes for the duration of this call.
unsafe extern "C" fn dispatch_room_event(
    event_type: u32,
    room_ptr: *const u8,
    room_len: usize,
    from_ptr: *const u8,
    from_len: usize,
    data_ptr: *const u8,
    data_len: usize,
) {
    let room = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(room_ptr, room_len) });
    let from = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(from_ptr, from_len) });
    let data = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };
    if matches!(
        event_type,
        mistlib::EVENT_ROOM_JOINED | mistlib::EVENT_ROOM_JOIN_FAILED
    ) {
        let mut states = JOIN_STATES.write().expect("net join states poisoned");
        record_join_event(&mut states, event_type, &room, data);
    }
    // mistlib joins further rooms for web pages (`peer_relay.local_link`). They
    // are none of the features' business: no DID hello, no messages.
    // Disconnects always pass, since one may follow our own leave.
    if event_type != EVENT_PEER_DISCONNECTED && !is_held(&room) {
        return;
    }
    rejoin::observe(event_type, &room, &from);
    if event_type == EVENT_RAW {
        record_rx(&room, &from, data.len());
    } else if event_type == EVENT_PEER_DISCONNECTED {
        forget_peer_activity(&room, &from);
    }
    // Session frames go to the features only after decryption.
    if session::observe(event_type, &room, &from, data) {
        return;
    }
    notify_handlers(event_type, &room, &from, data);
}

fn notify_handlers(event_type: u32, room: &str, from: &str, data: &[u8]) {
    for handler in HANDLERS
        .read()
        .expect("net handler registry poisoned")
        .iter()
    {
        handler(event_type, from, data);
    }
    for handler in ROOM_HANDLERS
        .read()
        .expect("net room handler registry poisoned")
        .iter()
    {
        handler(event_type, room, from, data);
    }
}

/// Whether a feature holds `room`, or is joining it.
pub(crate) fn is_held(room: &str) -> bool {
    JOIN_STATES
        .read()
        .expect("net join states poisoned")
        .contains_key(room)
}

/// Capacity of the bounded mistlib media notice queues (track ends and
/// keyframe requests).
const MEDIA_NOTICE_QUEUE: usize = 256;

/// The embedded relay's client address. Wildcard binds also accept
/// loopback connections; a specific interface bind must use that interface.
/// A fixed port is required since the engine config is built before joining.
fn embedded_signaling_relay(config: &NostrConfig) -> Option<String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    if !config.enabled {
        return None;
    }
    let scheme = if config.tls { "wss" } else { "ws" };
    let listen = if let Ok(addr) = config.listen.parse::<SocketAddr>() {
        let ip = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        SocketAddr::new(ip, addr.port()).to_string()
    } else {
        // Hostname binds are supported by the relay as well. Do not resolve
        // them here, and require a port rather than a URL path or query.
        let (host, port) = config.listen.rsplit_once(':')?;
        if host.contains(['/', '?', '#']) || port.parse::<u16>().ok()? == 0 {
            return None;
        }
        config.listen.clone()
    };
    let relay = format!("{scheme}://{listen}");
    valid_signaling_relay(&relay).then_some(relay)
}

// Partial configs use mistlib's flat spelling for WebRTC settings.
fn engine_config(config: &Config) -> String {
    use mistlib_core::config::DEFAULT_NOSTR_RELAY_LIST_URL;
    use mistlib_core::signaling::nostr::is_local_relay;

    let mut relays = Vec::new();
    if let Some(relay) = embedded_signaling_relay(&config.nostr) {
        relays.push(relay);
    }
    for relay in &config.network.signaling_relays {
        if !relays.contains(relay) {
            relays.push(relay.clone());
        }
    }

    // With no seeds, preserve local-first signaling and the embedded relay's
    // public bridge. Explicit seeds must not be skipped on local success:
    // plain Nostr mode attempts all configured relays instead.
    let mode = if config.network.signaling_relays.is_empty()
        && relays.iter().all(|relay| is_local_relay(relay))
    {
        "nostr_auto"
    } else {
        "nostr"
    };
    let mut value = json!({
        "webrtcIceQuic": config.network.ice_quic,
        "signaling": {
            "mode": mode,
            "nostr": {
                "relays": relays,
                "inviteSalt": MIST_INVITE_SALT,
                "inviteCode": MIST_INVITE_CODE,
            }
        }
    });
    // mistlib only implies the default list URL with an empty inline list.
    // Keep it as a fallback for an embedded relay, but intentionally omit
    // it for explicit seeds: plain Nostr waits for the fetch before dialing,
    // and the fetch timeout would exceed mistl's room-join deadline.
    if !relays.is_empty() && config.network.signaling_relays.is_empty() {
        value["signaling"]["nostr"]["relayListUrl"] = json!(DEFAULT_NOSTR_RELAY_LIST_URL);
    }
    if let Some(servers) = &config.network.ice_servers {
        value["iceServers"] = json!(servers);
    }
    let relay = &config.peer_relay;
    if relay.enabled {
        value["peerRelay"] = json!({
            "serve": true,
            "maxCircuits": relay.max_circuits,
            "maxCircuitsPerPeer": relay.max_circuits_per_peer,
            "maxBytesPerSecond": relay.max_bytes_per_second,
            "maxBytesPerSecondPerPeer": relay.max_bytes_per_second_per_peer,
        });
        // An engine without it rejects the whole configuration.
        if relay.local_link && crate::peer_relay::local_link_supported() {
            value["localLink"] = local_link_config(relay);
        }
    }
    value.to_string()
}

fn local_link_config(relay: &crate::config::PeerRelayConfig) -> Value {
    let origins = relay.local_origins.iter();
    json!({
        "listen": relay.local_listen,
        "allowedOrigins": origins
            .filter_map(|origin| crate::config::normalize_origin(origin))
            .collect::<Vec<_>>(),
        "joinRooms": true,
    })
}

/// One-time process-wide setup: identity load, engine init, media-track
/// handler, raw handler. Does *not* join any room -- that's [`ensure_started`]'s
/// job on every call, first or not.
async fn start_engine(state: &Arc<AppState>) -> Result<Arc<Engine>> {
    let identity = crate::identity::current(state)
        .await
        .context("net: loading identity")?;
    let node_id = identity.node_id();

    let config = state.config();
    if config.nostr.enabled && embedded_signaling_relay(&config.nostr).is_none() {
        warn!("net: embedded signaling relay needs a valid listen address with a nonzero port");
    }
    let config_json = engine_config(&config);
    let explicit_ice_servers = config.network.ice_servers.is_some();

    // mistlib's sync app entry points block_on its internal runtime, which
    // panics on a tokio worker thread -- run them on a blocking thread.
    {
        let node_id = node_id.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if !mistlib::app::init_with_config(node_id.clone(), config_json.as_bytes()) {
                if explicit_ice_servers {
                    anyhow::bail!(
                        "net: mistlib rejected the engine configuration with explicit ICE servers"
                    );
                }
                warn!(
                    "net: init_with_config rejected the signaling config; falling back to init()"
                );
                mistlib::app::init(node_id, String::new());
            }
            Ok(())
        })
        .await
        .context("net: initializing mistlib engine")??;
    }

    // Room sessions inherit the global handlers. Install all of them before
    // the first join so native peers can negotiate iq1 from the outset.
    use crate::stream::media;
    let (rtc_tx, mut rtc_rx) = tokio::sync::mpsc::unbounded_channel();
    let (packet_tx, packet_rx) = tokio::sync::mpsc::unbounded_channel();
    // mistlib try_sends ends and keyframe requests into these bounded queues
    // and counts what overflows; relay tracks also expire on inactivity.
    let (end_tx, end_rx) = tokio::sync::mpsc::channel(MEDIA_NOTICE_QUEUE);
    let (feedback_tx, mut feedback_rx) = tokio::sync::mpsc::channel(MEDIA_NOTICE_QUEUE);
    tokio::task::spawn_blocking(move || {
        if let Err(error) = mistlib::app::register_media_track_handler(rtc_tx) {
            warn!(%error, "net: media track handler registration failed; WebRTC stream input unavailable");
        }
        mistlib::app::register_media_track_ended_handler(end_tx);
        mistlib::app::register_media_feedback_handler(feedback_tx);
        mistlib::app::register_media_packet_handler(packet_tx);
    })
    .await
    .context("net: registering media handlers")?;
    tokio::spawn(async move {
        while let Some(track) = rtc_rx.recv().await {
            media::receive_webrtc(track);
        }
    });
    tokio::spawn(media::receive_iq1(packet_rx, end_rx));
    tokio::spawn(async move {
        while let Some(request) = feedback_rx.recv().await {
            media::receive_feedback(request);
        }
    });

    // The one process-wide event callback; it fans out to both kinds of handler.
    rejoin::start(state);
    mistlib::app::register_event_callback_v2(dispatch_room_event);

    session::start(identity.clone())?;

    // DID hello: prove our node id belongs to our DID, and verify peers'
    // (see `peer_auth`'s module doc for why the transport `from` can't be
    // trusted on its own).
    peer_auth::start(identity.clone(), tokio::runtime::Handle::current());

    Ok(Arc::new(Engine { node_id }))
}

/// Currently-connected peer node ids, bounded by [`NET_TIMEOUT`] (empty on
/// timeout). A union across every room this process has joined, deduplicated.
pub async fn connected_nodes() -> Vec<String> {
    match tokio::time::timeout(NET_TIMEOUT, mistlib::app::get_connected_nodes_async()).await {
        Ok(nodes) => nodes,
        Err(_) => {
            tracing::debug!("net: get_connected_nodes timed out");
            Vec::new()
        }
    }
}

/// Per-room connected peers and their per-room connection state, bounded by
/// [`NET_TIMEOUT`] (empty on timeout) the same way [`connected_nodes`] is.
/// Unlike that cross-session union, this is one entry per active session
/// (room), so a peer connected in more than one room appears once under each
/// room -- and a joined room with no peers yet still appears, with an empty
/// peer list. No cross-room dedup. Backs `topology.status`'s `room_peers`.
pub async fn room_connections() -> Vec<(String, Vec<(String, String)>)> {
    match tokio::time::timeout(NET_TIMEOUT, mistlib::app::get_room_connections_async()).await {
        Ok(rooms) => rooms,
        Err(_) => {
            tracing::debug!("net: get_room_connections timed out");
            Vec::new()
        }
    }
}

/// Rooms this process currently holds (refcount > 0), sorted for a
/// deterministic result. Read for `topology.status`'s dashboard view --
/// e.g. chat_relay/ai/stream relay each sitting in their own room, or sharing
/// one.
pub async fn joined_rooms() -> Vec<String> {
    let rooms = ROOMS.lock().await;
    let mut list: Vec<String> = rooms
        .iter()
        .filter(|(_, holds)| !holds.is_empty())
        .map(|(room, _)| room.clone())
        .collect();
    list.sort();
    list
}

/// Rooms currently held by this process and their sorted, unique feature ids.
/// Both the room list and the feature lists are sorted for deterministic output.
pub async fn room_uses() -> Vec<(String, Vec<&'static str>)> {
    let rooms = ROOMS.lock().await;
    room_uses_snapshot(&rooms)
}

fn room_uses_snapshot(rooms: &HashMap<String, RoomHolds>) -> Vec<(String, Vec<&'static str>)> {
    let mut list: Vec<_> = rooms
        .iter()
        .filter(|(_, holds)| !holds.is_empty())
        .map(|(room, holds)| (room.clone(), holds.feature_ids()))
        .collect();
    list.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    list
}

/// Best-known connection state for `node_id`, bounded by [`NET_TIMEOUT`] the
/// same way [`connected_nodes`] is. Backed by
/// `mistlib::app::get_connection_state_async`'s "most-connected session
/// wins" union across every room this process has joined -- one of
/// `"disconnected"`, `"connecting"`, `"connected"`, `"reconnecting"`,
/// `"failed"` (mistlib's `ConnectionState` `Display` impl), or `"unknown"` on
/// timeout.
///
/// mistlib exposes no finer-grained per-peer detail than this (no ICE state,
/// RTT, or bitrate) -- for a room-scoped breakdown of who's connected where,
/// see [`room_connections`] instead.
pub async fn peer_connection_state(node_id: &str) -> String {
    match tokio::time::timeout(
        NET_TIMEOUT,
        mistlib::app::get_connection_state_async(node_id),
    )
    .await
    {
        Ok(state) => state,
        Err(_) => {
            tracing::debug!(%node_id, "net: get_connection_state timed out");
            "unknown".to_string()
        }
    }
}

/// Whether a message for `room` can reach anyone. Before the join there are no
/// peers, and mistlib would drop the message with a warning each time.
fn can_send(room: &str) -> bool {
    let states = JOIN_STATES.read().expect("net join states poisoned");
    let joined = states.get(room) == Some(&JoinState::Joined);
    if !joined {
        tracing::debug!(room, "net: message dropped, the room is not joined");
    }
    joined
}

/// Reliable direct send to one peer, scoped to `room` (the peer must be
/// reachable in that specific room's session -- unlike a bare broadcast,
/// there's no reasonable cross-room fallback). Records TX activity (see
/// [`activity_snapshot`]) once the send itself has succeeded. `Ok` does not mean
/// delivered: a message for a room that is not joined is dropped.
pub async fn send_direct(room: &str, to_node: &str, bytes: Vec<u8>) -> Result<()> {
    queue_direct(room, to_node, &bytes)
}

/// [`send_direct`] without a runtime: only queues, in call order.
fn queue_direct(room: &str, to_node: &str, bytes: &[u8]) -> Result<()> {
    if !can_send(room) {
        return Ok(());
    }
    mistlib::app::try_send_message_in_room(
        room.to_string(),
        to_node.to_string(),
        bytes,
        mistlib::app::DELIVERY_RELIABLE,
    )
    .map_err(|err| anyhow::anyhow!("net: send in room {room:?} failed: {err}"))?;
    record_tx(room, to_node, bytes.len());
    Ok(())
}

/// Reliable room-scoped send that waits for capacity and the local DataChannel
/// write, bounded by [`NET_TIMEOUT`]. Storage responders use this to avoid
/// dropping chunks when mistlib's bounded peer queues are full. This is not
/// an acknowledgement from the remote application.
pub async fn send_direct_wait(room: &str, to_node: &str, bytes: Vec<u8>) -> Result<()> {
    let len = bytes.len();
    tokio::time::timeout(
        NET_TIMEOUT,
        mistlib::app::send_message_direct_wait_in_room(
            room.to_string(),
            to_node.to_string(),
            bytes,
            mistlib::app::DELIVERY_RELIABLE,
        ),
    )
    .await
    .with_context(|| format!("net: send in room {room:?} timed out"))?
    .map_err(|err| anyhow::anyhow!("net: send in room {room:?} failed: {err}"))?;
    record_tx(room, to_node, len);
    Ok(())
}

/// Reliable room-wide broadcast (every peer in `room`), scoped the same way
/// [`send_direct`] is. An empty target node id is mistlib-core's broadcast
/// sentinel -- the same convention tc-chat's own web client uses
/// (`node.sendMessage(null, ...)`). Records TX activity under the same empty
/// peer id, meaning "room-wide" rather than one specific node (see
/// [`activity_snapshot`]), once the send itself has succeeded. Dropped like
/// [`send_direct`] while the room is not joined.
pub async fn send_broadcast(room: &str, bytes: Vec<u8>) -> Result<()> {
    if !can_send(room) {
        return Ok(());
    }
    let len = bytes.len();
    mistlib::app::try_send_message_in_room(
        room.to_string(),
        String::new(),
        &bytes,
        mistlib::app::DELIVERY_RELIABLE,
    )
    .map_err(|err| anyhow::anyhow!("net: broadcast in room {room:?} failed: {err}"))?;
    record_tx(room, "", len);
    Ok(())
}

#[cfg(test)]
mod room_tests {
    use super::*;

    #[test]
    fn join_state_follows_the_reported_outcome_of_held_rooms() {
        let mut states = BTreeMap::from([("held".to_string(), JoinState::Connecting)]);
        let shown = |states: &BTreeMap<_, _>| join_state_fields(states.get("held"));
        assert_eq!(shown(&states), (json!("connecting"), Value::Null));

        let failed = mistlib::EVENT_ROOM_JOIN_FAILED;
        record_join_event(&mut states, failed, "held", b"no relay");
        assert_eq!(shown(&states), (json!("waiting"), json!("no relay")));

        // A late relay: the failure is not terminal.
        record_join_event(&mut states, mistlib::EVENT_ROOM_JOINED, "held", b"");
        assert_eq!(shown(&states), (json!("joined"), Value::Null));

        // ROOM_LEFT of an earlier session must not hide the current one.
        record_join_event(&mut states, mistlib::EVENT_ROOM_LEFT, "held", b"");
        assert_eq!(shown(&states), (json!("joined"), Value::Null));

        record_join_event(&mut states, failed, "left", b"join cancelled by leave");
        assert_eq!(states.len(), 1);
        assert_eq!(join_state_fields(None), (Value::Null, Value::Null));
    }

    #[test]
    fn join_errors_are_counted_without_room_names() {
        let waiting = |error: &str| JoinState::Waiting(error.into());
        let states = BTreeMap::from([
            ("secret-a".to_string(), waiting("no relay")),
            ("secret-b".to_string(), waiting("no relay")),
            ("secret-c".to_string(), JoinState::Joined),
        ]);
        assert_eq!(
            join_errors(&states),
            json!([{ "error": "no relay", "rooms": 2 }])
        );
    }

    #[tokio::test]
    async fn nothing_is_sent_before_the_room_is_joined() {
        let room = "unit-test-not-joined";
        let set = |state| JOIN_STATES.write().unwrap().insert(room.into(), state);
        let sent = || activity_snapshot().iter().any(|entry| entry.room == room);
        assert!(!can_send(room));
        for state in [JoinState::Connecting, JoinState::Waiting("x".into())] {
            set(state);
            send_broadcast(room, vec![1]).await.unwrap();
            send_direct(room, "peer", vec![1]).await.unwrap();
            assert!(!sent());
        }
        set(JoinState::Joined);
        assert!(can_send(room));
        JOIN_STATES.write().unwrap().remove(room);
    }

    #[test]
    fn partial_engine_config_preserves_ice_quic_opt_out() {
        for enabled in [false, true] {
            let mut app = Config::default();
            app.network.ice_quic = enabled;
            let mut config = mistlib_core::config::Config::new_default();
            config.update_from_json(&engine_config(&app)).unwrap();
            assert_eq!(config.webrtc.ice_quic, enabled);
        }
    }

    #[test]
    fn engine_serves_as_peer_relay_only_when_enabled() {
        let engine = |app: &Config| {
            let mut config = mistlib_core::config::Config::new_default();
            config.update_from_json(&engine_config(app)).unwrap();
            config.peer_relay
        };
        let mut app = Config::default();
        app.peer_relay.rooms = vec!["room".into()];
        app.peer_relay.max_circuits = 3;
        assert_eq!(engine(&app), Default::default());

        app.peer_relay.enabled = true;
        app.peer_relay.max_circuits_per_peer = 2;
        app.peer_relay.max_bytes_per_second = 5000;
        app.peer_relay.max_bytes_per_second_per_peer = 4000;
        let served = engine(&app);
        assert!(served.enabled, "this node may still use other relays");
        assert!(served.serve);
        assert_eq!(served.max_circuits, 3);
        assert_eq!(served.max_circuits_per_peer, 2);
        assert_eq!(served.max_bytes_per_second, 5000);
        assert_eq!(served.max_bytes_per_second_per_peer, 4000);
    }

    #[test]
    fn local_link_never_breaks_the_engine_config() {
        let mut app = Config::default();
        app.peer_relay.local_link = true;
        app.peer_relay.local_origins = vec!["https://A.example/".into()];
        let link = |app: &Config| -> Value {
            let json = engine_config(app);
            let mut engine = mistlib_core::config::Config::new_default();
            engine.update_from_json(&json).unwrap();
            assert_eq!(engine.peer_relay.serve, app.peer_relay.enabled);
            serde_json::from_str::<Value>(&json).unwrap()["localLink"].take()
        };
        assert_eq!(link(&app), Value::Null);
        app.peer_relay.enabled = true;
        let expected = json!({
            "listen": "127.0.0.1:6491",
            "allowedOrigins": ["https://a.example"],
            "joinRooms": true,
        });
        assert_eq!(local_link_config(&app.peer_relay), expected);
        let supported = crate::peer_relay::local_link_supported();
        assert_eq!(link(&app), if supported { expected } else { Value::Null });
        app.peer_relay.local_link = false;
        assert_eq!(link(&app), Value::Null);
    }

    #[test]
    fn engine_config_distinguishes_default_empty_and_explicit_ice_servers() {
        use mistlib_core::config::{IceServer, default_ice_servers};

        let servers = vec![IceServer {
            urls: vec!["turn:turn.example.com:3478".into()],
            username: Some("user".into()),
            credential: Some("password".into()),
        }];
        for (configured, expected) in [
            (None, default_ice_servers()),
            (Some(vec![]), vec![]),
            (Some(servers.clone()), servers),
        ] {
            let mut app = Config::default();
            app.network.ice_servers = configured;
            let engine_json = engine_config(&app);
            let value: serde_json::Value = serde_json::from_str(&engine_json).unwrap();
            assert_eq!(
                value.get("iceServers").cloned(),
                app.network
                    .ice_servers
                    .as_ref()
                    .map(|servers| json!(servers))
            );
            let mut mistlib = mistlib_core::config::Config::new_default();
            mistlib.update_from_json(&engine_json).unwrap();
            assert_eq!(mistlib.webrtc.ice_servers, expected);
        }
    }

    #[test]
    fn signaling_config_maps_inline_relays_and_optional_default_list() {
        use mistlib_core::config::{DEFAULT_NOSTR_RELAY_LIST_URL, SignalingMode};

        for (embedded, seeds, expected_mode, expected_relays, expected_list_url) in [
            (false, vec![], SignalingMode::NostrAuto, vec![], None),
            (
                true,
                vec![],
                SignalingMode::NostrAuto,
                vec!["ws://127.0.0.1:7447"],
                Some(DEFAULT_NOSTR_RELAY_LIST_URL),
            ),
            (
                false,
                vec!["wss://relay.example/nostr"],
                SignalingMode::Nostr,
                vec!["wss://relay.example/nostr"],
                None,
            ),
            (
                true,
                vec!["wss://relay.example/nostr", "ws://127.0.0.1:7447"],
                SignalingMode::Nostr,
                vec!["ws://127.0.0.1:7447", "wss://relay.example/nostr"],
                None,
            ),
        ] {
            let mut app = Config::default();
            app.nostr.enabled = embedded;
            app.network.signaling_relays = seeds.into_iter().map(str::to_owned).collect();
            app.network.validate().unwrap();

            let mut config = mistlib_core::config::Config::new_default();
            config.update_from_json(&engine_config(&app)).unwrap();
            assert_eq!(config.signaling.mode, expected_mode);
            let nostr = config.signaling.nostr.unwrap();
            assert_eq!(nostr.relays, expected_relays);
            assert_eq!(nostr.relay_list_url.as_deref(), expected_list_url);
            assert_eq!(
                nostr.effective_relay_list_url(),
                if app.network.signaling_relays.is_empty() {
                    Some(DEFAULT_NOSTR_RELAY_LIST_URL)
                } else {
                    None
                }
            );
            assert_eq!(nostr.invite_salt, MIST_INVITE_SALT);
            assert_eq!(nostr.invite_code, MIST_INVITE_CODE);
        }
    }

    #[test]
    fn embedded_signaling_relay_uses_configured_address_and_scheme() {
        for (listen, tls, expected) in [
            ("0.0.0.0:8123", false, "ws://127.0.0.1:8123"),
            ("[::]:8124", true, "wss://[::1]:8124"),
            ("127.0.0.2:9000", true, "wss://127.0.0.2:9000"),
            ("localhost:7448", false, "ws://localhost:7448"),
            ("192.0.2.1:7449", false, "ws://192.0.2.1:7449"),
        ] {
            let nostr = NostrConfig {
                enabled: true,
                listen: listen.into(),
                tls,
                ..Default::default()
            };
            assert_eq!(embedded_signaling_relay(&nostr).as_deref(), Some(expected));
        }
    }

    #[tokio::test]
    async fn shutdown_without_an_engine_does_not_touch_mistlib() {
        // Tests never start the engine; leaving must not initialize mistlib.
        assert!(ENGINE.get().is_none());
        tokio::time::timeout(Duration::from_millis(100), shutdown())
            .await
            .expect("no-op shutdown returns at once");
        assert!(ENGINE.get().is_none());
    }

    #[test]
    fn shared_room_stays_held_until_the_last_feature_leaves() {
        let mut holds = RoomHolds::default();
        holds.acquire(RoomUse::Ai);
        holds.acquire(RoomUse::Storage);
        assert!(!holds.is_last(RoomUse::Ai));
        assert!(!holds.is_last(RoomUse::Storage));

        holds.release(RoomUse::Ai);
        assert_eq!(holds.feature_ids(), vec!["storage"]);
        assert!(!holds.is_empty());
        assert!(holds.is_last(RoomUse::Storage));

        holds.release(RoomUse::Storage);
        assert!(holds.is_empty());
    }

    #[test]
    fn releasing_an_unheld_feature_does_not_affect_other_holders() {
        let mut holds = RoomHolds::default();
        holds.acquire(RoomUse::Storage);
        assert!(!holds.is_last(RoomUse::Ai));

        holds.release(RoomUse::Ai);
        assert_eq!(holds.counts.get(&RoomUse::Storage), Some(&1));
        assert!(holds.is_last(RoomUse::Storage));

        holds.release(RoomUse::Storage);
        holds.release(RoomUse::Ai);
        assert!(holds.is_empty());
    }

    #[test]
    fn multiple_holds_by_the_same_feature_are_counted_individually() {
        let mut holds = RoomHolds::default();
        holds.acquire(RoomUse::Ai);
        holds.acquire(RoomUse::Ai);
        assert_eq!(holds.feature_ids(), vec!["ai"]);
        assert!(!holds.is_last(RoomUse::Ai));

        holds.release(RoomUse::Ai);
        assert!(holds.is_last(RoomUse::Ai));
        holds.release(RoomUse::Ai);
        assert!(holds.is_empty());
    }

    #[test]
    fn room_uses_are_sorted_and_list_each_feature_only_once() {
        let mut rooms = HashMap::new();
        let mut first = RoomHolds::default();
        first.acquire(RoomUse::Storage);
        first.acquire(RoomUse::Ai);
        first.acquire(RoomUse::Storage);
        let mut second = RoomHolds::default();
        second.acquire(RoomUse::Tunnel);
        rooms.insert("z-room".to_string(), second);
        rooms.insert("a-room".to_string(), first);
        rooms.insert("empty".to_string(), RoomHolds::default());

        assert_eq!(
            room_uses_snapshot(&rooms),
            vec![
                ("a-room".to_string(), vec!["ai", "storage"]),
                ("z-room".to_string(), vec!["tunnel"]),
            ]
        );
    }

    #[test]
    fn feature_ids_are_stable() {
        let cases = [
            (RoomUse::Ai, "ai"),
            (RoomUse::ChatRelay, "chat_relay"),
            (RoomUse::Storage, "storage"),
            (RoomUse::Escrow, "escrow"),
            (RoomUse::Nostr, "nostr"),
            (RoomUse::Tunnel, "tunnel"),
            (RoomUse::Stream, "stream"),
            (RoomUse::Bot, "bot"),
            (RoomUse::Pairing, "pairing"),
            (RoomUse::Mcp, "mcp"),
            (RoomUse::Web, "web"),
            (RoomUse::AgentNet, "agentnet"),
            (RoomUse::PeerRelay, "peer_relay"),
        ];
        for (use_, id) in cases {
            assert_eq!(use_.id(), id);
        }
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[tokio::test]
    async fn join_waits_for_the_native_session_before_returning() {
        let mut probes = 0;
        wait_for_join("external-only", Duration::from_secs(1), || {
            probes += 1;
            std::future::ready(probes >= 3)
        })
        .await
        .unwrap();
        assert_eq!(probes, 3);
    }

    #[tokio::test]
    async fn missing_native_session_is_a_join_error() {
        let err = wait_for_join("external-only", Duration::from_millis(30), || {
            std::future::ready(false)
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("external-only"));
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn activity_table_is_capped_and_evicts_the_least_recent_entry() {
        let mut table: HashMap<(String, String), ActivityRecord> = HashMap::new();
        let t0 = Instant::now();
        for i in 0..MAX_ACTIVITY_ENTRIES {
            let entry = activity_entry(&mut table, "room", &format!("p{i}"));
            entry.rx.last = Some(t0 + Duration::from_millis(i as u64 + 1));
        }
        assert_eq!(table.len(), MAX_ACTIVITY_ENTRIES);
        // p0 is the least recently active; a new key evicts exactly it.
        activity_entry(&mut table, "room", "newcomer");
        assert_eq!(table.len(), MAX_ACTIVITY_ENTRIES);
        assert!(!table.contains_key(&("room".to_string(), "p0".to_string())));
        assert!(table.contains_key(&("room".to_string(), "newcomer".to_string())));
        // An existing key never evicts anything.
        activity_entry(&mut table, "room", "p1");
        assert_eq!(table.len(), MAX_ACTIVITY_ENTRIES);
        assert!(table.contains_key(&("room".to_string(), "p1".to_string())));
    }
}
