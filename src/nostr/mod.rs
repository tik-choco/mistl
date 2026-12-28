//! Nostr relay hosted by the daemon.
//!
//! A NIP-01 relay (plus NIP-09 deletion, NIP-11 info document, NIP-40
//! expiration and NIP-45 COUNT) listening on `[nostr] listen`, over plain
//! `ws://` by default (loopback) or `wss://` (see [`tls`]). Optionally, the
//! relays in the same mistl rooms (`[nostr] rooms`) form a cluster per room
//! ([`mesh`]): a Raft leader is elected, every node hands the events it
//! accepts to the leader, and the leader re-distributes them to the whole
//! room in one sequence, except for ephemeral signaling messages (kinds
//! 25049 and 25050), which use unsequenced interest-routed delivery directly
//! from the origin when all peers support it. Only a leader (or a standalone
//! relay) connects to external relays (`[nostr] upstreams`, [`upstream`]).
//!
//! Layout:
//! - [`event`] / [`filter`]: NIP-01 event model, id + signature checks,
//!   filter matching (pure).
//! - [`store`]: bounded event store with replaceable / addressable /
//!   ephemeral / deletion semantics, persisted to `<data_dir>/nostr/`.
//! - [`subs`]: optional index of which sessions an event may concern
//!   (`[nostr] live_index`), and their live queues.
//! - [`server`]: TCP listener, TLS, HTTP upgrade, per-connection protocol.
//! - [`mesh`]: the leader-sequenced cluster between mistl nodes.
//! - [`upstream`]: WebSocket client to external relays, gateway-only; dials
//!   through [`proxy`], which honors `HTTPS_PROXY` and `NO_PROXY`.
//! - this file: the shared [`Relay`] core every event goes through
//!   ([`Relay::submit`]), the service lifecycle and the `nostr.*` IPC.
//!
//! Events are self-authenticating (BIP-340 signature over the id), so mesh
//! peers are not trusted for content -- every event from a peer is verified
//! and passes the same write policy as one from a local client.
//!
//! IPC (`nostr.*`):
//! - `nostr.status {}` -> `{running, url?, listen, tls, events, connections, live_index, mesh}`
//! - `nostr.start {scope?: "common"|"standalone"}` / `nostr.stop {}` -> status
//!   (also persist `[nostr] enabled`; a scope is saved to `[nostr] rooms`, and
//!   starting in the common room requires naming it)
//! - `nostr.query {filters: [..] | filter: {..}, limit?}` -> `{events}`

#[cfg(all(test, target_os = "linux"))]
mod bench;
pub mod event;
pub mod filter;
pub mod interest;
pub mod mesh;
mod proxy;
pub mod server;
pub mod store;
mod subs;
pub mod tls;
pub mod upstream;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};

use crate::config::NostrConfig;
use crate::daemon::AppState;

use event::{Event, EventError};
use filter::Filter;
use interest::{DeliveryInterest, DeliveryKind};
use store::{Insert, Store, StoreLimits};
use subs::SubIndex;

/// Default `[nostr] rooms` entry: the shared, open cluster a relay joins when
/// it is started with scope `common`. Changing it splits the cluster between versions.
pub const COMMON_ROOM: &str = "mistl-nostr-global-v1";
/// How often new / removed events are written to disk.
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// Live fan-out buffer to connections; a connection that falls further
/// behind misses events (it logs and keeps its subscriptions).
const LIVE_BUFFER: usize = 1024;
/// Newly accepted events queued for the mesh; dropped when full.
const MESH_BUFFER: usize = 1024;
/// Accepted distance of `created_at` into the future.
pub const MAX_FUTURE_SECS: u64 = 15 * 60;
/// Recently seen event ids (stored or ephemeral), so ephemeral events and
/// mesh re-forwards are not processed twice.
const SEEN_CAPACITY: usize = 16_384;

/// Where an event came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A WebSocket client of this relay.
    Client,
    /// A mistl peer, identified by the transport sender in `room`.
    Mesh { room: String, peer: String },
    /// Unsequenced routed delivery, already distributed in its source room.
    MeshDelivery { room: String, peer: String },
    /// An external relay this node is connected to as the gateway.
    Upstream { url: String },
}

/// A freshly accepted event and where it came from, for the cluster
/// ([`mesh`]) to route.
#[derive(Debug, Clone)]
pub struct Fresh {
    pub event: Arc<Event>,
    pub origin: Origin,
}

/// Who holds a set of mirrored subscriptions (see [`interest`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InterestSource {
    /// A WebSocket client connection of this relay.
    Conn(u64),
    /// A cluster peer's clients, reported over the mesh (transport sender).
    Peer { room: String, peer: String },
}

/// Interest sources kept at most (connections are already capped by
/// `max_connections`; this bounds peers).
const MAX_INTEREST_SOURCES: usize = 2048;

struct InterestEntry {
    filters: Vec<Filter>,
    expires: Option<Instant>,
}

/// Separate from the mirrored-interest map: even subscriptions that are not
/// mirrored (wildcard kinds, ids, mixed kinds, etc.) affect local delivery.
#[derive(Default)]
struct LocalDelivery {
    sources: HashMap<u64, DeliveryInterest>,
    /// If a configured connection limit exceeds our source budget, we can no
    /// longer prove that we know every subscription. Fail open until restart.
    overflowed: bool,
}

