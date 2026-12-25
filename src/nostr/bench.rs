//! Linux live delivery benchmarks, using the lab profile.
//!
//! CONNS=100000 ROOMS=1000 DIST=zipf EVENTS=100 RATE=100 DURATION=10 NOSTR_BENCH_OUT=/tmp/nostr.jsonl cargo test --offline --locked --profile lab -p mistl --bin mistl -- --ignored --exact nostr::bench::mem --nocapture
//! CONNS=100 RATE=150 DURATION=10 SLOW=2 NOSTR_BENCH_OUT=/tmp/nostr.jsonl cargo test --offline --locked --profile lab -p mistl --bin mistl -- --ignored --exact nostr::bench::ws --nocapture
//! mem compares ENGINE=broadcast (every connection sees every event, as before the index) with
//! ENGINE=indexed; ws measures the real relay with LIVE_INDEX=0 or 1. See docs/nostr-live-delivery.md.
//! footprint reports the heap that idle subscriptions need, with no events at all.
//! ws with SLOW=n FLOOD_KIB=k EVENT_BYTES=b sends k KiB meant only for each of n clients that never
//! read (FLOOD_SHARED=1: the same events to all of them) and samples what the server holds.
//! interest times `Relay::set_interest` alone: CONNS connections register, rotate and disconnect.
//! CHURN counts rotations per event in mem and per second in ws. Each rotation replaces two REQs.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, sleep_until, timeout};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

use super::{
    InterestSource, Relay,
    event::{Event, test_event},
    filter::Filter,
    now_secs, server,
    store::{Store, StoreLimits},
    subs::{SessionSubs, SubIndex},
};
use crate::config::NostrConfig;

const DISC: u32 = 25049;
const MSG: u32 = 25050;
const AUTHORS: usize = 64;
const WARMUP: usize = 4;
const LIVE_CAPACITY: usize = 1024;
const RELAXED: Ordering = Ordering::Relaxed;
type Subscriptions = HashMap<String, Vec<Filter>>;
type Client = WebSocketStream<TcpStream>;

fn env<T: FromStr>(key: &str, default: T) -> T
where
    T::Err: Display,
{
    std::env::var(key).map_or(default, |s| {
        s.parse().unwrap_or_else(|e| panic!("{key}: {e}"))
    })
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Dist {
    Uniform,
    Zipf,
    Giant,
}

impl FromStr for Dist {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "uniform" => Ok(Self::Uniform),
            "zipf" => Ok(Self::Zipf),
            "giant" => Ok(Self::Giant),
            _ => Err("expected uniform, zipf or giant"),
        }
    }
}

#[derive(Serialize)]
struct Params {
    conns: usize,
    rooms: usize,
    dist: Dist,
    events: usize,
    rate: f64,
    duration: f64,
    churn: f64,
    seed: u64,
    rep: u64,
    extra_subs: usize,
    fallback_pct: f64,
    slow: usize,
    live_index: u8,
    flood_kib: usize,
    flood_shared: u8,
    event_bytes: usize,
    label: String,
    serialize: bool,
    workers: usize,
}

impl Params {
    fn read() -> Self {
        let p = Self {
            conns: env("CONNS", 100),
            rooms: env("ROOMS", 10),
            dist: env("DIST", Dist::Uniform),
            events: env("EVENTS", 100),
            rate: env("RATE", 100.),
            duration: env("DURATION", 5.),
            churn: env("CHURN", 0.),
            seed: env("SEED", 1),
            rep: env("REP", 0),
            extra_subs: env("EXTRA_SUBS", 0),
            fallback_pct: env("FALLBACK_PCT", 0.),
            slow: env("SLOW", 0),
            live_index: env("LIVE_INDEX", 0),
            flood_kib: env("FLOOD_KIB", 0),
            flood_shared: env("FLOOD_SHARED", 0),
            event_bytes: env("EVENT_BYTES", 48 * 1024),
            label: env("LABEL", String::new()),
            serialize: env("SERIALIZE", 1) == 1,
            workers: env("WORKERS", 8),
        };
        assert!(p.conns > 0 && p.rooms > 0 && p.events > 0 && p.workers > 0);
        assert!(p.rate.is_finite() && p.rate > 0. && p.duration.is_finite() && p.duration > 0.);
        assert!(p.churn.is_finite() && p.churn >= 0. && (0. ..=100.).contains(&p.fallback_pct));
        p
    }

    fn open_events(&self) -> usize {
        (self.rate * self.duration).ceil() as usize
    }
}

fn key(domain: &str, a: usize, b: usize) -> String {
    hex::encode(Sha256::digest(format!("{domain}/{a}/{b}")))
}

fn secret(author: usize) -> [u8; 32] {
    [author as u8 + 1; 32]
}

struct Room {
    members: Vec<usize>,
    scopes: [String; 4],
    sentinels: [String; 4],
}

struct Conn {
    room: usize,
    slot: usize,
    pubkey: String,
    fallback: Option<usize>,
}

#[derive(Clone, Copy)]
enum Target {
    Directed(Option<usize>),
    Room(usize),
}

struct Route {
    target: Target,
    kind: u32,
    author: usize,
    expected: u64,
}

impl Route {
    fn matches(&self, conn: usize, c: &Conn, sub: &str) -> bool {
        match sub {
            "fallback" => c.fallback == Some(self.author),
            "disc" | "msg" if (sub == "disc") == (self.kind == DISC) => match self.target {
                Target::Directed(to) => to == Some(conn),
                Target::Room(room) => c.room == room,
            },
            _ => false,
        }
    }
}

struct Workload {
    conns: Vec<Conn>,
    rooms: Vec<Room>,
    authors: Vec<String>,
    fallback_counts: [u64; AUTHORS],
    now: u64,
}

impl Workload {
    fn new(p: &Params, now: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(p.seed);
        let n = if matches!(p.dist, Dist::Giant) {
            1
        } else {
            p.rooms
        };
        let mut total = 0.;
        let zipf: Vec<_> = (1..=n)
            .map(|i| {
                total += 1. / i as f64;
                total
            })
            .collect();
        let mut rooms: Vec<_> = (0..n)
            .map(|r| Room {
                members: Vec::new(),
                scopes: std::array::from_fn(|b| key("scope", r, b)),
                sentinels: std::array::from_fn(|b| key("sentinel", r, b)),
            })
            .collect();
        let mut fallback_counts = [0; AUTHORS];
        let mut fallbacks = (p.conns as f64 * p.fallback_pct / 100.).round() as usize;
        let conns = (0..p.conns)
            .map(|i| {
                let room = match p.dist {
                    Dist::Uniform => rng.gen_range(0..n),
                    Dist::Zipf => {
                        let sample = rng.gen_range(0. ..total);
                        zipf.partition_point(|&x| x <= sample)
                    }
                    Dist::Giant => 0,
                };
                let slot = rooms[room].members.len();
                rooms[room].members.push(i);
                let fallback = (rng.gen_range(0..p.conns - i) < fallbacks).then(|| {
                    fallbacks -= 1;
                    let author = rng.gen_range(0..AUTHORS);
                    fallback_counts[author] += 1;
                    author
                });
                Conn {
                    room,
                    slot,
                    pubkey: key("conn", i, 0),
                    fallback,
                }
            })
            .collect();
        let authors = (0..AUTHORS)
            .map(|a| test_event(&secret(a), now, DISC, vec![], "").pubkey)
            .collect();
        Self {
            conns,
            rooms,
            authors,
            fallback_counts,
            now,
        }
    }

