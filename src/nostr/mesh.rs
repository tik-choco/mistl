//! Room-scoped Nostr replication, with authenticated transport senders.
//!
//! The permanent callback gates and queues input and tracks connections.
//! A blocking worker parses messages and verifies events. Bounded sync sessions assemble
//! size-limited batches without trusting identities supplied in JSON.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rand::seq::IteratorRandom;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::event::Event;
use super::filter::Filter;
use super::interest::{self, DeliveryFilter, DeliveryInterest, DeliveryKind};
use super::{Fresh, InterestSource, Origin, Relay, now_secs};
use crate::consensus::{ConsensusRole, Plane, RelayConsensus};
use crate::daemon::AppState;
use crate::net::RoomUse;

const TAG: &str = "mistl-nostr-v1";
const MAX_WIRE_BYTES: usize = 60_000;
const MAX_INBOUND_BYTES: usize = 65_536;
const MAX_PEERS: usize = 1024;
const MAX_PAGE_EVENTS: usize = 500;
const MAX_SESSION_PAGES: usize = 20;
const MAX_SESSION_EVENTS: usize = 5000;
const SESSION_TTL: Duration = Duration::from_secs(60);
const PEER_IDLE: Duration = Duration::from_secs(600);
const SYNC_SPACING: Duration = Duration::from_secs(10);
const JOIN_DELAY: Duration = Duration::from_secs(3);
/// How long a joined peer may stay unverified (its DID hello not landed
/// yet, e.g. right after we rejoined the room) before its initial sync is
/// given up; until then it is retried every `JOIN_DELAY`.
const JOIN_WAIT: Duration = Duration::from_secs(60);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const RING_ENTRIES: usize = 4096;
const RING_BYTES: usize = 8 * 1024 * 1024;
/// Leader-change catch-up pulls events from shortly before the previous
/// leader was last seen: anything older already went through it (or through
/// the join sync), so the full `sync_days` window would only resend known
/// events.
const CATCH_UP_MARGIN: u64 = 300;
/// Window of the periodic entropy sync and of the fetch-timeout fallback.
const ENTROPY_WINDOW: u64 = 86_400;
const INTEREST_DEBOUNCE: Duration = Duration::from_secs(1);
const INTEREST_REFRESH: Duration = Duration::from_secs(60);
const INTEREST_TTL: Duration = Duration::from_secs(180);
/// How long a newly connected peer may take to send its first report before
/// it counts as a legacy relay (which needs the forwarder).
const REPORT_GRACE: Duration = Duration::from_secs(10);
const AD_TTL: Duration = Duration::from_secs(60);
const AD_CACHE_ENTRIES: usize = 256;
const AD_CACHE_BYTES: usize = 1024 * 1024;
const AD_REPLAY_ENTRIES: usize = 16;
const AD_REPLAY_BYTES: usize = 128 * 1024;
type Peer = (String, String);

static REGISTER: Once = Once::new();
static CURRENT: RwLock<Option<Arc<Inner>>> = RwLock::new(None);
static LIFECYCLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Independent room duties, currently all assigned to the advisory Raft leader.
#[derive(Clone, Copy)]
enum ClusterRole {
    /// Connect to and publish via external relays.
    UpstreamGateway,
    /// Issue sequence numbers and handle sequence gap repair.
    Sequencer,
    /// Distribute events on the legacy forwarding path.
    Forwarder,
    /// Receive peer wants and aggregate mirrored interest.
    WantAggregator,
    /// Collect on election and serve as the preferred history sync peer.
    SyncCoordinator,
    /// Eligible for the larger inbound event budget.
    HighRateSender,
}

/// Resolve roles against one election snapshot. T is either a borrowed node
/// ID (room state) or an owned one (a live consensus read).
#[derive(Clone, Copy)]
struct RoleAssignment<T> {
    leader: Option<T>,
}

impl<T: AsRef<str>> RoleAssignment<T> {
    fn new(leader: Option<T>) -> Self {
        Self { leader }
    }

    fn holder(self, role: ClusterRole) -> Option<T> {
        match role {
            ClusterRole::UpstreamGateway
            | ClusterRole::Sequencer
            | ClusterRole::Forwarder
            | ClusterRole::WantAggregator
            | ClusterRole::SyncCoordinator
            | ClusterRole::HighRateSender => self.leader,
        }
    }

    fn holds(self, role: ClusterRole, node_id: &str) -> bool {
        self.holder(role).as_ref().map(AsRef::as_ref) == Some(node_id)
    }
}

#[derive(Debug)]
enum Wire {
    Want(Vec<Filter>),
    Cap(DeliveryKind, DeliveryInterest, DeliveryCaps),
    Event(Value),
    Forward(Value),
    Sequence {
        epoch: String,
        n: u64,
        event: Value,
    },
    Fetch {
        epoch: String,
        from: u64,
    },
    Sync {
        since: u64,
        until: Option<u64>,
        limit: u32,
    },
    Batch {
        events: Vec<Value>,
        more: bool,
        until: Option<u64>,
    },
}

fn looks_like_mesh(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_INBOUND_BYTES && bytes.windows(TAG.len()).any(|part| part == TAG.as_bytes())
}

fn decode(bytes: &[u8]) -> Option<Wire> {
    if !looks_like_mesh(bytes) {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;
    if object.get("t")?.as_str()? != TAG {
        return None;
    }
    let keys: &[&str] = match object.get("op")?.as_str()? {
        "ev" | "fwd" => &["t", "op", "ev"],
        "seq" => &["t", "op", "ep", "n", "ev"],
        "fetch" => &["t", "op", "ep", "from"],
        "sync" => &["t", "op", "since", "until", "limit"],
        "batch" => &["t", "op", "evs", "more", "until"],
        "want" => &["t", "op", "f"],
        "cap" | "cap2" => &["t", "op", "caps", "all", "f"],
        _ => return None,
    };
    if object.len() != keys.len() || keys.iter().any(|key| !object.contains_key(*key)) {
        return None;
    }
    let until = || match object.get("until")? {
        Value::Null => Some(None),
        value => Some(Some(value.as_u64()?)),
    };
    let epoch = || {
        let ep = object.get("ep")?.as_str()?;
        (ep.len() == 16 && ep.bytes().all(|b| b.is_ascii_hexdigit())).then(|| ep.to_string())
    };
    match object.get("op")?.as_str()? {
        "cap" | "cap2" => {
            // Stage 1 strictly checks op keys and filter fields. Keep cap's
            // exact shape and use a separate report for discovery scopes.
            let kind = if object.get("op")?.as_str()? == "cap" {
                DeliveryKind::Signal
            } else {
                DeliveryKind::Discovery
            };
            if bytes.len() > interest::MAX_DELIVERY_WIRE_BYTES {
                return None;
            }
            let caps = object.get("caps")?.as_array()?;
            if caps.len() > 8
                || caps
                    .iter()
                    .any(|cap| cap.as_str().is_none_or(|s| s.len() > 32))
                || !caps.iter().any(|cap| {
                    cap.as_str()
                        == Some(match kind {
                            DeliveryKind::Signal => "route1",
                            DeliveryKind::Discovery => "route2",
                        })
                })
            {
                return None;
            }
            let all = object.get("all")?.as_bool()?;
            let filters = object.get("f")?.as_array()?;
            if filters.len() > interest::MAX_DELIVERY_FILTERS
                || (all && !filters.is_empty())
                || filters.iter().any(|filter| {
                    !filter.as_object().is_some_and(|fields| {
                        fields.len() == 2 && fields.contains_key("p") && fields.contains_key("d")
                    })
                })
            {
                return None;
            }
            let filters: Vec<DeliveryFilter> =
                serde_json::from_value(object.get("f")?.clone()).ok()?;
            if !DeliveryInterest::bounded(&filters)
                || (kind == DeliveryKind::Discovery
                    && (filters.len() > 1
                        || filters.iter().any(|f| {
                            f.p.is_some() || f.d.as_ref().is_none_or(|d| d.iter().any(|v| v == "*"))
                        })))
            {
                return None;
            }
            Some(Wire::Cap(
                kind,
                if all {
                    DeliveryInterest::All
                } else {
                    DeliveryInterest::Filters(filters)
                },
                DeliveryCaps {
                    origin: caps.iter().any(|cap| cap.as_str() == Some("origin1")),
                    publish: caps.iter().any(|cap| cap.as_str() == Some("publish1")),
                },
            ))
        }
        "want" => {
            let filters = object.get("f")?.as_array()?;
            if bytes.len() > MAX_WIRE_BYTES || filters.len() > interest::MAX_FILTERS {
                return None;
            }
            Some(Wire::Want(
                filters
                    .iter()
                    .map(Filter::parse)
                    .collect::<Result<_, _>>()
                    .ok()?,
            ))
        }
        "ev" => Some(Wire::Event(object.get("ev")?.clone())),
        "fwd" => Some(Wire::Forward(object.get("ev")?.clone())),
        "seq" => {
            let n = object.get("n")?.as_u64()?;
            if n == 0 {
                return None;
            }
            Some(Wire::Sequence {
                epoch: epoch()?,
                n,
                event: object.get("ev")?.clone(),
            })
        }
        "fetch" => {
            let from = object.get("from")?.as_u64()?;
            if from == 0 {
                return None;
            }
            Some(Wire::Fetch {
                epoch: epoch()?,
                from,
            })
        }
        "sync" => Some(Wire::Sync {
            since: object.get("since")?.as_u64()?,
            until: until()?,
            limit: u32::try_from(object.get("limit")?.as_u64()?).ok()?,
        }),
        "batch" => {
            let events = object.get("evs")?.as_array()?;
            if events.is_empty() || events.len() > MAX_PAGE_EVENTS {
                return None;
            }
            Some(Wire::Batch {
                events: events.clone(),
                more: object.get("more")?.as_bool()?,
                until: until()?,
            })
        }
        _ => None,
    }
}

fn event_bytes(event: &Event) -> Option<Vec<u8>> {
    event_envelope(json!({"t": TAG, "op": "ev", "ev": event}))
}

fn filter_json(filter: &Filter) -> Value {
    let mut value = json!({});
    for (key, field) in [
        ("ids", filter.ids.as_ref().map(|v| json!(v))),
        ("authors", filter.authors.as_ref().map(|v| json!(v))),
        ("kinds", filter.kinds.as_ref().map(|v| json!(v))),
        ("since", filter.since.map(|v| json!(v))),
        ("until", filter.until.map(|v| json!(v))),
        ("limit", filter.limit.map(|v| json!(v))),
    ] {
        if let Some(field) = field {
            value[key] = field;
        }
    }
    for (letter, values) in &filter.tags {
        value[format!("#{letter}")] = json!(values);
    }
    value
}

fn want_bytes(filters: &[Filter]) -> Option<Vec<u8>> {
    let encode = |filters: &[Filter]| {
        if filters.len() > interest::MAX_FILTERS {
            return None;
        }
        let values: Vec<_> = filters.iter().map(filter_json).collect();
        // Merged local filters can exceed the individual wire filter's limits.
        // Do not send a report the receiver cannot parse.
        if values.iter().any(|value| Filter::parse(value).is_err()) {
            return None;
        }
        let bytes = serde_json::to_vec(&json!({"t": TAG, "op": "want", "f": values})).ok()?;
        (bytes.len() <= MAX_WIRE_BYTES).then_some(bytes)
    };
    // Without a report the gateway mirrors nothing for our clients; whole
    // rooms are better than that.
    encode(filters).or_else(|| encode(&interest::coarsen(filters)))
}

#[derive(Debug, Clone, Copy, Default)]
struct DeliveryCaps {
    origin: bool,
    /// This relay can publish this kind externally when it is the gateway.
    publish: bool,
}

fn cap_bytes(kind: DeliveryKind, delivery: &DeliveryInterest, flags: DeliveryCaps) -> Vec<u8> {
    let (op, mut caps) = match kind {
        DeliveryKind::Signal => ("cap", vec!["route1", "route2"]),
        DeliveryKind::Discovery => ("cap2", vec!["route2"]),
    };
    if flags.origin {
        caps.push("origin1");
    }
    if flags.publish {
        caps.push("publish1");
    }
    if let DeliveryInterest::Filters(filters) = delivery
        && DeliveryInterest::bounded(filters)
    {
        let bytes = json!({"t": TAG, "op": op, "caps": caps, "all": false, "f": filters})
            .to_string()
            .into_bytes();
        if bytes.len() <= interest::MAX_DELIVERY_WIRE_BYTES {
            return bytes;
        }
    }
    // Escaping can push an otherwise bounded projection past the wire cap.
    // Report wildcard, never a truncated or omitted subscription.
    json!({"t": TAG, "op": op, "caps": caps, "all": true, "f": []})
        .to_string()
        .into_bytes()
}

struct SentDelivery {
    delivery: Arc<DeliveryInterest>,
    at: Instant,
}

fn should_send_delivery(
    last: Option<&SentDelivery>,
    delivery: &DeliveryInterest,
    now: Instant,
) -> bool {
    last.is_none_or(|last| {
        *last.delivery != *delivery || now.saturating_duration_since(last.at) >= INTEREST_REFRESH
    })
}

struct PeerDelivery {
    interest: DeliveryInterest,
    expires: Instant,
    caps: DeliveryCaps,
    replay: Bucket,
}

#[derive(Default)]
struct RoomDelivery {
    sent: HashMap<String, SentDelivery>,
    /// Complete, live reports keyed by authenticated transport sender.
    /// Missing reports always fail open.
    peers: HashMap<String, PeerDelivery>,
}

struct CachedAd {
    event: Arc<Event>,
    bytes: Vec<u8>,
    at: Instant,
}

#[derive(Default)]
struct AdCache {
    entries: VecDeque<CachedAd>,
    bytes: usize,
}

impl AdCache {
    fn prune(&mut self, now: Instant) {
        let wall = now_secs();
        self.entries.retain(|ad| {
            let keep = now.saturating_duration_since(ad.at) < AD_TTL
                && ad.event.created_at.saturating_add(AD_TTL.as_secs()) > wall
                && ad.event.expiration().is_none_or(|expires| expires > wall);
            if !keep {
                self.bytes -= ad.bytes.len();
            }
            keep
        });
    }

    fn remember(&mut self, event: Arc<Event>, now: Instant) {
        if event.kind != interest::DISCOVERY_KIND {
            return;
        }
        self.prune(now);
        let wall = now_secs();
        if event.created_at.saturating_add(AD_TTL.as_secs()) <= wall
            || event.expiration().is_some_and(|expires| expires <= wall)
            || self.entries.iter().any(|ad| ad.event.id == event.id)
        {
            return;
        }
        let Some(bytes) = event_bytes(&event) else {
            return;
        };
        self.bytes += bytes.len();
        self.entries.push_back(CachedAd {
            event,
            bytes,
            at: now,
        });
        while self.entries.len() > AD_CACHE_ENTRIES || self.bytes > AD_CACHE_BYTES {
            if let Some(ad) = self.entries.pop_front() {
                self.bytes -= ad.bytes.len();
            }
        }
    }

    /// Select newly covered ads only, newest first. The per-peer bucket
    /// also bounds repeated report changes, independently of inbound rate.
    fn new_matches(
        &self,
        old: Option<&DeliveryInterest>,
        new: &DeliveryInterest,
        now: Instant,
        budget: &mut Bucket,
    ) -> Vec<Vec<u8>> {
        if old == Some(new) || new.is_empty() {
            return Vec::new();
        }
        let wall = now_secs();
        let mut bytes = 0;
        let mut result = Vec::new();
        for ad in self.entries.iter().rev() {
            if now.saturating_duration_since(ad.at) >= AD_TTL
                || ad.event.created_at.saturating_add(AD_TTL.as_secs()) <= wall
                || ad.event.expiration().is_some_and(|expires| expires <= wall)
                || old.is_some_and(|interest| interest.matches(&ad.event))
                || !new.matches(&ad.event)
            {
                continue;
            }
            if result.len() >= AD_REPLAY_ENTRIES
                || bytes + ad.bytes.len() > AD_REPLAY_BYTES
                || !budget.take(1, 32.0, 4.0, now)
            {
                break;
            }
            bytes += ad.bytes.len();
            result.push(ad.bytes.clone());
        }
        result
    }
}

struct SentInterest {
    aggregator: String,
    filters: Arc<Vec<Filter>>,
    at: Instant,
}

fn should_send_interest(
    last: Option<&SentInterest>,
    aggregator: &str,
    filters: &[Filter],
    now: Instant,
) -> bool {
    let previous = last.filter(|last| last.aggregator == aggregator);
    if filters.is_empty() {
        return previous.is_some_and(|last| !last.filters.is_empty());
    }
    previous.is_none_or(|last| {
        last.filters.as_slice() != filters
            || now.saturating_duration_since(last.at) >= INTEREST_REFRESH
    })
}

fn event_envelope(value: Value) -> Option<Vec<u8>> {
    let bytes = serde_json::to_vec(&value).ok()?;
    if bytes.len() > MAX_WIRE_BYTES {
        debug!("nostr: event too large for mesh replication");
        return None;
    }
    Some(bytes)
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Distribute,
    Forward(String),
    Broadcast,
    Origin(Vec<String>),
    Skip,
}

fn route(forwarder: Option<&str>, self_id: &str, room: &str, origin: &Origin) -> Route {
    if matches!(origin, Origin::MeshDelivery { room: source, .. } if source == room) {
        return Route::Skip;
    }
    match forwarder {
        Some(peer) if peer == self_id => Route::Distribute,
        Some(peer) => {
            if matches!(origin, Origin::Mesh { room: source, peer: sender } if source == room && sender == peer)
            {
                Route::Skip
            } else {
                Route::Forward(peer.to_string())
            }
        }
        None if matches!(origin, Origin::Mesh { room: source, .. } if source == room) => {
            Route::Skip
        }
        None => Route::Broadcast,
    }
}

#[derive(Default)]
struct Ring {
    entries: VecDeque<(u64, Vec<u8>)>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, n: u64, bytes: Vec<u8>) {
        self.bytes += bytes.len();
        self.entries.push_back((n, bytes));
        while self.entries.len() > RING_ENTRIES || self.bytes > RING_BYTES {
            if let Some((_, bytes)) = self.entries.pop_front() {
                self.bytes -= bytes.len();
            }
        }
    }

    fn fetch(&self, from: u64) -> Vec<Vec<u8>> {
        if self.entries.front().is_none_or(|(first, _)| from < *first) {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|(n, _)| *n >= from)
            .take(MAX_PAGE_EVENTS)
            .map(|(_, bytes)| bytes.clone())
            .collect()
    }
}

struct Sequencer {
    epoch: String,
    last: u64,
    ring: Ring,
}

impl Sequencer {
    fn new() -> Self {
        Self {
            epoch: format!("{:016x}", rand::random::<u64>()),
            last: 0,
            ring: Ring::default(),
        }
    }

    fn issue(&mut self, event: &Event) -> Option<Vec<u8>> {
        let n = self.last.checked_add(1)?;
        let bytes =
            event_envelope(json!({"t": TAG, "op": "seq", "ep": self.epoch, "n": n, "ev": event}))?;
        self.last = n;
        self.ring.push(n, bytes.clone());
        Some(bytes)
    }

    fn fetch(&self, sequencing: bool, epoch: &str, from: u64) -> Vec<Vec<u8>> {
        if sequencing && epoch == self.epoch {
            self.ring.fetch(from)
        } else {
            Vec::new()
        }
    }
}

struct PendingFetch {
    next: u64,
    end: u64,
    seen: BTreeSet<u64>,
    deadline: Instant,
    resync: bool,
}

#[derive(Default)]
struct Tracker {
    epoch: Option<String>,
    next: u64,
    last: u64,
    fetch: Option<PendingFetch>,
}

#[derive(Debug, PartialEq, Eq)]
enum TrackerAction {
    None,
    Sync,
    Fetch(u64),
}

impl Tracker {
    fn on_seq(&mut self, epoch: &str, n: u64, now: Instant) -> TrackerAction {
        if self.epoch.as_deref() != Some(epoch) {
            self.epoch = Some(epoch.to_string());
            self.next = n.saturating_add(1);
            self.last = n;
            self.fetch = None;
            return TrackerAction::Sync;
        }
        if let Some(fetch) = &mut self.fetch {
            if n >= fetch.next && n <= fetch.end && fetch.seen.len() < MAX_PAGE_EVENTS {
                fetch.seen.insert(n);
                while fetch.seen.remove(&fetch.next) {
                    fetch.next += 1;
                }
            }
            // A second gap cannot start another fetch while this one is in flight.
            // Keep its timeout armed so a sync also repairs that later gap.
            fetch.resync |= n > self.next;
            if fetch.next > fetch.end && !fetch.resync {
                self.fetch = None;
            }
        }
        if n < self.next {
            return TrackerAction::None;
        }
        let missing = self.next;
        self.next = n.saturating_add(1);
        self.last = n;
        if n > missing && self.fetch.is_none() {
            self.fetch = Some(PendingFetch {
                next: missing,
                end: n - 1,
                seen: BTreeSet::new(),
                deadline: now + FETCH_TIMEOUT,
                resync: false,
            });
            TrackerAction::Fetch(missing)
        } else {
            TrackerAction::None
        }
    }