impl LocalDelivery {
    fn set(&mut self, kind: DeliveryKind, conn: u64, filters: &[Filter]) -> DeliveryInterest {
        if self.overflowed {
            return DeliveryInterest::All;
        }
        let projected = match kind {
            DeliveryKind::Signal => DeliveryInterest::from_filters(filters),
            DeliveryKind::Discovery => DeliveryInterest::from_scope_filters(filters),
        };
        if projected.is_empty() {
            self.sources.remove(&conn);
        } else if self.sources.len() >= MAX_INTEREST_SOURCES && !self.sources.contains_key(&conn) {
            self.overflowed = true;
            self.sources.clear();
            return DeliveryInterest::All;
        } else {
            self.sources.insert(conn, projected);
        }
        match kind {
            DeliveryKind::Signal => DeliveryInterest::combine(self.sources.values()),
            DeliveryKind::Discovery => DeliveryInterest::combine_scopes(self.sources.values()),
        }
    }
}

/// Result of [`Relay::submit`], mapped 1:1 onto a NIP-01 `OK` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub accepted: bool,
    /// NIP-01 machine-readable prefixed message (`duplicate: ...`,
    /// `invalid: ...`, `blocked: ...`, `restricted: ...`) or empty.
    pub message: String,
    /// The event was new (stored or relayed as ephemeral).
    pub fresh: bool,
}

impl Submitted {
    fn ok(fresh: bool, message: impl Into<String>) -> Self {
        Self {
            accepted: true,
            message: message.into(),
            fresh,
        }
    }

    fn rejected(message: impl Into<String>) -> Self {
        Self {
            accepted: false,
            message: message.into(),
            fresh: false,
        }
    }
}

/// Bounded FIFO set of event ids.
#[derive(Default)]
struct Seen {
    order: VecDeque<String>,
    ids: HashMap<String, ()>,
}

impl Seen {
    fn contains(&self, id: &str) -> bool {
        self.ids.contains_key(id)
    }

    /// `false` if already present.
    fn insert(&mut self, id: &str) -> bool {
        if self.ids.contains_key(id) {
            return false;
        }
        if self.order.len() >= SEEN_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        self.order.push_back(id.to_string());
        self.ids.insert(id.to_string(), ());
        true
    }
}

/// The shared relay core: store, live fan-out and policy.
pub struct Relay {
    cfg: NostrConfig,
    /// With `live_index`: held from storing an event until it is queued for
    /// every session, so all see one order. Taken before `store`, never while
    /// holding it.
    order: Mutex<()>,
    store: Mutex<Store>,
    /// Events accepted so far. Updated under the store lock so a query sees the
    /// matching value.
    seq: AtomicU64,
    seen: Mutex<Seen>,
    live: broadcast::Sender<Arc<Event>>,
    index: SubIndex,
    mesh_tx: Option<mpsc::Sender<Fresh>>,
    /// Fresh events not from an upstream, for publishing to the upstreams.
    upstream_tx: Option<mpsc::Sender<Arc<Event>>>,
    /// `<data_dir>/nostr`; `None` keeps everything in memory (tests).
    dir: Option<PathBuf>,
    pub connections: AtomicUsize,
    pub subscriptions: AtomicUsize,
    pub accepted: AtomicU64,
    pub rejected: AtomicU64,
    interest: Mutex<HashMap<InterestSource, InterestEntry>>,
    /// Merged interest of every source (what the gateway mirrors).
    interest_all: watch::Sender<Arc<Vec<Filter>>>,
    /// Merged interest of local connections only (what this node reports
    /// to its cluster leader).
    interest_local: watch::Sender<Arc<Vec<Filter>>>,
    delivery_sources: Mutex<[LocalDelivery; 2]>,
    delivery_local: [watch::Sender<Arc<DeliveryInterest>>; 2],
    next_conn: AtomicU64,
}

impl Relay {
    /// `mesh_tx` receives every fresh event for the cluster (`None`: no
    /// mesh); `upstream_tx` every fresh event that did not come from an
    /// upstream (`None`: no upstreams).
    pub fn new(
        cfg: NostrConfig,
        store: Store,
        dir: Option<PathBuf>,
        mesh_tx: Option<mpsc::Sender<Fresh>>,
        upstream_tx: Option<mpsc::Sender<Arc<Event>>>,
    ) -> Self {
        let (live, _) = broadcast::channel(LIVE_BUFFER);
        Self {
            cfg,
            order: Mutex::new(()),
            store: Mutex::new(store),
            seq: AtomicU64::new(0),
            seen: Mutex::new(Seen::default()),
            live,
            index: SubIndex::default(),
            mesh_tx,
            upstream_tx,
            dir,
            connections: AtomicUsize::new(0),
            subscriptions: AtomicUsize::new(0),
            accepted: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            interest: Mutex::new(HashMap::new()),
            interest_all: watch::channel(Arc::new(Vec::new())).0,
            interest_local: watch::channel(Arc::new(Vec::new())).0,
            delivery_sources: Mutex::new(Default::default()),
            delivery_local: std::array::from_fn(|_| {
                watch::channel(Arc::new(DeliveryInterest::empty())).0
            }),
            next_conn: AtomicU64::new(0),
        }
    }

    /// A fresh interest key for a client connection.
    pub fn next_conn_id(&self) -> u64 {
        self.next_conn.fetch_add(1, Ordering::Relaxed)
    }

    /// Replaces `source`'s mirrored subscriptions (filters outside
    /// `[nostr] mirror_kinds` are ignored; none left removes the source),
    /// and, for local clients, updates the separate delivery projection.
    /// Peer sources should pass a `ttl` and refresh before it runs out.
    pub fn set_interest(&self, source: InterestSource, filters: &[Filter], ttl: Option<Duration>) {
        if let InterestSource::Conn(conn) = &source {
            let mut sources = self
                .delivery_sources
                .lock()
                .expect("nostr delivery interest poisoned");
            for kind in DeliveryKind::ALL {
                let delivery = sources[kind as usize].set(kind, *conn, filters);
                self.delivery_local[kind as usize].send_if_modified(|current| {
                    if **current == delivery {
                        false
                    } else {
                        *current = Arc::new(delivery);
                        true
                    }
                });
            }
        }
        let kept: Vec<Filter> = filters
            .iter()
            .filter(|f| interest::mirrored(f, &self.cfg.mirror_kinds))
            .cloned()
            .collect();
        let mut map = self.interest.lock().expect("nostr interest poisoned");
        let changed = if kept.is_empty() {
            map.remove(&source).is_some()
        } else if !map.contains_key(&source) && map.len() >= MAX_INTEREST_SOURCES {
            false
        } else {
            let expires = ttl.map(|ttl| Instant::now() + ttl);
            let same = map.get(&source).is_some_and(|e| e.filters == kept);
            map.insert(
                source,
                InterestEntry {
                    filters: kept,
                    expires,
                },
            );
            !same
        };
        if changed {
            self.publish_interest(&map);
        }
    }