    fn window(&self, c: &Conn, offset: usize) -> [(&'static str, Value); 2] {
        let room = &self.rooms[c.room];
        let d = &room.scopes[offset..offset + 3];
        let s = &room.sentinels[offset..offset + 3];
        let since = self.now.saturating_sub(600);
        [
            ("disc", json!({"kinds":[DISC], "since":since, "#d":d})),
            (
                "msg",
                json!({"kinds":[MSG], "since":since, "#d":d, "#p":[c.pubkey,s[0],s[1],s[2]]}),
            ),
        ]
    }

    fn requests(&self, c: &Conn, extra: usize) -> impl Iterator<Item = (String, Value)> {
        self.window(c, 0)
            .into_iter()
            .map(|(id, v)| (id.into(), v))
            .chain(
                c.fallback
                    .map(|a| ("fallback".into(), json!({"authors":[self.authors[a]]}))),
            )
            .chain((0..extra).map(|i| {
                (
                    format!("extra{i}"),
                    json!({"kinds":[1], "#p":[key("unused", i, 0)]}),
                )
            }))
    }

    fn event(&self, rng: &mut StdRng, i: usize, signed: bool) -> (Event, Route) {
        let sender = &self.conns[rng.gen_range(0..self.conns.len())];
        let room = &self.rooms[sender.room];
        let author = rng.gen_range(0..AUTHORS);
        let mut tags = vec![vec!["d".into(), room.scopes[1].clone()]];
        let (kind, target, expected) = match rng.gen_range(0..100) {
            0..70 => {
                let to = (room.members.len() > 1).then(|| {
                    let slot = rng.gen_range(0..room.members.len() - 1);
                    room.members[slot + usize::from(slot >= sender.slot)]
                });
                let p = to.map_or_else(
                    || key("unused-recipient", i, 0),
                    |c| self.conns[c].pubkey.clone(),
                );
                tags.push(vec!["p".into(), p]);
                (MSG, Target::Directed(to), u64::from(to.is_some()))
            }
            70..80 => {
                tags.push(vec!["p".into(), room.sentinels[1].clone()]);
                (MSG, Target::Room(sender.room), room.members.len() as u64)
            }
            _ => (DISC, Target::Room(sender.room), room.members.len() as u64),
        };
        let content = format!("{i:016x}{}", "x".repeat(584));
        let event = if signed {
            test_event(&secret(author), self.now, kind, tags, &content)
        } else {
            Event {
                id: format!("{i:064x}"),
                pubkey: self.authors[author].clone(),
                created_at: self.now,
                kind,
                tags,
                content,
                sig: "0".repeat(128),
            }
        };
        (
            event,
            Route {
                target,
                kind,
                author,
                expected: expected + self.fallback_counts[author],
            },
        )
    }
}

fn subscription((id, raw): (impl Into<String>, Value)) -> (String, Vec<Filter>) {
    (id.into(), vec![Filter::parse(&raw).unwrap()])
}

thread_local! { static WORKER: Cell<usize> = const { Cell::new(0) }; }

fn runtime(workers: usize) -> Runtime {
    let next = AtomicUsize::new(0);
    Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .on_thread_start(move || WORKER.set(next.fetch_add(1, RELAXED)))
        .build()
        .unwrap()
}

const BINS: usize = 64 * 32;

struct Histogram {
    bins: Box<[AtomicU64]>,
    max: AtomicU64,
}

impl Histogram {
    fn new() -> Self {
        Self {
            bins: (0..BINS).map(|_| AtomicU64::new(0)).collect(),
            max: AtomicU64::new(0),
        }
    }

    fn record(&self, duration: Duration) {
        let ns = (duration.as_nanos() as u64).max(1);
        let exp = ns.ilog2();
        let base = 1u64 << exp;
        let bin = (((ns - base) as u128 * 32) >> exp) as usize;
        self.bins[32 * exp as usize + bin].fetch_add(1, RELAXED);
        self.max.fetch_max(ns, RELAXED);
    }
}

fn percentiles<'a>(histograms: impl Iterator<Item = &'a Histogram>) -> Value {
    let mut bins = [0u64; BINS];
    let mut max = 0;
    for h in histograms {
        max = max.max(h.max.swap(0, RELAXED));
        for (total, count) in bins.iter_mut().zip(&h.bins) {
            *total += count.swap(0, RELAXED);
        }
    }
    let count: u64 = bins.iter().sum();
    let percentile = |pct| {
        let rank = (count * pct as u64).div_ceil(100);
        let mut cumulative = 0;
        bins.iter().zip(0..).find_map(|(&n, i)| {
            cumulative += n;
            (rank > 0 && cumulative >= rank).then(|| {
                let midpoint = 2f64.powi(i / 32) * (1. + (f64::from(i % 32) + 0.5) / 32.);
                midpoint.min(max as f64) / 1000.
            })
        })
    };
    json!({"samples":count, "p50":percentile(50), "p95":percentile(95), "p99":percentile(99),
        "max":(count > 0).then_some(max as f64 / 1000.)})
}

#[derive(Clone, Copy)]
enum Count {
    Wakes,
    Candidates,
    Calls,
    Matches,
    Delivered,
    Lagged,
    Rotations,
    Duplicates,
    Unexpected,
    Queue,
}
const COUNTS: usize = Count::Queue as usize + 1;

#[repr(align(64))]
struct Shard {
    counts: [AtomicU64; COUNTS],
    latency: Histogram,
    churn: Histogram,
}

impl Shard {
    fn add(&self, count: Count, n: u64) {
        self.counts[count as usize].fetch_add(n, RELAXED);
    }

    fn complete(&self, count: Count, n: u64) {
        self.counts[count as usize].fetch_add(n, Ordering::Release);
    }

    fn queue_depth(&self, depth: usize) {
        let max = &self.counts[Count::Queue as usize];
        let depth = depth.min(LIVE_CAPACITY) as u64;
        if depth > max.load(RELAXED) {
            max.store(depth, RELAXED);
        }
    }
}

struct Sink {
    shards: Vec<Shard>,
    sent: Vec<OnceLock<Instant>>,
    serialize: bool,
    offered: AtomicUsize,
    queued: AtomicU64,
}

impl Sink {
    fn new(p: &Params, events: usize) -> Self {
        Self {
            shards: (0..p.workers)
                .map(|_| Shard {
                    counts: Default::default(),
                    latency: Histogram::new(),
                    churn: Histogram::new(),
                })
                .collect(),
            sent: (0..events).map(|_| OnceLock::new()).collect(),
            serialize: p.serialize,
            offered: AtomicUsize::new(0),
            queued: AtomicU64::new(0),
        }
    }

    fn shard(&self) -> &Shard {
        &self.shards[WORKER.get() % self.shards.len()]
    }
    fn total(&self, count: Count) -> u64 {
        self.shards
            .iter()
            .map(|s| s.counts[count as usize].load(Ordering::Acquire))
            .sum()
    }

    fn deliver(&self, _conn: usize, sub: &str, event: &Event) {
        if self.serialize {
            black_box(json!(["EVENT", sub, event]).to_string());
        }
        let i = usize::from_str_radix(&event.id[48..], 16).unwrap();
        self.receive(i, Instant::now());
    }

    fn receive(&self, i: usize, now: Instant) {
        let shard = self.shard();
        shard
            .latency
            .record(now.duration_since(*self.sent[i].get().unwrap()));
        shard.add(Count::Delivered, 1);
    }

    fn take(&self, mem: bool) -> (Value, Value, Value) {
        let read = |count: Count| -> u64 {
            let values = self
                .shards
                .iter()
                .map(|s| s.counts[count as usize].swap(0, RELAXED));
            if matches!(count, Count::Queue) {
                values.max().unwrap()
            } else {
                values.sum()
            }
        };
        let counters = json!({
            "wakes":mem.then(|| read(Count::Wakes)), "candidates":mem.then(|| read(Count::Candidates)),
            "filter_matches_calls":mem.then(|| read(Count::Calls)), "true_matches":mem.then(|| read(Count::Matches)),
            "delivered":read(Count::Delivered), "lagged":mem.then(|| read(Count::Lagged)),
            "max_queue_depth":mem.then(|| read(Count::Queue)), "rotations_applied":read(Count::Rotations),
            "duplicates":(!mem).then(|| read(Count::Duplicates)), "unexpected":(!mem).then(|| read(Count::Unexpected))
        });
        (
            counters,
            percentiles(self.shards.iter().map(|s| &s.latency)),
            percentiles(self.shards.iter().map(|s| &s.churn)),
        )
    }
}