    fn expired(&mut self, now: Instant) -> bool {
        if self
            .fetch
            .as_ref()
            .is_some_and(|fetch| now >= fetch.deadline)
        {
            self.fetch = None;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct RoomState {
    leader: Option<String>,
    sequencer: Option<Sequencer>,
    tracker: Tracker,
    aggregate: bool,
    /// Unix seconds a leader was last known in this room.
    leader_seen_at: Option<u64>,
    /// `since` of the catch-up sync after the latest leader change.
    catch_up: Option<u64>,
    interest_sent: Option<SentInterest>,
    /// Transport senders with live interest, bounded per room by MAX_PEERS.
    interest_peers: HashMap<String, Instant>,
    delivery: [RoomDelivery; 2],
    /// When peers (re)connected, kept for `REPORT_GRACE`.
    connected: HashMap<String, Instant>,
}

enum ForwardSend {
    Broadcast {
        bytes: Vec<u8>,
        fallback: bool,
    },
    Routed {
        bytes: Vec<u8>,
        peers: Vec<String>,
        skipped: usize,
    },
}

impl RoomState {
    // Use the room's cached election snapshot while holding the cluster lock.
    fn roles(&self) -> RoleAssignment<&str> {
        RoleAssignment::new(self.leader.as_deref())
    }

    fn update(&mut self, leader: Option<String>, self_id: &str, now: u64) -> bool {
        let previous_seen = self.leader_seen_at;
        if RoleAssignment::new(leader.as_deref())
            .holder(ClusterRole::Sequencer)
            .is_some()
        {
            self.leader_seen_at = Some(now);
        }
        if self.leader == leader {
            return false;
        }
        // For now all roles change together on an election transition.
        self.catch_up = Some(previous_seen.unwrap_or(now).saturating_sub(CATCH_UP_MARGIN));
        self.interest_sent = None;
        // Reports are room-wide, not tied to the elected leader. Force a
        // fresh send (including to a newly elected legacy leader).
        for report in &mut self.delivery {
            report.sent.clear();
            // Legacy reports may have been addressed only to this node
            // when it previously led; they are not room-wide snapshots.
            report.peers.retain(|_, peer| peer.caps.origin);
        }
        self.leader = leader;
        self.tracker = Tracker::default();
        let roles = self.roles();
        let sequencing = roles.holds(ClusterRole::Sequencer, self_id);
        let aggregate = roles.holds(ClusterRole::SyncCoordinator, self_id);
        self.sequencer = sequencing.then(Sequencer::new);
        self.aggregate = aggregate;
        sequencing
    }

    fn receive_delivery(
        &mut self,
        kind: DeliveryKind,
        from: &str,
        delivery: DeliveryInterest,
        caps: DeliveryCaps,
        now: Instant,
        ads: &AdCache,
        replay_allowed: bool,
    ) -> Vec<Vec<u8>> {
        let peers = &mut self.delivery[kind as usize].peers;
        if !peers.contains_key(from) && peers.len() >= MAX_PEERS {
            peers.retain(|_, report| now < report.expires);
            if peers.len() >= MAX_PEERS {
                return Vec::new();
            }
        }
        let previous = peers.remove(from);
        let old = previous.as_ref().filter(|report| now < report.expires);
        let mut budget = previous
            .as_ref()
            .map(|p| p.replay.clone())
            .unwrap_or_else(|| Bucket::new(32.0, now));
        let replay = if kind == DeliveryKind::Discovery && replay_allowed {
            ads.new_matches(old.map(|p| &p.interest), &delivery, now, &mut budget)
        } else {
            Vec::new()
        };
        peers.insert(
            from.to_string(),
            PeerDelivery {
                interest: delivery,
                expires: now + INTEREST_TTL,
                caps,
                replay: budget,
            },
        );
        replay
    }

    /// None means use the existing forwarding path. Only an admitted room with
    /// a known forwarder and no legacy relays can skip that path. A peer that
    /// just connected gets the event unconditionally until its report lands,
    /// so one join does not send the whole room through the forwarder.
    fn origin_send(
        &self,
        event: &Event,
        peers: &[String],
        self_id: &str,
        now: Instant,
    ) -> Option<Vec<String>> {
        let kind = DeliveryKind::of(event.kind)?;
        let roles = self.roles();
        let forwarder = roles.holder(ClusterRole::Forwarder)?;
        if forwarder != self_id && !peers.iter().any(|peer| peer == forwarder) {
            return None;
        }
        let gateway = roles.holder(ClusterRole::UpstreamGateway);
        let reports = &self.delivery[kind as usize].peers;
        let mut selected = Vec::new();
        for peer in peers {
            let Some(report) = reports.get(peer).filter(|report| now < report.expires) else {
                let at = self.connected.get(peer)?;
                if now.saturating_duration_since(*at) >= REPORT_GRACE {
                    return None;
                }
                selected.push(peer.clone());
                continue;
            };
            if !report.caps.origin {
                return None;
            }
            if report.interest.matches(event)
                || (gateway == Some(peer.as_str()) && report.caps.publish)
            {
                selected.push(peer.clone());
            }
        }
        Some(selected)
    }

    fn forward_send(
        &mut self,
        event: &Event,
        peers: Vec<String>,
        now: Instant,
    ) -> Option<ForwardSend> {
        let Some(kind) = DeliveryKind::of(event.kind) else {
            // Stored events still combine forwarding with sequencing. Routed
            // events below do not need the sequence state.
            let sequence = self.sequencer.as_mut()?;
            return Some(ForwardSend::Broadcast {
                bytes: sequence.issue(event)?,
                fallback: false,
            });
        };
        // Ephemeral signaling messages must not consume a room sequence
        // number (nor enter the replay ring): skipped followers see no gaps.
        let bytes = event_bytes(event)?;
        let total = peers.len();
        let peers: Vec<_> = peers
            .into_iter()
            .filter(|peer| {
                self.delivery[kind as usize]
                    .peers
                    .get(peer)
                    .is_none_or(|report| now >= report.expires || report.interest.matches(event))
            })
            .collect();
        let skipped = total - peers.len();
        if skipped == 0 {
            // No selective benefit: keep the efficient room broadcast,
            // including old relays and peers still advertising interest.
            Some(ForwardSend::Broadcast {
                bytes,
                fallback: true,
            })
        } else {
            Some(ForwardSend::Routed {
                bytes,
                peers,
                skipped,
            })
        }
    }

    fn on_seq(
        &mut self,
        sequencer: Option<&str>,
        from: &str,
        epoch: &str,
        n: u64,
        now: Instant,
    ) -> TrackerAction {
        if sequencer == Some(from) {
            self.tracker.on_seq(epoch, n, now)
        } else {
            TrackerAction::None
        }
    }
}

fn sync_bytes(since: u64, until: Option<u64>) -> Vec<u8> {
    json!({"t": TAG, "op": "sync", "since": since, "until": until,
        "limit": MAX_PAGE_EVENTS})
    .to_string()
    .into_bytes()
}

const BATCH_PREFIX: &[u8] = b"{\"t\":\"mistl-nostr-v1\",\"op\":\"batch\",\"evs\":[";

fn batch_suffix(more: bool, until: Option<u64>) -> Vec<u8> {
    format!(
        "],\"more\":{more},\"until\":{}}}",
        until
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".into())
    )
    .into_bytes()
}

fn finish_batch(events: &[Vec<u8>], more: bool, until: Option<u64>) -> Vec<u8> {
    let mut bytes = BATCH_PREFIX.to_vec();
    for (index, event) in events.iter().enumerate() {
        if index != 0 {
            bytes.push(b',');
        }
        bytes.extend_from_slice(event);
    }
    bytes.extend(batch_suffix(more, until));
    bytes
}

/// Intermediate fragments use `more: true, until: null`; only the final
/// fragment carries a page cursor (or `more: false`). No empty batches are sent.
fn pack_batches(events: &[Event], full: bool) -> Vec<Vec<u8>> {
    let until = full
        .then(|| events.iter().map(|event| event.created_at).min())
        .flatten();
    let overhead = BATCH_PREFIX.len()
        + batch_suffix(true, None)
            .len()
            .max(batch_suffix(full, until).len());
    let mut batches = Vec::new();
    let mut chunk = Vec::new();
    let mut size = overhead;
    for event in events {
        if event_bytes(event).is_none() {
            continue;
        }
        let Ok(bytes) = serde_json::to_vec(event) else {
            continue;
        };
        if overhead + bytes.len() > MAX_WIRE_BYTES {
            debug!(id = %event.id, "nostr: event too large for mesh batch envelope");
            continue;
        }
        let comma = usize::from(!chunk.is_empty());
        if size + comma + bytes.len() > MAX_WIRE_BYTES {
            batches.push(finish_batch(&chunk, true, None));
            chunk.clear();
            size = overhead;
        }
        size += usize::from(!chunk.is_empty()) + bytes.len();
        chunk.push(bytes);
    }
    if !chunk.is_empty() {
        batches.push(finish_batch(&chunk, full, until));
    }
    batches
}

#[derive(Clone)]
struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl Bucket {
    fn new(cap: f64, now: Instant) -> Self {
        Self {
            tokens: cap,
            updated: now,
        }
    }

    fn take(&mut self, count: usize, cap: f64, refill: f64, now: Instant) -> bool {
        self.tokens = (self.tokens
            + now.saturating_duration_since(self.updated).as_secs_f64() * refill)
            .min(cap);
        self.updated = now;
        if self.tokens < count as f64 {
            return false;
        }
        self.tokens -= count as f64;
        true
    }
}

struct PeerRate {
    events: Bucket,
    high_rate_events: Bucket,
    syncs: Bucket,
    last: Instant,
}

#[derive(Default)]
struct Rates(HashMap<Peer, PeerRate>);

impl Rates {
    fn take(&mut self, key: &Peer, count: usize, sync: bool, now: Instant) -> bool {
        self.take_budget(key, count, sync, false, now)
    }

    fn take_budget(
        &mut self,
        key: &Peer,
        count: usize,
        sync: bool,
        high_rate_sender: bool,
        now: Instant,
    ) -> bool {
        if !self.0.contains_key(key) && self.0.len() >= MAX_PEERS {
            self.0
                .retain(|_, rate| now.saturating_duration_since(rate.last) < PEER_IDLE);
            if self.0.len() >= MAX_PEERS {
                return false;
            }
        }
        let rate = self.0.entry(key.clone()).or_insert_with(|| PeerRate {
            events: Bucket::new(2000.0, now),
            high_rate_events: Bucket::new(16000.0, now),
            syncs: Bucket::new(3.0, now),
            last: now,
        });
        rate.last = now;
        if sync {
            rate.syncs.take(count, 3.0, 0.1, now)
        } else if high_rate_sender {
            rate.high_rate_events.take(count, 16000.0, 1600.0, now)
        } else {
            rate.events.take(count, 2000.0, 200.0, now)
        }
    }
}

struct Session {
    since: u64,
    until: Option<u64>,
    pages: usize,
    events: usize,
    page_events: usize,
    deadline: Instant,
    /// A continuation waits for the remote sync bucket to refill.
    due: Option<Instant>,
}

impl Session {
    fn new(since: u64, now: Instant) -> Self {
        Self {
            since,
            until: None,
            pages: 0,
            events: 0,
            page_events: 0,
            deadline: now + SESSION_TTL,
            due: None,
        }
    }

    fn accept(&mut self, count: usize, now: Instant) -> bool {
        if now >= self.deadline
            || self.due.is_some()
            || self.pages >= MAX_SESSION_PAGES
            || self.events + count > MAX_SESSION_EVENTS
            || self.page_events + count > MAX_PAGE_EVENTS
        {
            return false;
        }
        self.events += count;
        self.page_events += count;
        true
    }

    fn finish(&mut self, more: bool, until: Option<u64>, now: Instant) -> bool {
        self.pages += 1;
        let Some(until) = until.filter(|cursor| {
            *cursor >= self.since && self.until.is_none_or(|previous| *cursor < previous)
        }) else {
            return false;
        };
        if !more || self.pages >= MAX_SESSION_PAGES || self.events >= MAX_SESSION_EVENTS {
            return false;
        }
        self.until = Some(until);
        self.page_events = 0;
        self.due = Some(now + SYNC_SPACING);
        self.deadline = now + SYNC_SPACING + SESSION_TTL;
        true
    }
}

struct Inbound {
    room: String,
    from: String,
    bytes: Vec<u8>,
}
struct Reply {
    room: String,
    peer: String,
    bytes: Vec<u8>,
}

struct Inner {
    relay: Arc<Relay>,
    rooms: Vec<String>,
    node_id: String,
    consensus: HashMap<String, Arc<RelayConsensus>>,
    cluster: Mutex<HashMap<String, RoomState>>,
    interest_changed: Notify,
    delivery_changed: Notify,
    ads: Mutex<AdCache>,
    gateway: watch::Sender<bool>,
    runtime: Handle,
    inbound: mpsc::Sender<Inbound>,
    active: AtomicBool,
    rates: Mutex<Rates>,
    sessions: Mutex<HashMap<Peer, Session>>,
    /// Pending initial syncs: peer -> (next attempt, give up at).
    joins: Mutex<HashMap<Peer, (Instant, Instant)>>,
    sent: AtomicU64,
    received: AtomicU64,
    forwarded: AtomicU64,
    sync_requests: AtomicU64,
    sync_served: AtomicU64,
    routed_deliveries: AtomicU64,
    skipped_peers: AtomicU64,
    fallback_broadcasts: AtomicU64,
    discovery_routed: AtomicU64,
    discovery_skipped: AtomicU64,
    discovery_fallback_broadcasts: AtomicU64,
    origin_routed: AtomicU64,
    origin_fallback: AtomicU64,
    replayed_ads: AtomicU64,
}

fn admitted(room: &str, peer: &str) -> bool {
    crate::net::peer_auth::admitted_did(room, peer).is_some()
}

impl Inner {
    fn new(relay: Arc<Relay>, rooms: Vec<String>, inbound: mpsc::Sender<Inbound>) -> Self {
        let cluster = rooms
            .iter()
            .map(|room| (room.clone(), RoomState::default()))
            .collect();
        Self {
            relay,
            rooms,
            node_id: String::new(),
            consensus: HashMap::new(),
            cluster: Mutex::new(cluster),
            interest_changed: Notify::new(),
            delivery_changed: Notify::new(),
            ads: Mutex::new(AdCache::default()),
            gateway: watch::channel(false).0,
            runtime: Handle::current(),
            inbound,
            active: AtomicBool::new(true),
            rates: Mutex::new(Rates::default()),
            sessions: Mutex::new(HashMap::new()),
            joins: Mutex::new(HashMap::new()),
            sent: AtomicU64::new(0),
            received: AtomicU64::new(0),
            forwarded: AtomicU64::new(0),
            sync_requests: AtomicU64::new(0),
            sync_served: AtomicU64::new(0),
            routed_deliveries: AtomicU64::new(0),
            skipped_peers: AtomicU64::new(0),
            fallback_broadcasts: AtomicU64::new(0),
            discovery_routed: AtomicU64::new(0),
            discovery_skipped: AtomicU64::new(0),
            discovery_fallback_broadcasts: AtomicU64::new(0),
            origin_routed: AtomicU64::new(0),
            origin_fallback: AtomicU64::new(0),
            replayed_ads: AtomicU64::new(0),
        }
    }

    fn leader(&self, room: &str) -> Option<String> {
        self.consensus
            .get(room)
            .and_then(|consensus| consensus.leader())
    }

    // Live election snapshot, for decisions that already read consensus.
    fn roles(&self, room: &str) -> RoleAssignment<String> {
        RoleAssignment::new(self.leader(room))
    }

    fn refresh_room(&self, room: &str) {
        self.update_room(room, self.leader(room));
        self.gateway.send_if_modified(|gateway| {
            let value = self.active.load(Ordering::Acquire)
                && self.consensus.values().any(|consensus| {
                    RoleAssignment::new(consensus.leader())
                        .holds(ClusterRole::UpstreamGateway, &self.node_id)
                });
            if *gateway == value {
                false
            } else {
                *gateway = value;
                true
            }
        });
    }

    fn update_room(&self, room: &str, leader: Option<String>) {
        let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
        if let Some(state) = cluster.get_mut(room) {
            let changed = state.leader != leader;
            state.update(leader, &self.node_id, now_secs());
            if !state
                .roles()
                .holds(ClusterRole::WantAggregator, &self.node_id)
            {
                self.clear_peer_interest(room, state);
            }
            if changed {
                self.interest_changed.notify_one();
                self.delivery_changed.notify_waiters();
            }
        }
    }

    fn delivery_caps(&self, kind: DeliveryKind) -> DeliveryCaps {
        let cfg = self.relay.cfg();
        let kind = match kind {
            DeliveryKind::Signal => interest::ROUTED_KIND,
            DeliveryKind::Discovery => interest::DISCOVERY_KIND,
        };
        DeliveryCaps {
            origin: cfg.origin_routing,
            // Match upstream::Connection::publishes, including explicit
            // relays carrying the bridge when upstream_publish is false.
            publish: (!cfg.upstreams.is_empty() && cfg.upstream_publish)
                || (cfg.signaling_bridge && cfg.mirror_kinds.contains(&kind)),
        }
    }

    fn receive_delivery(
        &self,
        kind: DeliveryKind,
        room: &str,
        from: &str,
        delivery: DeliveryInterest,
        caps: DeliveryCaps,
        now: Instant,
    ) -> Vec<Reply> {
        let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
        let Some(state) = cluster.get_mut(room).filter(|_| self.running_in(room)) else {
            return Vec::new();
        };
        // Legacy peers only expect delivery from the leader. A capable
        // peer can receive replay directly from any relay in the room.
        let replay_allowed =
            caps.origin || state.roles().holds(ClusterRole::Forwarder, &self.node_id);
        state
            .receive_delivery(
                kind,
                from,
                delivery,
                caps,
                now,
                &self.ads.lock().expect("nostr mesh ad cache poisoned"),
                replay_allowed,
            )
            .into_iter()
            .map(|bytes| Reply {
                room: room.to_string(),
                peer: from.to_string(),
                bytes,
            })
            .collect()
    }

    /// A reconnect can mean a restarted relay (possibly an older version).
    /// Do not reuse its previous connection's selective report.
    fn forget_delivery(&self, room: &str, peer: &str, connected: Option<Instant>) {
        let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
        if let Some(state) = cluster.get_mut(room) {
            for report in &mut state.delivery {
                report.peers.remove(peer);
                report.sent.remove(peer);
            }
            state.connected.remove(peer);
            if let Some(now) = connected {
                state
                    .connected
                    .retain(|_, at| now.saturating_duration_since(*at) < REPORT_GRACE);
                if state.connected.len() < MAX_PEERS {
                    state.connected.insert(peer.to_string(), now);
                }
            }
            self.delivery_changed.notify_waiters();
        }
    }

    fn clear_peer_interest(&self, room: &str, state: &mut RoomState) {
        for (peer, _) in state.interest_peers.drain() {
            self.relay.set_interest(
                InterestSource::Peer {
                    room: room.to_string(),
                    peer,
                },
                &[],
                None,
            );
        }
    }

    fn receive_interest(&self, room: &str, from: &str, filters: &[Filter], now: Instant) {
        let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
        let Some(state) = cluster.get_mut(room) else {
            return;
        };
        if !self.running_in(room)
            || !state
                .roles()
                .holds(ClusterRole::WantAggregator, &self.node_id)
        {
            return;
        }
        let nonempty = filters
            .iter()
            .any(|filter| interest::mirrored(filter, &self.relay.cfg().mirror_kinds));
        if nonempty {
            if !state.interest_peers.contains_key(from) && state.interest_peers.len() >= MAX_PEERS {
                return;
            }
            state
                .interest_peers
                .insert(from.to_string(), now + INTEREST_TTL);
        } else {
            state.interest_peers.remove(from);
        }
        self.relay.set_interest(
            InterestSource::Peer {
                room: room.to_string(),
                peer: from.to_string(),
            },
            filters,
            Some(INTEREST_TTL),
        );
    }

    fn prune_interest(&self, now: Instant) {
        self.relay.prune_interest(now);
        self.ads
            .lock()
            .expect("nostr mesh ad cache poisoned")
            .prune(now);
        let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
        for (room, state) in cluster.iter_mut() {
            for delivery in &mut state.delivery {
                delivery.peers.retain(|_, report| now < report.expires);
            }
            state.interest_peers.retain(|peer, expires| {
                if now < *expires {
                    true
                } else {
                    self.relay.set_interest(
                        InterestSource::Peer {
                            room: room.clone(),
                            peer: peer.clone(),
                        },
                        &[],
                        None,
                    );
                    false
                }
            });
        }
    }

    fn since(&self) -> u64 {
        now_secs().saturating_sub(self.relay.cfg().sync_days.saturating_mul(86400))
    }

    /// `since` for a leader-change catch-up in `room` (see [`CATCH_UP_MARGIN`]).
    fn catch_up_since(&self, room: &str) -> u64 {
        let catch_up = self
            .cluster
            .lock()
            .expect("nostr mesh cluster poisoned")
            .get(room)
            .and_then(|state| state.catch_up);
        catch_up
            .unwrap_or_else(|| now_secs().saturating_sub(CATCH_UP_MARGIN))
            .max(self.since())
    }

    fn leadership_replies(&self, room: &str, now: Instant) -> Vec<Reply> {
        self.refresh_room(room);
        let aggregate = {
            let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
            cluster
                .get_mut(room)
                .is_some_and(|state| std::mem::take(&mut state.aggregate))
        };
        if !aggregate {
            return Vec::new();
        }
        let since = self.catch_up_since(room);
        self.consensus
            .get(room)
            .map(|consensus| consensus.relay_peers())
            .unwrap_or_default()
            .into_iter()
            .filter(|peer| peer != &self.node_id && admitted(room, peer))
            .filter_map(|peer| self.begin_sync((room.to_string(), peer), since, now))
            .collect()
    }

    fn running_in(&self, room: &str) -> bool {
        self.active.load(Ordering::Acquire) && self.rooms.iter().any(|joined| joined == room)
    }

    fn room_peers(&self, room: &str) -> Vec<String> {
        crate::net::peer_auth::verified_peers()
            .into_iter()
            .filter(|(joined, peer, did)| {
                joined == room && peer != &self.node_id && crate::net::peer_auth::admitted(did)
            })
            .map(|(_, peer, _)| peer)
            .collect()
    }

    fn plan_route(
        &self,
        state: &RoomState,
        room: &str,
        event: &Event,
        origin: &Origin,
        peers: &[String],
        now: Instant,
    ) -> Route {
        if self.relay.cfg().origin_routing
            && matches!(origin, Origin::Client | Origin::Upstream { .. })
            && DeliveryKind::of(event.kind).is_some()
            // A control-plane member whose transport verification has
            // not landed (or has expired) cannot count as capable.
            && self.consensus.get(room).is_none_or(|consensus| {
                consensus.relay_peers().iter().all(|peer| peer == &self.node_id || peers.contains(peer))
            })
        {
            if let Some(selected) = state.origin_send(event, peers, &self.node_id, now) {
                return Route::Origin(selected);
            }
        }
        route(
            state.roles().holder(ClusterRole::Forwarder),
            &self.node_id,
            room,
            origin,
        )
    }

    fn delivery_report(&self, local: Arc<DeliveryInterest>) -> Arc<DeliveryInterest> {
        // The existing mesh also propagates events across rooms. A relay
        // shared by several rooms is a transit node, so its local clients
        // alone cannot describe who needs events in its other rooms.
        if self.rooms.len() > 1 {
            Arc::new(DeliveryInterest::All)
        } else {
            local
        }
    }

    fn queue_join(&self, room: &str, peer: &str) {
        let Ok(mut joins) = self.joins.try_lock() else {
            return;
        };
        let key = (room.to_string(), peer.to_string());
        if joins.len() < MAX_PEERS {
            joins
                .entry(key)
                .or_insert_with(|| (Instant::now() + JOIN_DELAY, Instant::now() + JOIN_WAIT));
        }
    }

    /// Called before allocating the queued payload; no JSON or crypto here.
    fn gate(
        &self,
        room: &str,
        from: &str,
        bytes: &[u8],
        admitted: &dyn Fn(&str, &str) -> bool,
    ) -> bool {
        if !self.running_in(room) || !looks_like_mesh(bytes) || !admitted(room, from) {
            return false;
        }
        let Ok(mut rates) = self.rates.try_lock() else {
            return false;
        };
        rates.take_budget(
            &(room.to_string(), from.to_string()),
            1,
            false,
            self.roles(room).holds(ClusterRole::HighRateSender, from),
            Instant::now(),
        )
    }

    /// All expensive inbound work runs on the blocking pool, also in tests.
    fn process(
        &self,
        room: &str,
        from: &str,
        bytes: &[u8],
        admitted: &dyn Fn(&str, &str) -> bool,
    ) -> Vec<Reply> {
        if !self.running_in(room) || !admitted(room, from) {
            return Vec::new();
        }
        let Some(wire) = decode(bytes) else {
            return Vec::new();
        };
        let key = (room.to_string(), from.to_string());
        let now = Instant::now();
        match wire {
            Wire::Cap(kind, delivery, caps) => {
                self.refresh_room(room);
                self.receive_delivery(kind, room, from, delivery, caps, now)
            }
            Wire::Want(filters) => {
                self.refresh_room(room);
                self.receive_interest(room, from, &filters, now);
                Vec::new()
            }
            Wire::Event(event) => {
                self.submit(room, from, &event, true);
                Vec::new()
            }
            Wire::Forward(event) => {
                self.submit(room, from, &event, false);
                Vec::new()
            }
            Wire::Sequence { epoch, n, event } => {
                self.submit(room, from, &event, false);
                self.refresh_room(room);
                let action = {
                    let mut cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
                    match cluster.get_mut(room) {
                        Some(state) => {
                            let sequencer = state
                                .roles()
                                .holder(ClusterRole::Sequencer)
                                .map(str::to_string);
                            state.on_seq(sequencer.as_deref(), from, &epoch, n, now)
                        }
                        _ => TrackerAction::None,
                    }
                };
                match action {
                    TrackerAction::None => Vec::new(),
                    TrackerAction::Sync => self
                        .begin_sync(key, self.catch_up_since(room), now)
                        .into_iter()
                        .collect(),
                    TrackerAction::Fetch(first) => vec![Reply {
                        room: room.to_string(),
                        peer: from.to_string(),
                        bytes: json!({"t": TAG, "op": "fetch", "ep": epoch, "from": first})
                            .to_string()
                            .into_bytes(),
                    }],
                }
            }
            Wire::Fetch { epoch, from: first } => {
                if !self
                    .roles(room)
                    .holds(ClusterRole::Sequencer, &self.node_id)
                    || !self
                        .rates
                        .lock()
                        .expect("nostr mesh rates poisoned")
                        .take(&key, 1, true, now)
                {
                    return Vec::new();
                }
                self.refresh_room(room);
                let cluster = self.cluster.lock().expect("nostr mesh cluster poisoned");
                cluster
                    .get(room)
                    .and_then(|state| state.sequencer.as_ref())
                    .map(|sequence| {
                        sequence.fetch(
                            self.roles(room)
                                .holds(ClusterRole::Sequencer, &self.node_id),
                            &epoch,
                            first,
                        )
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .map(|bytes| Reply {
                        room: room.to_string(),
                        peer: from.to_string(),
                        bytes,
                    })
                    .collect()
            }
            Wire::Sync {
                since,
                until,
                limit,
            } => {
                if until.is_some_and(|until| until < since)
                    || !self
                        .rates
                        .lock()
                        .expect("nostr mesh rates poisoned")
                        .take(&key, 1, true, now)
                {
                    return Vec::new();
                }
                let limit = (limit as usize).min(MAX_PAGE_EVENTS);
                if limit == 0 {
                    return Vec::new();
                }
                let events = self.relay.query(
                    &[Filter {
                        since: Some(since),
                        until,
                        limit: Some(limit),
                        ..Filter::default()
                    }],
                    MAX_PAGE_EVENTS,
                    now_secs(),
                );
                self.sync_served.fetch_add(1, Ordering::Relaxed);
                pack_batches(&events, events.len() == limit)
                    .into_iter()
                    .map(|bytes| Reply {
                        room: room.to_string(),
                        peer: from.to_string(),
                        bytes,
                    })
                    .collect()
            }
            Wire::Batch {
                events,
                more,
                until,
            } => {
                let mut sessions = self.sessions.lock().expect("nostr mesh sessions poisoned");
                let Some(session) = sessions.get_mut(&key) else {
                    return Vec::new();
                };
                if !session.accept(events.len(), now) {
                    sessions.remove(&key);
                    return Vec::new();
                }
                // The callback has already charged one token for this message.
                if !self.rates.lock().expect("nostr mesh rates poisoned").take(
                    &key,
                    events.len().saturating_sub(1),
                    false,
                    now,
                ) {
                    sessions.remove(&key);
                    return Vec::new();
                }
                if (!more || until.is_some()) && !session.finish(more, until, now) {
                    sessions.remove(&key);
                }
                drop(sessions);
                for event in events {
                    if !self.running_in(room) {
                        break;
                    }
                    self.submit(room, from, &event, false);
                }
                Vec::new()
            }
        }
    }

    fn submit(&self, room: &str, from: &str, value: &Value, delivered: bool) {
        let Ok(event) = Event::parse(value) else {
            return;
        };
        if self.relay.knows(&event.id) {
            return;
        }
        let origin = if delivered && DeliveryKind::of(event.kind).is_some() {
            Origin::MeshDelivery {
                room: room.to_string(),
                peer: from.to_string(),
            }
        } else {
            Origin::Mesh {
                room: room.to_string(),
                peer: from.to_string(),
            }
        };
        let result = self.relay.submit(event, &origin, now_secs());
        if result.fresh {
            self.received.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn begin_sync(&self, key: Peer, since: u64, now: Instant) -> Option<Reply> {
        let mut sessions = self.sessions.lock().expect("nostr mesh sessions poisoned");
        sessions.retain(|_, session| now < session.deadline);
        if sessions.contains_key(&key) || sessions.len() >= MAX_PEERS {
            return None;
        }
        sessions.insert(key.clone(), Session::new(since, now));
        Some(Reply {
            room: key.0,
            peer: key.1,
            bytes: sync_bytes(since, None),
        })
    }

    fn continuations(&self, now: Instant) -> Vec<Reply> {
        let mut sessions = self.sessions.lock().expect("nostr mesh sessions poisoned");
        sessions.retain(|_, session| now < session.deadline);
        let mut replies = Vec::new();
        for ((room, peer), session) in sessions.iter_mut() {
            if session.due.is_some_and(|due| now >= due) {
                session.due = None;
                session.deadline = now + SESSION_TTL;
                replies.push(Reply {
                    room: room.clone(),
                    peer: peer.clone(),
                    bytes: sync_bytes(session.since, session.until),
                });
            }
        }
        replies
    }

    async fn send(&self, reply: Reply) {
        if !self.running_in(&reply.room) || !admitted(&reply.room, &reply.peer) {
            return;
        }
        let wire = decode(&reply.bytes);
        let is_sync = matches!(wire, Some(Wire::Sync { .. }));
        // Event replies to cap2 are discovery replays.
        let is_replay = matches!(wire, Some(Wire::Event(_)));
        match tokio::time::timeout(
            SEND_TIMEOUT,
            crate::net::send_direct(&reply.room, &reply.peer, reply.bytes),
        )
        .await
        {
            Ok(Ok(())) => {
                if is_sync {
                    self.sync_requests.fetch_add(1, Ordering::Relaxed);
                }
                if is_replay {
                    self.replayed_ads.fetch_add(1, Ordering::Relaxed);
                    self.sent.fetch_add(1, Ordering::Relaxed);
                }
            }
            result => {
                debug!(room = %reply.room, peer = %reply.peer, ?result, "nostr: mesh direct send failed");
                if is_sync {
                    self.sessions
                        .lock()
                        .expect("nostr mesh sessions poisoned")
                        .remove(&(reply.room, reply.peer));
                }
            }
        }
    }
}

fn register() {
    REGISTER.call_once(|| {
        crate::net::register_room_handler(|event, room, from, bytes| {
            let Ok(current) = CURRENT.try_read() else {
                return;
            };
            let Some(inner) = current.as_ref() else {
                return;
            };
            if !inner.running_in(room) {
                return;
            }
            if event == crate::net::EVENT_PEER_CONNECTED {
                // Admission is checked after the DID hello has had time to arrive.
                inner.forget_delivery(room, from, Some(Instant::now()));
                inner.queue_join(room, from);
            } else if event == crate::net::EVENT_PEER_DISCONNECTED {
                inner.forget_delivery(room, from, None);
            } else if event == crate::net::EVENT_RAW && inner.gate(room, from, bytes, &admitted) {
                let _ = inner.inbound.try_send(Inbound {
                    room: room.to_string(),
                    from: from.to_string(),
                    bytes: bytes.to_vec(),
                });
            }
        })
    });
}

async fn receive(inner: Arc<Inner>, mut inbound: mpsc::Receiver<Inbound>) {
    while let Some(message) = inbound.recv().await {
        let worker = inner.clone();
        let result = inner
            .runtime
            .spawn_blocking(move || {
                worker.process(&message.room, &message.from, &message.bytes, &admitted)
            })
            .await;
        match result {
            Ok(replies) => {
                for reply in replies {
                    inner.send(reply).await;
                }
            }
            Err(error) => debug!(%error, "nostr: mesh inbound worker failed"),
        }
    }
}

async fn broadcast(inner: Arc<Inner>, mut outbound: mpsc::Receiver<Fresh>) {
    while let Some(Fresh { event, origin }) = outbound.recv().await {
        let kind = DeliveryKind::of(event.kind);
        if kind == Some(DeliveryKind::Discovery) {
            // Cache before planning any send, so a concurrent scope report
            // either affects the live plan or sees the ad in the cache.
            inner
                .ads
                .lock()
                .expect("nostr mesh ad cache poisoned")
                .remember(event.clone(), Instant::now());
        }
        let (routed, skipped_count, fallback_count) = if kind == Some(DeliveryKind::Discovery) {
            (
                &inner.discovery_routed,
                &inner.discovery_skipped,
                &inner.discovery_fallback_broadcasts,
            )
        } else {
            (
                &inner.routed_deliveries,
                &inner.skipped_peers,
                &inner.fallback_broadcasts,
            )
        };
        for room in &inner.rooms {
            if !inner.running_in(room) {
                return;
            }
            inner.refresh_room(room);
            let peers = if kind.is_some() {
                inner.room_peers(room)
            } else {
                Vec::new()
            };
            let total = peers.len();
            let (decision, forward_send) = {
                let mut cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                let Some(state) = cluster.get_mut(room) else {
                    continue;
                };
                let now = Instant::now();
                let decision = inner.plan_route(state, room, &event, &origin, &peers, now);
                let send = if decision == Route::Distribute {
                    state.forward_send(&event, peers, now)
                } else {
                    None
                };
                (decision, send)
            };
            if kind.is_some()
                && matches!(origin, Origin::Client | Origin::Upstream { .. })
                && inner.relay.cfg().origin_routing
                && !matches!(decision, Route::Origin(_))
            {
                inner.origin_fallback.fetch_add(1, Ordering::Relaxed);
            }
            let (bytes, fallback) = match decision {
                Route::Skip => continue,
                Route::Origin(peers) => {
                    let Some(bytes) = event_bytes(&event) else {
                        continue;
                    };
                    inner.origin_routed.fetch_add(1, Ordering::Relaxed);
                    skipped_count.fetch_add((total - peers.len()) as u64, Ordering::Relaxed);
                    let mut failed = false;
                    for peer in peers {
                        if admitted(room, &peer)
                            && matches!(
                                tokio::time::timeout(
                                    SEND_TIMEOUT,
                                    crate::net::send_direct(room, &peer, bytes.clone())
                                )
                                .await,
                                Ok(Ok(()))
                            )
                        {
                            routed.fetch_add(1, Ordering::Relaxed);
                            inner.sent.fetch_add(1, Ordering::Relaxed);
                        } else {
                            failed = true;
                        }
                    }
                    if !failed {
                        continue;
                    }
                    // The gateway may already have deduped a direct copy.
                    // Broadcast on send failure rather than fwd to it again.
                    inner.origin_fallback.fetch_add(1, Ordering::Relaxed);
                    (Some(bytes), true)
                }
                Route::Distribute => match forward_send {
                    Some(ForwardSend::Broadcast { bytes, fallback }) => (Some(bytes), fallback),
                    Some(ForwardSend::Routed {
                        bytes,
                        peers,
                        skipped,
                    }) => {
                        skipped_count.fetch_add(skipped as u64, Ordering::Relaxed);
                        for peer in peers {
                            if !admitted(room, &peer) {
                                continue;
                            }
                            match tokio::time::timeout(
                                SEND_TIMEOUT,
                                crate::net::send_direct(room, &peer, bytes.clone()),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    routed.fetch_add(1, Ordering::Relaxed);
                                    inner.sent.fetch_add(1, Ordering::Relaxed);
                                }
                                result => {
                                    debug!(%room, %peer, ?result, "nostr: mesh routed send failed")
                                }
                            }
                        }
                        continue;
                    }
                    None => continue,
                },
                Route::Broadcast => (event_bytes(&event), kind.is_some()),
                Route::Forward(peer) => {
                    let Some(bytes) = event_envelope(json!({"t": TAG, "op": "fwd", "ev": &*event}))
                    else {
                        continue;
                    };
                    if admitted(room, &peer)
                        && matches!(
                            tokio::time::timeout(
                                SEND_TIMEOUT,
                                crate::net::send_direct(room, &peer, bytes)
                            )
                            .await,
                            Ok(Ok(()))
                        )
                    {
                        inner.forwarded.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    (event_bytes(&event), kind.is_some())
                }
            };
            if let Some(bytes) = bytes {
                match tokio::time::timeout(SEND_TIMEOUT, crate::net::send_broadcast(room, bytes))
                    .await
                {
                    Ok(Ok(())) => {
                        inner.sent.fetch_add(1, Ordering::Relaxed);
                        if fallback {
                            fallback_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    result => debug!(%room, ?result, "nostr: mesh broadcast failed"),
                }
            }
        }
    }
}

/// Delivery reports include empty interest and are independent of the
/// debounced upstream mirror. Send on local subscription changes, leadership
/// changes and reconnects; refresh even unchanged reports before their TTL.
async fn report_delivery(inner: Arc<Inner>, kind: DeliveryKind) {
    let mut local = inner.relay.local_delivery(kind);
    let mut tick = tokio::time::interval(INTEREST_DEBOUNCE);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = local.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tick.tick() => {},
            _ = inner.delivery_changed.notified() => {},
        }
        if !inner.active.load(Ordering::Acquire) {
            return;
        }
        let delivery = inner.delivery_report(local.borrow_and_update().clone());
        let now = Instant::now();
        let mut encoded = None;
        for room in &inner.rooms {
            inner.refresh_room(room);
            let peers = inner.room_peers(room);
            let pending = {
                let mut cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                let Some(state) = cluster.get_mut(room) else {
                    continue;
                };
                let sent = &mut state.delivery[kind as usize].sent;
                sent.retain(|peer, _| peers.contains(peer));
                let mut pending = peers
                    .into_iter()
                    .filter(|peer| should_send_delivery(sent.get(peer), &delivery, now))
                    .collect::<Vec<_>>();
                // The legacy fallback depends on the leader learning the
                // report too; send to it first when it is remote.
                pending.sort_by_key(|peer| !state.roles().holds(ClusterRole::Forwarder, peer));
                pending
            };
            for peer in pending {
                if !admitted(room, &peer) {
                    continue;
                }
                let bytes = encoded
                    .get_or_insert_with(|| cap_bytes(kind, &delivery, inner.delivery_caps(kind)))
                    .clone();
                if matches!(
                    tokio::time::timeout(SEND_TIMEOUT, crate::net::send_direct(room, &peer, bytes))
                        .await,
                    Ok(Ok(()))
                ) {
                    let mut cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                    if let Some(state) = cluster.get_mut(room) {
                        let sent = &mut state.delivery[kind as usize].sent;
                        if sent.len() < MAX_PEERS || sent.contains_key(&peer) {
                            sent.insert(
                                peer,
                                SentDelivery {
                                    delivery: delivery.clone(),
                                    at: Instant::now(),
                                },
                            );
                        }
                    }
                }
            }
        }
    }
}

async fn watch_leadership(
    inner: Arc<Inner>,
    room: String,
    mut view: watch::Receiver<crate::consensus::ConsensusView>,
) {
    loop {
        // Mark this view observed before reading the live consensus state.
        view.borrow_and_update();
        // Aggregation is sent by the sync loop; transport timeouts must not
        // delay reacting to gateway changes on this watch.
        inner.refresh_room(&room);
        if view.changed().await.is_err() || !inner.running_in(&room) {
            return;
        }
    }
}

async fn report_interest(inner: Arc<Inner>) {
    let mut local = inner.relay.local_interest();
    let mut filters = local.borrow_and_update().clone();
    let mut pending = None;
    let mut tick = tokio::time::interval(INTEREST_DEBOUNCE);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let leadership_changed = tokio::select! {
            changed = local.changed() => {
                if changed.is_err() {
                    return;
                }
                filters = local.borrow_and_update().clone();
                pending = Some(Instant::now() + INTEREST_DEBOUNCE);
                continue;
            }
            _ = tick.tick() => false,
            _ = inner.interest_changed.notified() => true,
        };
        if !inner.active.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let debouncing = pending.is_some_and(|due| now < due);
        if !debouncing {
            pending = None;
        }
        let mut encoded = None;
        for room in &inner.rooms {
            inner.refresh_room(room);
            let aggregator = {
                let cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                let Some(state) = cluster.get(room) else {
                    continue;
                };
                let Some(aggregator) = state
                    .roles()
                    .holder(ClusterRole::WantAggregator)
                    .filter(|id| *id != inner.node_id)
                else {
                    continue;
                };
                // A new leader learns our current interest even during a burst.
                if (debouncing && !(leadership_changed && state.interest_sent.is_none()))
                    || !should_send_interest(
                        state.interest_sent.as_ref(),
                        aggregator,
                        &filters,
                        now,
                    )
                {
                    continue;
                }
                aggregator.to_string()
            };
            if !admitted(room, &aggregator) {
                continue;
            }
            let Some(bytes) = encoded.get_or_insert_with(|| want_bytes(&filters)).as_ref() else {
                debug!(%room, "nostr: local interest exceeds mesh wire limits");
                continue;
            };
            if matches!(
                tokio::time::timeout(
                    SEND_TIMEOUT,
                    crate::net::send_direct(room, &aggregator, bytes.clone()),
                )
                .await,
                Ok(Ok(()))
            ) {
                let mut cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                if let Some(state) = cluster.get_mut(room)
                    && state
                        .roles()
                        .holds(ClusterRole::WantAggregator, &aggregator)
                {
                    state.interest_sent = Some(SentInterest {
                        aggregator,
                        filters: filters.clone(),
                        at: Instant::now(),
                    });
                }
            }
        }
    }
}

async fn synchronize(inner: Arc<Inner>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut next_entropy = Instant::now() + Duration::from_secs(600);
    loop {
        tick.tick().await;
        if !inner.active.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        inner.prune_interest(now);
        for room in &inner.rooms {
            for reply in inner.leadership_replies(room, now) {
                inner.send(reply).await;
            }
            let catch_up = {
                let mut cluster = inner.cluster.lock().expect("nostr mesh cluster poisoned");
                cluster.get_mut(room).and_then(|state| {
                    state
                        .tracker
                        .expired(now)
                        .then(|| {
                            state
                                .roles()
                                .holder(ClusterRole::Sequencer)
                                .map(str::to_string)
                        })
                        .flatten()
                })
            };
            if let Some(peer) = catch_up
                && let Some(reply) = inner.begin_sync(
                    (room.clone(), peer),
                    now_secs().saturating_sub(ENTROPY_WINDOW).max(inner.since()),
                    now,
                )
            {
                inner.send(reply).await;
            }
        }
        let joins: Vec<(Peer, Instant)> = {
            let mut joins = inner.joins.lock().expect("nostr mesh joins poisoned");
            let ready = joins
                .iter()
                .filter(|(_, (due, _))| now >= *due)
                .map(|(key, (_, give_up))| (key.clone(), *give_up))
                .collect::<Vec<_>>();
            for (key, _) in &ready {
                joins.remove(key);
            }
            ready
        };
        for (key, give_up) in joins {
            if admitted(&key.0, &key.1) {
                let preferred = inner
                    .roles(&key.0)
                    .holder(ClusterRole::SyncCoordinator)
                    .filter(|peer| peer != &inner.node_id && admitted(&key.0, peer));
                let key = (key.0, preferred.unwrap_or(key.1));
                if let Some(reply) = inner.begin_sync(key, inner.since(), now) {
                    inner.send(reply).await;
                }
            } else if now < give_up {
                // Not verified yet: the hello usually lands within seconds.
                let mut joins = inner.joins.lock().expect("nostr mesh joins poisoned");
                if joins.len() < MAX_PEERS {
                    joins.insert(key, (now + JOIN_DELAY, give_up));
                }
            }
        }
        for reply in inner.continuations(now) {
            inner.send(reply).await;
        }
        if now >= next_entropy {
            next_entropy = now + Duration::from_secs(600);
            let peers = crate::net::peer_auth::verified_peers();
            for room in &inner.rooms {
                let peer = inner
                    .roles(room)
                    .holder(ClusterRole::SyncCoordinator)
                    .filter(|peer| peer != &inner.node_id && admitted(room, peer))
                    .or_else(|| {
                        peers
                            .iter()
                            .filter(|(joined, peer, _)| joined == room && admitted(room, peer))
                            .choose(&mut rand::thread_rng())
                            .map(|(_, peer, _)| peer.clone())
                    });
                if let Some(peer) = peer
                    && let Some(reply) = inner.begin_sync(
                        (room.clone(), peer),
                        now_secs().saturating_sub(ENTROPY_WINDOW).max(inner.since()),
                        now,
                    )
                {
                    inner.send(reply).await;
                }
            }
        }
    }
}

/// A running room mesh. The permanent handler refers only to `CURRENT`.
pub struct Mesh {
    inner: Arc<Inner>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Mesh {
    /// Joins `rooms`, starts replicating: forwards every event from
    /// `outbound` to the rooms and submits peers' events to `relay`.
    pub async fn start(
        state: &Arc<AppState>,
        relay: Arc<Relay>,
        rooms: Vec<String>,
        outbound: mpsc::Receiver<Fresh>,
    ) -> Result<Arc<Mesh>> {
        let _lifecycle = LIFECYCLE.lock().await;
        if CURRENT
            .read()
            .expect("nostr mesh current poisoned")
            .is_some()
        {
            bail!("nostr: mesh is already running")
        }
        register();
        if rooms.len() > MAX_PEERS {
            bail!("nostr: too many mesh rooms");
        }
        let node_id = crate::identity::current(state).await?.node_id();
        let mut joined = Vec::new();
        let mut consensus = HashMap::new();
        for room in rooms {
            if joined.contains(&room) {
                continue;
            }
            match crate::net::ensure_started(state, RoomUse::Nostr, room.clone()).await {
                Ok(_) => {
                    match RelayConsensus::start_plane(state, room.clone(), Plane::Nostr).await {
                        Ok(instance) => {
                            consensus.insert(room.clone(), instance);
                        }
                        Err(error) => {
                            warn!(%room, %error, "nostr: consensus unavailable, using mesh fallback")
                        }
                    }
                    joined.push(room);
                }
                Err(error) => warn!(%room, %error, "nostr: could not join mesh room"),
            }
        }
        if joined.is_empty() {
            bail!("nostr: could not join any mesh rooms")
        }
        let (tx, rx) = mpsc::channel(256);
        let mut inner = Inner::new(relay, joined, tx);
        inner.node_id = node_id;
        inner.consensus = consensus;
        let inner = Arc::new(inner);
        *CURRENT.write().expect("nostr mesh current poisoned") = Some(inner.clone());
        // Catch connections that predate installation of the current mesh.
        for (room, peer, _) in crate::net::peer_auth::verified_peers() {
            if inner.running_in(&room) {
                inner.queue_join(&room, &peer);
            }
        }
        let mut tasks = vec![
            inner.runtime.spawn(receive(inner.clone(), rx)),
            inner.runtime.spawn(broadcast(inner.clone(), outbound)),
            inner.runtime.spawn(synchronize(inner.clone())),
            inner.runtime.spawn(report_interest(inner.clone())),
            inner
                .runtime
                .spawn(report_delivery(inner.clone(), DeliveryKind::Signal)),
            inner
                .runtime
                .spawn(report_delivery(inner.clone(), DeliveryKind::Discovery)),
        ];
        for (room, consensus) in &inner.consensus {
            tasks.push(inner.runtime.spawn(watch_leadership(
                inner.clone(),
                room.clone(),
                consensus.subscribe(),
            )));
        }
        Ok(Arc::new(Self {
            inner,
            tasks: Mutex::new(tasks),
        }))
    }

    /// Stops replicating and leaves the rooms. Repeated stops are harmless.
    pub async fn stop(&self) {
        let _lifecycle = LIFECYCLE.lock().await;
        if !self.inner.active.swap(false, Ordering::AcqRel) {
            return;
        }
        {
            let mut current = CURRENT.write().expect("nostr mesh current poisoned");
            if current
                .as_ref()
                .is_some_and(|inner| Arc::ptr_eq(inner, &self.inner))
            {
                *current = None;
            }
        }
        let tasks = std::mem::take(&mut *self.tasks.lock().expect("nostr mesh tasks poisoned"));
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        self.inner
            .sessions
            .lock()
            .expect("nostr mesh sessions poisoned")
            .clear();
        self.inner.gateway.send_replace(false);
        {
            let mut cluster = self
                .inner
                .cluster
                .lock()
                .expect("nostr mesh cluster poisoned");
            for (room, state) in cluster.iter_mut() {
                self.inner.clear_peer_interest(room, state);
            }
        }
        for consensus in self.inner.consensus.values() {
            consensus.shutdown().await;
        }
        for room in &self.inner.rooms {
            if let Err(error) = crate::net::leave_room(RoomUse::Nostr, room).await {
                debug!(%room, %error, "nostr: could not leave mesh room");
            }
        }
    }

    /// `true` while this node should act as the cluster's gateway to
    /// external relays (see [`super::upstream`]): it leads at least one of
    /// its rooms.
    pub fn gateway(&self) -> watch::Receiver<bool> {
        self.inner.gateway.subscribe()
    }

    /// Counters and currently admitted peers in each joined room.
    pub fn status(&self) -> Value {
        let peers = crate::net::peer_auth::verified_peers();
        let rooms: Vec<Value> = self
            .inner
            .rooms
            .iter()
            .map(|room| {
                self.inner.refresh_room(room);
                let count = if self.inner.active.load(Ordering::Acquire) {
                    peers
                        .iter()
                        .filter(|(joined, peer, _)| joined == room && admitted(room, peer))
                        .count()
                } else {
                    0
                };
                let consensus = self.inner.consensus.get(room);
                let role = consensus.map(|c| c.role()).unwrap_or(ConsensusRole::Unknown);
                let leader = self.inner.leader(room);
                let members = consensus.map(|c| c.relay_peers().len()).unwrap_or(0);
                let cluster = self.inner.cluster.lock().expect("nostr mesh cluster poisoned");
                let (epoch, seq) = cluster.get(room).map(|state| {
                    if let Some(sequence) = &state.sequencer { (Some(sequence.epoch.clone()), sequence.last) }
                    else { (state.tracker.epoch.clone(), state.tracker.last) }
                }).unwrap_or((None, 0));
                json!({"room": room, "peers": count, "role": role, "leader": leader, "members": members, "epoch": epoch, "seq": seq})
            })
            .collect();
        let (interest_peers, wildcard_reports) = {
            let cluster = self
                .inner
                .cluster
                .lock()
                .expect("nostr mesh cluster poisoned");
            (
                cluster
                    .values()
                    .map(|state| state.interest_peers.len())
                    .sum::<usize>(),
                // Peers that get every event of a kind: too many (or
                // unconstrained) subscriptions to report selectively.
                cluster
                    .values()
                    .flat_map(|state| &state.delivery)
                    .flat_map(|delivery| delivery.peers.values())
                    .filter(|report| report.interest == DeliveryInterest::All)
                    .count(),
            )
        };
        json!({"gateway": *self.inner.gateway.borrow(), "rooms": rooms, "sent": self.inner.sent.load(Ordering::Relaxed),
            "interest_peers": interest_peers,
            "received": self.inner.received.load(Ordering::Relaxed),
            "forwarded": self.inner.forwarded.load(Ordering::Relaxed),
            "routed_deliveries": self.inner.routed_deliveries.load(Ordering::Relaxed),
            "skipped_peers": self.inner.skipped_peers.load(Ordering::Relaxed),
            "fallback_broadcasts": self.inner.fallback_broadcasts.load(Ordering::Relaxed),
            "discovery_routed": self.inner.discovery_routed.load(Ordering::Relaxed),
            "discovery_skipped": self.inner.discovery_skipped.load(Ordering::Relaxed),
            "discovery_fallback_broadcasts": self.inner.discovery_fallback_broadcasts.load(Ordering::Relaxed),
            "origin_routed": self.inner.origin_routed.load(Ordering::Relaxed),
            "origin_fallback": self.inner.origin_fallback.load(Ordering::Relaxed),
            "wildcard_reports": wildcard_reports,
            "replayed_ads": self.inner.replayed_ads.load(Ordering::Relaxed),
            "sync_requests": self.inner.sync_requests.load(Ordering::Relaxed),
            "sync_served": self.inner.sync_served.load(Ordering::Relaxed)})
    }
}

#[cfg(test)]
mod tests {
    use super::super::event::test_event;
    use super::super::store::{Store, StoreLimits};
    use super::interest::DISCOVERY_KIND;
    use super::interest::ROUTED_KIND;
    use super::*;
    use crate::config::NostrConfig;
    use DeliveryKind::{Discovery, Signal};

    #[test]
    fn cluster_roles_follow_the_advisory_leader() {
        for role in [
            ClusterRole::UpstreamGateway,
            ClusterRole::Sequencer,
            ClusterRole::Forwarder,
            ClusterRole::WantAggregator,
            ClusterRole::SyncCoordinator,
            ClusterRole::HighRateSender,
        ] {
            let elected = RoleAssignment::new(Some("elected"));
            assert_eq!(elected.holder(role), Some("elected"));
            assert!(elected.holds(role, "elected"));
            assert!(!elected.holds(role, "other"));

            let unknown = RoleAssignment::<&str>::new(None);
            assert_eq!(unknown.holder(role), None);
            assert!(!unknown.holds(role, "elected"));
        }
    }
    fn cap_bytes(kind: DeliveryKind, delivery: &DeliveryInterest) -> Vec<u8> {
        super::cap_bytes(
            kind,
            delivery,
            DeliveryCaps {
                origin: true,
                publish: false,
            },
        )
    }

    fn event(created_at: u64, content: &str) -> Event {
        test_event(&[1; 32], created_at, 1, vec![], content)
    }

    fn inner(cfg: NostrConfig) -> Inner {
        let store = Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap();
        let relay = Arc::new(Relay::new(cfg, store, None, None, None));
        let (tx, _) = mpsc::channel(256);
        Inner::new(relay, vec!["room".into(), "other".into()], tx)
    }

    fn ingest(inner: &Inner, room: &str, peer: &str, bytes: &[u8]) -> Vec<Reply> {
        if inner.gate(room, peer, bytes, &|_, _| true) {
            inner.process(room, peer, bytes, &|_, _| true)
        } else {
            Vec::new()
        }
    }

    fn batch(events: &[Event], more: bool, until: Option<u64>) -> Vec<u8> {
        json!({"t": TAG, "op": "batch", "evs": events, "more": more, "until": until})
            .to_string()
            .into_bytes()
    }

    fn interest_filter(tag: &str) -> Filter {
        Filter::parse(&json!({"kinds": [25049], "#d": [tag]})).unwrap()
    }

    fn signal_filter(targets: &[&str], scope: &str) -> Filter {
        Filter::parse(&json!({"kinds": [ROUTED_KIND], "#p": targets, "#d": [scope]})).unwrap()
    }

    fn signal(target: &str, scope: &str, content: &str) -> Event {
        test_event(
            &[1; 32],
            now_secs(),
            ROUTED_KIND,
            vec![
                vec!["p".into(), target.into()],
                vec!["d".into(), scope.into()],
            ],
            content,
        )
    }

    fn local_relay(id: &str) -> Inner {
        let relay = Arc::new(Relay::new(
            NostrConfig::default(),
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            None,
            None,
        ));
        let (tx, _) = mpsc::channel(256);
        let mut inner = Inner::new(relay, vec!["room".into()], tx);
        inner.node_id = id.into();
        inner
    }

    fn advertise(leader: &Inner, follower: &Inner, now: Instant) {
        advertise_kind(Signal, leader, follower, now);
    }

    fn advertise_kind(kind: DeliveryKind, leader: &Inner, follower: &Inner, now: Instant) {
        let delivery =
            follower.delivery_report(follower.relay.local_delivery(kind).borrow().clone());
        let bytes = super::cap_bytes(kind, &delivery, follower.delivery_caps(kind));
        assert!(leader.gate("room", &follower.node_id, &bytes, &|_, _| true));
        // The test provides the elected leader, rather than starting Raft.
        let Some(Wire::Cap(decoded_kind, delivery, caps)) = decode(&bytes) else {
            panic!("cap expected")
        };
        assert_eq!(decoded_kind, kind);
        leader.receive_delivery(kind, "room", &follower.node_id, delivery, caps, now);
    }

    fn discovery(scope: &str, content: &str) -> Event {
        test_event(
            &[1; 32],
            now_secs(),
            DISCOVERY_KIND,
            vec![vec!["d".into(), scope.into()]],
            content,
        )
    }

    fn routed_relay(
        id: &str,
        cfg: NostrConfig,
    ) -> (Inner, mpsc::Receiver<Fresh>, mpsc::Receiver<Arc<Event>>) {
        let (mesh_tx, mesh_rx) = mpsc::channel(64);
        let (upstream_tx, upstream_rx) = mpsc::channel(64);
        let relay = Arc::new(Relay::new(
            cfg,
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            Some(mesh_tx),
            Some(upstream_tx),
        ));
        let (tx, _) = mpsc::channel(256);
        let mut inner = Inner::new(relay, vec!["room".into()], tx);
        inner.node_id = id.into();
        (inner, mesh_rx, upstream_rx)
    }

    fn no_bridge() -> NostrConfig {
        NostrConfig {
            signaling_bridge: false,
            ..NostrConfig::default()
        }
    }

    fn origin_plan(
        origin: &Inner,
        event: &Event,
        source: &Origin,
        peers: &[String],
        now: Instant,
    ) -> Route {
        origin.plan_route(
            &origin.cluster.lock().unwrap()["room"],
            "room",
            event,
            source,
            peers,
            now,
        )
    }

    #[tokio::test]
    async fn follower_origin_delivers_directly_without_leader_ingest_or_ev_reforward() {
        let (leader, mut leader_out, _) = routed_relay("leader", no_bridge());
        let (sender, mut sender_out, _) = routed_relay("sender", no_bridge());
        let (target, mut target_out, _) = routed_relay("target", no_bridge());
        for relay in [&leader, &sender, &target] {
            relay.update_room("room", Some("leader".into()));
        }
        target.relay.set_interest(
            InterestSource::Conn(1),
            &[signal_filter(&["target"], "scope")],
            None,
        );
        let now = Instant::now();
        for (a, b) in [
            (&sender, &leader),
            (&sender, &target),
            (&target, &sender),
            (&target, &leader),
            (&leader, &sender),
            (&leader, &target),
        ] {
            advertise_kind(Signal, a, b, now);
        }
        let peers = vec!["leader".into(), "target".into()];
        let mut live = target.relay.subscribe();
        let mut leader_live = leader.relay.subscribe();
        let event = signal("target", "scope", "direct");
        assert!(
            sender
                .relay
                .submit(event.clone(), &Origin::Client, now_secs())
                .fresh
        );
        let fresh = sender_out.try_recv().unwrap();
        let Route::Origin(recipients) =
            origin_plan(&sender, &fresh.event, &fresh.origin, &peers, now)
        else {
            panic!("origin route expected");
        };
        assert_eq!(recipients, ["target"]);
        let bytes = event_bytes(&fresh.event).unwrap();
        assert!(ingest(&target, "room", "sender", &bytes).is_empty());
        assert_eq!(live.try_recv().unwrap().id, event.id);
        let received = target_out.try_recv().unwrap();
        assert!(matches!(received.origin, Origin::MeshDelivery { .. }));
        assert_eq!(
            origin_plan(
                &target,
                &received.event,
                &received.origin,
                &["leader".into(), "sender".into()],
                now
            ),
            Route::Skip
        );
        // Replays and duplicate transport deliveries do not produce another event.
        assert!(ingest(&target, "room", "sender", &bytes).is_empty());
        assert!(target_out.try_recv().is_err());
        assert!(live.try_recv().is_err());
        assert!(leader_live.try_recv().is_err());
        assert!(leader_out.try_recv().is_err());
        assert_eq!(leader.received.load(Ordering::Relaxed), 0);
        assert!(!leader.relay.knows(&event.id));
    }

    #[tokio::test]
    async fn origin_requires_all_current_reports_and_flag_for_each_kind() {
        let (sender, _, _) = routed_relay("sender", no_bridge());
        let (leader, _, _) = routed_relay("leader", no_bridge());
        let (target, _, _) = routed_relay("target", no_bridge());
        sender.update_room("room", Some("leader".into()));
        target.relay.set_interest(
            InterestSource::Conn(1),
            &[
                signal_filter(&["target"], "scope"),
                interest_filter("scope"),
            ],
            None,
        );
        let peers = vec!["leader".into(), "target".into()];
        let now = Instant::now();
        for (kind, event) in [
            (Signal, signal("target", "scope", "signal")),
            (Discovery, discovery("scope", "ad")),
        ] {
            let plan = |at| origin_plan(&sender, &event, &Origin::Client, &peers, at);
            let fallback = Route::Forward("leader".into());
            advertise_kind(kind, &sender, &leader, now);
            assert_eq!(plan(now), fallback); // no target report
            // Legacy decoder accepts the same caps shape, but no origin1.
            let report = target.delivery_report(target.relay.local_delivery(kind).borrow().clone());
            let legacy = super::cap_bytes(kind, &report, DeliveryCaps::default());
            let Some(Wire::Cap(_, report, flags)) = decode(&legacy) else {
                panic!("legacy cap");
            };
            sender.receive_delivery(kind, "room", "target", report, flags, now);
            assert_eq!(plan(now), fallback);
            advertise_kind(kind, &sender, &target, now);
            assert_eq!(plan(now), Route::Origin(vec!["target".into()]));
            assert_eq!(
                origin_plan(
                    &sender,
                    &event,
                    &Origin::Client,
                    &["leader".into(), "target".into(), "unknown".into()],
                    now
                ),
                fallback
            );
            advertise_kind(kind, &sender, &leader, now + INTEREST_TTL);
            assert_eq!(plan(now + INTEREST_TTL), fallback); // stale target, fresh gateway
            advertise_kind(kind, &sender, &target, now + INTEREST_TTL);
            assert_eq!(
                plan(now + INTEREST_TTL),
                Route::Origin(vec!["target".into()])
            );
            sender.forget_delivery("room", "target", None);
            assert_eq!(plan(now + INTEREST_TTL), fallback);
        }
        let (disabled, _, _) = routed_relay(
            "disabled",
            NostrConfig {
                origin_routing: false,
                ..no_bridge()
            },
        );
        disabled.update_room("room", Some("leader".into()));
        advertise_kind(Signal, &disabled, &leader, now);
        advertise_kind(Signal, &disabled, &target, now);
        assert!(!disabled.delivery_caps(Signal).origin);
        assert_eq!(
            origin_plan(
                &disabled,
                &signal("target", "scope", "disabled"),
                &Origin::Client,
                &peers,
                now
            ),
            Route::Forward("leader".into())
        );
    }

    /// A joining relay is verified before its first report lands. Until then
    /// it gets events directly; a relay that never reports is legacy.
    #[tokio::test]
    async fn newly_connected_peer_does_not_disable_origin_routing() {
        let (sender, _, _) = routed_relay("sender", no_bridge());
        let (leader, _, _) = routed_relay("leader", no_bridge());
        let (joiner, _, _) = routed_relay("joiner", no_bridge());
        sender.update_room("room", Some("leader".into()));
        let peers = vec!["leader".into(), "joiner".into()];
        let now = Instant::now();
        let event = signal("target", "scope", "signal");
        let plan = |at| origin_plan(&sender, &event, &Origin::Client, &peers, at);
        let fallback = Route::Forward("leader".into());
        advertise_kind(Signal, &sender, &leader, now);
        sender.forget_delivery("room", "joiner", Some(now));
        assert_eq!(plan(now), Route::Origin(vec!["joiner".into()]));
        assert_eq!(plan(now + REPORT_GRACE), fallback);
        // Known to be legacy: no grace.
        sender.receive_delivery(
            Signal,
            "room",
            "joiner",
            DeliveryInterest::empty(),
            DeliveryCaps::default(),
            now,
        );
        assert_eq!(plan(now), fallback);
        advertise_kind(Signal, &sender, &joiner, now);
        assert_eq!(plan(now), Route::Origin(Vec::new()));
        // Gone, then still listed as verified: not a join.
        sender.forget_delivery("room", "joiner", None);
        assert_eq!(plan(now), fallback);
        // An unreported gateway is still included (it may publish upstream).
        advertise_kind(Signal, &sender, &joiner, now);
        sender.forget_delivery("room", "leader", Some(now));
        assert_eq!(plan(now), Route::Origin(vec!["leader".into()]));
    }

    /// 30 relays, one event per second; a relay is replaced every 10 s and its
    /// report lands 2 s after it connects.
    #[tokio::test]
    async fn relay_churn_keeps_origin_routing() {
        let (sender, _, _) = routed_relay("sender", no_bridge());
        sender.update_room("room", Some("peer-0".into()));
        let start = Instant::now();
        let mut peers: Vec<String> = (0..29).map(|i| format!("peer-{i}")).collect();
        let report = |peer: &str, at| {
            let flags = DeliveryCaps {
                origin: true,
                publish: false,
            };
            sender.receive_delivery(Signal, "room", peer, DeliveryInterest::empty(), flags, at);
        };
        let (mut direct, mut legacy_rule_direct, mut sends) = (0, 0, 0);
        for second in 0..600u64 {
            let now = start + Duration::from_secs(second);
            if second % 60 == 0 {
                for peer in &peers {
                    report(peer, now);
                }
            }
            let slot = 1 + (second / 10) as usize % 28;
            if second % 10 == 5 {
                sender.forget_delivery("room", &peers[slot], None);
                peers[slot] = format!("joiner-{second}");
                sender.forget_delivery("room", &peers[slot], Some(now));
            } else if second % 10 == 7 {
                report(&peers[slot], now);
            }
            let event = signal("nobody", "scope", "churn");
            if let Route::Origin(selected) =
                origin_plan(&sender, &event, &Origin::Client, &peers, now)
            {
                direct += 1;
                sends += selected.len();
                // Every unreported peer used to send the event to the leader.
                legacy_rule_direct += usize::from(selected.is_empty());
            }
        }
        eprintln!("direct {legacy_rule_direct} -> {direct} of 600, {sends} extra copies");
        assert_eq!((legacy_rule_direct, direct, sends), (480, 600, 120));
    }

    #[tokio::test]
    async fn origin_includes_gateway_for_upstream_publication_even_without_interest() {
        let (sender, _, _) = routed_relay("sender", no_bridge());
        // Different configs are valid: the origin learns the gateway's
        // publish policy from its report, not from its own configuration.
        let (gateway, mut outbound, mut upstream) = routed_relay(
            "gateway",
            NostrConfig {
                upstreams: vec!["ws://relay.example.test".into()],
                upstream_publish: true,
                ..no_bridge()
            },
        );
        let (target, _, _) = routed_relay("target", no_bridge());
        for relay in [&sender, &gateway, &target] {
            relay.update_room("room", Some("gateway".into()));
        }
        target.relay.set_interest(
            InterestSource::Conn(1),
            &[
                signal_filter(&["target"], "scope"),
                interest_filter("scope"),
            ],
            None,
        );
        let peers = vec!["gateway".into(), "target".into()];
        let now = Instant::now();
        for (kind, event) in [
            (Signal, signal("target", "scope", "to upstream")),
            (Discovery, discovery("scope", "to upstream")),
        ] {
            advertise_kind(kind, &sender, &gateway, now);
            advertise_kind(kind, &sender, &target, now);
            assert_eq!(
                origin_plan(&sender, &event, &Origin::Client, &peers, now),
                Route::Origin(peers.clone())
            );
            assert!(ingest(&gateway, "room", "sender", &event_bytes(&event).unwrap()).is_empty());
            assert_eq!(upstream.try_recv().unwrap().id, event.id);
            let received = outbound.try_recv().unwrap();
            assert_eq!(
                origin_plan(
                    &gateway,
                    &received.event,
                    &received.origin,
                    &["sender".into(), "target".into()],
                    now
                ),
                Route::Skip
            );
            // When the gateway itself receives from upstream, no echo to itself.
            advertise_kind(kind, &gateway, &sender, now);
            advertise_kind(kind, &gateway, &target, now);
            let source = Origin::Upstream {
                url: "ws://relay.example.test".into(),
            };
            assert_eq!(
                origin_plan(
                    &gateway,
                    &event,
                    &source,
                    &["sender".into(), "target".into()],
                    now
                ),
                Route::Origin(vec!["target".into()])
            );
        }
        let (bridge, _, _) = routed_relay(
            "bridge",
            NostrConfig {
                upstream_publish: false,
                mirror_kinds: vec![interest::DISCOVERY_KIND],
                ..NostrConfig::default()
            },
        );
        assert!(bridge.delivery_caps(Discovery).publish);
        assert!(!bridge.delivery_caps(Signal).publish);
    }

    #[tokio::test]
    async fn discovery_replay_is_peer_only_new_scope_and_bounded() {
        let (sender, _, _) = routed_relay("sender", no_bridge());
        let (target, _, _) = routed_relay("target", no_bridge());
        let now = Instant::now();
        let mut local = sender.relay.subscribe();
        let ad = discovery("new", "missed");
        let old = discovery("old", "already covered");
        let flags = target.delivery_caps(Discovery);
        let report = |scopes: &[&str]| {
            DeliveryInterest::from_scope_filters(&[Filter::parse(
                &json!({"kinds":[25049], "#d":scopes}),
            )
            .unwrap()])
        };
        // Start on an old scope before the ads were sent.
        let previous = report(&["old"]);
        assert!(
            sender
                .receive_delivery(Discovery, "room", "target", previous, flags, now)
                .is_empty()
        );
        {
            let mut cache = sender.ads.lock().unwrap();
            for event in [&ad, &old, &discovery("other", "irrelevant")] {
                cache.remember(Arc::new(event.clone()), now);
            }
        }
        let bytes = super::cap_bytes(Discovery, &report(&["old", "new"]), flags);
        assert!(
            sender
                .process("room", "denied", &bytes, &|_, _| false)
                .is_empty()
        );
        let replies = ingest(&sender, "room", "target", &bytes);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].peer, "target");
        assert_eq!(replies[0].room, "room");
        assert_eq!(replies[0].bytes, event_bytes(&ad).unwrap());
        assert!(ingest(&sender, "room", "target", &bytes).is_empty());
        assert!(local.try_recv().is_err()); // never a local NIP-01 history replay
        assert_eq!(sender.relay.event_count(), 0);
        let mut live = target.relay.subscribe();
        assert!(ingest(&target, "room", "sender", &replies[0].bytes).is_empty());
        assert_eq!(live.try_recv().unwrap().id, ad.id);

        let mut cache = sender.ads.lock().unwrap();
        for i in 0..AD_CACHE_ENTRIES + 5 {
            cache.remember(Arc::new(discovery("many", &i.to_string())), now);
        }
        assert_eq!(cache.entries.len(), AD_CACHE_ENTRIES);
        assert!(cache.bytes <= AD_CACHE_BYTES);
        drop(cache);
        for _ in 0..2 {
            let replies =
                sender.receive_delivery(Discovery, "room", "target", report(&["many"]), flags, now);
            assert!(replies.len() <= AD_REPLAY_ENTRIES);
            assert!(replies.iter().map(|r| r.bytes.len()).sum::<usize>() <= AD_REPLAY_BYTES);
            sender.receive_delivery(
                Discovery,
                "room",
                "target",
                DeliveryInterest::empty(),
                flags,
                now,
            );
        }
        assert!(
            sender
                .receive_delivery(Discovery, "room", "target", report(&["many"]), flags, now)
                .is_empty()
        ); // exhausted peer bucket
        assert!(
            sender
                .receive_delivery(
                    Discovery,
                    "room",
                    "late",
                    report(&["many"]),
                    flags,
                    now + AD_TTL
                )
                .is_empty()
        );
        sender.ads.lock().unwrap().prune(now + AD_TTL);
        assert!(sender.ads.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn ad_cache_bounds_bytes_and_respects_expiration() {
        let now = Instant::now();
        let wall = now_secs();
        let mut cache = AdCache::default();
        let expired = test_event(
            &[1; 32],
            wall,
            interest::DISCOVERY_KIND,
            vec![
                vec!["d".into(), "scope".into()],
                vec!["expiration".into(), wall.to_string()],
            ],
            "expired",
        );
        cache.remember(Arc::new(expired), now);
        let old = test_event(
            &[1; 32],
            wall.saturating_sub(60),
            interest::DISCOVERY_KIND,
            vec![vec!["d".into(), "scope".into()]],
            "old",
        );
        cache.remember(Arc::new(old), now);
        assert!(cache.entries.is_empty());
        for i in 0..30 {
            cache.remember(
                Arc::new(discovery("scope", &format!("{i}{}", "x".repeat(50_000)))),
                now,
            );
        }
        assert!(cache.bytes <= AD_CACHE_BYTES);
        assert!(cache.entries.len() < 30);
        let replies = cache.new_matches(
            None,
            &DeliveryInterest::All,
            now,
            &mut Bucket::new(32.0, now),
        );
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().map(Vec::len).sum::<usize>() <= AD_REPLAY_BYTES);
    }

    #[test]
    fn mesh_delivery_skips_only_its_source_room_and_config_defaults_on() {
        let from = Origin::MeshDelivery {
            room: "room".into(),
            peer: "sender".into(),
        };
        assert_eq!(route(Some("self"), "self", "room", &from), Route::Skip);
        assert_eq!(route(Some("leader"), "self", "room", &from), Route::Skip);
        assert_eq!(route(None, "self", "room", &from), Route::Skip);
        assert_eq!(
            route(Some("leader"), "self", "other", &from),
            Route::Forward("leader".into())
        );
        assert!(
            serde_json::from_value::<NostrConfig>(json!({}))
                .unwrap()
                .origin_routing
        );
    }

    #[tokio::test]
    async fn twenty_relay_origin_routing_removes_leader_ingest_and_extra_hop() {
        let nodes: Vec<_> = (0..20)
            .map(|i| routed_relay(&format!("peer-{i}"), no_bridge()).0)
            .collect();
        let now = Instant::now();
        for (index, relay) in nodes.iter().enumerate() {
            relay.update_room("room", Some("peer-0".into()));
            relay.relay.set_interest(
                InterestSource::Conn(1),
                &[signal_filter(&[&format!("peer-{index}")], "scope")],
                None,
            );
        }
        let sender = &nodes[1];
        let leader = &nodes[0];
        let peers: Vec<_> = nodes
            .iter()
            .filter(|r| r.node_id != sender.node_id)
            .map(|r| r.node_id.clone())
            .collect();
        for relay in nodes.iter().filter(|r| r.node_id != sender.node_id) {
            advertise_kind(Signal, sender, relay, now);
        }
        for relay in nodes.iter().skip(1) {
            advertise_kind(Signal, leader, relay, now);
        }
        let mut old_sends = 0;
        let mut new_sends = 0;
        for index in 2..20 {
            let target = &nodes[index];
            let event = signal(&target.node_id, "scope", &format!("old {index}"));
            // Stage 1: one fwd to the leader, one routed ev to recipient.
            let bytes = event_envelope(json!({"t":TAG,"op":"fwd","ev":event})).unwrap();
            assert!(ingest(leader, "room", &sender.node_id, &bytes).is_empty());
            let followers: Vec<_> = nodes.iter().skip(1).collect();
            old_sends += 1 + deliver(leader, &followers, &event, now).len();
        }
        assert_eq!(leader.received.load(Ordering::Relaxed), 18);
        for index in 2..20 {
            let target = &nodes[index];
            let event = signal(&target.node_id, "scope", &format!("new {index}"));
            let Route::Origin(recipients) =
                origin_plan(sender, &event, &Origin::Client, &peers, now)
            else {
                panic!("origin route");
            };
            assert_eq!(recipients, [target.node_id.clone()]);
            new_sends += recipients.len();
            assert!(
                ingest(
                    target,
                    "room",
                    &sender.node_id,
                    &event_bytes(&event).unwrap()
                )
                .is_empty()
            );
            assert!(target.relay.knows(&event.id));
            assert!(!leader.relay.knows(&event.id));
        }
        assert_eq!(leader.received.load(Ordering::Relaxed), 18);
        assert_eq!((old_sends, new_sends), (36, 18));
        eprintln!("M=20: leader ingest 1 -> 0; sends per targeted event 2 -> 1");
    }

    // Exercise the production delivery planner, then emulate the room's
    // broadcast/direct transport with real relay inbound handlers.
    fn deliver(leader: &Inner, followers: &[&Inner], event: &Event, now: Instant) -> Vec<String> {
        let peers: Vec<_> = followers
            .iter()
            .map(|follower| follower.node_id.clone())
            .collect();
        let plan = leader
            .cluster
            .lock()
            .unwrap()
            .get_mut("room")
            .unwrap()
            .forward_send(event, peers.clone(), now)
            .unwrap();
        let (bytes, recipients) = match plan {
            ForwardSend::Broadcast { bytes, fallback } => {
                assert!(fallback);
                (bytes, peers)
            }
            ForwardSend::Routed {
                bytes,
                peers: selected,
                skipped,
            } => {
                assert_eq!(skipped, peers.len() - selected.len());
                (bytes, selected)
            }
        };
        assert!(matches!(decode(&bytes), Some(Wire::Event(_))));
        for follower in followers {
            if recipients.contains(&follower.node_id) {
                // The unsequenced event must not trigger sync or fetch.
                assert!(ingest(follower, "room", &leader.node_id, &bytes).is_empty());
            }
        }
        recipients
    }

    #[tokio::test]
    async fn signaling_routes_to_matching_relays_and_preserves_upstream_forwarding() {
        let mut leader = local_relay("x");
        leader.update_room("room", Some("x".into()));
        let (mesh_tx, mut outbound) = mpsc::channel(16);
        let (upstream_tx, mut upstream) = mpsc::channel(16);
        leader.relay = Arc::new(Relay::new(
            NostrConfig::default(),
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            Some(mesh_tx),
            Some(upstream_tx),
        ));
        let y = local_relay("y");
        let z = local_relay("z");
        let w = local_relay("w");
        let followers = [&y, &z, &w];
        let mut y_live = y.relay.subscribe();
        let mut z_live = z.relay.subscribe();
        let mut w_live = w.relay.subscribe();
        let mut leader_live = leader.relay.subscribe();
        let now = Instant::now();
        let sentinel = "broadcast-sentinel";
        for (follower, target) in [(&y, "target"), (&z, "other"), (&w, "third")] {
            follower.relay.set_interest(
                InterestSource::Conn(1),
                &[signal_filter(&[target, sentinel], "scope")],
                None,
            );
            advertise(&leader, follower, now);
        }
        let first = signal("target", "scope", "first");
        let forward = json!({"t": TAG, "op": "fwd", "ev": first}).to_string();
        assert!(ingest(&leader, "room", "w", forward.as_bytes()).is_empty());
        let fresh = outbound.try_recv().unwrap();
        assert_eq!(fresh.event.id, first.id);
        assert_eq!(
            fresh.origin,
            Origin::Mesh {
                room: "room".into(),
                peer: "w".into()
            }
        );
        assert_eq!(
            route(Some("x"), "x", "room", &fresh.origin),
            Route::Distribute
        );
        assert_eq!(upstream.try_recv().unwrap().id, first.id);
        assert_eq!(leader_live.try_recv().unwrap().id, first.id);
        assert_eq!(deliver(&leader, &followers, &fresh.event, now), ["y"]);
        assert_eq!(y_live.try_recv().unwrap().id, first.id);
        assert!(z_live.try_recv().is_err());
        assert!(w_live.try_recv().is_err());
        assert!(!z.relay.knows(&first.id));

        z.relay.set_interest(
            InterestSource::Conn(1),
            &[signal_filter(&["target", sentinel], "scope")],
            None,
        );
        advertise(&leader, &z, now);
        let second = signal("target", "scope", "second");
        assert_eq!(deliver(&leader, &followers, &second, now), ["y", "z"]);
        assert_eq!(y_live.try_recv().unwrap().id, second.id);
        assert_eq!(z_live.try_recv().unwrap().id, second.id);
        assert!(w_live.try_recv().is_err());

        w.relay.set_interest(
            InterestSource::Conn(1),
            &[signal_filter(&["third"], "scope")],
            None,
        );
        advertise(&leader, &w, now);
        let selective_broadcast = signal(sentinel, "scope", "selective broadcast");
        assert_eq!(
            deliver(&leader, &followers, &selective_broadcast, now),
            ["y", "z"]
        );
        assert_eq!(y_live.try_recv().unwrap().id, selective_broadcast.id);
        assert_eq!(z_live.try_recv().unwrap().id, selective_broadcast.id);
        assert!(w_live.try_recv().is_err());
        w.relay.set_interest(
            InterestSource::Conn(1),
            &[signal_filter(&["third", sentinel], "scope")],
            None,
        );
        advertise(&leader, &w, now);
        let broadcast = signal(sentinel, "scope", "broadcast");
        assert_eq!(
            deliver(&leader, &followers, &broadcast, now),
            ["y", "z", "w"]
        );
        assert_eq!(y_live.try_recv().unwrap().id, broadcast.id);
        assert_eq!(z_live.try_recv().unwrap().id, broadcast.id);
        assert_eq!(w_live.try_recv().unwrap().id, broadcast.id);
        // Same target, wrong scope is not a match.
        assert!(
            deliver(
                &leader,
                &followers,
                &signal("target", "wrong", "scope"),
                now
            )
            .is_empty()
        );
        for relay in [&leader, &y, &z, &w] {
            assert_eq!(relay.relay.event_count(), 0);
            assert!(
                relay.cluster.lock().unwrap()["room"]
                    .tracker
                    .fetch
                    .is_none()
            );
        }
        assert_eq!(
            leader.cluster.lock().unwrap()["room"]
                .sequencer
                .as_ref()
                .unwrap()
                .last,
            0
        );
    }

    #[tokio::test]
    async fn signaling_fails_open_for_legacy_missing_expired_wildcard_and_overflow_reports() {
        let leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        let old = local_relay("legacy"); // pre-route1: never sends cap
        let missing = local_relay("missing");
        let expired = local_relay("expired");
        let wildcard = local_relay("wildcard");
        let overflow = local_relay("overflow");
        let skip = local_relay("skip");
        let now = Instant::now();
        for follower in [&expired, &skip] {
            follower.relay.set_interest(
                InterestSource::Conn(1),
                &[signal_filter(&["other"], "scope")],
                None,
            );
        }
        advertise(&leader, &expired, now);
        let later = now + INTEREST_TTL;
        advertise(&leader, &skip, later);
        wildcard
            .relay
            .set_interest(InterestSource::Conn(1), &[Filter::default()], None);
        advertise(&leader, &wildcard, later);
        let filters: Vec<_> = (0..=interest::MAX_DELIVERY_FILTERS)
            .map(|i| signal_filter(&["target"], &format!("scope-{i}")))
            .collect();
        overflow
            .relay
            .set_interest(InterestSource::Conn(1), &filters, None);
        assert_eq!(
            *overflow.relay.local_delivery(Signal).borrow().as_ref(),
            DeliveryInterest::All
        );
        advertise(&leader, &overflow, later);
        let ev = signal("target", "scope", "fallback");
        assert_eq!(
            deliver(
                &leader,
                &[&old, &missing, &expired, &wildcard, &overflow, &skip],
                &ev,
                later
            ),
            ["legacy", "missing", "expired", "wildcard", "overflow"]
        );
        for follower in [&old, &missing, &expired, &wildcard, &overflow] {
            assert!(follower.relay.knows(&ev.id));
        }
        assert!(!skip.relay.knows(&ev.id));
        leader.prune_interest(later);
        assert!(
            !leader.cluster.lock().unwrap()["room"].delivery[Signal as usize]
                .peers
                .contains_key("expired")
        );
    }

    #[tokio::test]
    async fn multi_room_relay_remains_a_transit_peer_even_without_local_interest() {
        let leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        let mut transit = inner(NostrConfig::default());
        transit.node_id = "transit".into();
        let skip = local_relay("skip");
        let now = Instant::now();
        assert!(transit.relay.local_delivery(Signal).borrow().is_empty());
        advertise(&leader, &transit, now);
        advertise(&leader, &skip, now);
        let event = signal("target", "scope", "cross room");
        assert_eq!(
            deliver(&leader, &[&transit, &skip], &event, now),
            ["transit"]
        );
        assert!(transit.relay.knows(&event.id));
        assert_eq!(
            route(
                Some("transit"),
                "transit",
                "other",
                &Origin::Mesh {
                    room: "room".into(),
                    peer: "leader".into()
                }
            ),
            Route::Distribute
        );
    }

    #[tokio::test]
    async fn discovery_routes_rotating_scopes_and_preserves_local_and_gateway_delivery() {
        let mut leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        let (mesh_tx, mut outbound) = mpsc::channel(16);
        let (upstream_tx, mut upstream) = mpsc::channel(16);
        leader.relay = Arc::new(Relay::new(
            NostrConfig::default(),
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            Some(mesh_tx),
            Some(upstream_tx),
        ));
        let rotating = local_relay("rotating");
        let unrelated = local_relay("unrelated");
        let empty = local_relay("empty");
        let filter = Filter::parse(
            &json!({"kinds": [25049], "#d": ["prev", "current", "next"], "since": now_secs() - 60}),
        )
        .unwrap();
        rotating
            .relay
            .set_interest(InterestSource::Conn(1), std::slice::from_ref(&filter), None);
        leader
            .relay
            .set_interest(InterestSource::Conn(1), std::slice::from_ref(&filter), None);
        unrelated.relay.set_interest(
            InterestSource::Conn(1),
            &[interest_filter("other-room")],
            None,
        );
        let followers = [&rotating, &unrelated, &empty];
        let now = Instant::now();
        for follower in followers {
            advertise_kind(Discovery, &leader, follower, now);
        }
        let mut leader_live = leader.relay.subscribe();
        let mut rotating_live = rotating.relay.subscribe();
        let mut empty_live = empty.relay.subscribe();
        let mut unrelated_live = unrelated.relay.subscribe();
        for scope in ["prev", "current", "next"] {
            let event = discovery(scope, scope);
            let forward = json!({"t": TAG, "op": "fwd", "ev": event}).to_string();
            assert!(ingest(&leader, "room", "empty", forward.as_bytes()).is_empty());
            let fresh = outbound.try_recv().unwrap();
            assert_eq!(fresh.event.id, event.id);
            assert_eq!(upstream.try_recv().unwrap().id, event.id);
            let live = leader_live.try_recv().unwrap();
            assert_eq!(live.id, event.id);
            assert!(filter.matches(&live));
            assert_eq!(
                deliver(&leader, &followers, &fresh.event, now),
                ["rotating"]
            );
            let live = rotating_live.try_recv().unwrap();
            assert_eq!(live.id, event.id);
            assert!(filter.matches(&live));
            assert!(empty_live.try_recv().is_err());
            assert!(unrelated_live.try_recv().is_err());
            assert!(!empty.relay.knows(&event.id));
            assert!(!unrelated.relay.knows(&event.id));
        }
        // Gateway-originated events follow the same mesh path, but are not
        // echoed back upstream.
        let event = discovery("current", "upstream");
        assert!(
            leader
                .relay
                .submit(
                    event.clone(),
                    &Origin::Upstream {
                        url: "ws://upstream.test".into()
                    },
                    now_secs()
                )
                .fresh
        );
        let fresh = outbound.try_recv().unwrap();
        assert_eq!(fresh.event.id, event.id);
        assert!(upstream.try_recv().is_err());
        assert_eq!(
            deliver(&leader, &followers, &fresh.event, now),
            ["rotating"]
        );
        rotating
            .relay
            .set_interest(InterestSource::Conn(1), &[], None);
        advertise_kind(Discovery, &leader, &rotating, now);
        assert!(deliver(&leader, &followers, &discovery("next", "withdrawn"), now).is_empty());
        for relay in [&leader, &rotating, &unrelated, &empty] {
            assert_eq!(relay.relay.event_count(), 0);
            assert!(
                relay.cluster.lock().unwrap()["room"]
                    .tracker
                    .fetch
                    .is_none()
            );
        }
        let rooms = leader.cluster.lock().unwrap();
        let sequence = rooms["room"].sequencer.as_ref().unwrap();
        assert_eq!(sequence.last, 0);
        assert!(sequence.ring.entries.is_empty());
    }

    #[tokio::test]
    async fn discovery_fails_open_for_legacy_route1_only_missing_expired_wildcard_and_transit() {
        let leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        let legacy = local_relay("legacy");
        let route1 = local_relay("route1");
        let missing = local_relay("missing-cap2");
        let expired = local_relay("expired");
        let wildcard = local_relay("wildcard");
        let overflow = local_relay("overflow");
        let skip = local_relay("skip");
        let mut transit = inner(NostrConfig::default());
        transit.node_id = "transit".into();
        let now = Instant::now();
        // A genuine stage-1 report has no route2 capability.
        let legacy_cap = json!({"t": TAG, "op": "cap", "caps": ["route1"], "all": false, "f": []});
        let Some(Wire::Cap(Signal, report, caps)) = decode(legacy_cap.to_string().as_bytes())
        else {
            panic!("stage-1 report rejected");
        };
        leader.receive_delivery(
            Signal,
            "room",
            &route1.node_id,
            report,
            caps,
            now + INTEREST_TTL,
        );
        // Advertising route2 in cap without a complete cap2 is also fallback.
        advertise(&leader, &missing, now + INTEREST_TTL);
        advertise_kind(Discovery, &leader, &expired, now);
        let later = now + INTEREST_TTL;
        advertise_kind(Discovery, &leader, &skip, later);
        wildcard
            .relay
            .set_interest(InterestSource::Conn(1), &[Filter::default()], None);
        advertise_kind(Discovery, &leader, &wildcard, later);
        let filters: Vec<_> = (0..=interest::MAX_DELIVERY_VALUES)
            .map(|i| interest_filter(&i.to_string()))
            .collect();
        overflow
            .relay
            .set_interest(InterestSource::Conn(1), &filters, None);
        assert_eq!(
            *overflow.relay.local_delivery(Discovery).borrow().as_ref(),
            DeliveryInterest::All
        );
        advertise_kind(Discovery, &leader, &overflow, later);
        advertise_kind(Discovery, &leader, &transit, later);
        let event = discovery("scope", "fallback");
        assert_eq!(
            deliver(
                &leader,
                &[
                    &legacy, &route1, &missing, &expired, &wildcard, &overflow, &transit, &skip
                ],
                &event,
                later
            ),
            [
                "legacy",
                "route1",
                "missing-cap2",
                "expired",
                "wildcard",
                "overflow",
                "transit"
            ]
        );
        assert!(!skip.relay.knows(&event.id));
        assert!(transit.relay.knows(&event.id));
        leader.prune_interest(later);
        assert!(
            !leader.cluster.lock().unwrap()["room"].delivery[Discovery as usize]
                .peers
                .contains_key("expired")
        );
    }

    #[test]
    fn routed_events_do_not_consume_sequence_or_trigger_fetch() {
        let mut leader = RoomState::default();
        leader.update(Some("leader".into()), "leader", 1);
        let now = Instant::now();
        leader.receive_delivery(
            Signal,
            "other",
            DeliveryInterest::empty(),
            DeliveryCaps::default(),
            now,
            &AdCache::default(),
            false,
        );
        leader.receive_delivery(
            Discovery,
            "other",
            DeliveryInterest::empty(),
            DeliveryCaps::default(),
            now,
            &AdCache::default(),
            false,
        );
        let mut follower = Tracker::default();
        for (expected, kind) in [(1, 1), (2, 2)] {
            let event = test_event(&[1; 32], 1, kind, vec![], "sequenced");
            let Some(ForwardSend::Broadcast {
                bytes,
                fallback: false,
            }) = leader.forward_send(&event, vec!["other".into()], now)
            else {
                panic!("seq expected")
            };
            let Some(Wire::Sequence { epoch, n, .. }) = decode(&bytes) else {
                panic!("seq expected")
            };
            assert_eq!(n, expected);
            assert_eq!(
                follower.on_seq(&epoch, n, now),
                if n == 1 {
                    TrackerAction::Sync
                } else {
                    TrackerAction::None
                }
            );
            for event in [
                signal("target", "scope", "skipped"),
                discovery("scope", "skipped"),
            ] {
                let Some(ForwardSend::Routed {
                    peers,
                    skipped: 1,
                    bytes,
                }) = leader.forward_send(&event, vec!["other".into()], now)
                else {
                    panic!("routed expected")
                };
                assert!(peers.is_empty());
                assert!(matches!(decode(&bytes), Some(Wire::Event(_))));
            }
            let sequence = leader.sequencer.as_ref().unwrap();
            assert_eq!(sequence.last, expected);
            assert_eq!(sequence.ring.entries.len(), expected as usize);
            assert!(follower.fetch.is_none());
        }
    }

    #[tokio::test]
    async fn targeted_signal_leader_sends_one_in_twenty_relay_cluster() {
        let leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        leader.relay.set_interest(
            InterestSource::Conn(1),
            &[signal_filter(&["leader"], "scope")],
            None,
        );
        let now = Instant::now();
        let followers: Vec<_> = (1..20)
            .map(|i| {
                let id = format!("peer-{i}");
                let follower = local_relay(&id);
                follower.relay.set_interest(
                    InterestSource::Conn(1),
                    &[signal_filter(&[&id], "scope")],
                    None,
                );
                advertise(&leader, &follower, now);
                follower
            })
            .collect();
        let refs: Vec<_> = followers.iter().collect();
        // Before route1, every signal used the unchanged sequence broadcast
        // path: one wire copy per other relay, not one per broadcast API call.
        let peers: Vec<_> = refs.iter().map(|relay| relay.node_id.clone()).collect();
        let baseline = peers.len();
        let discovery = test_event(&[1; 32], now_secs(), 1, vec![], "broadcast baseline");
        assert!(matches!(
            leader
                .cluster
                .lock()
                .unwrap()
                .get_mut("room")
                .unwrap()
                .forward_send(&discovery, peers, now),
            Some(ForwardSend::Broadcast {
                fallback: false,
                ..
            })
        ));
        let mut sends = 0;
        for i in 1..20 {
            let target = format!("peer-{i}");
            let recipients = deliver(&leader, &refs, &signal(&target, "scope", &target), now);
            assert_eq!(recipients, [target]);
            sends += recipients.len();
        }
        assert_eq!(baseline, 19);
        assert_eq!(sends, baseline);
        assert!(
            deliver(
                &leader,
                &refs,
                &signal("leader", "scope", "leader target"),
                now
            )
            .is_empty()
        );
        eprintln!(
            "M=20: before={baseline} peer sends/event, after={} peer send/event ({baseline} follower-targeted events); leader-only target=0",
            sends / baseline
        );
    }

    #[tokio::test]
    async fn scope_discovery_leader_sends_two_in_twenty_relay_cluster() {
        let leader = local_relay("leader");
        leader.update_room("room", Some("leader".into()));
        let now = Instant::now();
        let followers: Vec<_> = (1..20)
            .map(|i| {
                let follower = local_relay(&format!("peer-{i}"));
                let scope = if i <= 2 { "scope" } else { "unrelated" };
                follower.relay.set_interest(
                    InterestSource::Conn(1),
                    &[interest_filter(scope)],
                    None,
                );
                follower
            })
            .collect();
        let refs: Vec<_> = followers.iter().collect();
        // Before route2 (stage 1), the sequencer broadcast every ad to every
        // other relay, regardless of local interest.
        let event = discovery("scope", "baseline");
        let mut stage1_sequence = Sequencer::new();
        assert!(matches!(
            decode(&stage1_sequence.issue(&event).unwrap()),
            Some(Wire::Sequence { .. })
        ));
        let baseline = refs.len();
        assert_eq!(deliver(&leader, &refs, &event, now).len(), baseline); // all unreported
        for follower in &refs {
            advertise_kind(Discovery, &leader, follower, now);
        }
        let recipients = deliver(&leader, &refs, &discovery("scope", "routed"), now);
        assert_eq!(recipients, ["peer-1", "peer-2"]);
        assert_eq!(baseline, 19);
        assert_eq!(recipients.len(), 2);
        eprintln!(
            "M=20 discovery: before={baseline} peer sends/ad, after={} peer sends/ad",
            recipients.len()
        );
    }

    #[test]
    fn cap_wire_is_strict_and_bounded_and_encoding_overflow_advertises_all() {
        let precise = DeliveryInterest::from_filters(&[signal_filter(&["target"], "scope")]);
        let bytes = cap_bytes(Signal, &precise);
        assert!(matches!(decode(&bytes), Some(Wire::Cap(Signal, got, _)) if got == precise));
        for report in [DeliveryInterest::All, DeliveryInterest::empty()] {
            assert!(
                matches!(decode(&cap_bytes(Signal, &report)), Some(Wire::Cap(Signal, got, _)) if got == report)
            );
        }
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let mut extra = value.clone();
        extra["peer"] = json!("claimed-sender");
        assert!(decode(extra.to_string().as_bytes()).is_none());
        for key in value.as_object().unwrap().keys() {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(decode(missing.to_string().as_bytes()).is_none());
        }
        for (key, bad) in [
            ("caps", json!(["route2"])),
            ("caps", json!(["route1", 1])),
            ("caps", json!(vec!["route1"; 9])),
            ("caps", json!(["route1", "x".repeat(33)])),
            ("all", json!(true)),
            ("all", json!("false")),
            ("f", json!([{"p": null, "d": null}])),
            ("f", json!([{"p": ["target"]}])),
            ("f", json!([[["target"], ["scope"]]])),
            ("f", json!([{"p": [1], "d": null}])),
            (
                "f",
                json!([{"p": ["target"], "d": null, "peer": "claimed"}]),
            ),
            (
                "f",
                json!(vec![
                    json!({"p": ["x"], "d": null});
                    interest::MAX_DELIVERY_FILTERS + 1
                ]),
            ),
            (
                "f",
                json!([{"p": vec!["x"; interest::MAX_DELIVERY_VALUES + 1], "d": null}]),
            ),
            ("f", json!([{"p": ["x".repeat(1025)], "d": null}])),
            ("f", json!([{"p": vec!["x".repeat(1024); 9], "d": null}])),
        ] {
            let mut invalid = value.clone();
            invalid[key] = bad;
            assert!(decode(invalid.to_string().as_bytes()).is_none(), "{key}");
        }
        let mut exact = bytes;
        exact.resize(interest::MAX_DELIVERY_WIRE_BYTES, b' ');
        assert!(matches!(decode(&exact), Some(Wire::Cap(Signal, _, _))));
        exact.push(b' ');
        assert!(decode(&exact).is_none());
        let escaped = DeliveryInterest::Filters(vec![DeliveryFilter {
            p: Some(
                (0..4)
                    .map(|i| format!("{i}{}", "\u{0001}".repeat(1023)))
                    .collect(),
            ),
            d: None,
        }]);
        assert!(matches!(
            decode(&cap_bytes(Signal, &escaped)),
            Some(Wire::Cap(Signal, DeliveryInterest::All, _))
        ));
    }

    #[test]
    fn stage1_decoder_accepts_stage2_cap_and_ignores_independent_cap2() {
        // The stage-1 cap decoder (6f92836) rejects any extra/missing key,
        // but accepts unknown capability strings alongside route1. Keep
        // these checks independent of the current op dispatch.
        fn stage1_cap(bytes: &[u8]) -> Option<DeliveryInterest> {
            if !looks_like_mesh(bytes) || bytes.len() > interest::MAX_DELIVERY_WIRE_BYTES {
                return None;
            }
            let value: Value = serde_json::from_slice(bytes).ok()?;
            let object = value.as_object()?;
            let keys = ["t", "op", "caps", "all", "f"];
            if object.len() != keys.len()
                || keys.iter().any(|key| !object.contains_key(*key))
                || object.get("t")?.as_str()? != TAG
                || object.get("op")?.as_str()? != "cap"
            {
                return None;
            }
            let caps = object.get("caps")?.as_array()?;
            if caps.len() > 8
                || caps
                    .iter()
                    .any(|cap| cap.as_str().is_none_or(|s| s.len() > 32))
                || !caps.iter().any(|cap| cap.as_str() == Some("route1"))
            {
                return None;
            }
            let all = object.get("all")?.as_bool()?;
            let filters = object.get("f")?.as_array()?;
            if filters.len() > interest::MAX_DELIVERY_FILTERS
                || (all && !filters.is_empty())
                || filters.iter().any(|filter| {
                    !filter.as_object().is_some_and(|fields| {
                        fields.len() == 2 && fields.contains_key("p") && fields.contains_key("d")
                    })
                })
            {
                return None;
            }
            let filters: Vec<DeliveryFilter> =
                serde_json::from_value(object.get("f")?.clone()).ok()?;
            DeliveryInterest::bounded(&filters).then_some(if all {
                DeliveryInterest::All
            } else {
                DeliveryInterest::Filters(filters)
            })
        }
        for report in [
            DeliveryInterest::from_filters(&[signal_filter(&["target"], "scope")]),
            DeliveryInterest::All,
            DeliveryInterest::empty(),
        ] {
            let bytes = super::cap_bytes(
                Signal,
                &report,
                DeliveryCaps {
                    origin: true,
                    publish: true,
                },
            );
            assert_eq!(stage1_cap(&bytes), Some(report.clone()));
            assert!(matches!(
                decode(&bytes),
                Some(Wire::Cap(
                    Signal,
                    _,
                    DeliveryCaps {
                        origin: true,
                        publish: true
                    }
                ))
            ));
            let mut legacy: Value = serde_json::from_slice(&bytes).unwrap();
            legacy["caps"] = json!(["route1"]);
            assert!(
                matches!(decode(legacy.to_string().as_bytes()), Some(Wire::Cap(Signal, got, _)) if got == report)
            );
        }
        let scope = DeliveryInterest::from_scope_filters(&[interest_filter("scope")]);
        let bytes = cap_bytes(Discovery, &scope);
        assert!(stage1_cap(&bytes).is_none());
        assert!(matches!(decode(&bytes), Some(Wire::Cap(Discovery, got, _)) if got == scope));
        // Stage-1 leaders can still send sequenced discovery to new relays.
        let bytes = Sequencer::new()
            .issue(&discovery("scope", "stage1 seq"))
            .unwrap();
        assert!(matches!(decode(&bytes), Some(Wire::Sequence { n: 1, .. })));
    }

    #[test]
    fn cap2_wire_is_strict_bounded_and_fails_open_on_encoding_overflow() {
        let scope = DeliveryInterest::from_scope_filters(&[interest_filter("scope")]);
        let bytes = cap_bytes(Discovery, &scope);
        assert!(matches!(decode(&bytes), Some(Wire::Cap(Discovery, got, _)) if got == scope));
        for report in [DeliveryInterest::All, DeliveryInterest::empty()] {
            assert!(
                matches!(decode(&cap_bytes(Discovery, &report)), Some(Wire::Cap(Discovery, got, _)) if got == report)
            );
        }
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        for (key, bad) in [
            ("caps", json!(["route1"])),
            ("peer", json!("claimed")),
            ("all", json!(true)),
            ("f", json!([{"p": ["target"], "d": ["scope"]}])),
            ("f", json!([{"p": null, "d": null}])),
            ("f", json!([{"p": null, "d": ["*"]}])),
            (
                "f",
                json!([{"p": null, "d": ["a"]}, {"p": null, "d": ["b"]}]),
            ),
            (
                "f",
                json!([{"p": null, "d": vec!["x"; interest::MAX_DELIVERY_VALUES + 1]}]),
            ),
            ("f", json!([{"p": null, "d": vec!["x".repeat(1024); 9]}])),
        ] {
            let mut invalid = value.clone();
            invalid[key] = bad;
            assert!(decode(invalid.to_string().as_bytes()).is_none(), "{key}");
        }
        let escaped = DeliveryInterest::from_scope_filters(&[Filter::parse(&json!({
            "kinds": [25049], "#d": (0..4).map(|i| format!("{i}{}", "\u{0001}".repeat(1023))).collect::<Vec<_>>()
        })).unwrap()]);
        assert!(matches!(
            decode(&cap_bytes(Discovery, &escaped)),
            Some(Wire::Cap(Discovery, DeliveryInterest::All, _))
        ));
    }

    #[tokio::test]
    async fn cap_reports_are_room_and_transport_bound_with_expiring_peer_cap() {
        for kind in DeliveryKind::ALL {
            let mut leader = inner(NostrConfig::default());
            leader.node_id = "leader".into();
            let precise = match kind {
                Signal => DeliveryInterest::from_filters(&[signal_filter(&["target"], "scope")]),
                Discovery => DeliveryInterest::from_scope_filters(&[interest_filter("scope")]),
            };
            let bytes = cap_bytes(kind, &precise);
            let now = Instant::now();
            leader.update_room("room", Some("other-leader".into()));
            leader.receive_delivery(
                kind,
                "room",
                "peer",
                precise.clone(),
                DeliveryCaps::default(),
                now,
            );
            assert_eq!(
                leader.cluster.lock().unwrap()["room"].delivery[kind as usize].peers["peer"]
                    .interest,
                precise
            );
            leader.forget_delivery("room", "peer", None);
            leader.update_room("room", Some("leader".into()));
            assert!(!leader.gate("room", "denied", &bytes, &|_, _| false));
            leader.process("room", "denied", &bytes, &|_, _| false);
            assert!(
                leader.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .peers
                    .is_empty()
            );
            assert!(leader.gate("room", "transport", &bytes, &|_, _| true));
            let Some(Wire::Cap(decoded_kind, decoded, caps)) = decode(&bytes) else {
                panic!("cap expected")
            };
            assert_eq!(decoded_kind, kind);
            leader.receive_delivery(kind, "room", "transport", decoded, caps, now);
            {
                let mut rooms = leader.cluster.lock().unwrap();
                assert!(rooms["other"].delivery[kind as usize].peers.is_empty());
                let state = rooms.get_mut("room").unwrap();
                assert_eq!(state.delivery[kind as usize].peers.len(), 1);
                assert_eq!(
                    state.delivery[kind as usize].peers["transport"].interest,
                    precise
                );
                for i in 1..MAX_PEERS {
                    state.receive_delivery(
                        kind,
                        &format!("peer-{i}"),
                        DeliveryInterest::All,
                        DeliveryCaps::default(),
                        now,
                        &AdCache::default(),
                        false,
                    );
                }
            }
            leader.receive_delivery(
                kind,
                "room",
                "overflow",
                DeliveryInterest::empty(),
                DeliveryCaps::default(),
                now,
            );
            assert_eq!(
                leader.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .peers
                    .len(),
                MAX_PEERS
            );
            assert!(
                !leader.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .peers
                    .contains_key("overflow")
            );
            leader.receive_delivery(
                kind,
                "room",
                "overflow",
                DeliveryInterest::empty(),
                DeliveryCaps::default(),
                now + INTEREST_TTL,
            );
            assert_eq!(
                leader.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .peers
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn leader_change_preserves_reports_and_reconnect_forces_fresh_cap_even_when_empty() {
        for kind in DeliveryKind::ALL {
            let old = local_relay("old");
            let new = local_relay("new");
            let follower = local_relay("follower");
            let now = Instant::now();
            old.update_room("room", Some("old".into()));
            new.update_room("room", Some("old".into()));
            follower.update_room("room", Some("old".into()));
            let delivery = follower.relay.local_delivery(kind).borrow().clone();
            assert!(delivery.is_empty());
            assert!(should_send_delivery(None, &delivery, now));
            advertise_kind(kind, &old, &follower, now);
            {
                let mut rooms = follower.cluster.lock().unwrap();
                let state = rooms.get_mut("room").unwrap();
                state.delivery[kind as usize].sent.insert(
                    "old".into(),
                    SentDelivery {
                        delivery: delivery.clone(),
                        at: now,
                    },
                );
                assert!(!should_send_delivery(
                    state.delivery[kind as usize].sent.get("old"),
                    &delivery,
                    now
                ));
                assert!(should_send_delivery(
                    state.delivery[kind as usize].sent.get("old"),
                    &delivery,
                    now + INTEREST_REFRESH
                ));
                assert!(should_send_delivery(
                    state.delivery[kind as usize].sent.get("old"),
                    &DeliveryInterest::All,
                    now
                ));
            }
            let ev = match kind {
                Signal => signal("target", "scope", "leadership"),
                Discovery => discovery("scope", "leadership"),
            };
            assert!(deliver(&old, &[&follower], &ev, now).is_empty());
            old.update_room("room", Some("new".into()));
            new.update_room("room", Some("new".into()));
            follower.update_room("room", Some("new".into()));
            assert!(
                old.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .peers
                    .contains_key("follower")
            );
            assert!(
                follower.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .sent
                    .is_empty()
            );
            // Until the new leader receives a complete cap, delivery is open.
            assert_eq!(deliver(&new, &[&follower], &ev, now), ["follower"]);
            advertise_kind(kind, &new, &follower, now);
            assert!(deliver(&new, &[&follower], &ev, now).is_empty());
            follower
                .cluster
                .lock()
                .unwrap()
                .get_mut("room")
                .unwrap()
                .delivery[kind as usize]
                .sent
                .insert("new".into(), SentDelivery { delivery, at: now });
            new.forget_delivery("room", "follower", None);
            follower.forget_delivery("room", "new", None);
            assert!(
                follower.cluster.lock().unwrap()["room"].delivery[kind as usize]
                    .sent
                    .is_empty()
            );
            assert_eq!(deliver(&new, &[&follower], &ev, now), ["follower"]);
            advertise_kind(kind, &new, &follower, now);
            assert!(deliver(&new, &[&follower], &ev, now).is_empty());
        }
    }

    #[test]
    fn want_decode_is_strict_bounded_and_allows_withdrawal() {
        let filters = vec![interest_filter("room")];
        let bytes = want_bytes(&filters).unwrap();
        assert!(matches!(decode(&bytes), Some(Wire::Want(got)) if got == filters));
        assert!(
            matches!(decode(&want_bytes(&[]).unwrap()), Some(Wire::Want(got)) if got.is_empty())
        );
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let mut extra = value.clone();
        extra["peer"] = json!("claimed-sender");
        assert!(decode(extra.to_string().as_bytes()).is_none());
        for key in ["t", "op", "f"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(decode(missing.to_string().as_bytes()).is_none());
        }
        for bad in [
            Value::Null,
            json!({}),
            json!([null]),
            json!([{"kinds": [-1]}]),
            json!([{"#d": [42]}]),
            json!(vec![json!({}); interest::MAX_FILTERS + 1]),
        ] {
            let mut value = value.clone();
            value["f"] = bad;
            assert!(decode(value.to_string().as_bytes()).is_none());
        }
        let mut exact = want_bytes(&[]).unwrap();
        exact.resize(MAX_WIRE_BYTES, b' ');
        assert!(matches!(decode(&exact), Some(Wire::Want(_))));
        exact.push(b' ');
        assert!(decode(&exact).is_none());
        let long: Vec<_> = (0..60).map(|i| format!("{i:01024}")).collect();
        let wide = Filter::parse(&json!({"kinds": [25049], "#d": long})).unwrap();
        assert!(want_bytes(&[wide]).is_none());
        let mut wide = interest_filter("room");
        wide.tags.insert(
            'd',
            (0..=super::super::filter::MAX_FILTER_VALUES)
                .map(|i| i.to_string())
                .collect(),
        );
        // Split, as the receiver parses at most MAX_FILTER_VALUES per filter.
        assert!(
            matches!(decode(&want_bytes(&[wide]).unwrap()), Some(Wire::Want(f)) if f.len() == 2)
        );
    }

    #[test]
    fn want_filter_serializer_preserves_all_fields() {
        let filter = Filter::parse(&json!({
            "ids": ["a".repeat(64)], "authors": ["b".repeat(64)],
            "kinds": [25049], "#d": ["room"], "#P": ["peer"],
            "since": 1, "until": 2, "limit": 3,
        }))
        .unwrap();
        assert_eq!(Filter::parse(&filter_json(&filter)).unwrap(), filter);
    }

    #[test]
    fn oversized_want_reports_whole_rooms() {
        let hex = |kind: u8, room: usize, n: usize| format!("{kind:02x}{room:030x}{n:032x}");
        let wants = |rooms: usize| {
            let filters: Vec<_> = (0..rooms)
                .flat_map(|room| {
                    let d: Vec<_> = (0..3).map(|n| hex(1, room, n)).collect();
                    let p: Vec<_> = (0..4).map(|n| hex(2, room, n)).collect();
                    [
                        json!({"kinds": [25049], "#d": d}),
                        json!({"kinds": [25050], "#d": d, "#p": p}),
                    ]
                })
                .map(|value| Filter::parse(&value).unwrap())
                .collect();
            let bytes = want_bytes(&interest::merge(&filters, interest::MAX_FILTERS))?;
            match decode(&bytes) {
                Some(Wire::Want(filters)) => Some(filters),
                _ => panic!("want expected"),
            }
        };
        assert!(wants(80).unwrap().iter().any(|f| f.tags.contains_key(&'p')));
        // Over 89 rooms there used to be no report at all.
        for rooms in [100, 256] {
            let filters = wants(rooms).unwrap();
            assert_eq!(filters.len(), 1);
            assert_eq!(filters[0].kinds, Some(vec![25049, 25050]));
            assert_eq!(filters[0].tags[&'d'].len(), 3 * rooms);
        }
        assert!(wants(1000).is_none());
    }

    #[test]
    fn interest_send_dedupes_changes_leaders_refreshes_and_withdrawals() {
        let now = Instant::now();
        let filters = Arc::new(vec![interest_filter("room")]);
        assert!(!should_send_interest(None, "leader", &[], now));
        assert!(should_send_interest(None, "leader", &filters, now));
        let sent = SentInterest {
            aggregator: "leader".into(),
            filters: filters.clone(),
            at: now,
        };
        assert!(!should_send_interest(Some(&sent), "leader", &filters, now));
        assert!(!should_send_interest(
            Some(&sent),
            "leader",
            &filters,
            now + INTEREST_REFRESH - Duration::from_millis(1)
        ));
        assert!(should_send_interest(
            Some(&sent),
            "leader",
            &filters,
            now + INTEREST_REFRESH
        ));
        assert!(should_send_interest(
            Some(&sent),
            "new-leader",
            &filters,
            now
        ));
        assert!(should_send_interest(
            Some(&sent),
            "leader",
            &[interest_filter("changed")],
            now
        ));
        assert!(should_send_interest(Some(&sent), "leader", &[], now));
        assert!(!should_send_interest(Some(&sent), "new-leader", &[], now));
        let withdrawn = SentInterest {
            aggregator: "leader".into(),
            filters: Arc::new(vec![]),
            at: now,
        };
        assert!(!should_send_interest(
            Some(&withdrawn),
            "leader",
            &[],
            now + INTEREST_REFRESH
        ));
        assert!(should_send_interest(
            Some(&withdrawn),
            "leader",
            &filters,
            now
        ));
        let mut state = RoomState::default();
        state.update(Some("leader".into()), "self", 1);
        state.interest_sent = Some(sent);
        state.update(None, "self", 2);
        state.update(Some("leader".into()), "self", 3);
        assert!(should_send_interest(
            state.interest_sent.as_ref(),
            "leader",
            &filters,
            now
        ));
    }

    #[tokio::test]
    async fn want_only_leader_stores_transport_senders_and_withdraws_per_room() {
        let mut inner = inner(NostrConfig::default());
        inner.node_id = "self".into();
        let now = Instant::now();
        let filters = vec![interest_filter("peer-a")];
        let bytes = want_bytes(&filters).unwrap();
        let all = inner.relay.interest();
        inner.update_room("room", Some("other-leader".into()));
        inner.receive_interest("room", "peer-a", &filters, now);
        assert!(all.borrow().is_empty());
        inner.update_room("room", Some("self".into()));
        assert!(!inner.gate("room", "denied", &bytes, &|_, _| false));
        inner.process("room", "denied", &bytes, &|_, _| false);
        assert!(all.borrow().is_empty());
        assert!(inner.gate("room", "peer-a", &bytes, &|_, _| true));
        // Exercise the decoded want handler with the same authenticated sender.
        let Some(Wire::Want(decoded)) = decode(&bytes) else {
            panic!("want expected")
        };
        inner.receive_interest("room", "peer-a", &decoded, now);
        assert_eq!(all.borrow().as_ref(), &filters);
        assert!(inner.relay.local_interest().borrow().is_empty());
        inner.update_room("other", Some("self".into()));
        inner.receive_interest("other", "peer-b", &[interest_filter("peer-b")], now);
        inner.receive_interest("room", "peer-b", &[], now);
        assert_eq!(all.borrow()[0].tags[&'d'], vec!["peer-a", "peer-b"]);
        inner.receive_interest("room", "peer-a", &[], now);
        assert_eq!(all.borrow()[0].tags[&'d'], vec!["peer-b"]);
        assert!(
            inner.cluster.lock().unwrap()["room"]
                .interest_peers
                .is_empty()
        );
        inner.receive_interest("other", "peer-b", &[Filter::default()], now);
        assert!(all.borrow().is_empty());
    }

    #[tokio::test]
    async fn losing_leadership_clears_room_interest_and_expiry_prunes_tracking() {
        let mut inner = inner(NostrConfig::default());
        inner.node_id = "self".into();
        let now = Instant::now();
        inner
            .relay
            .set_interest(InterestSource::Conn(1), &[interest_filter("local")], None);
        for (room, peer) in [("room", "peer-a"), ("other", "peer-b")] {
            inner.update_room(room, Some("self".into()));
            inner.receive_interest(room, peer, &[interest_filter(peer)], now);
        }
        let all = inner.relay.interest();
        inner.update_room("room", Some("new-leader".into()));
        assert_eq!(all.borrow()[0].tags[&'d'], vec!["local", "peer-b"]);
        assert!(
            inner.cluster.lock().unwrap()["room"]
                .interest_peers
                .is_empty()
        );
        inner.update_room("other", None);
        assert_eq!(all.borrow()[0].tags[&'d'], vec!["local"]);
        inner.update_room("room", Some("self".into()));
        inner.receive_interest("room", "peer-a", &[interest_filter("peer-a")], now);
        inner.prune_interest(now + INTEREST_TTL + Duration::from_secs(1));
        assert_eq!(all.borrow()[0].tags[&'d'], vec!["local"]);
        assert!(
            inner.cluster.lock().unwrap()["room"]
                .interest_peers
                .is_empty()
        );
    }

    #[tokio::test]
    async fn want_peer_tracking_and_transport_rate_are_bounded() {
        let mut inner = inner(NostrConfig::default());
        inner.node_id = "self".into();
        inner.update_room("room", Some("self".into()));
        {
            let mut cluster = inner.cluster.lock().unwrap();
            let peers = &mut cluster.get_mut("room").unwrap().interest_peers;
            for i in 0..MAX_PEERS {
                peers.insert(format!("peer-{i}"), Instant::now() + INTEREST_TTL);
            }
        }
        let filters = [interest_filter("new")];
        inner.receive_interest("room", "overflow", &filters, Instant::now());
        assert!(inner.relay.interest().borrow().is_empty());
        inner.receive_interest("room", "peer-0", &filters, Instant::now());
        assert_eq!(inner.relay.interest().borrow()[0], filters[0]);
        assert_eq!(
            inner.cluster.lock().unwrap()["room"].interest_peers.len(),
            MAX_PEERS
        );
        let key = ("room".into(), "rate-peer".into());
        assert!(
            inner
                .rates
                .lock()
                .unwrap()
                .take(&key, 2000, false, Instant::now())
        );
        assert!(!inner.gate(
            "room",
            "rate-peer",
            &want_bytes(&filters).unwrap(),
            &|_, _| true
        ));
    }

    #[test]
    fn routes_by_room_leader_and_transport_origin() {
        let origins = [
            Origin::Client,
            Origin::Upstream {
                url: "ws://relay".into(),
            },
            Origin::Mesh {
                room: "other".into(),
                peer: "leader".into(),
            },
            Origin::Mesh {
                room: "room".into(),
                peer: "follower".into(),
            },
        ];
        for origin in &origins {
            assert_eq!(
                route(Some("self"), "self", "room", origin),
                Route::Distribute
            );
            assert_eq!(
                route(Some("leader"), "self", "room", origin),
                Route::Forward("leader".into())
            );
        }
        let from_leader = Origin::Mesh {
            room: "room".into(),
            peer: "leader".into(),
        };
        assert_eq!(
            route(Some("leader"), "self", "room", &from_leader),
            Route::Skip
        );
        assert_eq!(
            route(Some("self"), "self", "room", &from_leader),
            Route::Distribute
        );
        assert_eq!(
            route(None, "self", "room", &Origin::Client),
            Route::Broadcast
        );
        assert_eq!(route(None, "self", "room", &from_leader), Route::Skip);
        assert_eq!(route(None, "self", "other", &from_leader), Route::Broadcast);
    }

    #[test]
    fn tracker_adopts_advances_repairs_gaps_and_changes_epoch() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        let epoch = "0123456789abcdef";
        assert_eq!(tracker.on_seq(epoch, 10, now), TrackerAction::Sync);
        assert_eq!(tracker.next, 11);
        assert_eq!(tracker.on_seq(epoch, 10, now), TrackerAction::None);
        assert_eq!(tracker.on_seq(epoch, 11, now), TrackerAction::None);
        assert_eq!(tracker.next, 12);
        assert_eq!(tracker.on_seq(epoch, 14, now), TrackerAction::Fetch(12));
        assert_eq!(tracker.next, 15);
        assert_eq!(tracker.on_seq(epoch, 13, now), TrackerAction::None);
        assert!(tracker.fetch.is_some());
        assert_eq!(tracker.on_seq(epoch, 12, now), TrackerAction::None);
        assert!(tracker.fetch.is_none());
        assert_eq!(tracker.next, 15);
        assert_eq!(tracker.on_seq(epoch, 17, now), TrackerAction::Fetch(15));
        assert_eq!(
            tracker.on_seq("ffffffffffffffff", 1, now),
            TrackerAction::Sync
        );
        assert_eq!(tracker.next, 2);
        assert!(tracker.fetch.is_none());
    }

    #[test]
    fn tracker_allows_one_fetch_then_times_out_to_sync() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.on_seq("0123456789abcdef", 1, now);
        assert_eq!(
            tracker.on_seq("0123456789abcdef", 3, now),
            TrackerAction::Fetch(2)
        );
        assert_eq!(
            tracker.on_seq("0123456789abcdef", 5, now),
            TrackerAction::None
        );
        tracker.on_seq("0123456789abcdef", 2, now);
        assert!(!tracker.expired(now + FETCH_TIMEOUT - Duration::from_millis(1)));
        assert!(tracker.expired(now + FETCH_TIMEOUT));
        assert!(!tracker.expired(now + FETCH_TIMEOUT));
        assert_eq!(
            tracker.on_seq("0123456789abcdef", 8, now),
            TrackerAction::Fetch(6)
        );
    }

    #[test]
    fn tracker_pending_reorder_buffer_is_bounded() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.on_seq("0123456789abcdef", 1, now);
        tracker.on_seq("0123456789abcdef", 10_000, now);
        for n in 3..1000 {
            tracker.on_seq("0123456789abcdef", n, now);
        }
        assert_eq!(tracker.fetch.as_ref().unwrap().seen.len(), MAX_PAGE_EVENTS);
        assert!(tracker.expired(now + FETCH_TIMEOUT));
    }

    #[test]
    fn sequence_tracking_is_bound_to_current_transport_leader() {
        let now = Instant::now();
        let mut state = RoomState::default();
        state.update(Some("leader".into()), "self", 1_000);
        assert_eq!(
            state.on_seq(Some("leader"), "other", "0123456789abcdef", 10, now),
            TrackerAction::None
        );
        assert!(state.tracker.epoch.is_none());
        assert_eq!(
            state.on_seq(None, "leader", "0123456789abcdef", 10, now),
            TrackerAction::None
        );
        assert_eq!(
            state.on_seq(Some("leader"), "leader", "0123456789abcdef", 10, now),
            TrackerAction::Sync
        );
        state.update(Some("new".into()), "self", 1_000);
        assert!(state.tracker.epoch.is_none());
        assert_eq!(
            state.on_seq(Some("new"), "new", "0123456789abcdef", 1, now),
            TrackerAction::Sync
        );
    }

    #[test]
    fn leadership_gain_rotates_epoch_and_resets_sequence_ring() {
        let mut state = RoomState::default();
        assert!(state.update(Some("self".into()), "self", 1_000));
        assert!(state.aggregate);
        let sequence = state.sequencer.as_mut().unwrap();
        let epoch = sequence.epoch.clone();
        sequence.issue(&event(1, "first")).unwrap();
        assert!(!state.update(Some("self".into()), "self", 1_000));
        assert_eq!(state.sequencer.as_ref().unwrap().last, 1);
        state.update(None, "self", 1_000);
        assert!(state.sequencer.is_none());
        assert!(!state.aggregate);
        assert!(state.update(Some("self".into()), "self", 1_000));
        let sequence = state.sequencer.as_ref().unwrap();
        assert_ne!(sequence.epoch, epoch);
        assert_eq!(sequence.last, 0);
        assert!(sequence.ring.entries.is_empty());
    }

    #[test]
    fn leader_change_catch_up_starts_before_the_previous_leader_was_last_seen() {
        let mut state = RoomState::default();
        state.update(Some("a".into()), "self", 1_000);
        state.update(Some("a".into()), "self", 1_400);
        state.update(None, "self", 1_500);
        state.update(Some("b".into()), "self", 2_000);
        assert_eq!(state.catch_up, Some(1_400 - CATCH_UP_MARGIN));
    }

    #[test]
    fn ring_bounds_count_bytes_and_fetch_range() {
        let mut ring = Ring::default();
        for n in 1..=RING_ENTRIES as u64 + 2 {
            ring.push(n, vec![0]);
        }
        assert_eq!(ring.entries.len(), RING_ENTRIES);
        assert_eq!(ring.bytes, RING_ENTRIES);
        assert!(ring.fetch(2).is_empty());
        assert_eq!(ring.fetch(3).len(), MAX_PAGE_EVENTS);
        assert_eq!(ring.fetch(RING_ENTRIES as u64 + 1).len(), 2);
        assert!(ring.fetch(RING_ENTRIES as u64 + 3).is_empty());
        ring = Ring::default();
        ring.push(1, vec![0; RING_BYTES / 2]);
        ring.push(2, vec![0; RING_BYTES / 2]);
        assert_eq!(ring.bytes, RING_BYTES);
        ring.push(3, vec![0]);
        assert_eq!(ring.entries.front().unwrap().0, 2);
        assert_eq!(ring.bytes, RING_BYTES / 2 + 1);
        assert!(ring.fetch(1).is_empty());
        ring.push(4, vec![0; RING_BYTES + 1]);
        assert_eq!(ring.bytes, 0);
        assert!(ring.entries.is_empty());
    }

    #[test]
    fn fetch_requires_local_leadership_and_current_epoch() {
        let mut sequence = Sequencer::new();
        let first = sequence.issue(&event(1, "one")).unwrap();
        let second = sequence.issue(&event(2, "two")).unwrap();
        assert!(sequence.fetch(false, &sequence.epoch, 1).is_empty());
        assert!(sequence.fetch(true, "wrong-epoch", 1).is_empty());
        assert_eq!(
            sequence.fetch(true, &sequence.epoch, 1),
            vec![first, second.clone()]
        );
        assert_eq!(sequence.fetch(true, &sequence.epoch, 2), vec![second]);
    }

    #[test]
    fn wire_cluster_ops_are_strict_and_sequence_envelope_is_capped() {
        let ev = event(1, "wire");
        let ep = "0123456789abcdef";
        let values = [
            json!({"t": TAG, "op": "fwd", "ev": ev}),
            json!({"t": TAG, "op": "seq", "ep": ep, "n": 1, "ev": ev}),
            json!({"t": TAG, "op": "fetch", "ep": ep, "from": 1}),
        ];
        assert!(matches!(
            decode(values[0].to_string().as_bytes()),
            Some(Wire::Forward(_))
        ));
        assert!(matches!(
            decode(values[1].to_string().as_bytes()),
            Some(Wire::Sequence { n: 1, .. })
        ));
        assert!(matches!(
            decode(values[2].to_string().as_bytes()),
            Some(Wire::Fetch { from: 1, .. })
        ));
        for value in &values {
            let mut extra = value.clone();
            extra["unexpected"] = json!(true);
            assert!(decode(extra.to_string().as_bytes()).is_none());
            for key in value.as_object().unwrap().keys() {
                let mut missing = value.clone();
                missing.as_object_mut().unwrap().remove(key);
                assert!(decode(missing.to_string().as_bytes()).is_none());
            }
        }
        for op in ["seq", "fetch"] {
            for bad in [
                json!(""),
                json!("short"),
                json!("0123456789abcdeg"),
                json!("0123456789abcdef0"),
                json!(123),
                Value::Null,
            ] {
                let mut value = if op == "seq" {
                    values[1].clone()
                } else {
                    values[2].clone()
                };
                value["ep"] = bad;
                assert!(decode(value.to_string().as_bytes()).is_none());
            }
        }
        for bad in [json!(0), json!(-1), json!("1")] {
            let mut value = values[1].clone();
            value["n"] = bad;
            assert!(decode(value.to_string().as_bytes()).is_none());
        }
        let mut zero_fetch = values[2].clone();
        zero_fetch["from"] = json!(0);
        assert!(decode(zero_fetch.to_string().as_bytes()).is_none());
        let mut sequence = Sequencer::new();
        let mut ev = ev;
        ev.content =
            "x".repeat(MAX_WIRE_BYTES - event_bytes(&ev).unwrap().len() + ev.content.len());
        assert_eq!(event_bytes(&ev).unwrap().len(), MAX_WIRE_BYTES);
        assert!(sequence.issue(&ev).is_none());
        assert_eq!(sequence.last, 0);
        assert!(sequence.ring.entries.is_empty());
    }

    #[test]
    fn leader_budget_has_eight_times_burst_and_refill_and_sync_stays_capped() {
        let now = Instant::now();
        let key = ("room".into(), "peer".into());
        let mut rates = Rates::default();
        assert!(rates.take(&key, 2000, false, now));
        assert!(!rates.take(&key, 1, false, now));
        assert!(rates.take_budget(&key, 16000, false, true, now));
        assert!(!rates.take_budget(&key, 1, false, true, now));
        assert!(rates.take_budget(&key, 1600, false, true, now + Duration::from_secs(1)));
        assert!(!rates.take_budget(&key, 1, false, true, now + Duration::from_secs(1)));
        assert!(rates.take_budget(&key, 3, true, true, now));
        assert!(!rates.take_budget(&key, 1, true, true, now));
    }

    #[tokio::test]
    async fn gateway_subscribes_to_retained_sender_and_status_has_cluster_fields() {
        let mesh = Mesh {
            inner: Arc::new(inner(NostrConfig::default())),
            tasks: Mutex::new(Vec::new()),
        };
        let status = mesh.status();
        assert_eq!(status["gateway"], false);
        assert_eq!(status["forwarded"], 0);
        assert_eq!(status["interest_peers"], 0);
        assert_eq!(status["routed_deliveries"], 0);
        assert_eq!(status["skipped_peers"], 0);
        assert_eq!(status["fallback_broadcasts"], 0);
        assert_eq!(status["discovery_routed"], 0);
        assert_eq!(status["origin_routed"], 0);
        assert_eq!(status["origin_fallback"], 0);
        assert_eq!(status["replayed_ads"], 0);
        assert_eq!(status["discovery_skipped"], 0);
        assert_eq!(status["discovery_fallback_broadcasts"], 0);
        for room in status["rooms"].as_array().unwrap() {
            assert_eq!(room["role"], "unknown");
            assert_eq!(room["leader"], Value::Null);
            assert_eq!(room["members"], 0);
            assert_eq!(room["epoch"], Value::Null);
            assert_eq!(room["seq"], 0);
        }
        let mut gateway = mesh.gateway();
        assert!(!*gateway.borrow());
        mesh.inner.gateway.send_replace(true);
        assert!(gateway.has_changed().unwrap());
        gateway.changed().await.unwrap();
        assert!(*gateway.borrow());
        drop(gateway);
        assert!(*mesh.gateway().borrow());
    }

    #[test]
    fn maximum_sequence_does_not_overflow_tracker_or_sequencer() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.on_seq("0123456789abcdef", u64::MAX, now),
            TrackerAction::Sync
        );
        assert_eq!(
            tracker.on_seq("0123456789abcdef", u64::MAX, now),
            TrackerAction::None
        );
        assert_eq!(tracker.last, u64::MAX);
        let mut sequence = Sequencer::new();
        sequence.last = u64::MAX - 1;
        let bytes = sequence.issue(&event(1, "last")).unwrap();
        assert!(matches!(
            decode(&bytes),
            Some(Wire::Sequence { n: u64::MAX, .. })
        ));
        assert!(sequence.issue(&event(2, "overflow")).is_none());
    }

    #[tokio::test]
    async fn cluster_ops_submit_events_even_from_nonleader_but_do_not_track_them() {
        let inner = inner(NostrConfig::default());
        let ep = "0123456789abcdef";
        let forwarded = event(now_secs(), "forwarded");
        let sequenced = event(now_secs(), "sequenced");
        for (op, ev) in [("fwd", &forwarded), ("seq", &sequenced)] {
            let mut value = json!({"t": TAG, "op": op, "ev": ev});
            if op == "seq" {
                value["ep"] = json!(ep);
                value["n"] = json!(1);
            }
            assert!(ingest(&inner, "room", "peer", value.to_string().as_bytes()).is_empty());
            assert!(inner.relay.knows(&ev.id));
        }
        assert!(
            inner.cluster.lock().unwrap()["room"]
                .tracker
                .epoch
                .is_none()
        );
        assert_eq!(inner.received.load(Ordering::Relaxed), 2);
        let fetch = json!({"t": TAG, "op": "fetch", "ep": ep, "from": 1});
        assert!(ingest(&inner, "room", "peer", fetch.to_string().as_bytes()).is_empty());
    }

    #[test]
    fn wire_sync_round_trip() {
        let bytes = sync_bytes(42, Some(99));
        assert!(bytes.len() < MAX_WIRE_BYTES);
        assert!(matches!(
            decode(&bytes),
            Some(Wire::Sync {
                since: 42,
                until: Some(99),
                limit: 500,
            })
        ));
        assert!(matches!(
            decode(&sync_bytes(0, None)),
            Some(Wire::Sync { until: None, .. })
        ));
    }

    #[test]
    fn wire_event_is_nested() {
        let ev = event(100, "hello");
        let bytes = event_bytes(&ev).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        for key in ["type", "kind", "v"] {
            assert!(value.get(key).is_none());
        }
        let Some(Wire::Event(value)) = decode(&bytes) else {
            panic!("expected event")
        };
        assert_eq!(Event::parse(&value).unwrap(), ev);
    }

    #[test]
    fn wire_rejects_foreign_malformed_and_extra_fields() {
        for value in [
            json!({"t":"foreign", "op":"ev", "ev":{"content":TAG}}),
            json!({"t":TAG, "op":"ev", "ev":{}, "kind":1}),
            json!({"t":TAG, "op":"ev", "ev":{}, "from":"forged"}),
            json!({"t":TAG, "op":"sync", "since":0, "until":null}),
            json!({"t":TAG, "op":"sync", "since":-1, "until":null, "limit":5}),
            json!({"t":TAG, "op":"sync", "since":0, "until":false, "limit":5}),
            json!({"t":TAG, "op":"sync", "since":0, "until":null, "limit":u64::MAX}),
            json!({"t":TAG, "op":"batch", "evs":[], "more":false, "until":null}),
            json!({"t":TAG, "op":"batch", "evs":[{}], "more":"yes", "until":null}),
            json!({"t":TAG, "op":"unknown"}),
        ] {
            assert!(decode(value.to_string().as_bytes()).is_none(), "{value}");
        }
        assert!(decode(b"mistl-nostr-v1 broken json").is_none());
        assert!(decode(b"{\"t\":\"mistl-nostr-v1\",\"t\":\"other\"}").is_none());
        let mut bytes = sync_bytes(0, None);
        bytes.resize(MAX_INBOUND_BYTES + 1, b' ');
        assert!(!looks_like_mesh(&bytes));
        assert!(decode(&bytes).is_none());
        let too_many =
            json!({"t":TAG,"op":"batch","evs":vec![json!({});501],"more":false,"until":null});
        assert!(decode(too_many.to_string().as_bytes()).is_none());
    }

    #[test]
    fn batches_pack_greedily_and_skip_oversized_events() {
        let mut normal = event(10, "small");
        normal.content = "x".repeat(20_000);
        let mut giant = normal.clone();
        giant.created_at = 1;
        giant.content = "x".repeat(MAX_WIRE_BYTES);
        assert!(event_bytes(&giant).is_none());
        let events = vec![normal.clone(), normal.clone(), giant, normal.clone()];
        let packed = pack_batches(&events, true);
        assert_eq!(packed.len(), 2);
        let mut counts = Vec::new();
        for (index, bytes) in packed.iter().enumerate() {
            assert!(bytes.len() <= MAX_WIRE_BYTES);
            let Some(Wire::Batch {
                events,
                more,
                until,
            }) = decode(bytes)
            else {
                panic!("batch")
            };
            counts.push(events.len());
            assert!(more);
            assert_eq!(until, if index == 1 { Some(1) } else { None });
        }
        assert_eq!(counts, [2, 1]);
        assert!(pack_batches(&[], false).is_empty());
        let final_page = pack_batches(&[normal], false);
        assert!(matches!(
            decode(&final_page[0]),
            Some(Wire::Batch {
                more: false,
                until: None,
                ..
            })
        ));
    }

    #[test]
    fn batch_envelope_overhead_is_also_capped() {
        let mut ev = event(0, "");
        let base = event_bytes(&ev).unwrap().len();
        ev.content = "x".repeat(MAX_WIRE_BYTES - base);
        assert_eq!(event_bytes(&ev).unwrap().len(), MAX_WIRE_BYTES);
        assert!(pack_batches(&[ev], true).is_empty());
    }

    #[test]
    fn bucket_refills_and_never_exceeds_burst() {
        let now = Instant::now();
        let mut events = Bucket::new(2000.0, now);
        assert!(events.take(2000, 2000.0, 200.0, now));
        assert!(!events.take(1, 2000.0, 200.0, now));
        assert!(events.take(200, 2000.0, 200.0, now + Duration::from_secs(1)));
        assert!(!events.take(1, 2000.0, 200.0, now + Duration::from_secs(1)));
        assert!(!events.take(2001, 2000.0, 200.0, now + Duration::from_secs(100)));
        let mut syncs = Bucket::new(3.0, now);
        assert!(syncs.take(3, 3.0, 0.1, now));
        assert!(!syncs.take(1, 3.0, 0.1, now + Duration::from_secs(9)));
        assert!(syncs.take(1, 3.0, 0.1, now + Duration::from_secs(10)));
    }

    #[test]
    fn peer_rate_table_is_bounded_and_evicts_idle_entries() {
        let now = Instant::now();
        let mut rates = Rates::default();
        for n in 0..MAX_PEERS {
            assert!(rates.take(&("room".into(), n.to_string()), 1, false, now));
        }
        let key = ("room".into(), "extra".into());
        assert!(!rates.take(&key, 1, false, now));
        assert_eq!(rates.0.len(), MAX_PEERS);
        assert!(rates.take(&key, 1, false, now + PEER_IDLE));
        assert_eq!(rates.0.len(), 1);
    }

    #[test]
    fn session_page_and_event_budgets() {
        let mut now = Instant::now();
        let mut session = Session::new(0, now);
        for page in 0..MAX_SESSION_PAGES {
            assert!(session.accept(1, now));
            let keep = session.finish(true, Some(1000 - page as u64), now);
            assert_eq!(keep, page + 1 < MAX_SESSION_PAGES);
            now += SYNC_SPACING;
            session.due = None;
        }
        assert!(!session.accept(1, now));
        let mut session = Session::new(0, now);
        for page in 0..10 {
            assert!(session.accept(500, now));
            assert_eq!(session.finish(true, Some(1000 - page), now), page < 9);
            now += SYNC_SPACING;
            session.due = None;
        }
        assert!(!session.accept(1, now));
    }

    #[test]
    fn session_rejects_expiry_overflow_and_nonprogressing_cursor() {
        let now = Instant::now();
        assert!(!Session::new(0, now).accept(1, now + SESSION_TTL));
        let mut session = Session::new(0, now);
        assert!(session.accept(300, now));
        assert!(!session.accept(201, now));
        assert!(session.finish(true, Some(100), now));
        assert!(!session.accept(1, now));
        session.due = None;
        assert!(!session.finish(true, Some(100), now));
        assert!(!Session::new(100, now).finish(true, Some(99), now));
    }

    #[tokio::test]
    async fn inbound_event_submits_once_and_notifies_live_clients() {
        let inner = inner(NostrConfig::default());
        let mut live = inner.relay.subscribe();
        let ev = event(now_secs(), "live");
        let bytes = event_bytes(&ev).unwrap();
        ingest(&inner, "room", "peer", &bytes);
        assert_eq!(live.try_recv().unwrap().id, ev.id);
        ingest(&inner, "room", "peer", &bytes);
        assert!(live.try_recv().is_err());
        assert!(inner.relay.knows(&ev.id));
        assert_eq!(inner.received.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn inbound_enforces_room_admission_and_stopped_state() {
        let inner = inner(NostrConfig::default());
        let bytes = event_bytes(&event(now_secs(), "blocked")).unwrap();
        assert!(!inner.gate("unjoined", "peer", &bytes, &|_, _| true));
        assert!(!inner.gate("room", "peer", &bytes, &|_, _| false));
        inner.process("unjoined", "peer", &bytes, &|_, _| true);
        inner.process("room", "peer", &bytes, &|_, _| false);
        inner.active.store(false, Ordering::Release);
        ingest(&inner, "room", "peer", &bytes);
        assert_eq!(inner.relay.event_count(), 0);
    }

    #[tokio::test]
    async fn inbound_verifies_signatures_and_write_policy() {
        let inner = inner(NostrConfig {
            write_pubkeys: vec![super::super::event::test_pubkey(&[2; 32])],
            ..NostrConfig::default()
        });
        let ev = event(now_secs(), "not allowlisted");
        ingest(&inner, "room", "peer", &event_bytes(&ev).unwrap());
        assert_eq!(inner.relay.event_count(), 0);
        let inner = self::inner(NostrConfig::default());
        let mut forged = ev;
        forged.sig = "00".repeat(64);
        ingest(&inner, "room", "peer", &event_bytes(&forged).unwrap());
        let malformed = json!({"t":TAG, "op":"ev", "ev":{"id":"bad"}});
        ingest(&inner, "room", "peer", malformed.to_string().as_bytes());
        assert_eq!(inner.relay.event_count(), 0);
        assert_eq!(inner.received.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn batches_require_outstanding_session_bound_to_room_and_sender() {
        let inner = inner(NostrConfig::default());
        let ev = event(now_secs(), "batch");
        let bytes = batch(&[ev.clone()], false, None);
        let key = ("room".into(), "peer".into());
        ingest(&inner, "room", "peer", &bytes);
        assert_eq!(inner.relay.event_count(), 0);
        inner.begin_sync(key.clone(), 0, Instant::now()).unwrap();
        ingest(&inner, "room", "impostor", &bytes);
        ingest(&inner, "other", "peer", &bytes);
        assert_eq!(inner.relay.event_count(), 0);
        ingest(&inner, "room", "peer", &bytes);
        assert!(inner.relay.knows(&ev.id));
        assert!(!inner.sessions.lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn expired_session_does_not_accept_batch() {
        let inner = inner(NostrConfig::default());
        let key = ("room".into(), "peer".into());
        inner
            .begin_sync(key.clone(), 0, Instant::now() - SESSION_TTL)
            .unwrap();
        ingest(
            &inner,
            "room",
            "peer",
            &batch(&[event(now_secs(), "expired")], false, None),
        );
        assert_eq!(inner.relay.event_count(), 0);
        assert!(inner.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fragmented_page_schedules_one_continuation_after_final_fragment() {
        let inner = inner(NostrConfig::default());
        let key = ("room".into(), "peer".into());
        let now = Instant::now();
        inner.begin_sync(key.clone(), 0, now).unwrap();
        ingest(
            &inner,
            "room",
            "peer",
            &batch(&[event(100, "first")], true, None),
        );
        assert!(inner.continuations(Instant::now()).is_empty());
        ingest(
            &inner,
            "room",
            "peer",
            &batch(&[event(99, "last")], true, Some(99)),
        );
        assert_eq!(inner.relay.event_count(), 2);
        assert_eq!(inner.sessions.lock().unwrap()[&key].pages, 1);
        assert!(inner.continuations(now).is_empty());
        let replies = inner.continuations(Instant::now() + SYNC_SPACING);
        assert_eq!(replies.len(), 1);
        assert_eq!((&replies[0].room, &replies[0].peer), (&key.0, &key.1));
        assert!(matches!(
            decode(&replies[0].bytes),
            Some(Wire::Sync {
                until: Some(99),
                ..
            })
        ));
        assert!(
            inner
                .continuations(Instant::now() + SYNC_SPACING)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn inbound_batch_charges_each_event_to_bucket() {
        let inner = inner(NostrConfig::default());
        let key = ("room".into(), "peer".into());
        let ev = event(now_secs(), "limited");
        let bytes = batch(&[ev.clone(), ev.clone(), ev], false, None);
        let now = Instant::now();
        inner.begin_sync(key.clone(), 0, now).unwrap();
        assert!(inner.rates.lock().unwrap().take(&key, 1998, false, now));
        ingest(&inner, "room", "peer", &bytes);
        assert_eq!(inner.relay.event_count(), 0);
        assert!(inner.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn serves_filtered_sync_to_transport_sender_with_request_limit() {
        let inner = inner(NostrConfig::default());
        for created_at in [10, 20, 30, 40] {
            assert!(
                inner
                    .relay
                    .submit(event(created_at, "history"), &Origin::Client, now_secs())
                    .accepted
            );
        }
        let request = json!({"t":TAG,"op":"sync","since":15,"until":35,"limit":2});
        let replies = ingest(
            &inner,
            "room",
            "transport-peer",
            request.to_string().as_bytes(),
        );
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].peer, "transport-peer");
        assert_eq!(replies[0].room, "room");
        let Some(Wire::Batch {
            events,
            more,
            until,
        }) = decode(&replies[0].bytes)
        else {
            panic!("batch")
        };
        assert_eq!(
            events
                .iter()
                .map(|event| event["created_at"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [30, 20]
        );
        assert!(more);
        assert_eq!(until, Some(20));
        assert_eq!(inner.sync_served.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn sync_requests_are_rate_limited_and_invalid_ranges_ignored() {
        let inner = inner(NostrConfig::default());
        inner
            .relay
            .submit(event(10, "history"), &Origin::Client, now_secs());
        for _ in 0..3 {
            assert_eq!(
                ingest(&inner, "room", "peer", &sync_bytes(0, None)).len(),
                1
            );
        }
        assert!(ingest(&inner, "room", "peer", &sync_bytes(0, None)).is_empty());
        assert!(ingest(&inner, "room", "another", &sync_bytes(20, Some(10))).is_empty());
        assert_eq!(inner.sync_served.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn session_and_join_tables_are_bounded_and_expire() {
        let inner = inner(NostrConfig::default());
        let now = Instant::now();
        for n in 0..MAX_PEERS {
            inner
                .begin_sync(("room".into(), n.to_string()), 0, now)
                .unwrap();
            inner.queue_join("room", &n.to_string());
        }
        assert!(
            inner
                .begin_sync(("room".into(), "extra".into()), 0, now)
                .is_none()
        );
        inner.queue_join("room", "extra");
        assert_eq!(inner.joins.lock().unwrap().len(), MAX_PEERS);
        assert!(inner.continuations(now + SESSION_TTL).is_empty());
        assert!(inner.sessions.lock().unwrap().is_empty());
    }
}