    /// Drops peer interest whose TTL ran out.
    pub fn prune_interest(&self, now: Instant) {
        let mut map = self.interest.lock().expect("nostr interest poisoned");
        let before = map.len();
        map.retain(|_, e| e.expires.is_none_or(|at| now < at));
        if map.len() != before {
            self.publish_interest(&map);
        }
    }

    fn publish_interest(&self, map: &HashMap<InterestSource, InterestEntry>) {
        let of = |conns| {
            map.iter()
                .filter(move |(k, _)| matches!(k, InterestSource::Conn(_)) == conns)
                .flat_map(|(_, e)| e.filters.iter())
        };
        let conns = interest::pack(of(true));
        // Without peers, and that is every relay but a cluster's gateway, both
        // reports are about the same filters.
        let all = if of(false).next().is_none() {
            interest::limit(conns.clone(), interest::MAX_MIRROR_FILTERS)
        } else {
            interest::merge(of(true).chain(of(false)), interest::MAX_MIRROR_FILTERS)
        };
        let local = interest::limit(conns, interest::MAX_FILTERS);
        for (tx, merged) in [(&self.interest_all, all), (&self.interest_local, local)] {
            tx.send_if_modified(|current| {
                if **current == merged {
                    false
                } else {
                    *current = Arc::new(merged);
                    true
                }
            });
        }
    }

    /// Merged interest of the whole cluster as seen here (local clients
    /// plus peers that reported to this node).
    pub fn interest(&self) -> watch::Receiver<Arc<Vec<Filter>>> {
        self.interest_all.subscribe()
    }

    /// Merged interest of this node's own clients.
    pub fn local_interest(&self) -> watch::Receiver<Arc<Vec<Filter>>> {
        self.interest_local.subscribe()
    }

    /// Local delivery interest from all client filters, not the lossy mirror.
    pub fn local_delivery(&self, kind: DeliveryKind) -> watch::Receiver<Arc<DeliveryInterest>> {
        self.delivery_local[kind as usize].subscribe()
    }

    pub fn cfg(&self) -> &NostrConfig {
        &self.cfg
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().expect("nostr store poisoned")
    }