#[repr(align(64))]
struct Pending(AtomicUsize);

struct Completion {
    pending: Vec<Pending>,
    remaining: AtomicUsize,
    done: Notify,
}

impl Completion {
    fn new(n: usize) -> Arc<Self> {
        Self::with_shards(n, 64)
    }

    fn with_shards(n: usize, shards: usize) -> Arc<Self> {
        let shards = n.min(shards);
        Arc::new(Self {
            pending: (0..shards)
                .map(|i| Pending(AtomicUsize::new((n - i).div_ceil(shards))))
                .collect(),
            remaining: AtomicUsize::new(shards),
            done: Notify::new(),
        })
    }

    fn arrive(&self, conn: usize) {
        if self.pending[conn % self.pending.len()]
            .0
            .fetch_sub(1, Ordering::AcqRel)
            == 1
            && self.remaining.fetch_sub(1, Ordering::AcqRel) == 1
        {
            self.done.notify_one();
        }
    }

    async fn wait(&self) {
        if self.remaining.load(Ordering::Acquire) != 0 {
            self.done.notified().await;
        }
    }
}

struct Rotation {
    edits: [(String, Vec<Filter>); 2],
    done: Option<oneshot::Sender<()>>,
}

trait Engine {
    fn new(w: &Workload, p: &Params, sink: Arc<Sink>) -> Self;
    fn name(&self) -> &'static str;
    fn replace(&self, conn: usize, rotation: Rotation);
    fn completion(&self, expected: u64) -> Arc<Completion>;
    fn publish(&self, event: Arc<Event>, closed: Option<Arc<Completion>>);
    async fn drain(&self, events: usize, rotations: u64);
    async fn shutdown(&mut self);
}

#[derive(Clone)]
struct Live {
    event: Arc<Event>,
    closed: Option<Arc<Completion>>,
}

struct Broadcast {
    live: broadcast::Sender<Live>,
    controls: Vec<mpsc::UnboundedSender<Rotation>>,
    tasks: JoinSet<()>,
    sink: Arc<Sink>,
}

impl Engine for Broadcast {
    fn new(w: &Workload, p: &Params, sink: Arc<Sink>) -> Self {
        let (live, _) = broadcast::channel::<Live>(LIVE_CAPACITY);
        let mut tasks = JoinSet::new();
        let controls = w.conns.iter().enumerate().map(|(i, c)| {
            let mut subs: Subscriptions = w.requests(c, p.extra_subs).map(subscription).collect();
            let (tx, mut rx) = mpsc::unbounded_channel::<Rotation>();
            let mut live = live.subscribe();
            let sink = sink.clone();
            tasks.spawn(async move {
                let mut next = 0;
                loop {
                    tokio::select! {
                        control = rx.recv() => {
                            let Some(rotation) = control else { break };
                            let start = Instant::now();
                            subs.extend(rotation.edits);
                            let shard = sink.shard();
                            shard.churn.record(start.elapsed());
                            shard.complete(Count::Rotations, 1);
                            if let Some(done) = rotation.done { let _ = done.send(()); }
                        }
                        received = live.recv() => {
                            let shard = sink.shard();
                            // Sample the offered backlog without taking the broadcast tail lock.
                            shard.queue_depth(sink.offered.load(RELAXED).saturating_sub(next));
                            match received {
                                Ok(Live { event, closed }) => {
                                    next += 1;
                                    let (mut calls, mut matches) = (0, 0);
                                    for (id, filters) in &subs {
                                        if filters.iter().any(|filter| { calls += 1; filter.matches(&event) }) {
                                            matches += 1;
                                            sink.deliver(i, id, &event);
                                        }
                                    }
                                    shard.add(Count::Calls, calls);
                                    shard.add(Count::Matches, matches);
                                    shard.add(Count::Candidates, 1);
                                    shard.complete(Count::Wakes, 1);
                                    if let Some(done) = closed { done.arrive(i); }
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => {
                                    next += n as usize;
                                    shard.complete(Count::Lagged, n);
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });
            tx
        }).collect();
        Self {
            live,
            controls,
            tasks,
            sink,
        }
    }
    fn name(&self) -> &'static str {
        "broadcast"
    }
    fn replace(&self, conn: usize, rotation: Rotation) {
        self.controls[conn].send(rotation).unwrap();
    }
    fn completion(&self, _expected: u64) -> Arc<Completion> {
        Completion::new(self.controls.len())
    }
    fn publish(&self, event: Arc<Event>, closed: Option<Arc<Completion>>) {
        assert!(self.live.send(Live { event, closed }).is_ok());
    }
    async fn drain(&self, events: usize, rotations: u64) {
        let expected = (events * self.controls.len()) as u64;
        while self.sink.total(Count::Wakes) + self.sink.total(Count::Lagged) < expected
            || self.sink.total(Count::Rotations) < rotations
        {
            sleep(Duration::from_millis(1)).await;
        }
    }
    async fn shutdown(&mut self) {
        self.tasks.abort_all();
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                assert!(error.is_cancelled(), "{error}");
            }
        }
        self.controls.clear();
    }
}

/// The production index and queue, with the session's delivery decision.
struct Indexed {
    index: Arc<SubIndex>,
    seq: Arc<AtomicU64>,
    closed: Arc<RwLock<Option<Arc<Completion>>>>,
    controls: Vec<mpsc::UnboundedSender<Rotation>>,
    tasks: JoinSet<()>,
    sink: Arc<Sink>,
}

impl Engine for Indexed {
    fn new(w: &Workload, p: &Params, sink: Arc<Sink>) -> Self {
        let index = Arc::new(SubIndex::default());
        let seq = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(RwLock::new(None::<Arc<Completion>>));
        let mut tasks = JoinSet::new();
        let mut controls = Vec::new();
        for (i, c) in w.conns.iter().enumerate() {
            let conn = i as u64;
            let queue = index.connect(conn);
            let mut subs = SessionSubs::default();
            let (index, seq, closed) = (index.clone(), seq.clone(), closed.clone());
            let set = move |subs: &mut SessionSubs, (id, filters): (String, Vec<Filter>)| {
                let filters: Arc<[Filter]> = filters.into();
                let key = subs.key_for_set(&id);
                index.set(conn, key, filters.clone());
                subs.set(&id, key, filters, seq.load(RELAXED), HashSet::new());
            };
            for request in w.requests(c, p.extra_subs) {
                set(&mut subs, subscription(request));
            }
            let (tx, mut rx) = mpsc::unbounded_channel::<Rotation>();
            controls.push(tx);
            let sink = sink.clone();
            tasks.spawn(async move {
                loop {
                    tokio::select! {
                        control = rx.recv() => {
                            let Some(rotation) = control else { break };
                            let start = Instant::now();
                            for edit in rotation.edits { set(&mut subs, edit); }
                            let shard = sink.shard();
                            shard.churn.record(start.elapsed());
                            shard.complete(Count::Rotations, 1);
                            if let Some(done) = rotation.done { let _ = done.send(()); }
                        }
                        (live, skipped) = queue.recv() => {
                            let shard = sink.shard();
                            let filters = subs.filters().count() as u64;
                            let ids = subs.deliveries(&live);
                            shard.add(Count::Matches, ids.len() as u64);
                            shard.add(Count::Calls, filters);
                            shard.queue_depth(queue.len() + 1);
                            for id in &ids { sink.deliver(i, id, &live.event); }
                            shard.complete(Count::Lagged, skipped);
                            shard.complete(Count::Wakes, 1);
                            if let Some(done) = closed.read().unwrap().as_ref() {
                                for _ in &ids { done.arrive(0); }
                            }
                        }
                    }
                }
            });
        }
        Self {
            index,
            seq,
            closed,
            controls,
            tasks,
            sink,
        }
    }
    fn name(&self) -> &'static str {
        "indexed"
    }
    fn replace(&self, conn: usize, rotation: Rotation) {
        self.controls[conn].send(rotation).unwrap();
    }
    fn completion(&self, expected: u64) -> Arc<Completion> {
        Completion::with_shards(expected as usize, 1)
    }
    fn publish(&self, event: Arc<Event>, closed: Option<Arc<Completion>>) {
        *self.closed.write().unwrap() = closed;
        let stats = self
            .index
            .dispatch(&event, self.seq.fetch_add(1, RELAXED) + 1);
        let shard = self.sink.shard();
        shard.add(Count::Candidates, stats.candidates);
        shard.add(Count::Calls, stats.matches_calls);
        self.sink.queued.fetch_add(stats.queued, RELAXED);
    }
    async fn drain(&self, _events: usize, rotations: u64) {
        while self.sink.total(Count::Wakes) + self.sink.total(Count::Lagged)
            < self.sink.queued.load(RELAXED)
            || self.sink.total(Count::Rotations) < rotations
        {
            sleep(Duration::from_millis(1)).await;
        }
    }
    async fn shutdown(&mut self) {
        self.tasks.abort_all();
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                assert!(error.is_cancelled(), "{error}");
            }
        }
        for conn in 0..self.controls.len() {
            self.index.disconnect(conn as u64);
        }
        assert_eq!(self.index.index_len(), (0, 0, 0));
        self.controls.clear();
    }
}

