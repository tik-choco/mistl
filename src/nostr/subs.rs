//! Which WebSocket sessions an event may concern, and their live queues. Used
//! only with `[nostr] live_index`.
//!
//! The index maps (kind, `#p` value), (kind, `#d` value) or the kind alone to
//! subscriptions; filters without such a key are checked for every event. It
//! only narrows: [`SessionSubs`] makes the final decision with
//! `Filter::matches` against the subscriptions as they are when the event
//! leaves the queue. Keys are hashes, so a collision costs one extra wake.
//! Measurements: `docs/nostr-live-delivery.md`.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};

use serde::Serialize;
use tokio::sync::Notify;

use super::event::Event;
use super::filter::Filter;

const MAX_FILTER_KEYS: usize = 64;
const MAX_CONN_KEYS: usize = 4096;
const MAX_QUEUE_EVENTS: usize = 1024;
const MAX_QUEUE_BYTES: usize = 2 * 1024 * 1024;

type Key = u64;
type Sub = (u64, u32);

#[derive(Default)]
pub(super) struct SubIndex {
    hash: RandomState,
    inner: RwLock<Inner>,
    dispatched: AtomicU64,
    candidates: AtomicU64,
    filter_checks: AtomicU64,
    queued: AtomicU64,
    dropped: AtomicU64,
}

#[derive(Default)]
struct Inner {
    /// (kind, #p/#d value): close enough to exact that the session alone decides.
    tagged: HashMap<Key, BTreeMap<Sub, Arc<LiveQueue>>>,
    /// Kind only, and filters with no usable key: matched before waking anyone.
    by_kind: HashMap<Key, BTreeSet<Sub>>,
    fallback: BTreeSet<Sub>,
    connections: HashMap<u64, Connection>,
}

struct Connection {
    queue: Arc<LiveQueue>,
    subs: HashMap<u32, IndexedSub>,
    keys: usize,
}

struct IndexedSub {
    filters: Arc<[Filter]>,
    tagged: HashSet<Key>,
    by_kind: HashSet<Key>,
    fallback: bool,
}