    /// Live feed of every fresh event (stored or ephemeral), for
    /// subscriptions opened after their initial query.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Event>> {
        self.live.subscribe()
    }

    /// Cheap pre-signature duplicate check (for mesh input).
    pub fn knows(&self, id: &str) -> bool {
        let seen = self.seen.lock().expect("nostr seen poisoned").contains(id);
        seen || self.store().contains(id)
    }

    /// Every event, from a client or a mesh peer, goes through here: shape
    /// and signature, write policy, store semantics, then fan-out to local
    /// subscriptions and (if fresh) to the mesh.
    pub fn submit(&self, ev: Event, origin: &Origin, now: u64) -> Submitted {
        let result = self.submit_inner(ev, origin, now);
        if result.accepted {
            self.accepted.fetch_add(1, Ordering::Relaxed);
        } else {
            self.rejected.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn submit_inner(&self, ev: Event, origin: &Origin, now: u64) -> Submitted {
        // The id is a cheap hash; check it before trusting it as a dedupe
        // key, so a tampered copy of a known event is reported as invalid.
        if ev.compute_id() != ev.id {
            return Submitted::rejected(reject_message(&EventError::BadId));
        }
        if self.knows(&ev.id) {
            return Submitted::ok(false, "duplicate: already have this event");
        }
        if let Err(error) = ev.verify() {
            return Submitted::rejected(reject_message(&error));
        }
        if !self.cfg.write_pubkeys.is_empty()
            && !self
                .cfg
                .write_pubkeys
                .iter()
                .any(|pk| pk.eq_ignore_ascii_case(&ev.pubkey))
        {
            return Submitted::rejected(
                "restricted: this relay only accepts events from listed pubkeys",
            );
        }
        if ev.created_at > now + MAX_FUTURE_SECS {
            return Submitted::rejected("invalid: created_at is too far in the future");
        }
        if ev.expiration().is_some_and(|exp| exp <= now) {
            return Submitted::rejected("invalid: event has expired");
        }
        let ev = Arc::new(ev);
        let order = self
            .cfg
            .live_index
            .then(|| self.order.lock().expect("nostr live order poisoned"));
        let (outcome, seq) = {
            let mut store = self.store();
            if order.is_some()
                && self
                    .seen
                    .lock()
                    .expect("nostr seen poisoned")
                    .contains(&ev.id)
            {
                return Submitted::ok(false, "duplicate: already have this event");
            }
            let outcome = store.insert((*ev).clone(), now);
            let seq = if matches!(outcome, Insert::Stored | Insert::Ephemeral) {
                self.seq.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                0
            };
            (outcome, seq)
        };
        let result = match outcome {
            Insert::Stored | Insert::Ephemeral => {
                self.seen
                    .lock()
                    .expect("nostr seen poisoned")
                    .insert(&ev.id);
                let _ = self.live.send(ev.clone());
                if order.is_some() {
                    self.index.dispatch(&ev, seq);
                }
                if let Some(tx) = &self.mesh_tx {
                    // The mesh distinguishes forwarded events from terminal
                    // room deliveries. Both may cross rooms; `seen` + the
                    // store stop the echo.
                    let _ = tx.try_send(Fresh {
                        event: ev.clone(),
                        origin: origin.clone(),
                    });
                }
                if let Some(tx) = &self.upstream_tx
                    && !matches!(origin, Origin::Upstream { .. })
                {
                    let _ = tx.try_send(ev.clone());
                }
                Submitted::ok(true, "")
            }
            Insert::Duplicate => Submitted::ok(false, "duplicate: already have this event"),
            Insert::Obsolete => Submitted::ok(false, "duplicate: a newer version is stored"),
            Insert::Deleted => Submitted::rejected("blocked: this event was deleted by its author"),
        };
        drop(order);
        if let Origin::Mesh { room, peer } | Origin::MeshDelivery { room, peer } = origin
            && !result.accepted
        {
            tracing::debug!(%room, %peer, id = %ev.id, message = %result.message, "nostr: mesh event not accepted");
        }
        result
    }

    /// Stored events matching any filter, newest first, at most `cap`
    /// (and each filter's own `limit`).
    pub fn query(&self, filters: &[Filter], cap: usize, now: u64) -> Vec<Event> {
        self.store().query(filters, cap, now)
    }

    /// `query` plus the sequence number of the last event it could have seen.
    pub fn query_with_seq(&self, filters: &[Filter], cap: usize, now: u64) -> (Vec<Event>, u64) {
        let store = self.store();
        (
            store.query(filters, cap, now),
            self.seq.load(Ordering::Relaxed),
        )
    }

    pub fn count(&self, filters: &[Filter], now: u64) -> usize {
        self.store().count(filters, now)
    }

    pub fn event_count(&self) -> usize {
        self.store().len()
    }

    /// NIP-11 relay information document.
    pub fn info_document(&self) -> Value {
        let cfg = &self.cfg;
        json!({
            "name": cfg.name,
            "description": cfg.description,
            "contact": cfg.contact,
            "software": "https://github.com/tik-choco-lab/mistl",
            "version": env!("CARGO_PKG_VERSION"),
            "supported_nips": [1, 9, 11, 40, 45],
            "limitation": {
                "max_message_length": cfg.max_event_bytes,
                "max_subscriptions": cfg.max_subscriptions,
                "max_filters": cfg.max_filters,
                "max_limit": cfg.max_limit,
                "restricted_writes": !cfg.write_pubkeys.is_empty(),
                "auth_required": false,
                "payment_required": false,
            },
        })
    }

    /// Writes new / removed events to disk.
    async fn flush(self: &Arc<Self>) {
        let Some(dir) = self.dir.clone() else {
            return;
        };
        let pending = self.store().take_pending();
        if pending.is_empty() {
            return;
        }
        let result = tokio::task::spawn_blocking(move || pending.apply(&dir))
            .await
            .map_err(|e| anyhow!("join error: {e}"))
            .and_then(|r| r);
        if let Err(error) = result {
            warn!(%error, "nostr: persisting events failed; will rewrite on next flush");
            self.store().mark_all_dirty();
        }
    }
}

fn reject_message(error: &EventError) -> String {
    let text = error.to_string();
    if text.starts_with("invalid:") {
        text
    } else {
        format!("invalid: {text}")
    }
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    crate::net::peer_auth::now_ms() / 1000
}

/// A running relay.
struct Running {
    relay: Arc<Relay>,
    url: String,
    tls: Option<tls::CertInfo>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    mesh: Option<Arc<mesh::Mesh>>,
    upstreams: Option<Arc<upstream::Upstreams>>,
}

static RUNNING: tokio::sync::Mutex<Option<Running>> = tokio::sync::Mutex::const_new(None);

fn validate(cfg: &NostrConfig) -> Result<()> {
    if cfg.max_events == 0
        || cfg.max_event_bytes < 1024
        || cfg.max_connections == 0
        || cfg.max_subscriptions == 0
        || cfg.max_filters == 0
        || cfg.max_limit == 0
    {
        bail!("[nostr] limits must be positive (max_event_bytes >= 1024)");
    }
    for pk in &cfg.write_pubkeys {
        if pk.len() != 64 || !pk.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("[nostr] write_pubkeys: {pk:?} is not a 64-hex pubkey");
        }
    }
    if cfg.cert_path.trim().is_empty() != cfg.key_path.trim().is_empty() {
        bail!("[nostr] cert_path and key_path must be set together");
    }
    for url in &cfg.upstreams {
        upstream::parse_url(url).with_context(|| format!("[nostr] upstreams: {url:?}"))?;
    }
    upstream_filters(cfg)?;
    for url in &cfg.bridge_relays {
        upstream::parse_url(url).with_context(|| format!("[nostr] bridge_relays: {url:?}"))?;
    }
    Ok(())
}

/// Parses `[nostr] upstream_filters` (JSON objects as text).
fn upstream_filters(cfg: &NostrConfig) -> Result<Vec<Filter>> {
    cfg.upstream_filters
        .iter()
        .map(|text| {
            let value: Value = serde_json::from_str(text)
                .with_context(|| format!("[nostr] upstream_filters: {text:?} is not JSON"))?;
            Filter::parse(&value).map_err(|e| anyhow!("[nostr] upstream_filters: {text:?}: {e}"))
        })
        .collect()
}

/// What each choice shares. Shown by the CLI before it asks, and in the error
/// when a start does not say which one is meant.
pub const SCOPE_HELP: &str = "\
Common:     joins the open room mistl-nostr-global-v1. Anyone in it can read and
            publish events. Events already stored on this relay and new ones are
            copied to the other relays, and stopping does not remove those copies.