fn rss(pid: &str) -> [Option<u64>; 2] {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    ["VmRSS:", "VmHWM:"].map(|key| {
        status.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|kb| kb * 1024)
        })
    })
}

fn self_cpu() -> [f64; 2] {
    // getrusage initializes the output on success.
    let mut usage = std::mem::MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );
    let usage = unsafe { usage.assume_init() };
    [usage.ru_utime, usage.ru_stime].map(|t| t.tv_sec as f64 + t.tv_usec as f64 / 1e6)
}

fn loadavg() -> Option<Vec<f64>> {
    fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .take(3)
        .map(|v| v.parse().ok())
        .collect()
}

struct Start {
    wall: Instant,
    cpu: [f64; 2],
    load: Option<Vec<f64>>,
    rss: [Option<u64>; 2],
}

impl Start {
    fn new() -> Self {
        let (load, rss) = (loadavg(), rss("self"));
        Self {
            wall: Instant::now(),
            cpu: self_cpu(),
            load,
            rss,
        }
    }

    fn finish(self, n: usize, wall: Duration, cpu: Option<[f64; 2]>) -> Value {
        let [user, sys] = delta(self.cpu, self_cpu());
        let [cpu_user, cpu_sys] = cpu.unwrap_or([user, sys]);
        let end = rss("self");
        let per_event = |seconds| (n > 0).then(|| seconds * 1e6 / n as f64);
        json!({"process_cpu_user_seconds":user, "process_cpu_sys_seconds":sys,
            "cpu_us_per_event":per_event(cpu_user + cpu_sys), "wall_us_per_event":per_event(wall.as_secs_f64()),
            "loadavg_start":self.load, "loadavg_end":loadavg(),
            "rss_bytes_start":self.rss[0], "rss_bytes_end":end[0], "rss_hwm_bytes":end[1]})
    }
}

fn delta(start: [f64; 2], end: [f64; 2]) -> [f64; 2] {
    [end[0] - start[0], end[1] - start[1]]
}

fn row(p: &Params, bench: &str, engine: &str, phase: &str) -> Value {
    let mut row = serde_json::to_value(p).unwrap();
    let common = json!({"bench":bench, "engine":engine, "phase":phase,
        "server_peak_rss_bytes":null, "server_peak_queued_bytes":null, "server_peak_queued_events":null,
        "server_fullest_queue_bytes":null, "server_queue_dropped":null, "flood_published":null,
        "flood_accepted":null, "slow_disconnected":null,
        "git_sha":std::env::var("BENCH_SHA").ok(), "host_cpus":std::thread::available_parallelism().ok().map(usize::from),
        "server_cpu_user_seconds":null, "server_cpu_sys_seconds":null, "server_rss_bytes_start":null,
        "server_rss_bytes_end":null, "server_rss_hwm_bytes":null, "server_voluntary_context_switches":null,
        "server_involuntary_context_switches":null, "registration_seconds":null, "publish_us":null,
        "churn_apply_us":null, "publisher_connections":null, "ok_accepted":null, "ok_rejected":null,
        "ok_missing":null, "ok_duplicates":null, "drain_timed_out":null, "cleanup_seconds":null,
        "rss_before_connections_bytes":null, "rss_after_connections_bytes":null, "rss_after_cleanup_bytes":null,
        "warmup_events":null, "achieved_rate":null, "churn_per_event":null, "churn_per_second":null});
    extend(&mut row, common);
    row
}

fn extend(row: &mut Value, fields: Value) {
    row.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
}

fn emit(row: Value) {
    let line = format!("{row}\n");
    println!("{row}");
    if let Some(path) = std::env::var_os("NOSTR_BENCH_OUT") {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
    }
}

async fn pace(start: Instant, at: f64) {
    sleep_until((start + Duration::from_secs_f64(at)).into()).await;
}

struct MemRun<'a, E> {
    p: &'a Params,
    workload: &'a Workload,
    engine: E,
    sink: Arc<Sink>,
    events: Vec<(Arc<Event>, u64)>,
    rng: StdRng,
    windows: Vec<usize>,
}

impl<E: Engine> MemRun<'_, E> {
    async fn phase(&mut self, range: std::ops::Range<usize>, closed: bool, warm: bool) -> Value {
        let (mut expected, mut n, mut rotations) = (0, 0, 0);
        let publish = Histogram::new();
        let start = Start::new();
        for (slot, i) in range.enumerate() {
            if !closed {
                pace(start.wall, slot as f64 / self.p.rate).await;
                if start.wall.elapsed().as_secs_f64() >= self.p.duration {
                    break;
                }
            }
            let due = if warm {
                0
            } else {
                ((slot + 1) as f64 * self.p.churn) as u64
            };
            while rotations < due {
                let conn = self.rng.gen_range(0..self.windows.len());
                self.windows[conn] ^= 1;
                let edits = self
                    .workload
                    .window(&self.workload.conns[conn], self.windows[conn]);
                let (done, wait) = if closed {
                    let (done, wait) = oneshot::channel();
                    (Some(done), Some(wait))
                } else {
                    (None, None)
                };
                self.engine.replace(
                    conn,
                    Rotation {
                        edits: edits.map(subscription),
                        done,
                    },
                );
                if let Some(wait) = wait {
                    timeout(Duration::from_secs(10), wait)
                        .await
                        .unwrap()
                        .unwrap();
                }
                rotations += 1;
            }
            let (event, count) = &self.events[i];
            let event = event.clone();
            let completion = closed.then(|| self.engine.completion(*count));
            self.sink.offered.store(i + 1, RELAXED);
            self.sink.sent[i].set(Instant::now()).unwrap();
            let publish_start = Instant::now();
            self.engine.publish(event, completion.clone());
            publish.record(publish_start.elapsed());
            expected += count;
            n += 1;
            if let Some(done) = completion {
                timeout(Duration::from_secs(10), done.wait())
                    .await
                    .expect("closed event timed out");
                assert_eq!(
                    self.sink.total(Count::Delivered),
                    expected,
                    "closed delivery mismatch at event {i}"
                );
            }
        }
        if !closed {
            pace(start.wall, self.p.duration).await;
        }
        let wall = start.wall.elapsed();
        let drain = Instant::now();
        let timed_out = !closed
            && timeout(Duration::from_secs(10), self.engine.drain(n, rotations))
                .await
                .is_err();
        let drain_seconds = drain.elapsed().as_secs_f64();
        let cleanup_seconds = if timed_out {
            let cleanup = Instant::now();
            self.engine.shutdown().await;
            Some(cleanup.elapsed().as_secs_f64())
        } else {
            None
        };
        let mut row = row(
            self.p,
            "mem",
            self.engine.name(),
            if closed { "closed" } else { "open" },
        );
        extend(&mut row, start.finish(n, wall, None));
        let (counters, latency, churn) = self.sink.take(true);
        self.sink.queued.store(0, RELAXED);
        let delivered = counters["delivered"].as_u64().unwrap();
        extend(
            &mut row,
            json!({"warmup_events":WARMUP, "churn_per_event":self.p.churn,
            "rotations_requested":rotations, "published":n, "expected":expected, "delivered":delivered,
            "lost":expected.saturating_sub(delivered), "counters":counters, "latency_us":latency,
            "publish_us":percentiles(std::iter::once(&publish)), "churn_apply_us":churn,
            "achieved_rate":n as f64 / wall.as_secs_f64(), "drain_timed_out":timed_out,
            "drain_seconds":drain_seconds, "cleanup_seconds":cleanup_seconds}),
        );
        row
    }
}

