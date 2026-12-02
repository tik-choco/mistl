//! Nostr discovery as an event simulation, independent of the relay topology model.

use super::{Rng, hash, parse_list};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

mod protocol;
mod report;
use protocol::*;

type Time = u32; // milliseconds
const SECOND: Time = 1000;
const TTL: Time = 600 * SECOND;
const WARMUP: Time = 600 * SECOND;
const MEASURE: Time = 600 * SECOND;
const FOLLOWUP: Time = 300 * SECOND;
const COLD_JOIN_WINDOW: Time = 60 * SECOND;
const DISRUPTION: Time = 300 * SECOND;
const RECONNECT_DELAY: Time = 500;
const OVERLAY_PERIOD: Time = 2 * SECOND;
const LEARNING_ROUNDS: usize = 3;
const TARGET_PEERS: usize = 2;
const OUTBOX_CAPACITY: usize = 32;
const PACING: Time = 100;
const NO_COMPONENT: usize = usize::MAX;

const HELP: &str = "signal-sim --discovery [options]\n\
    --discovery-n 50,200,1000,5000     Room sizes\n\
    --discovery-k 4,8                  Newcomer sample sizes\n\
    --discovery-scenarios steady,churn,high-churn,mass-departure,reconnect,long-run\n\
    --discovery-extra-policies         Also compare uniform/sticky ad samples\n\
    --discovery-degree 30              Maximum overlay links per node\n\
    --discovery-cache 256               Newcomer cache capacity in ads\n\
    --session-s 3600                    Mean session in seconds (churn)\n\
    --seed 42                           Deterministic seed\n\
    --discovery-output PATH             Summary CSV (default target/signal-sim/results-liveness.csv)";

#[derive(Clone, Debug)]
struct Settings {
    n: Vec<usize>,
    k: Vec<usize>,
    degree: usize,
    cache: usize,
    session_s: f64,
    scenarios: Vec<Scenario>,
    extra_policies: bool,
    seed: u64,
    output: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            n: vec![50, 200, 1000, 5000],
            k: vec![4, 8],
            degree: 30,
            cache: 256,
            session_s: 3600.0,
            scenarios: Scenario::ALL.to_vec(),
            extra_policies: false,
            seed: 42,
            output: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/signal-sim/results-liveness.csv"),
        }
    }
}

fn parse_args(args: Vec<String>) -> Result<Settings, String> {
    let mut settings = Settings::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--discovery" {
            continue;
        }
        if arg == "--discovery-extra-policies" {
            settings.extra_policies = true;
            continue;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), value.to_owned()),
            None => (
                arg.clone(),
                args.next()
                    .ok_or_else(|| format!("missing value for {arg}"))?,
            ),
        };
        macro_rules! parse {
            () => {
                value
                    .parse()
                    .map_err(|_| format!("invalid value for {flag}: {value}"))?
            };
        }
        match flag.as_str() {
            "--discovery-n" => settings.n = parse_list(&value)?,
            "--discovery-k" => settings.k = parse_list(&value)?,
            "--discovery-degree" => settings.degree = parse!(),
            "--discovery-cache" => settings.cache = parse!(),
            "--discovery-scenarios" => {
                settings.scenarios = value
                    .split(',')
                    .map(|name| {
                        Scenario::ALL
                            .into_iter()
                            .find(|s| s.name() == name)
                            .ok_or_else(|| format!("unknown discovery scenario: {name}"))
                    })
                    .collect::<Result<_, _>>()?;
            }
            "--session-s" => settings.session_s = parse!(),
            "--seed" => settings.seed = parse!(),
            "--discovery-output" => settings.output = value.into(),
            _ => return Err(format!("unknown flag: {flag}")),
        }
    }
    if settings.n.iter().any(|&n| n < 2)
        || settings.k.contains(&0)
        || settings.degree < 2
        || settings.cache == 0
        || !settings.session_s.is_finite()
        || settings.session_s <= 0.0
    {
        return Err(
            "room size and degree must be at least two; K, cache and mean session must be positive"
                .into(),
        );
    }
    Ok(settings)
}