Standalone: joins no room. Events are not copied to other mistl relays. Peer
            discovery still uses public relays, and any nostr.upstreams you set
            still receive events.
The choice is saved and also applies when mistl restarts.";

fn joins_common(rooms: &[String]) -> bool {
    rooms.iter().any(|room| room == COMMON_ROOM)
}

/// The rooms a start uses. The common room is the default, so being configured
/// is not consent: the caller has to name the scope.
fn rooms_for_start(saved: &[String], scope: Option<&str>) -> Result<Vec<String>> {
    match scope {
        Some("common") if joins_common(saved) => Ok(saved.to_vec()),
        Some("common") => Ok(vec![COMMON_ROOM.to_string()]),
        Some("standalone") => Ok(Vec::new()),
        Some(other) => bail!("unknown scope {other:?}; use \"common\" or \"standalone\""),
        None if joins_common(saved) => bail!(
            "choose who shares this relay before starting it\n{SCOPE_HELP}\n\
             Run `mistl nostr start --common` or `mistl nostr start --standalone`, \
             or choose on the dashboard's Nostr relay page."
        ),
        None => Ok(saved.to_vec()),
    }
}

/// Refuses `config.set nostr.enabled true` where `nostr.start` would ask for a
/// scope, before the setting is saved and starts the relay at the next launch.
pub async fn check_enable(state: &Arc<AppState>) -> Result<()> {
    if RUNNING.lock().await.is_none() {
        rooms_for_start(&state.config().nostr.rooms, None)?;
    }
    Ok(())
}

async fn start(args: &Value, state: &Arc<AppState>) -> Result<Value> {
    let scope = match args.get("scope") {
        None | Some(Value::Null) => None,
        Some(scope) => Some(scope.as_str().context("`scope` must be a string")?),
    };
    let mut guard = RUNNING.lock().await;
    if let Some(running) = guard.as_ref() {
        let rooms = &running.relay.cfg.rooms;
        if scope.is_some() && rooms_for_start(rooms, scope)? != *rooms {
            bail!("the relay is already running with other rooms; stop it first");
        }
    } else {
        let saved = state.config().nostr.rooms;
        let rooms = rooms_for_start(&saved, scope)?;
        if rooms != saved {
            // Saved first: a restart must not fall back to another scope.
            state.set_config_path("nostr.rooms", json!(rooms))?;
        }
        *guard = Some(launch(state).await?);
    }
    persist_enabled(state, true);
    Ok(status(guard.as_ref(), state))
}

async fn launch(state: &Arc<AppState>) -> Result<Running> {
    let cfg = state.config().nostr;
    validate(&cfg)?;
    let dir = crate::config::data_dir()
        .context("nostr: resolving data dir")?
        .join("nostr");

    let store = {
        let dir = dir.clone();
        let limits = StoreLimits {
            max_events: cfg.max_events,
        };
        tokio::task::spawn_blocking(move || Store::open(Some(&dir), limits, now_secs()))
            .await
            .context("nostr: loading events")??
    };

    let acceptor = if cfg.tls {
        let (cfg, dir) = (cfg.clone(), dir.clone());
        let (acceptor, info) = tokio::task::spawn_blocking(move || tls::acceptor(&cfg, &dir))
            .await
            .context("nostr: preparing TLS")??;
        Some((acceptor, info))
    } else {
        None
    };

    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("nostr: binding {}", cfg.listen))?;
    let local = listener.local_addr()?;
    let scheme = if acceptor.is_some() { "wss" } else { "ws" };
    let url = format!("{scheme}://{local}");

    let (mesh_tx, mesh_rx) = if cfg.rooms.is_empty() {
        (None, None)
    } else {
        let (tx, rx) = mpsc::channel(MESH_BUFFER);
        (Some(tx), Some(rx))
    };
    let (upstream_tx, upstream_rx) = if cfg.upstreams.is_empty() && !cfg.signaling_bridge {
        (None, None)
    } else {
        let (tx, rx) = mpsc::channel(MESH_BUFFER);
        (Some(tx), Some(rx))
    };
    let relay = Arc::new(Relay::new(
        cfg.clone(),
        store,
        Some(dir),
        mesh_tx,
        upstream_tx,
    ));
    let (shutdown, shutdown_rx) = watch::channel(false);

    let mut tasks = Vec::new();
    let (tls_acceptor, tls_info) = match acceptor {
        Some((a, i)) => (Some(a), Some(i)),
        None => (None, None),
    };
    tasks.push(tokio::spawn(server::serve(
        relay.clone(),
        listener,
        tls_acceptor,
        shutdown_rx.clone(),
    )));
    {
        let relay = relay.clone();
        let mut shutdown_rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(FLUSH_INTERVAL);
            loop {
                tokio::select! {
                    _ = tick.tick() => relay.flush().await,
                    _ = shutdown_rx.changed() => {
                        relay.flush().await;
                        return;
                    }
                }
            }
        }));
    }

    let mesh = match mesh_rx {
        Some(rx) => match mesh::Mesh::start(state, relay.clone(), cfg.rooms.clone(), rx).await {
            Ok(mesh) => Some(mesh),
            Err(error) => {
                // The relay itself still serves clients.
                warn!(%error, "nostr: mesh replication failed to start");
                None
            }
        },
        None => None,
    };
    let upstreams = upstream_rx.map(|rx| {
        // Without a running cluster this relay is its own gateway.
        let gateway = match &mesh {
            Some(mesh) => mesh.gateway(),
            None => watch::channel(true).1,
        };
        upstream::Upstreams::start(
            relay.clone(),
            upstream::Plan {
                upstreams: cfg.upstreams.clone(),
                filters: upstream_filters(&cfg).unwrap_or_default(),
                publish: cfg.upstream_publish,
                bridge: cfg.signaling_bridge.then(|| cfg.bridge_relays.clone()),
                mirror_kinds: cfg.mirror_kinds.clone(),
            },
            gateway,
            rx,
        )
    });
    info!(%url, events = relay.event_count(), "nostr: relay listening");
    Ok(Running {
        relay,
        url,
        tls: tls_info,
        shutdown,
        tasks,
        mesh,
        upstreams,
    })
}