async fn run_mem<E: Engine>(p: &Params, w: &Workload) -> [Value; 2] {
    let closed_end = WARMUP + p.events;
    let end = closed_end + p.open_events();
    let mut rng = StdRng::seed_from_u64(p.seed);
    let events = (0..end)
        .map(|i| {
            let (event, route) = w.event(&mut rng, i, false);
            (Arc::new(event), route.expected)
        })
        .collect();
    let sink = Arc::new(Sink::new(p, end));
    let before = rss("self")[0];
    let registration = Instant::now();
    let engine = E::new(w, p, sink.clone());
    let registered = registration.elapsed().as_secs_f64();
    let after = rss("self")[0];
    let mut run = MemRun {
        p,
        workload: w,
        engine,
        sink,
        events,
        rng: StdRng::seed_from_u64(p.seed ^ 1),
        windows: vec![0; p.conns],
    };
    run.phase(0..WARMUP, true, true).await;
    let closed_end = WARMUP + p.events;
    let closed = run.phase(WARMUP..closed_end, true, false).await;
    let open = run.phase(closed_end..run.events.len(), false, false).await;
    let cleanup = Instant::now();
    run.engine.shutdown().await;
    let cleanup = open["cleanup_seconds"]
        .as_f64()
        .unwrap_or_else(|| cleanup.elapsed().as_secs_f64());
    let cleaned = rss("self")[0];
    [closed, open].map(|mut row| {
        extend(&mut row, json!({"rss_before_connections_bytes":before, "rss_after_connections_bytes":after,
            "rss_after_cleanup_bytes":cleaned, "cleanup_seconds":cleanup, "registration_seconds":registered}));
        row
    })
}

#[test]
#[ignore]
fn mem() {
    let p = Params::read();
    let workload = Workload::new(&p, now_secs());
    runtime(p.workers).block_on(async {
        for name in env("ENGINE", "broadcast".to_owned())
            .split(',')
            .map(str::trim)
        {
            let rows = match name {
                "broadcast" => run_mem::<Broadcast>(&p, &workload).await,
                "indexed" => run_mem::<Indexed>(&p, &workload).await,
                _ => panic!("unknown ENGINE {name}"),
            };
            for row in rows {
                emit(row);
            }
        }
    });
}

/// The process and, once its input is closed, the line it ends with.
struct Server {
    child: Child,
    output: Option<BufReader<ChildStdout>>,
}

impl Server {
    fn start(max_connections: usize, live_index: bool) -> (Self, u16) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "nostr::bench::ws_server",
                "--nocapture",
            ])
            .env("NOSTR_BENCH_MAX_CONNECTIONS", max_connections.to_string())
            .env("LIVE_INDEX", u8::from(live_index).to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().map(BufReader::new);
        let mut server = Self { child, output };
        let port = server
            .output
            .as_mut()
            .unwrap()
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .find_map(|line| {
                line.strip_prefix("PORT=")
                    .map(|port| port.parse::<u16>().unwrap())
            })
            .expect("server exited before reporting its port");
        (server, port)
    }

    /// Stops the relay and returns what it sampled of its queues.
    fn finish(mut self) -> Value {
        drop(self.child.stdin.take());
        self.output
            .take()
            .unwrap()
            .lines()
            .map_while(Result::ok)
            .find_map(|line| serde_json::from_str(line.strip_prefix("QUEUES=")?).ok())
            .expect("server exited without its queue samples")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore]
fn ws_server() {
    let cfg = NostrConfig {
        max_connections: env("NOSTR_BENCH_MAX_CONNECTIONS", 256),
        rooms: Vec::new(),
        live_index: env("LIVE_INDEX", 0) == 1,
        ..NostrConfig::default()
    };
    let store = Store::open(
        None,
        StoreLimits {
            max_events: cfg.max_events,
        },
        now_secs(),
    )
    .unwrap();
    let relay = Arc::new(Relay::new(cfg, store, None, None, None));
    runtime(env("WORKERS", 8)).block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (shutdown, changes) = watch::channel(false);
        println!("\nPORT={}", listener.local_addr().unwrap().port());
        std::io::stdout().flush().unwrap();
        tokio::task::spawn_blocking(move || {
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            let _ = shutdown.send(true);
        });
        let sampled = relay.clone();
        let peak = Arc::new(Mutex::new((0, 0, 0)));
        let store = peak.clone();
        let sampler = tokio::spawn(async move {
            let mut peak: (usize, usize, usize) = (0, 0, 0);
            loop {
                let now = sampled.index.queued_now();
                peak = (peak.0.max(now.0), peak.1.max(now.1), peak.2.max(now.2));
                *store.lock().unwrap() = peak;
                sleep(Duration::from_millis(50)).await;
            }
        });
        server::serve(relay.clone(), listener, None, changes).await;
        sampler.abort();
        let (events, bytes, fullest) = *peak.lock().unwrap();
        let dropped = serde_json::to_value(relay.index.stats()).unwrap()["dropped"].clone();
        println!(
            "\nQUEUES={}",
            json!({"events":events, "bytes":bytes, "fullest":fullest, "dropped":dropped})
        );
    });
}

struct ServerStats {
    cpu: [f64; 2],
    rss: [Option<u64>; 2],
    switches: [u64; 2],
}

fn server_stats(pid: &str) -> ServerStats {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<_> = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    assert!(ticks > 0);
    let cpu = [11, 12].map(|i| fields[i].parse::<f64>().unwrap() / ticks as f64);
    let mut switches = [0; 2];
    for task in fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        if let Ok(status) = fs::read_to_string(task.path().join("status")) {
            for (total, key) in switches
                .iter_mut()
                .zip(["voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:"])
            {
                if let Some(value) = status.lines().find_map(|line| line.strip_prefix(key)) {
                    *total += value.trim().parse::<u64>().unwrap();
                }
            }
        }
    }
    ServerStats {
        cpu,
        rss: rss(pid),
        switches,
    }
}

async fn connect(port: u16) -> Client {
    connect_with(port, None).await
}

async fn connect_with(port: u16, receive_buffer: Option<u32>) -> Client {
    timeout(Duration::from_secs(10), async {
        let socket = TcpSocket::new_v4().unwrap();
        if let Some(bytes) = receive_buffer {
            socket.set_recv_buffer_size(bytes).unwrap();
        }
        let stream = socket.connect(([127, 0, 0, 1], port).into()).await.unwrap();
        stream.set_nodelay(true).unwrap();
        client_async(format!("ws://127.0.0.1:{port}/"), stream)
            .await
            .unwrap()
            .0
    })
    .await
    .expect("WebSocket handshake timed out")
}

fn req(id: &str, filter: Value) -> Message {
    Message::Text(json!(["REQ", id, filter]).to_string().into())
}