/// How a filter is found. An empty list is a filter that can never match.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Tagged(Vec<Key>),
    ByKind(Vec<Key>),
    Fallback,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DispatchStats {
    pub candidates: u64,
    pub matches_calls: u64,
    pub queued: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct LiveStats {
    dispatched: u64,
    candidates: u64,
    /// Filters checked before queueing; sessions check again on delivery.
    filter_checks: u64,
    queued: u64,
    dropped: u64,
}

impl Inner {
    fn unlink(&mut self, sub: Sub, entry: IndexedSub) {
        for key in entry.tagged {
            if let Entry::Occupied(mut posting) = self.tagged.entry(key) {
                posting.get_mut().remove(&sub);
                if posting.get().is_empty() {
                    posting.remove();
                }
            }
        }
        for key in entry.by_kind {
            if let Entry::Occupied(mut posting) = self.by_kind.entry(key) {
                posting.get_mut().remove(&sub);
                if posting.get().is_empty() {
                    posting.remove();
                }
            }
        }
        if entry.fallback {
            self.fallback.remove(&sub);
        }
    }

    fn remove(&mut self, conn: u64, sub: u32) {
        if let Some(connection) = self.connections.get_mut(&conn)
            && let Some(entry) = connection.subs.remove(&sub)
        {
            connection.keys -= entry.tagged.len() + entry.by_kind.len();
            self.unlink((conn, sub), entry);
        }
    }
}

impl SubIndex {
    fn key(&self, kind: u32, tag: Option<(char, &str)>) -> Key {
        self.hash.hash_one((kind, tag))
    }

    fn plan(&self, filter: &Filter) -> Plan {
        if filter.ids.as_ref().is_some_and(Vec::is_empty)
            || filter.authors.as_ref().is_some_and(Vec::is_empty)
            || filter.kinds.as_ref().is_some_and(Vec::is_empty)
            || filter.tags.values().any(Vec::is_empty)
        {
            return Plan::Tagged(Vec::new());
        }
        let Some(kinds) = &filter.kinds else {
            return Plan::Fallback;
        };
        let kinds: BTreeSet<_> = kinds.iter().copied().collect();
        if kinds.len() > MAX_FILTER_KEYS {
            return Plan::Fallback;
        }
        for tag in ['p', 'd'] {
            if let Some(values) = filter.tags.get(&tag) {
                let values: BTreeSet<_> = values.iter().map(String::as_str).collect();
                if kinds.len() * values.len() <= MAX_FILTER_KEYS {
                    return Plan::Tagged(
                        kinds
                            .iter()
                            .flat_map(|&kind| {
                                values.iter().map(move |&v| self.key(kind, Some((tag, v))))
                            })
                            .collect(),
                    );
                }
            }
        }
        Plan::ByKind(kinds.into_iter().map(|kind| self.key(kind, None)).collect())
    }

    pub fn connect(&self, conn: u64) -> Arc<LiveQueue> {
        let queue = Arc::new(LiveQueue::default());
        let mut inner = self
            .inner
            .write()
            .expect("nostr subscription index poisoned");
        assert!(!inner.connections.contains_key(&conn));
        inner.connections.insert(
            conn,
            Connection {
                queue: queue.clone(),
                subs: HashMap::new(),
                keys: 0,
            },
        );
        queue
    }

    pub fn set(&self, conn: u64, sub: u32, filters: Arc<[Filter]>) {
        let plans: Vec<_> = filters.iter().map(|filter| self.plan(filter)).collect();
        let mut inner = self
            .inner
            .write()
            .expect("nostr subscription index poisoned");
        inner.remove(conn, sub);
        let Some(connection) = inner.connections.get(&conn) else {
            return;
        };
        let queue = connection.queue.clone();
        let mut budget = MAX_CONN_KEYS - connection.keys;
        let mut entry = IndexedSub {
            filters,
            tagged: HashSet::new(),
            by_kind: HashSet::new(),
            fallback: false,
        };
        for plan in plans {
            let (set, mut keys) = match plan {
                Plan::Tagged(keys) => (&mut entry.tagged, keys),
                Plan::ByKind(keys) => (&mut entry.by_kind, keys),
                Plan::Fallback => {
                    entry.fallback = true;
                    continue;
                }
            };
            keys.sort_unstable();
            keys.dedup();
            keys.retain(|key| !set.contains(key));
            if keys.len() <= budget {
                budget -= keys.len();
                set.extend(keys);
            } else {
                entry.fallback = true;
            }
        }
        for &key in &entry.tagged {
            let posting = inner.tagged.entry(key).or_default();
            posting.insert((conn, sub), queue.clone());
        }
        for &key in &entry.by_kind {
            inner.by_kind.entry(key).or_default().insert((conn, sub));
        }
        if entry.fallback {
            inner.fallback.insert((conn, sub));
        }
        let connection = inner.connections.get_mut(&conn).expect("connected");
        connection.keys = MAX_CONN_KEYS - budget;
        connection.subs.insert(sub, entry);
    }

    pub fn remove(&self, conn: u64, sub: u32) {
        self.inner
            .write()
            .expect("nostr subscription index poisoned")
            .remove(conn, sub);
    }

    pub fn disconnect(&self, conn: u64) {
        let mut inner = self
            .inner
            .write()
            .expect("nostr subscription index poisoned");
        if let Some(connection) = inner.connections.remove(&conn) {
            for (sub, entry) in connection.subs {
                inner.unlink((conn, sub), entry);
            }
        }
    }

    /// Queues the event once for every connection that may want it. The caller
    /// serializes calls, so all queues see the same order.
    pub fn dispatch(&self, event: &Arc<Event>, seq: u64) -> DispatchStats {
        let inner = self
            .inner
            .read()
            .expect("nostr subscription index poisoned");
        let mut tagged = Vec::new();
        if !inner.tagged.is_empty() {
            let mut tags = HashSet::new();
            for tag in &event.tags {
                if let [name, value, ..] = tag.as_slice() {
                    match name.as_str() {
                        "p" => tags.insert(('p', value.as_str())),
                        "d" => tags.insert(('d', value.as_str())),
                        _ => false,
                    };
                }
            }
            for tag in tags {
                if let Some(posting) = inner.tagged.get(&self.key(event.kind, Some(tag))) {
                    tagged.extend(posting.iter().map(|(&(conn, _), queue)| (conn, queue)));
                }
            }
        }
        let candidates = tagged.len();
        tagged.sort_unstable_by_key(|&(conn, _)| conn);
        tagged.dedup_by_key(|&mut (conn, _)| conn);

        let bytes = event_bytes(event);
        let (mut matches_calls, mut queued, mut dropped) = (0, 0, 0);
        let mut push = |queue: &LiveQueue| {
            dropped += queue.push(Live {
                seq,
                event: event.clone(),
                bytes,
            });
            queued += 1;
        };
        // Matching a whole room here would serialize work its sessions do in parallel.
        for (_, queue) in &tagged {
            push(queue);
        }
        let by_kind = inner.by_kind.get(&self.key(event.kind, None));
        let mut broad: Vec<Sub> = by_kind
            .into_iter()
            .flatten()
            .chain(&inner.fallback)
            .copied()
            .collect();
        broad.sort_unstable();
        broad.dedup();
        let mut last_queued = None;
        for &(conn, sub) in &broad {
            if last_queued == Some(conn)
                || tagged
                    .binary_search_by_key(&conn, |&(conn, _)| conn)
                    .is_ok()
            {
                continue;
            }
            let connection = &inner.connections[&conn];
            if connection.subs[&sub].filters.iter().any(|filter| {
                matches_calls += 1;
                filter.matches(event)
            }) {
                push(&connection.queue);
                last_queued = Some(conn);
            }
        }
        let stats = DispatchStats {
            candidates: (candidates + broad.len()) as u64,
            matches_calls,
            queued,
        };
        self.dispatched.fetch_add(1, Relaxed);
        self.candidates.fetch_add(stats.candidates, Relaxed);
        self.filter_checks.fetch_add(stats.matches_calls, Relaxed);
        self.queued.fetch_add(stats.queued, Relaxed);
        self.dropped.fetch_add(dropped, Relaxed);
        stats
    }

    pub fn stats(&self) -> LiveStats {
        LiveStats {
            dispatched: self.dispatched.load(Relaxed),
            candidates: self.candidates.load(Relaxed),
            filter_checks: self.filter_checks.load(Relaxed),
            queued: self.queued.load(Relaxed),
            dropped: self.dropped.load(Relaxed),
        }
    }

    /// Queued (events, bytes) over all connections, and the fullest one's bytes.
    #[cfg(test)]
    pub fn queued_now(&self) -> (usize, usize, usize) {
        let inner = self.inner.read().unwrap();
        inner
            .connections
            .values()
            .fold((0, 0, 0), |(n, bytes, max), connection| {
                let queue = connection.queue.queue.lock().unwrap();
                (
                    n + queue.items.len(),
                    bytes + queue.bytes,
                    max.max(queue.bytes),
                )
            })
    }

    #[cfg(test)]
    pub fn index_len(&self) -> (usize, usize, usize) {
        let inner = self.inner.read().unwrap();
        (
            inner.connections.len(),
            inner.tagged.len() + inner.by_kind.len(),
            inner.fallback.len(),
        )
    }
}

pub(super) struct Live {
    pub seq: u64,
    pub event: Arc<Event>,
    bytes: usize,
}

fn event_bytes(event: &Event) -> usize {
    384 + event.content.len()
        + event
            .tags
            .iter()
            .map(|tag| 24 + tag.iter().map(|part| 24 + part.len()).sum::<usize>())
            .sum::<usize>()
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Live>,
    bytes: usize,
    skipped: u64,
}

#[derive(Default)]
pub(super) struct LiveQueue {
    queue: Mutex<Queue>,
    notify: Notify,
}

impl LiveQueue {
    fn push(&self, item: Live) -> u64 {
        let mut queue = self.queue.lock().expect("nostr live queue poisoned");
        let was_empty = queue.items.is_empty();
        let mut dropped = 0;
        while !queue.items.is_empty()
            && (queue.items.len() >= MAX_QUEUE_EVENTS || queue.bytes + item.bytes > MAX_QUEUE_BYTES)
        {
            queue.bytes -= queue.items.pop_front().expect("queue has items").bytes;
            dropped += 1;
        }
        queue.bytes += item.bytes;
        queue.skipped += dropped;
        queue.items.push_back(item);
        drop(queue);
        if was_empty {
            self.notify.notify_one();
        }
        dropped
    }

    pub async fn recv(&self) -> (Live, u64) {
        loop {
            {
                let mut queue = self.queue.lock().expect("nostr live queue poisoned");
                if let Some(item) = queue.items.pop_front() {
                    queue.bytes -= item.bytes;
                    if queue.items.is_empty() && queue.items.capacity() > 64 {
                        queue.items.shrink_to(64);
                    }
                    return (item, std::mem::take(&mut queue.skipped));
                }
            }
            // The single consumer checks on every poll after a wake or cancellation.
            // notify_one stores a permit even if the empty check raced with a push.
            self.notify.notified().await;
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.queue.lock().unwrap().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue
            .lock()
            .expect("nostr live queue poisoned")
            .items
            .is_empty()
    }

    pub fn history_ids(&self, stored: &[Event], boundary: u64) -> HashSet<String> {
        let stored: HashSet<_> = stored.iter().map(|event| event.id.as_str()).collect();
        self.queue
            .lock()
            .expect("nostr live queue poisoned")
            .items
            .iter()
            .take_while(|item| item.seq <= boundary)
            .filter(|item| stored.contains(item.event.id.as_str()))
            .map(|item| item.event.id.clone())
            .collect()
    }
}

/// A connection's subscriptions and, for each, where its REQ snapshot falls in
/// the relay's event sequence, so queued events are neither lost nor repeated.
#[derive(Default)]
pub(super) struct SessionSubs {
    subs: HashMap<String, SessionSub>,
    free_keys: Vec<u32>,
    next_key: u32,
}

struct SessionSub {
    key: u32,
    filters: Arc<[Filter]>,
    /// Last event accepted before the current REQ's history query.
    boundary: u64,
    /// The same for the first REQ of this id since it was last closed.
    origin: u64,
    /// Queued events already sent as that history.
    history: HashSet<String>,
}

impl SessionSubs {
    pub fn len(&self) -> usize {
        self.subs.len()
    }

    pub fn filters(&self) -> impl Iterator<Item = &Filter> {
        self.subs.values().flat_map(|sub| sub.filters.iter())
    }

    pub fn key(&self, id: &str) -> Option<u32> {
        self.subs.get(id).map(|sub| sub.key)
    }

    pub fn key_for_set(&mut self, id: &str) -> u32 {
        self.key(id)
            .or_else(|| self.free_keys.pop())
            .unwrap_or_else(|| {
                let key = self.next_key;
                self.next_key = key.checked_add(1).expect("nostr session key overflow");
                key
            })
    }

    pub fn set(
        &mut self,
        id: &str,
        key: u32,
        filters: Arc<[Filter]>,
        boundary: u64,
        history: HashSet<String>,
    ) -> bool {
        let origin = self.subs.get(id).map_or(boundary, |sub| sub.origin);
        self.subs
            .insert(
                id.to_owned(),
                SessionSub {
                    key,
                    filters,
                    boundary,
                    origin,
                    history,
                },
            )
            .is_none()
    }

    pub fn close(&mut self, id: &str) -> Option<u32> {
        let sub = self.subs.remove(id)?;
        self.free_keys.push(sub.key);
        Some(sub.key)
    }

    pub fn deliveries(&mut self, live: &Live) -> Vec<&str> {
        self.subs
            .iter_mut()
            .filter_map(|(id, sub)| {
                let eligible = if live.seq > sub.boundary {
                    sub.history = HashSet::new();
                    true
                } else {
                    // Queued under the filters this REQ replaced. Ephemeral events
                    // are in no history, so dropping them here would lose them.
                    live.seq > sub.origin && !sub.history.contains(&live.event.id)
                };
                (eligible && sub.filters.iter().any(|filter| filter.matches(&live.event)))
                    .then_some(id.as_str())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn event() -> Event {
        Event {
            id: String::new(),
            pubkey: String::new(),
            created_at: 0,
            kind: 1,
            tags: Vec::new(),
            content: String::new(),
            sig: String::new(),
        }
    }

    fn value(n: usize) -> String {
        if n == 0 { String::new() } else { n.to_string() }
    }

    fn filter(rng: &mut StdRng) -> Filter {
        let mut filter = Filter::default();
        if rng.gen_ratio(1, 9) {
            return filter;
        }
        if rng.gen_ratio(1, 5) {
            filter.ids = Some(
                (0..rng.gen_range(0..6))
                    .map(|_| format!("{:064x}", rng.gen_range(0..8)))
                    .collect(),
            );
        }
        if rng.gen_ratio(1, 5) {
            filter.authors = Some(
                (0..rng.gen_range(0..6))
                    .map(|_| format!("{:064x}", rng.gen_range(0..8)))
                    .collect(),
            );
        }
        if rng.gen_ratio(3, 4) {
            filter.kinds = Some(if rng.gen_ratio(1, 9) {
                (0..rng.gen_range(65..90)).collect()
            } else {
                (0..rng.gen_range(0..7))
                    .map(|_| rng.gen_range(0..8))
                    .collect()
            });
        }
        for tag in ['p', 'd', 'e'] {
            if rng.gen_ratio(1, 3) {
                let values = if rng.gen_ratio(1, 9) {
                    (0..rng.gen_range(65..90)).map(value).collect()
                } else {
                    (0..rng.gen_range(0..6))
                        .map(|_| value(rng.gen_range(0..5)))
                        .collect()
                };
                filter.tags.insert(tag, values);
            }
        }
        filter.since = rng.gen_ratio(1, 4).then(|| rng.gen_range(0..8));
        filter.until = rng.gen_ratio(1, 4).then(|| rng.gen_range(0..8));
        filter.limit = rng.gen_ratio(1, 4).then(|| rng.gen_range(0..5));
        filter
    }

    fn random_event(rng: &mut StdRng) -> Arc<Event> {
        let mut event = Event {
            id: format!("{:064x}", rng.gen_range(0..8)),
            pubkey: format!("{:064x}", rng.gen_range(0..8)),
            kind: rng.gen_range(0..8),
            created_at: rng.gen_range(0..8),
            ..event()
        };
        for _ in 0..rng.gen_range(0..9) {
            let mut tag = vec![["p", "d", "e"][rng.gen_range(0..3)].to_owned()];
            if rng.gen_ratio(4, 5) {
                tag.push(value(rng.gen_range(0..5)));
            }
            event.tags.push(tag);
        }
        Arc::new(event)
    }

    struct ModelConn {
        queue: Arc<LiveQueue>,
        session: SessionSubs,
        subs: HashMap<String, Arc<[Filter]>>,
    }

    #[test]
    fn differential_100000_operations() {
        for seed in [42, 117, 5049, 5050] {
            let index = SubIndex::default();
            let mut rng = StdRng::seed_from_u64(seed);
            let mut connections: [Option<ModelConn>; 20] = std::array::from_fn(|_| None);
            for seq in 1..=25_000 {
                let conn = rng.gen_range(0..connections.len());
                let op = rng.gen_range(0..100);
                let slot = &mut connections[conn];
                let conn = conn as u64;
                match op {
                    0..6 if slot.is_none() => {
                        *slot = Some(ModelConn {
                            queue: index.connect(conn),
                            session: SessionSubs::default(),
                            subs: HashMap::new(),
                        });
                    }
                    6..11 if slot.is_some() => {
                        index.disconnect(conn);
                        *slot = None;
                    }
                    11..20 => {
                        if let Some(state) = slot {
                            let id = rng.gen_range(0..8).to_string();
                            if let Some(key) = state.session.close(&id) {
                                index.remove(conn, key);
                            }
                            state.subs.remove(&id);
                        }
                    }
                    20..50 => {
                        if let Some(state) = slot {
                            let mut ids = (0..8)
                                .map(|i| i.to_string())
                                .filter(|id| state.subs.contains_key(id) == (op >= 35))
                                .collect::<Vec<_>>();
                            if !ids.is_empty() {
                                let id = ids.swap_remove(rng.gen_range(0..ids.len()));
                                let filters: Arc<[Filter]> = (0..rng.gen_range(0..=4))
                                    .map(|_| filter(&mut rng))
                                    .collect();
                                let key = state.session.key_for_set(&id);
                                index.set(conn, key, filters.clone());
                                state
                                    .session
                                    .set(&id, key, filters.clone(), seq, HashSet::new());
                                state.subs.insert(id, filters);
                            }
                        }
                    }
                    50.. => {
                        let event = random_event(&mut rng);
                        let stats = index.dispatch(&event, seq);
                        let mut queued = 0;
                        for (conn, state) in connections.iter_mut().enumerate() {
                            let Some(state) = state else { continue };
                            let mut expected = state
                                .subs
                                .iter()
                                .filter_map(|(id, filters)| {
                                    filters
                                        .iter()
                                        .any(|filter| filter.matches(&event))
                                        .then_some(id.as_str())
                                })
                                .collect::<Vec<_>>();
                            // A tag hit may wake a session that then delivers nothing.
                            assert!(
                                expected.is_empty() || !state.queue.is_empty(),
                                "seed {seed}, seq {seq}, conn {conn}"
                            );
                            if !state.queue.is_empty() {
                                queued += 1;
                                let (item, skipped) = state.queue.recv().now_or_never().unwrap();
                                assert_eq!(skipped, 0);
                                assert_eq!(item.seq, seq);
                                assert!(Arc::ptr_eq(&item.event, &event));
                                let mut delivered = state.session.deliveries(&item);
                                delivered.sort_unstable();
                                expected.sort_unstable();
                                assert_eq!(
                                    delivered, expected,
                                    "seed {seed}, seq {seq}, conn {conn}"
                                );
                                assert!(state.queue.is_empty());
                            }
                        }
                        assert_eq!(stats.queued, queued);
                    }
                    _ => {}
                }
            }
            for conn in 0..connections.len() as u64 {
                index.disconnect(conn);
            }
            assert_eq!(index.index_len(), (0, 0, 0));
        }
    }

    fn filters(json: serde_json::Value) -> Arc<[Filter]> {
        Arc::from([Filter::parse(&json).unwrap()])
    }

    #[test]
    fn plans_use_deduped_p_then_d_then_kind_and_skip_impossible_filters() {
        use serde_json::json;

        let index = SubIndex::default();
        let p = index.key(1, Some(('p', "")));
        let d = index.key(1, Some(('d', "scope")));
        let kind = index.key(1, None);
        for (filter, expected) in [
            (
                json!({"kinds": vec![1; 100], "#p": vec![""; 100], "#d": ["scope"]}),
                Plan::Tagged(vec![p]),
            ),
            (
                json!({"kinds": [1], "#p": (0..65).map(value).collect::<Vec<_>>(), "#d": ["scope"]}),
                Plan::Tagged(vec![d]),
            ),
            (
                json!({"kinds": [1], "#e": ["thread"]}),
                Plan::ByKind(vec![kind]),
            ),
            (
                json!({"kinds": [1], "#p": [""], "#e": []}),
                Plan::Tagged(vec![]),
            ),
            (json!({"kinds": [1], "ids": []}), Plan::Tagged(vec![])),
            (json!({"kinds": [1], "authors": []}), Plan::Tagged(vec![])),
            (json!({"#d": ["scope"]}), Plan::Fallback),
            (
                json!({"kinds": (0..65).collect::<Vec<_>>(), "#p": ["x"]}),
                Plan::Fallback,
            ),
        ] {
            assert_eq!(
                index.plan(&Filter::parse(&filter).unwrap()),
                expected,
                "{filter}"
            );
        }

        let queue = index.connect(1);
        let scope = filters(json!({"kinds": [1], "#d": ["scope"]}));
        index.set(1, 0, Arc::from([scope[0].clone(), scope[0].clone()]));
        index.set(1, 1, scope);
        let repeated = Arc::new(Event {
            tags: vec![
                vec!["d".into()],
                vec!["d".into(), "other".into()],
                vec!["d".into(), "scope".into()],
                vec!["d".into(), "scope".into()],
            ],
            ..event()
        });
        assert_eq!(
            index.dispatch(&repeated, 1),
            DispatchStats {
                candidates: 2,
                matches_calls: 0,
                queued: 1
            }
        );
        assert!(queue.recv().now_or_never().is_some());
        assert!(queue.is_empty());

        // One connection found through every kind of posting is still queued once.
        index.set(1, 2, filters(json!({"kinds": [1]})));
        index.set(1, 3, filters(json!({})));
        let both = Arc::new(Event {
            tags: vec![vec!["d".into(), "scope".into()]],
            ..event()
        });
        assert_eq!(index.dispatch(&both, 2).queued, 1);
        index.remove(1, 0);
        index.remove(1, 1);
        assert_eq!(index.dispatch(&both, 3).queued, 1);
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn key_budget_falls_back_and_replacement_reclaims_postings() {
        let index = SubIndex::default();
        let queue = index.connect(0);
        let cap = (MAX_CONN_KEYS / MAX_FILTER_KEYS) as u32;
        for sub in 0..=cap {
            let start = sub * MAX_FILTER_KEYS as u32;
            index.set(
                0,
                sub,
                Arc::from([Filter {
                    kinds: Some((start..start + MAX_FILTER_KEYS as u32).collect()),
                    ..Filter::default()
                }]),
            );
        }
        assert_eq!(index.index_len(), (1, MAX_CONN_KEYS, 1));
        let event = Arc::new(Event {
            kind: MAX_CONN_KEYS as u32,
            ..event()
        });
        assert_eq!(index.dispatch(&event, 1).queued, 1);
        assert!(queue.recv().now_or_never().is_some());
        index.remove(0, 0);
        index.set(
            0,
            cap,
            Arc::from([Filter {
                kinds: Some(vec![event.kind]),
                ..Filter::default()
            }]),
        );
        assert_eq!(
            index.index_len(),
            (1, MAX_CONN_KEYS - MAX_FILTER_KEYS + 1, 0)
        );
        assert_eq!(index.dispatch(&event, 2).queued, 1);
        index.disconnect(0);
        assert_eq!(index.index_len(), (0, 0, 0));
    }

    #[test]
    fn count_limit_drops_oldest_and_a_slow_reader_does_not_affect_another() {
        let index = SubIndex::default();
        let slow = index.connect(0);
        let fast = index.connect(1);
        for conn in [0, 1] {
            index.set(conn, 0, Arc::from([Filter::default()]));
        }
        let event = Arc::new(event());
        let count = MAX_QUEUE_EVENTS as u64;
        for seq in 1..=count + 3 {
            assert_eq!(index.dispatch(&event, seq).queued, 2);
            let (item, skipped) = fast.recv().now_or_never().unwrap();
            assert_eq!((item.seq, skipped), (seq, 0));
        }
        for seq in 4..=count + 3 {
            let (item, skipped) = slow.recv().now_or_never().unwrap();
            assert_eq!((item.seq, skipped), (seq, if seq == 4 { 3 } else { 0 }));
        }
        assert!(slow.is_empty());
        assert!(slow.queue.lock().unwrap().items.capacity() <= 64);
        assert_eq!(
            index.stats(),
            LiveStats {
                dispatched: count + 3,
                candidates: 2 * (count + 3),
                filter_checks: 2 * (count + 3),
                queued: 2 * (count + 3),
                dropped: 3
            }
        );
    }

    #[test]
    fn byte_limit_counts_tags_and_allows_one_oversized_event() {
        let queue = LiveQueue::default();
        let half = Arc::new(Event {
            tags: vec![vec!["v".repeat(MAX_QUEUE_BYTES / 2 - 432)]],
            ..event()
        });
        let oversized = Arc::new(Event {
            content: "x".repeat(MAX_QUEUE_BYTES),
            ..event()
        });
        for (seq, event, dropped) in [
            (1, &half, 0),
            (2, &half, 0),
            (3, &half, 1),
            (4, &oversized, 2),
        ] {
            assert_eq!(
                queue.push(Live {
                    seq,
                    event: event.clone(),
                    bytes: event_bytes(event)
                }),
                dropped
            );
        }
        let (item, skipped) = queue.recv().now_or_never().unwrap();
        assert_eq!((item.seq, skipped), (4, 3));
        assert!(Arc::ptr_eq(&item.event, &oversized));
        assert!(queue.is_empty());
        assert_eq!(queue.queue.lock().unwrap().bytes, 0);
    }

    #[tokio::test]
    async fn recv_is_cancel_safe_before_and_after_notification() {
        let index = SubIndex::default();
        let queue = index.connect(0);
        index.set(0, 0, Arc::from([Filter::default()]));
        let event = Arc::new(event());

        tokio::select! {
            biased;
            _ = queue.recv() => panic!("empty queue"),
            _ = std::future::ready(()) => {}
        }
        index.dispatch(&event, 1);
        tokio::select! {
            biased;
            _ = std::future::ready(()) => {},
            _ = queue.recv() => panic!("the ready branch wins"),
        }
        assert_eq!(queue.recv().now_or_never().unwrap().0.seq, 1);

        {
            let mut pending = std::pin::pin!(queue.recv());
            assert!(futures_util::poll!(&mut pending).is_pending());
            index.dispatch(&event, 2);
        }
        assert_eq!(queue.recv().now_or_never().unwrap().0.seq, 2);
        assert!(queue.is_empty());

        let mut pending = std::pin::pin!(queue.recv());
        assert!(futures_util::poll!(&mut pending).is_pending());
        index.dispatch(&event, 3);
        assert_eq!(pending.await.0.seq, 3);
    }
}