pub(super) fn run_args(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    if args.iter().any(|v| v == "--help" || v == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let settings = parse_args(args).map_err(|e| format!("{e}\n{HELP}"))?;
    report::run(&settings)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Steady,
    Churn,
    HighChurn,
    MassDeparture,
    Reconnect,
    LongRun,
}

impl Scenario {
    const ALL: [Self; 6] = [
        Self::Steady,
        Self::Churn,
        Self::HighChurn,
        Self::MassDeparture,
        Self::Reconnect,
        Self::LongRun,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::Churn => "churn",
            Self::HighChurn => "high-churn",
            Self::MassDeparture => "mass-departure",
            Self::Reconnect => "reconnect",
            Self::LongRun => "long-run",
        }
    }

    fn session_s(self, settings: &Settings) -> Option<f64> {
        match self {
            Self::Churn | Self::LongRun => Some(settings.session_s),
            Self::HighChurn => Some(300.0),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Routing {
    Broadcast,
    Directed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Design {
    Full,
    Uniform(usize),
    Sticky(usize),
    Newcomer(usize),
}

impl Design {
    fn name(self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Uniform(_) => "uniform",
            Self::Sticky(_) => "sticky",
            Self::Newcomer(_) => "newcomer",
        }
    }

    fn k(self) -> usize {
        match self {
            Self::Full => 0,
            Self::Uniform(k) | Self::Sticky(k) | Self::Newcomer(k) => k,
        }
    }

    fn label(self) -> String {
        if self == Self::Full {
            self.name().into()
        } else {
            format!("{}-{}", self.name(), self.k())
        }
    }
}

fn pick(rng: &mut Rng, n: usize) -> usize {
    (rng.unit() * n as f64) as usize
}

fn shuffle<T>(rng: &mut Rng, values: &mut [T]) {
    for i in (1..values.len()).rev() {
        values.swap(i, pick(rng, i + 1));
    }
}

fn uniform_sample(rng: &mut Rng, pool: &[usize], exclude: &[usize], k: usize) -> Vec<usize> {
    // Small samples from large rooms need not scan or copy the whole room.
    if pool.len().saturating_sub(exclude.len()) > k.saturating_mul(4) {
        let mut result = Vec::with_capacity(k);
        while result.len() < k {
            let member = pool[pick(rng, pool.len())];
            if !exclude.contains(&member) && !result.contains(&member) {
                result.push(member);
            }
        }
        result
    } else {
        let mut result: Vec<_> = pool
            .iter()
            .copied()
            .filter(|p| !exclude.contains(p))
            .collect();
        shuffle(rng, &mut result);
        result.truncate(k);
        result
    }
}

fn sticky_sample(
    rng: &mut Rng,
    pool: &[usize],
    publisher: usize,
    previous: &[usize],
    is_live: impl Fn(usize) -> bool,
    k: usize,
) -> Vec<usize> {
    let k = k.min(pool.len().saturating_sub(1));
    let mut retained: Vec<_> = previous.iter().copied().filter(|&p| is_live(p)).collect();
    shuffle(rng, &mut retained);
    retained.truncate(k - k.div_ceil(4));
    // Prefer truly new recipients for the rotated slots. If the room is too
    // small, reuse the remaining eligible previous recipients as necessary.
    let mut excluded = previous.to_vec();
    excluded.push(publisher);
    retained.extend(uniform_sample(rng, pool, &excluded, k - retained.len()));
    if retained.len() < k {
        let mut excluded = retained.clone();
        excluded.push(publisher);
        retained.extend(uniform_sample(rng, pool, &excluded, k - retained.len()));
    }
    retained
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Session {
    join: Time,
    leave: Time,
    ordinal: usize,
}

struct Workload {
    sessions: Vec<Session>, // sorted by (secret rank, synthetic ephemeral key)
    start: Time,
    end: Time,
    horizon: Time,
    scenario: Scenario,
}

impl Workload {
    fn new(n: usize, scenario: Scenario, config: &Settings) -> Self {
        let start = if scenario.session_s(config).is_some() {
            WARMUP
        } else {
            0
        };
        let end = match scenario {
            Scenario::LongRun => 3600 * SECOND,
            Scenario::MassDeparture | Scenario::Reconnect => 900 * SECOND,
            _ => start + MEASURE,
        };
        let horizon = end + FOLLOWUP;
        let mut rng = Rng(hash(config.seed ^ n as u64 ^ 0x91ec_1db4_4eab_72ad));
        let mut sessions: Vec<_> = (0..n)
            .map(|ordinal| Session {
                join: pick(&mut rng, COLD_JOIN_WINDOW as usize) as Time,
                leave: horizon + 1,
                ordinal,
            })
            .collect();
        if let Some(session_s) = scenario.session_s(config) {
            let mut slots: Vec<_> = (0..n).collect();
            // A superposed Poisson departure process with uniformly chosen
            // slots is exponential lifetime churn; replace a session at once.
            let mut time = COLD_JOIN_WINDOW as f64;
            let mean_ms = session_s * SECOND as f64 / n as f64;
            loop {
                time += -(1.0 - rng.unit()).ln() * mean_ms;
                if time > horizon as f64 {
                    break;
                }
                let at = time.ceil() as Time;
                let slot = pick(&mut rng, n);
                let prior = slots[slot];
                // Ignore a second replacement in the same millisecond/slot.
                if sessions[prior].join == at {
                    continue;
                }
                sessions[prior].leave = at;
                let ordinal = sessions.len();
                sessions.push(Session {
                    join: at,
                    leave: horizon + 1,
                    ordinal,
                });
                slots[slot] = ordinal;
            }
        } else if scenario == Scenario::MassDeparture {
            let mut victims: Vec<_> = (0..n).collect();
            shuffle(&mut rng, &mut victims);
            for prior in victims.into_iter().take(n / 2) {
                sessions[prior].leave = DISRUPTION;
                sessions.push(Session {
                    ordinal: sessions.len(),
                    join: DISRUPTION + pick(&mut rng, COLD_JOIN_WINDOW as usize) as Time,
                    leave: horizon + 1,
                });
            }
        }
        // Only the relative order of uniformly distributed secret SHA256
        // ranks matters. The relay never uses these surrogate rank values.
        sessions.sort_unstable_by_key(|s| {
            (
                hash(config.seed ^ 0xe119_ba66_c526_3993 ^ s.ordinal as u64),
                s.ordinal,
            )
        });
        Self {
            sessions,
            start,
            end,
            horizon,
            scenario,
        }
    }

    fn measured(&self, at: Time) -> bool {
        (self.start..self.end).contains(&at)
    }
}

// IDs are indexes in a global sorted rank array, but each receiver's ring
// includes ONLY its own pubkey plus the unexpired entries in its local table.
// Walk backward with wraparound instead of sorting on every ad.
fn predecessors(
    expires: &[Time],
    local: usize,
    subject: usize,
    now: Time,
) -> impl Iterator<Item = usize> + '_ {
    (0..subject)
        .rev()
        .chain((subject + 1..expires.len()).rev())
        .filter(move |&i| i == local || expires[i] > now)
}

fn should_request(expires: &[Time], local: usize, subject: usize, now: Time) -> bool {
    subject != local
        && predecessors(expires, local, subject, now)
            .take(2)
            .any(|i| i == local)
}

#[derive(Clone, Copy, Debug)]
struct Ad {
    author: usize,
    at: Time,
    responders: u32,
}

#[derive(Default)]
struct Cache(VecDeque<usize>); // ad IDs, oldest publication first

impl Cache {
    fn prune(&mut self, ads: &[Ad], now: Time) {
        while self.0.front().is_some_and(|&id| ads[id].at + TTL <= now) {
            self.0.pop_front();
        }
    }

    fn insert(&mut self, ads: &[Ad], id: usize, capacity: usize) {
        let ad = ads[id];
        self.prune(ads, ad.at);
        self.0.retain(|&old| ads[old].author != ad.author);
        self.0.push_back(id);
        if self.0.len() > capacity {
            self.0.pop_front();
        }
    }

    fn sample(&mut self, ads: &[Ad], now: Time, rng: &mut Rng, k: usize) -> Vec<usize> {
        self.prune(ads, now);
        uniform_sample(rng, self.0.make_contiguous(), &[], k)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestKind {
    Reply,
    Probe,
    Retry(u8),
    Ordinary(usize), // ad ID that induced this response
}

impl RequestKind {
    fn priority(self) -> u8 {
        match self {
            Self::Reply => 0,
            Self::Probe | Self::Retry(_) => 1,
            Self::Ordinary(_) => 2,
        }
    }

    fn proactive(self) -> bool {
        matches!(self, Self::Probe | Self::Retry(_))
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    target: usize,
    kind: RequestKind,
    queued_at: Time,
    delay: Time,
}

struct Node {
    expires: Vec<Time>,
    requested: HashSet<usize>,
    sent: HashSet<usize>,
    seen_ads: HashSet<usize>,
    bootstrap: Bootstrap,
    exchanges: Exchanges,
    outbox: VecDeque<Pending>,
    send_at: Option<Time>,
    maintain_at: Option<Time>,
    last_send: Option<Time>,
    previous_sample: Vec<usize>,
}

impl Node {
    fn new(count: usize) -> Self {
        Self {
            expires: vec![0; count],
            requested: HashSet::new(),
            sent: HashSet::new(),
            seen_ads: HashSet::new(),
            bootstrap: Bootstrap::default(),
            exchanges: Exchanges::default(),
            outbox: VecDeque::new(),
            send_at: None,
            maintain_at: None,
            last_send: None,
            previous_sample: Vec::new(),
        }
    }

    fn next_index(&self) -> Option<usize> {
        self.outbox
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| p.kind.priority())
            .map(|(i, _)| i)
    }

    fn send_deadline(&self) -> Option<Time> {
        let pending = self.outbox[self.next_index()?];
        Some(if matches!(pending.kind, RequestKind::Ordinary(_)) {
            // mistlib anchors ordinary jitter at the previous actual send
            // (or queue insertion on the first send).
            self.last_send.unwrap_or(pending.queued_at) + pending.delay.max(PACING)
        } else {
            self.last_send
                .map_or(pending.queued_at, |last| last + PACING)
        })
    }

    // Return the evicted reservation, even if it was this item.
    fn enqueue(&mut self, pending: Pending) -> Option<usize> {
        let mut dropped = None;
        if self.outbox.len() == OUTBOX_CAPACITY {
            let lowest = self.outbox.iter().map(|p| p.kind.priority()).max().unwrap();
            if pending.kind.priority() > lowest {
                return Some(pending.target);
            }
            let index = self
                .outbox
                .iter()
                .position(|p| p.kind.priority() == lowest)
                .unwrap();
            dropped = self.outbox.remove(index).map(|p| p.target);
        }
        self.outbox.push_back(pending);
        dropped
    }

    fn stop_bootstrap(&mut self, now: Time) {
        self.bootstrap.stop();
        self.outbox.retain(|p| {
            if p.kind.proactive() {
                self.exchanges.release(p.target, now);
                false
            } else {
                true
            }
        });
        self.maintain_at = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Leave(usize),
    RelayDown,
    RelayUp,
    Join(usize),
    Advertise(usize),
    Connected(usize, usize),
    Maintain(usize),
    Send(usize),
    Overlay,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Totals {
    ad_publications: u64,
    ad_deliveries: u64,
    replay_deliveries: u64,
    ordinary: u64,
    probes: u64,
    replies: u64,
    retries: u64,
    dropped: u64,
    dead_requests: u64,
    broadcast_deliveries: u64,
    targeted_deliveries: u64,
    negotiation_deliveries: u64,
}

impl Totals {
    fn requests(&self) -> u64 {
        self.ordinary + self.probes + self.replies + self.retries
    }

    fn total_deliveries(&self) -> u64 {
        self.ad_deliveries
            + self.broadcast_deliveries
            + self.targeted_deliveries
            + self.negotiation_deliveries
    }
}

struct Components {
    membership: Vec<usize>,
    groups: Vec<Vec<usize>>,
}

impl Components {
    fn from_graph(edges: &[Vec<usize>], live: &[usize]) -> Self {
        let mut membership = vec![NO_COMPONENT; edges.len()];
        let mut groups = Vec::new();
        for &id in live {
            if membership[id] != NO_COMPONENT {
                continue;
            }
            let component = groups.len();
            membership[id] = component;
            let mut group = vec![id];
            let mut cursor = 0;
            while cursor < group.len() {
                for &peer in &edges[group[cursor]] {
                    if membership[peer] == NO_COMPONENT {
                        membership[peer] = component;
                        group.push(peer);
                    }
                }
                cursor += 1;
            }
            groups.push(group);
        }
        Self { membership, groups }
    }
}

#[derive(Debug, PartialEq)]
struct GraphPoint {
    at: Time,
    members: usize,
    components: usize,
    largest: usize,
    second_largest: usize,
    isolated: usize,
    mean_degree: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DeadStats {
    attempts: u64,
    probes: u64,
    retries: u64,
    timeouts: u64,
    timeout_ms: u64,
}

struct ResultData {
    totals: Totals,
    ads: Vec<Ad>,
    received: Vec<u64>,
    first: Vec<Option<Time>>,
    second: Vec<Option<Time>>,
    graph: Vec<GraphPoint>,
    load_bins: Vec<u64>,
    dead: Vec<DeadStats>,
}

struct Sim<'a> {
    workload: &'a Workload,
    design: Design,
    routing: Routing,
    settings: &'a Settings,
    now: Time,
    events: BinaryHeap<Reverse<(Time, Event)>>,
    nodes: Vec<Option<Node>>,
    live: Vec<usize>,
    positions: Vec<usize>,
    edges: Vec<Vec<usize>>,
    history: VecDeque<Components>,
    relay_online: bool,
    // Reverse indexes of admitted local evidence, not a global liveness
    // oracle. Deliver each broadcast to every interested local observation.
    // A subscriber without an ad or exchange must ignore that activity.
    bootstrap_watchers: Vec<HashSet<usize>>,
    exchange_watchers: Vec<HashSet<usize>>,
    negotiating: HashSet<(usize, usize)>,
    cache: Cache,
    sample_rng: Rng,
    protocol_rng: Rng,
    overlay_rng: Rng,
    result: ResultData,
}

impl<'a> Sim<'a> {
    #[cfg(test)]
    fn new(workload: &'a Workload, design: Design, settings: &'a Settings) -> Self {
        Self::with_routing(workload, design, Routing::Broadcast, settings)
    }

    fn with_routing(
        workload: &'a Workload,
        design: Design,
        routing: Routing,
        settings: &'a Settings,
    ) -> Self {
        let count = workload.sessions.len();
        let mut events = BinaryHeap::new();
        for (id, session) in workload.sessions.iter().enumerate() {
            events.push(Reverse((session.join, Event::Join(id))));
            if session.leave <= workload.horizon {
                events.push(Reverse((session.leave, Event::Leave(id))));
            }
            // Precompute refresh schedules independently of sampling, pacing
            // and graph evolution. Each new ephemeral identity advertises on join.
            let mut rng = Rng(hash(
                settings.seed ^ 0xa16c_a99d_305f_f58a ^ session.ordinal as u64,
            ));
            let mut at = session.join;
            while at < session.leave && at <= workload.horizon {
                events.push(Reverse((at, Event::Advertise(id))));
                at += 225 * SECOND + pick(&mut rng, (150 * SECOND + 1) as usize) as Time;
            }
        }
        events.push(Reverse((OVERLAY_PERIOD, Event::Overlay)));
        if workload.scenario == Scenario::Reconnect {
            events.push(Reverse((DISRUPTION, Event::RelayDown)));
            events.push(Reverse((DISRUPTION + RECONNECT_DELAY, Event::RelayUp)));
        }
        Self {
            workload,
            design,
            routing,
            settings,
            now: 0,
            events,
            nodes: (0..count).map(|_| None).collect(),
            live: Vec::new(),
            positions: vec![usize::MAX; count],
            edges: vec![Vec::new(); count],
            history: VecDeque::new(),
            relay_online: true,
            bootstrap_watchers: (0..count).map(|_| HashSet::new()).collect(),
            exchange_watchers: (0..count).map(|_| HashSet::new()).collect(),
            negotiating: HashSet::new(),
            cache: Cache::default(),
            sample_rng: Rng(hash(settings.seed ^ 0x234a_9323_6693_24f5)),
            protocol_rng: Rng(hash(settings.seed ^ 0xb6da_ab26_fae8_cb95)),
            overlay_rng: Rng(hash(settings.seed ^ 0x75cb_1165_1aec_4c9d)),
            result: ResultData {
                totals: Totals::default(),
                ads: Vec::new(),
                received: vec![0; count],
                first: vec![None; count],
                second: vec![None; count],
                graph: Vec::new(),
                load_bins: vec![0; (workload.end - workload.start).div_ceil(SECOND) as usize],
                dead: vec![DeadStats::default(); count],
            },
        }
    }

    fn measured(&self) -> bool {
        self.workload.measured(self.now)
    }

    fn count_load(&mut self, deliveries: u64) {
        let bin = &mut self.result.load_bins[((self.now - self.workload.start) / SECOND) as usize];
        *bin += deliveries;
    }

    fn schedule(&mut self, at: Time, event: Event) {
        if at <= self.workload.horizon {
            self.events.push(Reverse((at, event)));
        }
    }

    fn maintenance_at(&self, id: usize, deadline: Time) -> Time {
        let join = self.workload.sessions[id].join;
        join + (deadline - join).div_ceil(SECOND) * SECOND
    }

    fn join(&mut self, id: usize) {
        self.positions[id] = self.live.len();
        self.live.push(id);
        self.nodes[id] = Some(Node::new(self.nodes.len()));
        if let Design::Newcomer(k) = self.design {
            let cached = self
                .cache
                .sample(&self.result.ads, self.now, &mut self.sample_rng, k);
            for ad in cached {
                self.receive_ad(id, ad, true);
            }
        }
    }

    fn leave(&mut self, id: usize) {
        let index = self.positions[id];
        self.live.swap_remove(index);
        if index < self.live.len() {
            self.positions[self.live[index]] = index;
        }
        self.positions[id] = usize::MAX;
        self.nodes[id] = None;
        for peer in std::mem::take(&mut self.edges[id]) {
            self.edges[peer].retain(|&p| p != id);
            self.schedule_maintenance(peer);
        }
        // Others retain this anonymous pubkey until its ad/binding expires.
    }

    fn advertise(&mut self, author: usize) {
        if !self.relay_online || self.nodes[author].is_none() {
            return;
        }
        let id = self.result.ads.len();
        self.result.ads.push(Ad {
            author,
            at: self.now,
            responders: 0,
        });
        if self.measured() {
            self.result.totals.ad_publications += 1;
        }
        let recipients = match self.design {
            Design::Full => self.live.clone(),
            Design::Uniform(k) | Design::Newcomer(k) => {
                uniform_sample(&mut self.sample_rng, &self.live, &[author], k)
            }
            Design::Sticky(k) => {
                let previous = &self.nodes[author].as_ref().unwrap().previous_sample;
                let sample = sticky_sample(
                    &mut self.sample_rng,
                    &self.live,
                    author,
                    previous,
                    |i| self.nodes[i].is_some(),
                    k,
                );
                self.nodes[author].as_mut().unwrap().previous_sample = sample.clone();
                sample
            }
        };
        if matches!(self.design, Design::Newcomer(_)) {
            self.cache.insert(&self.result.ads, id, self.settings.cache);
        }
        for receiver in recipients {
            self.receive_ad(receiver, id, false);
        }
    }

    fn receive_ad(&mut self, receiver: usize, id: usize, replay: bool) {
        if self.measured() {
            self.result.totals.ad_deliveries += 1;
            self.result.totals.replay_deliveries += u64::from(replay);
            self.result.received[receiver] += 1;
            self.count_load(1);
        }
        let ad = self.result.ads[id];
        if receiver == ad.author || ad.at + TTL <= self.now {
            return;
        }
        let node = self.nodes[receiver].as_mut().unwrap();
        if matches!(self.design, Design::Newcomer(_)) && !node.seen_ads.insert(id) {
            return; // counted relay delivery, but deduplicated event
        }
        node.expires[ad.author] = node.expires[ad.author].max(ad.at + TTL);
        let joined = signed(self.workload.sessions[ad.author].join);
        let first_bootstrap_ad = node.bootstrap.open() && node.bootstrap.next.is_none();
        if node
            .bootstrap
            .ad(ad.author, signed(ad.at), joined, self.now)
        {
            self.bootstrap_watchers[ad.author].insert(receiver);
        }
        let ordinary = should_request(&node.expires, receiver, ad.author, self.now)
            && node.requested.insert(ad.author);
        if ordinary {
            let delay = 100 + pick(&mut self.protocol_rng, 801) as Time;
            self.reserve_request(receiver, ad.author, RequestKind::Ordinary(id), delay);
        }
        // Like processing.rs, copy bootstrap evidence on reservation, then
        // record the signed ad in any existing exchange.
        self.nodes[receiver]
            .as_mut()
            .unwrap()
            .exchanges
            .ad(ad.author, signed(ad.at), joined);
        if first_bootstrap_ad {
            self.schedule_maintenance(receiver);
        }
    }

    // Relay-delivered, verified mailbox traffic not addressed to this client
    // updates existing evidence only. It neither adds a candidate nor extends
    // an anonymous ad's TTL. Reverse indexes skip recipients whose update
    // would be a no-op, while delivery accounting still includes everybody.
    fn observe_mailbox(&mut self, author: usize, recipient: usize) {
        if self.routing != Routing::Broadcast {
            return;
        }
        let at = signed(self.now);
        let nodes = &mut self.nodes;
        self.bootstrap_watchers[author].retain(|&observer| {
            nodes[observer].as_mut().is_some_and(|node| {
                if observer == recipient {
                    node.bootstrap.open() && node.bootstrap.observations.contains_key(&author)
                } else {
                    node.bootstrap.activity(author, at)
                }
            })
        });
        self.exchange_watchers[author].retain(|&observer| {
            nodes[observer]
                .as_mut()
                .is_some_and(|node| node.exchanges.activity(author, at))
        });
    }

    fn bootstrap(&mut self, id: usize) {
        let Some(node) = self.nodes[id].as_mut() else {
            return;
        };
        let candidates = node.bootstrap.poll(
            self.now,
            id,
            &node.expires,
            &node.requested,
            self.edges[id].len(),
        );
        node.requested.extend(candidates.iter().copied());
        for peer in candidates {
            self.reserve_request(id, peer, RequestKind::Probe, 0);
        }
    }

    fn reserve_request(&mut self, sender: usize, target: usize, kind: RequestKind, delay: Time) {
        let node = self.nodes[sender].as_mut().unwrap();
        if node.exchanges.reserve(target, self.now) {
            self.exchange_watchers[target].insert(sender);
            self.enqueue_reserved(sender, target, kind, delay);
        }
    }

    fn enqueue_reserved(&mut self, sender: usize, target: usize, kind: RequestKind, delay: Time) {
        let node = self.nodes[sender].as_mut().unwrap();
        node.exchanges
            .queue(target, node.bootstrap.evidence(target));
        let dropped = node.enqueue(Pending {
            target,
            kind,
            queued_at: self.now,
            delay,
        });
        if let Some(peer) = dropped {
            node.exchanges.release(peer, self.now);
            if self.measured() {
                self.result.totals.dropped += 1;
            }
        }
        self.schedule_send(sender);
        self.schedule_maintenance(sender);
    }

    fn schedule_send(&mut self, id: usize) {
        let node = self.nodes[id].as_mut().unwrap();
        let next = node.send_deadline().map(|at| at.max(self.now));
        if node.send_at != next {
            node.send_at = next;
            if let Some(at) = next {
                self.schedule(at, Event::Send(id));
            }
        }
    }

    fn send(&mut self, id: usize) {
        let Some(node) = self.nodes[id].as_mut() else {
            return;
        };
        if node.send_at != Some(self.now) {
            return; // stale event after promotion or eviction
        }
        node.send_at = None;
        let Some(index) = node.next_index() else {
            return;
        };
        let pending = node.outbox.remove(index).unwrap();
        let peer = pending.target;
        if node.exchanges.peers[&peer].progressed {
            node.exchanges.release(peer, self.now);
            self.schedule_send(id);
            return;
        }
        if pending.kind.proactive() && self.edges[id].len() >= TARGET_PEERS {
            node.exchanges.release(peer, self.now);
            self.schedule_send(id);
            return;
        }
        node.last_send = Some(self.now);
        let retries = node.exchanges.sent(peer, self.now);
        if !self.relay_online {
            // Failed local publication consumes the reserved attempt. All
            // clients are offline together; no event reaches any subscriber.
            self.schedule_send(id);
            self.schedule_maintenance(id);
            return;
        }
        node.sent.insert(peer);
        let alive = self.nodes[peer].is_some();
        if let RequestKind::Ordinary(ad) = pending.kind {
            self.result.ads[ad].responders += 1;
        }
        let deliveries = match self.routing {
            Routing::Broadcast => self.live.len() as u64,
            Routing::Directed => u64::from(alive),
        };
        if self.measured() {
            let totals = &mut self.result.totals;
            match pending.kind {
                RequestKind::Ordinary(_) => totals.ordinary += 1,
                RequestKind::Probe => totals.probes += 1,
                RequestKind::Reply => totals.replies += 1,
                RequestKind::Retry(_) => totals.retries += 1,
            }
            match self.routing {
                Routing::Broadcast => totals.broadcast_deliveries += deliveries,
                Routing::Directed => totals.targeted_deliveries += deliveries,
            }
            totals.dead_requests += u64::from(!alive);
            self.count_load(deliveries);
        }
        if !alive {
            // Only metrics use the departure oracle, never admission, ranking
            // or retry eligibility. Count unanswered per-exchange deadlines
            // in the joiner's fixed 300s follow-up (parallel waits may overlap).
            let session = self.workload.sessions[id];
            let censor = (session.join + FOLLOWUP).min(session.leave);
            if self.now < censor {
                let stats = &mut self.result.dead[id];
                stats.attempts += 1;
                stats.probes += u64::from(matches!(pending.kind, RequestKind::Probe));
                stats.retries += u64::from(retries > 0);
                let wait = retry_delay(retries);
                if self.now + wait <= censor {
                    stats.timeouts += 1;
                    stats.timeout_ms += u64::from(wait);
                }
            }
        }
        self.observe_mailbox(id, peer);
        if alive {
            self.receive_request(peer, id);
        }
        self.schedule_send(id);
        self.schedule_maintenance(id);
    }

    fn receive_request(&mut self, receiver: usize, sender: usize) {
        let node = self.nodes[receiver].as_mut().unwrap();
        node.expires[sender] = node.expires[sender].max(self.now + TTL);
        node.requested.insert(sender);
        node.exchanges.activity(sender, signed(self.now));
        if node.sent.contains(&sender) {
            let pair = (receiver.min(sender), receiver.max(sender));
            if !self.edges[receiver].contains(&sender) && self.negotiating.insert(pair) {
                // Mutual identifying messages permit directed Offer/Answer.
                // This is exchange progress, not yet a healthy connection.
                for (a, b) in [(receiver, sender), (sender, receiver)] {
                    let a = self.nodes[a].as_mut().unwrap();
                    a.expires[b] = a.expires[b].max(self.now + TTL);
                    a.exchanges.activity(b, signed(self.now));
                    a.exchanges.progress(b);
                }
                if self.measured() {
                    self.result.totals.negotiation_deliveries += 2;
                    self.count_load(2);
                }
                let delay = 300 + pick(&mut self.protocol_rng, 901) as Time;
                self.schedule(self.now + delay, Event::Connected(pair.0, pair.1));
            }
        } else if let Some(item) = node.outbox.iter_mut().find(|p| p.target == sender) {
            item.kind = RequestKind::Reply;
            item.delay = 0;
            self.schedule_send(receiver);
        } else {
            self.reserve_request(receiver, sender, RequestKind::Reply, 0);
            // Incoming Request may have created the exchange anew.
            self.nodes[receiver]
                .as_mut()
                .unwrap()
                .exchanges
                .activity(sender, signed(self.now));
        }
    }

    fn schedule_maintenance(&mut self, id: usize) {
        if self.edges[id].len() >= TARGET_PEERS {
            return;
        }
        let Some(node) = self.nodes[id].as_ref() else {
            return;
        };
        let deadline = node
            .bootstrap
            .next
            .into_iter()
            .chain(node.exchanges.next_due())
            .min();
        if let Some(deadline) = deadline {
            // Real maintenance runs on a 1s transport sweeper. Skip idle
            // ticks, but charge the same first eligible tick for each poll.
            let next = self.maintenance_at(id, deadline.max(self.now + 1));
            if node.maintain_at.is_none_or(|previous| previous > next) {
                self.nodes[id].as_mut().unwrap().maintain_at = Some(next);
                self.schedule(next, Event::Maintain(id));
            }
        }
    }

    fn maintain(&mut self, id: usize) {
        let Some(node) = self.nodes[id].as_mut() else {
            return;
        };
        if node.maintain_at != Some(self.now) {
            return;
        }
        node.maintain_at = None;
        if self.edges[id].len() >= TARGET_PEERS {
            return;
        }
        let sessions = &self.workload.sessions;
        let retries = node.exchanges.poll(self.now, &node.bootstrap, |p| {
            hash(sessions[p].ordinal as u64 ^ 0xc72c_1b12_23e8_91df)
        });
        for peer in retries {
            let attempt = self.nodes[id].as_ref().unwrap().exchanges.peers[&peer].retries;
            self.enqueue_reserved(id, peer, RequestKind::Retry(attempt), 0);
        }
        self.bootstrap(id);
        self.schedule_maintenance(id);
    }

    fn connect(&mut self, a: usize, b: usize, _discovery: bool) -> bool {
        if a == b
            || self.nodes[a].is_none()
            || self.nodes[b].is_none()
            || self.edges[a].contains(&b)
        {
            return false;
        }
        self.edges[a].push(b);
        self.edges[b].push(a);
        self.nodes[a].as_mut().unwrap().exchanges.progress(b);
        self.nodes[b].as_mut().unwrap().exchanges.progress(a);
        for id in [a, b] {
            self.result.first[id].get_or_insert(self.now);
            if self.edges[id].len() >= TARGET_PEERS {
                self.result.second[id].get_or_insert(self.now);
                self.nodes[id].as_mut().unwrap().stop_bootstrap(self.now);
                self.schedule_send(id);
            }
        }
        true
    }

    fn disconnect(&mut self, a: usize, b: usize) {
        self.edges[a].retain(|&p| p != b);
        self.edges[b].retain(|&p| p != a);
        self.schedule_maintenance(a);
        self.schedule_maintenance(b);
    }

    fn overlay(&mut self) {
        // Discovery can temporarily exceed the cap. Prune excess connections
        // before balancing; prefer not to remove another peer's only link.
        let max = self.settings.degree;
        let target = max - 1; // reserved discovery connection slot
        let live = self.live.clone();
        for &id in &live {
            while self.edges[id].len() > max {
                let mut peer = self.edges[id][pick(&mut self.overlay_rng, self.edges[id].len())];
                for _ in 0..8 {
                    if self.edges[peer].len() > 1 {
                        break;
                    }
                    peer = self.edges[id][pick(&mut self.overlay_rng, self.edges[id].len())];
                }
                self.disconnect(id, peer);
            }
        }
        let current = Components::from_graph(&self.edges, &self.live);
        // Component membership, delayed by three 2s node-list rounds, is an
        // optimistic abstraction of gossip. Intersect with current components:
        // the overlay cannot use old knowledge to bridge a real partition.
        if self.history.len() == LEARNING_ROUNDS {
            let old = self.history.pop_front().unwrap();
            let mut order = live;
            shuffle(&mut self.overlay_rng, &mut order);
            for id in order {
                let label = old.membership[id];
                if label == NO_COMPONENT || self.edges[id].len() >= target {
                    continue;
                }
                let members = &old.groups[label];
                if members.len() <= 1 || self.edges[id].len() >= members.len() - 1 {
                    continue;
                }
                let mut added = 0;
                for _ in 0..16 {
                    if self.edges[id].len() >= target || added == 4 {
                        break;
                    }
                    let peer = members[pick(&mut self.overlay_rng, members.len())];
                    if current.membership[peer] == current.membership[id]
                        && self.edges[peer].len() < max
                        && self.connect(id, peer, false)
                    {
                        added += 1;
                    }
                }
            }
        }
        if !self.live.is_empty() {
            let (mut largest, mut second_largest) = (0, 0);
            for size in current.groups.iter().map(Vec::len) {
                if size >= largest {
                    second_largest = largest;
                    largest = size;
                } else {
                    second_largest = second_largest.max(size);
                }
            }
            let isolated = current.groups.iter().filter(|g| g.len() == 1).count();
            let degree = self
                .live
                .iter()
                .map(|&id| self.edges[id].len())
                .sum::<usize>();
            self.result.graph.push(GraphPoint {
                at: self.now,
                members: self.live.len(),
                components: current.groups.len(),
                largest,
                second_largest,
                isolated,
                mean_degree: degree as f64 / self.live.len() as f64,
            });
        }
        self.history.push_back(current);
        self.schedule(self.now + OVERLAY_PERIOD, Event::Overlay);
    }

    fn relay_up(&mut self) {
        self.relay_online = true;
        // Same session/pubkey and same P2P links. Every client resubscribes,
        // then re-advertises; the relay's bounded warm cache survives this
        // synchronized client disconnect.
        for id in self.live.clone() {
            if let Design::Newcomer(k) = self.design {
                for ad in self
                    .cache
                    .sample(&self.result.ads, self.now, &mut self.sample_rng, k)
                {
                    self.receive_ad(id, ad, true);
                }
            }
            self.schedule(self.now, Event::Advertise(id));
        }
    }

    fn run(mut self) -> ResultData {
        while let Some(Reverse((at, event))) = self.events.pop() {
            self.now = at;
            match event {
                Event::Leave(id) => self.leave(id),
                Event::RelayDown => self.relay_online = false,
                Event::RelayUp => self.relay_up(),
                Event::Join(id) => self.join(id),
                Event::Advertise(id) => self.advertise(id),
                Event::Connected(a, b) => {
                    self.negotiating.remove(&(a.min(b), a.max(b)));
                    self.connect(a, b, true);
                }
                Event::Maintain(id) => self.maintain(id),
                Event::Send(id) => self.send(id),
                Event::Overlay => self.overlay(),
            }
        }
        self.result
    }
}

#[cfg(test)]
mod tests;