async fn register(ws: &mut Client, requests: impl Iterator<Item = (String, Value)>, slow: bool) {
    let mut pending = HashSet::new();
    for (id, filter) in requests {
        ws.send(req(&id, filter)).await.unwrap();
        if !slow {
            pending.insert(id);
        }
    }
    while !pending.is_empty() {
        if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
            let message: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(message[0], "EOSE", "registration failed: {message}");
            assert!(pending.remove(message[1].as_str().unwrap()));
        }
    }
}

struct WireEvents {
    indices: HashMap<String, usize>,
    routes: Vec<Route>,
    frames: Vec<Message>,
    acks: Vec<AtomicUsize>,
    duplicate_acks: AtomicU64,
}

impl WireEvents {
    fn new(p: &Params, w: &Workload) -> Self {
        let mut rng = StdRng::seed_from_u64(p.seed);
        let mut events = Self {
            indices: HashMap::new(),
            routes: Vec::new(),
            frames: Vec::new(),
            acks: Vec::new(),
            duplicate_acks: AtomicU64::new(0),
        };
        for i in 0..p.open_events() {
            let (event, route) = w.event(&mut rng, i, true);
            assert!(events.indices.insert(event.id.clone(), i).is_none());
            events.routes.push(route);
            events
                .frames
                .push(Message::Text(json!(["EVENT", event]).to_string().into()));
            events.acks.push(AtomicUsize::new(0));
        }
        events
    }
}

async fn subscriber(
    mut ws: Client,
    conn: usize,
    w: Arc<Workload>,
    events: Arc<WireEvents>,
    sink: Arc<Sink>,
    mut edits: mpsc::UnboundedReceiver<[Message; 2]>,
) {
    let mut seen = HashMap::<(&str, usize), u64>::new();
    let mut seen_unexpected = HashSet::new();
    loop {
        tokio::select! {
            edit = edits.recv() => {
                let Some(edit) = edit else { break };
                for req in edit { ws.send(req).await.unwrap(); }
            }
            frame = ws.next() => {
                let received = Instant::now();
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        let msg: Value = serde_json::from_str(&text).unwrap();
                        match msg[0].as_str().unwrap() {
                            "EVENT" => {
                                let id = msg[2]["id"].as_str().unwrap();
                                let sub = msg[1].as_str().unwrap();
                                if let Some(&i) = events.indices.get(id)
                                    && sink.sent[i].get().is_some()
                                    && events.routes[i].matches(conn, &w.conns[conn], sub) {
                                    let sub = match sub { "msg" => "msg", "disc" => "disc", _ => "fallback" };
                                    let bits = seen.entry((sub, i / 64)).or_default();
                                    let bit = 1 << (i % 64);
                                    if *bits & bit == 0 {
                                        *bits |= bit;
                                        sink.receive(i, received);
                                    } else { sink.shard().add(Count::Duplicates, 1); }
                                } else {
                                    let shard = sink.shard();
                                    shard.add(Count::Unexpected, 1);
                                    if !seen_unexpected.insert((sub.to_owned(), id.to_owned())) {
                                        shard.add(Count::Duplicates, 1);
                                    }
                                }
                            }
                            "EOSE" if msg[1] == "msg" => sink.shard().add(Count::Rotations, 1),
                            "EOSE" => {}
                            _ => panic!("subscriber {conn}: {msg}"),
                        }
                    }
                    Some(Ok(Message::Ping(_))) => ws.flush().await.unwrap(),
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(e)) => panic!("subscriber {conn}: {e}"),
                    _ => {}
                }
            }
        }
    }
}

async fn ws_churn(
    p: &Params,
    start: Instant,
    w: &Workload,
    edits: &[mpsc::UnboundedSender<[Message; 2]>],
) -> (u64, u64) {
    if p.churn == 0. {
        return (0, 0);
    }
    let mut rng = StdRng::seed_from_u64(p.seed ^ 1);
    let mut ready: Vec<_> = (0..p.conns).collect();
    let mut cooling = VecDeque::<(Instant, usize)>::new();
    let mut windows = vec![0; p.conns];
    let (mut sent, mut skipped) = (0, 0);
    for i in 0..(p.churn * p.duration).ceil() as u64 {
        pace(start, i as f64 / p.churn).await;
        let now = Instant::now();
        if now.duration_since(start).as_secs_f64() >= p.duration {
            break;
        }
        while cooling.front().is_some_and(|&(until, _)| until <= now) {
            ready.push(cooling.pop_front().unwrap().1);
        }
        if !ready.is_empty() {
            let conn = ready.swap_remove(rng.gen_range(0..ready.len()));
            cooling.push_back((now + Duration::from_millis(500), conn));
            windows[conn] ^= 1;
            let reqs = w
                .window(&w.conns[conn], windows[conn])
                .map(|(id, f)| req(id, f));
            edits[conn]
                .send(reqs)
                .expect("subscriber exited before rotation");
            sent += 1;
        } else {
            skipped += 1;
        }
    }
    (sent, skipped)
}

/// Established connections on the server's side, from the kernel.
fn established(port: u16) -> usize {
    let local = format!("0100007F:{port:04X}");
    fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.get(1) == Some(&local.as_str()) && f.get(3) == Some(&"01"))
        // A changing table can list a socket twice.
        .map(|f| f[2].to_owned())
        .collect::<HashSet<_>>()
        .len()
}

/// Large events only the clients that never read subscribe to. They are signed
/// while sending, as all of them together would not fit in memory.
struct Flood {
    shared: bool,
    events: usize,
    publishers: usize,
}

impl Flood {
    fn new(p: &Params) -> Self {
        let each = (p.flood_kib * 1024).div_ceil(p.event_bytes.max(1));
        let shared = p.flood_shared == 1;
        let events = each * if shared { p.slow.min(1) } else { p.slow };
        // The relay takes 20 events/s from one connection.
        let publishers = (events as f64 / (15. * p.duration)).ceil() as usize;
        Self {
            shared,
            events,
            publishers,
        }
    }

    fn shared_request(&self) -> Option<(String, Value)> {
        self.shared.then(|| {
            let target = key("flood", 0, 0);
            ("flood".into(), json!({"kinds":[MSG], "#p":[target]}))
        })
    }

    async fn run(
        &self,
        p: &Params,
        w: &Workload,
        start: Instant,
        clients: Vec<Client>,
    ) -> (usize, usize) {
        let mut tasks = JoinSet::new();
        for (first, mut ws) in clients.into_iter().enumerate() {
            let (events, step, shared) = (self.events, self.publishers, self.shared);
            let (slow, conns, duration, bytes) = (p.slow, p.conns, p.duration, p.event_bytes);
            let scopes: Vec<_> = (0..slow)
                .map(|i| w.rooms[w.conns[i % conns].room].scopes[1].clone())
                .collect();
            let now = w.now;
            tasks.spawn(async move {
                let (mut sent, mut accepted) = (0, 0);
                for i in (first..events).step_by(step) {
                    pace(start, i as f64 / events as f64 * duration).await;
                    let to = i % slow;
                    let target = if shared {
                        key("flood", 0, 0)
                    } else {
                        key("conn", conns + to, 0)
                    };
                    let tags = vec![
                        vec!["d".into(), scopes[to].clone()],
                        vec!["p".into(), target],
                    ];
                    let content = format!("{i:016x}{}", "y".repeat(bytes));
                    let event = test_event(&secret(0), now, MSG, tags, &content);
                    ws.send(Message::Text(json!(["EVENT", event]).to_string().into()))
                        .await
                        .unwrap();
                    sent += 1;
                    let Message::Text(reply) = ws.next().await.unwrap().unwrap() else {
                        panic!("expected OK");
                    };
                    let reply: Value = serde_json::from_str(&reply).unwrap();
                    accepted += usize::from(reply[0] == "OK" && reply[2] == true);
                }
                (ws, sent, accepted)
            });
        }
        let mut total = (0, 0);
        let mut open = Vec::new();
        while let Some(result) = tasks.join_next().await {
            let (ws, sent, accepted) = result.unwrap();
            open.push(ws);
            total = (total.0 + sent, total.1 + accepted);
        }
        std::mem::forget(open); // Keep them connected: their number is part of the count.
        total
    }
}