async fn stop(state: &Arc<AppState>) -> Result<Value> {
    persist_enabled(state, false);
    let mut guard = RUNNING.lock().await;
    if let Some(running) = guard.take() {
        let _ = running.shutdown.send(true);
        if let Some(upstreams) = &running.upstreams {
            upstreams.stop().await;
        }
        if let Some(mesh) = &running.mesh {
            mesh.stop().await;
        }
        for task in running.tasks {
            // The flusher exits after its final flush; the server drops its
            // listener and connections on the shutdown signal.
            if tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .is_err()
            {
                warn!("nostr: a relay task did not stop in time");
            }
        }
        info!("nostr: relay stopped");
    }
    Ok(status(guard.as_ref(), state))
}

/// Persists `[nostr] enabled` (best-effort, like `tunnel`'s): the live
/// start/stop already happened and must not be reported as failed.
fn persist_enabled(state: &Arc<AppState>, enabled: bool) {
    let mut cfg = state.config();
    if cfg.nostr.enabled == enabled {
        return;
    }
    cfg.nostr.enabled = enabled;
    match cfg.save() {
        Ok(()) => state.set_config(cfg),
        Err(error) => {
            warn!(%error, enabled, "nostr: failed to persist [nostr] enabled")
        }
    }
}

/// While stopped, `rooms` are the saved ones the next start would use.
fn status(running: Option<&Running>, state: &AppState) -> Value {
    let Some(running) = running else {
        let rooms = state.config().nostr.rooms;
        return json!({ "running": false, "common": joins_common(&rooms), "rooms": rooms });
    };
    let relay = &running.relay;
    json!({
        "running": true,
        "url": running.url,
        "listen": relay.cfg.listen,
        "tls": running.tls.as_ref().map(|t| json!({
            "source": t.source,
            "cert_path": t.cert_path,
            "sha256": t.sha256_fingerprint,
        })),
        "events": relay.event_count(),
        "connections": relay.connections.load(Ordering::Relaxed),
        "subscriptions": relay.subscriptions.load(Ordering::Relaxed),
        "accepted": relay.accepted.load(Ordering::Relaxed),
        "rejected": relay.rejected.load(Ordering::Relaxed),
        "live_index": relay.cfg.live_index.then(|| relay.index.stats()),
        "common": joins_common(&relay.cfg.rooms),
        "rooms": relay.cfg.rooms,
        "mesh": running.mesh.as_ref().map(|m| m.status()),
        "upstreams": running.upstreams.as_ref().map(|u| u.status()),
    })
}

/// Starts the relay at daemon startup when `[nostr] enabled`.
pub fn spawn_background(state: Arc<AppState>) {
    if !state.config().nostr.enabled {
        return;
    }
    tokio::spawn(async move {
        // Serialize startup with live toggles so a queued start cannot undo a stop.
        let _apply = state.config_apply.lock().await;
        if !state.network.permitted() || !state.config().nostr.enabled {
            return;
        }
        let mut guard = RUNNING.lock().await;
        if guard.is_some() {
            return;
        }
        match launch(&state).await {
            Ok(running) => *guard = Some(running),
            Err(error) => warn!(%error, "nostr: relay failed to start"),
        }
    });
}

fn filters_arg(args: &Value) -> Result<Vec<Filter>> {
    let raw: Vec<Value> = match (args.get("filters"), args.get("filter")) {
        (Some(Value::Array(list)), _) => list.clone(),
        (_, Some(single)) if single.is_object() => vec![single.clone()],
        (None, None) => vec![json!({})],
        _ => bail!("`filters` must be an array of objects (or `filter` an object)"),
    };
    raw.iter()
        .map(|v| Filter::parse(v).map_err(|e| anyhow!("invalid filter: {e}")))
        .collect()
}