/// Idle memory only, as growth of this process (mistl's allocator has no usable counter, so use
/// thousands of connections). EXTRA_SUBS adds subscriptions to mistlib's two; UNIQUE=1 gives each
/// its own value instead of one shared by all connections. PARTS=1 builds the indexed state in
/// stages to show where memory goes; the staging itself costs some, so totals come without it.
#[test]
#[ignore]
fn footprint() {
    let p = Params::read();
    let [unique, parts]: [u8; 2] = [env("UNIQUE", 0), env("PARTS", 0)];
    let w = Workload::new(&p, now_secs());
    let requests = |i: usize| {
        w.window(&w.conns[i], 0)
            .into_iter()
            .map(|(id, v)| (id.to_owned(), v))
            .chain((0..p.extra_subs).map(move |n| {
                let owner = if unique == 1 { i + 1 } else { 0 };
                let filter = json!({"kinds":[1], "#p":[key("unused", n, owner)]});
                (format!("extra{n}"), filter)
            }))
            .map(subscription)
    };
    let grown = |from: u64| (rss("self")[0].unwrap().saturating_sub(from)) as f64 / p.conns as f64;
    let now = || rss("self")[0].unwrap();
    let set = |session: &mut SessionSubs, id: &str, filters| {
        let key = session.key_for_set(id);
        session.set(id, key, filters, 0, HashSet::new());
    };

    // Let parsing and formatting reach their steady state first.
    drop((0..100).flat_map(requests).collect::<Vec<_>>());
    let start = now();
    let mut row = row(&p, "footprint", "indexed", "idle");
    extend(
        &mut row,
        json!({"unique_values":unique, "rss_bytes_per_connection":null,
        "filters_bytes_per_connection":null, "queues_bytes_per_connection":null,
        "index_bytes_per_connection":null, "sessions_bytes_per_connection":null}),
    );
    if p.live_index == 0 {
        let (live, _) = broadcast::channel::<Arc<Event>>(LIVE_CAPACITY);
        let sessions: Vec<(_, Subscriptions)> = (0..p.conns)
            .map(|i| (live.subscribe(), requests(i).collect()))
            .collect();
        extend(
            &mut row,
            json!({"engine":"broadcast", "rss_bytes_per_connection":grown(start)}),
        );
        drop(sessions);
    } else if parts == 0 {
        let index = SubIndex::default();
        let sessions: Vec<_> = (0..p.conns)
            .map(|i| {
                let queue = index.connect(i as u64);
                let mut session = SessionSubs::default();
                for (id, filters) in requests(i) {
                    let filters: Arc<[Filter]> = filters.into();
                    let key = session.key_for_set(&id);
                    index.set(i as u64, key, filters.clone());
                    set(&mut session, &id, filters);
                }
                (queue, session)
            })
            .collect();
        extend(&mut row, json!({"rss_bytes_per_connection":grown(start)}));
        drop(sessions);
    } else {
        let index = SubIndex::default();
        let filters: Vec<Vec<(String, Arc<[Filter]>)>> = (0..p.conns)
            .map(|i| requests(i).map(|(id, f)| (id, f.into())).collect())
            .collect();
        extend(
            &mut row,
            json!({"filters_bytes_per_connection":grown(start)}),
        );
        let start = now();
        let queues: Vec<_> = (0..p.conns).map(|i| index.connect(i as u64)).collect();
        extend(
            &mut row,
            json!({"queues_bytes_per_connection":grown(start)}),
        );
        let start = now();
        for (conn, subs) in filters.iter().enumerate() {
            for (key, (_, filters)) in subs.iter().enumerate() {
                index.set(conn as u64, key as u32, filters.clone());
            }
        }
        extend(&mut row, json!({"index_bytes_per_connection":grown(start)}));
        let start = now();
        let sessions: Vec<_> = filters
            .iter()
            .map(|subs| {
                let mut session = SessionSubs::default();
                for (id, filters) in subs {
                    set(&mut session, id, filters.clone());
                }
                session
            })
            .collect();
        extend(
            &mut row,
            json!({"sessions_bytes_per_connection":grown(start)}),
        );
        drop((queues, sessions));
    }
    emit(row);
}

async fn run_ws(p: &Params) {
    let w = Arc::new(Workload::new(p, now_secs()));
    let events = Arc::new(WireEvents::new(p, &w));
    let sink = Arc::new(Sink::new(p, events.frames.len()));
    let publishers = (p.rate / 15.).ceil().max(1.) as usize;
    let flood = Flood::new(p);
    let (server, port) = Server::start(
        p.conns + p.slow + publishers + flood.publishers,
        p.live_index == 1,
    );
    let pid = server.child.id().to_string();
    let before = rss(&pid)[0];
    let registration = Instant::now();
    let mut tasks = JoinSet::new();
    let mut edits = Vec::new();
    for (i, c) in w.conns.iter().enumerate() {
        let mut ws = connect(port).await;
        timeout(
            Duration::from_secs(10),
            register(&mut ws, w.requests(c, p.extra_subs), false),
        )
        .await
        .expect("subscription registration timed out");
        let (tx, rx) = mpsc::unbounded_channel();
        tasks.spawn(subscriber(
            ws,
            i,
            w.clone(),
            events.clone(),
            sink.clone(),
            rx,
        ));
        edits.push(tx);
    }
    let mut slow = Vec::new();
    for i in 0..p.slow {
        let mut ws = connect_with(port, Some(4096)).await;
        let c = Conn {
            room: w.conns[i % p.conns].room,
            slot: 0,
            pubkey: key("conn", p.conns + i, 0),
            fallback: None,
        };
        timeout(
            Duration::from_secs(10),
            register(
                &mut ws,
                w.requests(&c, p.extra_subs).chain(flood.shared_request()),
                true,
            ),
        )
        .await
        .expect("slow subscriber registration timed out");
        slow.push(ws);
    }
    let mut writers = Vec::new();
    for _ in 0..publishers {
        let (writer, mut reader) = connect(port).await.split();
        writers.push(writer);
        let events = events.clone();
        tasks.spawn(async move {
            while let Some(frame) = reader.next().await {
                match frame.unwrap() {
                    Message::Text(text) => {
                        let ack: Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(ack[0], "OK", "{ack}");
                        let i = events.indices[ack[1].as_str().unwrap()];
                        let status = if ack[2].as_bool().unwrap() { 1 } else { 2 };
                        if events.acks[i].swap(status, RELAXED) != 0 {
                            events.duplicate_acks.fetch_add(1, RELAXED);
                        }
                        if status == 2 {
                            eprintln!("rejected EVENT: {ack}");
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
    }
    let mut flooders = Vec::new();
    for _ in 0..flood.publishers {
        flooders.push(connect(port).await);
    }
    let registered = registration.elapsed().as_secs_f64();
    // Let a relay that has just accepted everyone settle, then restart its peak.
    sleep(Duration::from_millis(500)).await;
    fs::write(format!("/proc/{pid}/clear_refs"), "5").unwrap();
    let server_start = server_stats(&pid);
    let start = Start::new();
    let flooding = flood.run(p, &w, start.wall, flooders);
    let sending = async {
        let mut n = 0;
        for (i, event) in events.frames.iter().enumerate() {
            pace(start.wall, i as f64 / p.rate).await;
            if start.wall.elapsed().as_secs_f64() >= p.duration {
                break;
            }
            let frame = event.clone();
            sink.sent[i].set(Instant::now()).unwrap();
            timeout(Duration::from_secs(5), writers[i % publishers].send(frame))
                .await
                .unwrap()
                .unwrap();
            n += 1;
        }
        pace(start.wall, p.duration).await;
        n
    };
    let (n, (rotations, skipped), (flooded, flood_accepted)) =
        tokio::join!(sending, ws_churn(p, start.wall, &w, &edits), flooding);
    let wall = start.wall.elapsed();
    let end = server_stats(&pid);
    let server_cpu = delta(server_start.cpu, end.cpu);
    let mut row = row(p, "ws", "relay", "open");
    extend(&mut row, start.finish(n, wall, Some(server_cpu)));
    let drain = Instant::now();
    sleep(Duration::from_secs(5)).await;
    let drained = drain.elapsed().as_secs_f64();
    let peak_rss = rss(&pid)[1];
    let slow_disconnected = p.conns + p.slow + publishers + flood.publishers - established(port);
    let cleanup = Instant::now();
    drop((writers, slow, edits));
    tasks.abort_all();
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            assert!(error.is_cancelled(), "{error}");
        }
    }
    let cleanup = cleanup.elapsed().as_secs_f64();
    let cleaned = rss(&pid)[0];
    let queues = server.finish();
    let (counters, latency, _) = sink.take(false);
    let delivered = counters["delivered"].as_u64().unwrap();
    let expected: u64 = events.routes[..n].iter().map(|r| r.expected).sum();
    let mut acks = [0; 3];
    for ack in &events.acks[..n] {
        acks[ack.load(RELAXED)] += 1;
    }
    let duplicates = events.duplicate_acks.load(RELAXED);
    extend(
        &mut row,
        json!({
            "published":n, "expected":expected, "delivered":delivered, "lost":expected.saturating_sub(delivered),
            "achieved_rate":n as f64 / wall.as_secs_f64(), "churn_per_second":p.churn, "rotations_requested":rotations,
            "rotations_skipped":skipped, "counters":counters, "latency_us":latency, "drain_seconds":drained,
            "registration_seconds":registered, "cleanup_seconds":cleanup, "rss_before_connections_bytes":before,
            "rss_after_connections_bytes":server_start.rss[0], "rss_after_cleanup_bytes":cleaned,
            "server_rss_bytes_start":server_start.rss[0], "server_rss_bytes_end":end.rss[0], "server_rss_hwm_bytes":end.rss[1],
            "server_cpu_user_seconds":server_cpu[0], "server_cpu_sys_seconds":server_cpu[1],
            "server_voluntary_context_switches":end.switches[0].checked_sub(server_start.switches[0]),
            "server_involuntary_context_switches":end.switches[1].checked_sub(server_start.switches[1]),
            "server_peak_rss_bytes":peak_rss, "server_peak_queued_bytes":queues["bytes"],
            "server_peak_queued_events":queues["events"], "server_fullest_queue_bytes":queues["fullest"],
            "server_queue_dropped":queues["dropped"], "flood_published":flooded,
            "flood_accepted":flood_accepted, "slow_disconnected":slow_disconnected,
            "publisher_connections":publishers, "ok_missing":acks[0], "ok_accepted":acks[1], "ok_rejected":acks[2],
            "ok_duplicates":duplicates
        }),
    );
    emit(row);
    assert_eq!(
        (acks[0], acks[2], duplicates),
        (0, 0, 0),
        "missing, rejected or duplicate OK replies"
    );
}

#[test]
#[ignore]
fn ws() {
    let p = Params::read();
    runtime(p.workers).block_on(run_ws(&p));
}

/// `Relay::set_interest` alone, without sockets: every connection opens its two
/// subscriptions one after the other, rotates them, and disconnects.
#[test]
#[ignore]
fn interest() {
    let p = Params::read();
    let w = Workload::new(&p, now_secs());
    let cfg = NostrConfig::default();
    let limits = StoreLimits { max_events: 16 };
    let store = Store::open(None, limits, w.now).unwrap();
    let relay = Relay::new(cfg, store, None, None, None);
    let parse = |c: &Conn, offset| w.window(c, offset).map(|(_, v)| Filter::parse(&v).unwrap());
    let windows: Vec<_> = w.conns.iter().map(|c| [parse(c, 0), parse(c, 1)]).collect();
    let before = self_rss();
    let mut result = row(&p, "interest", "relay", "calls");
    let mut measure = |name: &str, calls: &mut dyn Iterator<Item = (usize, Vec<Filter>)>| {
        let histogram = Histogram::new();
        let mut total = Duration::ZERO;
        for (conn, filters) in calls {
            let start = Instant::now();
            relay.set_interest(InterestSource::Conn(conn as u64), &filters, None);
            let elapsed = start.elapsed();
            histogram.record(elapsed);
            total += elapsed;
        }
        let fields = json!({
            format!("{name}_seconds"): total.as_secs_f64(),
            format!("{name}_us"): percentiles([&histogram].into_iter()),
        });
        extend(&mut result, fields);
    };
    let all = || windows.iter().enumerate();
    measure(
        "register",
        &mut all().flat_map(|(i, [w, _])| [(i, vec![w[0].clone()]), (i, w.to_vec())]),
    );
    let held = self_rss();
    // Between the two REQs of a rotation one filter is already the next window.
    measure(
        "rotate",
        &mut all().flat_map(|(i, [old, new])| {
            [(i, vec![new[0].clone(), old[1].clone()]), (i, new.to_vec())]
        }),
    );
    measure("disconnect", &mut all().map(|(i, _)| (i, Vec::new())));
    extend(
        &mut result,
        json!({"interest_rss_growth_bytes": held.saturating_sub(before)}),
    );
    emit(result);
}

fn self_rss() -> u64 {
    rss("self")[0].unwrap()
}

#[test]
fn generator_and_broadcast() {
    let mut p = Params {
        conns: 32,
        rooms: 19,
        dist: Dist::Uniform,
        events: 6,
        rate: 30.,
        duration: 0.1,
        churn: 1.5,
        seed: 21,
        rep: 0,
        extra_subs: 2,
        fallback_pct: 75.,
        slow: 0,
        live_index: 0,
        flood_kib: 0,
        flood_shared: 0,
        event_bytes: 0,
        label: String::new(),
        serialize: false,
        workers: 2,
    };
    for dist in [Dist::Uniform, Dist::Zipf, Dist::Giant] {
        p.dist = dist;
        let (a, b) = (Workload::new(&p, 1000), Workload::new(&p, 1000));
        let mut rng = StdRng::seed_from_u64(p.seed);
        let mut other_rng = rng.clone();
        for i in 0..100 {
            let (event, route) = a.event(&mut rng, i, false);
            let (other, other_route) = b.event(&mut other_rng, i, false);
            assert_eq!(event, other);
            assert_eq!(route.expected, other_route.expected);
            for window in 0..2 {
                let mut count = 0;
                for (conn, c) in a.conns.iter().enumerate() {
                    let mut subs: Subscriptions =
                        a.requests(c, p.extra_subs).map(subscription).collect();
                    assert_eq!(
                        subs,
                        b.requests(&b.conns[conn], p.extra_subs)
                            .map(subscription)
                            .collect()
                    );
                    subs.extend(a.window(c, window).into_iter().map(subscription));
                    for (id, filters) in subs {
                        let matched = filters.iter().any(|f| f.matches(&event));
                        assert_eq!(matched, route.matches(conn, c, &id));
                        count += u64::from(matched);
                    }
                }
                assert_eq!(route.expected, count);
            }
        }
    }
    let w = Workload::new(&p, 1000);
    let [closed, _] = runtime(p.workers).block_on(run_mem::<Broadcast>(&p, &w));
    assert_eq!(closed["lost"], 0);
    assert_eq!(closed["counters"]["wakes"], p.events * p.conns);
    assert_eq!(closed["counters"]["lagged"], 0);
    let [closed, open] = runtime(p.workers).block_on(run_mem::<Indexed>(&p, &w));
    for row in [closed, open] {
        assert_eq!(row["lost"], 0);
        assert_eq!(row["delivered"], row["expected"]);
    }
}