/// IPC entry point for `nostr.*` commands.
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "nostr.status" => Ok(status(RUNNING.lock().await.as_ref(), state)),
        "nostr.start" => start(&args, state).await,
        "nostr.stop" => stop(state).await,
        "nostr.query" => {
            let filters = filters_arg(&args)?;
            let guard = RUNNING.lock().await;
            let running = guard.as_ref().context("the nostr relay is not running")?;
            let cap = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(running.relay.cfg.max_limit)
                .min(running.relay.cfg.max_limit);
            let events = running.relay.query(&filters, cap, now_secs());
            Ok(json!({ "events": events }))
        }
        _ => bail!("unknown command: {cmd}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use event::{test_event, test_pubkey};

    fn relay(cfg: NostrConfig) -> Relay {
        let store = Store::open(None, StoreLimits { max_events: 100 }, 0).unwrap();
        Relay::new(cfg, store, None, None, None)
    }

    /// Any order of registering, replacing, expiring and leaving publishes what
    /// merging the subscriptions still held from scratch gives.
    #[test]
    fn published_interest_matches_a_full_merge_after_any_change() {
        use rand::{Rng, SeedableRng, rngs::StdRng};

        fn filter(rng: &mut StdRng, pool: usize) -> Filter {
            let mut raw = json!({});
            match rng.gen_range(0..12) {
                0..5 => raw["kinds"] = json!([25049]),
                5..10 => raw["kinds"] = json!([25050]),
                10 => raw["kinds"] = json!([25050, 25049, 25050]),
                _ => raw["kinds"] = json!([1, 25050]),
            }
            for (letter, share) in [("#d", 0.9), ("#p", 0.5), ("#e", 0.05)] {
                if rng.gen_bool(share) {
                    let count = rng.gen_range(0..5);
                    raw[letter] = (0..count)
                        .map(|_| format!("{:064}", rng.gen_range(0..pool)))
                        .collect();
                }
            }
            if rng.gen_bool(0.05) {
                raw["authors"] = json!([format!("{:064x}", rng.gen_range(0..pool))]);
            }
            if rng.gen_bool(0.05) {
                raw["ids"] = json!(["a".repeat(64)]);
            }
            Filter::parse(&raw).unwrap()
        }

        const TTL: Duration = Duration::from_secs(60);
        let mut seen = [false; 3];
        // Few values: much shared. Many: split, widened and truncated merges.
        for (seed, pool, sources, steps) in
            [(1, 4, 6, 1500), (2, 60, 60, 600), (3, 5000, 1200, 2500)]
        {
            let mut rng = StdRng::seed_from_u64(seed);
            let relay = relay(NostrConfig::default());
            let kinds = &relay.cfg().mirror_kinds;
            let mut held: HashMap<InterestSource, (Vec<Filter>, bool)> = HashMap::new();
            for step in 0..steps {
                let n = rng.gen_range(0..sources);
                let peer = n % 4 == 0 && seed != 3;
                let source = if peer {
                    InterestSource::Peer {
                        room: "room".into(),
                        peer: n.to_string(),
                    }
                } else {
                    InterestSource::Conn(n)
                };
                if rng.gen_ratio(1, 60) {
                    relay.prune_interest(Instant::now() + 2 * TTL);
                    held.retain(|_, (_, expires)| !*expires);
                } else if rng.gen_ratio(1, 6) {
                    relay.set_interest(source.clone(), &[], None);
                    held.remove(&source);
                } else {
                    let filters: Vec<_> = (0..rng.gen_range(1..4))
                        .map(|_| filter(&mut rng, pool))
                        .collect();
                    relay.set_interest(source.clone(), &filters, peer.then_some(TTL));
                    held.insert(source, (filters, peer));
                }
                if seed == 3 && step % 50 != 0 {
                    continue;
                }
                let conns = || {
                    held.iter()
                        .filter(|(source, _)| matches!(source, InterestSource::Conn(_)))
                        .flat_map(|(_, (filters, _))| filters)
                };
                let kept = |f: &&Filter| interest::mirrored(f, kinds);
                let all = held.values().flat_map(|(filters, _)| filters).filter(kept);
                let all = interest::merge(all, interest::MAX_MIRROR_FILTERS);
                let local = interest::merge(conns().filter(kept), interest::MAX_FILTERS);
                assert_eq!(**relay.interest().borrow(), all, "seed {seed}, step {step}");
                assert_eq!(
                    **relay.local_interest().borrow(),
                    local,
                    "seed {seed}, step {step}"
                );
                seen[0] |= all != local;
                seen[1] |=
                    interest::pack(conns().filter(kept)).len() > interest::MAX_MIRROR_FILTERS;
                let delivery = relay.local_delivery(DeliveryKind::Signal);
                seen[2] |=
                    matches!(&**delivery.borrow(), DeliveryInterest::Filters(f) if f.len() > 1);
            }
        }
        assert_eq!(seen, [true; 3], "a case was not reached");
    }

    #[test]
    fn common_room_needs_an_explicit_scope() {
        let common = vec![COMMON_ROOM.to_string()];
        let mixed = vec!["mine".to_string(), COMMON_ROOM.to_string()];
        let mine = vec!["mine".to_string()];
        assert!(SCOPE_HELP.contains(COMMON_ROOM));
        for saved in [&common, &mixed] {
            let error = rooms_for_start(saved, None).unwrap_err().to_string();
            assert!(error.contains("--common") && error.contains("--standalone"));
            assert_eq!(rooms_for_start(saved, Some("common")).unwrap(), *saved);
        }
        for saved in [&mine, &vec![]] {
            assert_eq!(rooms_for_start(saved, None).unwrap(), *saved);
            assert_eq!(rooms_for_start(saved, Some("common")).unwrap(), common);
        }
        for saved in [&common, &mixed, &mine] {
            assert!(
                rooms_for_start(saved, Some("standalone"))
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(rooms_for_start(&mine, Some("public")).is_err());
    }

    #[tokio::test]
    async fn unscoped_start_and_enable_leave_the_default_relay_stopped() {
        use crate::daemon::{Caller, dispatch_as};
        let state = AppState::for_test();
        let mut config = state.config();
        config.nostr = NostrConfig::default();
        state.set_config(config);
        for (cmd, args) in [
            ("nostr.start", json!({})),
            (
                "config.set",
                json!({"path": "nostr.enabled", "value": true}),
            ),
        ] {
            let error = dispatch_as(Caller::Ipc, cmd, args, &state)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("--standalone"), "{cmd}: {error}");
            assert!(!state.config().nostr.enabled);
        }
        let status = handle("nostr.status", json!({}), &state).await.unwrap();
        assert_eq!(
            status,
            json!({"running": false, "common": true, "rooms": [COMMON_ROOM]})
        );
    }

    #[test]
    fn submit_accepts_then_reports_duplicates() {
        let relay = relay(NostrConfig::default());
        let ev = test_event(&[1; 32], 1_000, 1, vec![], "hi");
        let first = relay.submit(ev.clone(), &Origin::Client, 1_000);
        assert!(first.accepted && first.fresh);
        let again = relay.submit(ev, &Origin::Client, 1_000);
        assert!(again.accepted && !again.fresh);
        assert!(again.message.starts_with("duplicate:"));
    }

    #[test]
    fn tampered_copy_of_a_known_event_is_invalid_not_duplicate() {
        let relay = relay(NostrConfig::default());
        let ev = test_event(&[1; 32], 1_000, 1, vec![], "hi");
        relay.submit(ev.clone(), &Origin::Client, 1_000);
        let mut forged = ev;
        forged.content = "tampered".into();
        let result = relay.submit(forged, &Origin::Client, 1_000);
        assert!(!result.accepted);
        assert!(result.message.starts_with("invalid:"), "{}", result.message);
    }

    #[test]
    fn write_policy_and_clock_checks() {
        let cfg = NostrConfig {
            write_pubkeys: vec![test_pubkey(&[1; 32])],
            ..NostrConfig::default()
        };
        let relay = relay(cfg);
        let other = test_event(&[2; 32], 1_000, 1, vec![], "x");
        let result = relay.submit(other, &Origin::Client, 1_000);
        assert!(result.message.starts_with("restricted:"));
        let future = test_event(&[1; 32], 1_000 + MAX_FUTURE_SECS + 1, 1, vec![], "x");
        assert!(!relay.submit(future, &Origin::Client, 1_000).accepted);
        let expired = test_event(
            &[1; 32],
            900,
            1,
            vec![vec!["expiration".into(), "950".into()]],
            "x",
        );
        assert!(!relay.submit(expired, &Origin::Client, 1_000).accepted);
    }

    #[test]
    fn ephemeral_events_fan_out_once_without_being_stored() {
        let relay = relay(NostrConfig::default());
        let mut live = relay.subscribe();
        let ev = test_event(&[1; 32], 1_000, 20_001, vec![], "typing");
        assert!(relay.submit(ev.clone(), &Origin::Client, 1_000).fresh);
        assert!(!relay.submit(ev.clone(), &Origin::Client, 1_000).fresh);
        assert_eq!(live.try_recv().unwrap().id, ev.id);
        assert!(live.try_recv().is_err());
        assert_eq!(relay.event_count(), 0);
    }

    #[test]
    fn local_delivery_tracks_full_client_interest_and_withdrawal_not_peers() {
        let relay = relay(NostrConfig {
            mirror_kinds: vec![],
            ..NostrConfig::default()
        });
        let local = relay.local_delivery(DeliveryKind::Signal);
        let target = Filter::parse(&json!({"kinds": [25050, 1], "#p": ["target"]})).unwrap();
        relay.set_interest(InterestSource::Conn(1), std::slice::from_ref(&target), None);
        let precise = DeliveryInterest::from_filters(std::slice::from_ref(&target));
        assert_eq!(*local.borrow().as_ref(), precise);
        assert!(relay.local_interest().borrow().is_empty());
        relay.set_interest(InterestSource::Conn(2), &[Filter::default()], None);
        assert_eq!(*local.borrow().as_ref(), DeliveryInterest::All);
        relay.set_interest(InterestSource::Conn(2), &[], None);
        assert_eq!(*local.borrow().as_ref(), precise);
        relay.set_interest(
            InterestSource::Peer {
                room: "room".into(),
                peer: "peer".into(),
            },
            &[Filter::default()],
            Some(Duration::from_secs(180)),
        );
        assert_eq!(*local.borrow().as_ref(), precise);
        relay.set_interest(InterestSource::Conn(1), &[], None);
        assert!(local.borrow().is_empty());
    }

    #[test]
    fn local_discovery_delivery_is_independent_of_signaling_and_upstream_mirror() {
        let relay = relay(NostrConfig {
            mirror_kinds: vec![],
            ..NostrConfig::default()
        });
        let signal = relay.local_delivery(DeliveryKind::Signal);
        let discovery = relay.local_delivery(DeliveryKind::Discovery);
        let scopes =
            Filter::parse(&json!({"kinds": [25049], "#d": ["prev", "now", "next"]})).unwrap();
        let expected = DeliveryInterest::from_scope_filters(std::slice::from_ref(&scopes));
        relay.set_interest(InterestSource::Conn(1), std::slice::from_ref(&scopes), None);
        assert_eq!(**discovery.borrow(), expected);
        assert!(signal.borrow().is_empty());
        assert!(relay.local_interest().borrow().is_empty());
        relay.set_interest(
            InterestSource::Conn(2),
            &[Filter::parse(&json!({"kinds": [25050], "#p": ["target"]})).unwrap()],
            None,
        );
        assert_eq!(**discovery.borrow(), expected);
        assert!(!signal.borrow().is_empty());
        relay.set_interest(
            InterestSource::Peer {
                room: "room".into(),
                peer: "peer".into(),
            },
            &[Filter::default()],
            Some(Duration::from_secs(180)),
        );
        assert_eq!(**discovery.borrow(), expected);
        relay.set_interest(InterestSource::Conn(1), &[], None);
        assert!(discovery.borrow().is_empty());
        assert!(!signal.borrow().is_empty());
    }

    #[test]
    fn local_delivery_source_overflow_fails_open_without_retaining_extra_connections() {
        let filter = Filter::parse(&json!({"#p": ["target"]})).unwrap();
        let projected = DeliveryInterest::from_filters(std::slice::from_ref(&filter));
        let mut local = LocalDelivery::default();
        for conn in 0..MAX_INTEREST_SOURCES {
            local.sources.insert(conn as u64, projected.clone());
        }
        assert_eq!(
            local.set(DeliveryKind::Signal, MAX_INTEREST_SOURCES as u64, &[filter]),
            DeliveryInterest::All
        );
        assert!(local.sources.is_empty());
        // Cannot prove all untracked connections have closed.
        assert_eq!(
            local.set(DeliveryKind::Signal, 0, &[]),
            DeliveryInterest::All
        );
    }
}
