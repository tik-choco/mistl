use super::*;

const TICKS_PER_S: usize = 20;
const DURATION: usize = 300 * TICKS_PER_S;
const CRASH: usize = 100 * TICKS_PER_S;
const HEARTBEAT_TICKS: usize = TICKS_PER_S / 2;
const HELLO_TICKS: usize = 5 * TICKS_PER_S;
const EXPIRY: usize = 15 * TICKS_PER_S;
const RECONNECT: usize = 2 * TICKS_PER_S;
const REJOIN: usize = 30 * TICKS_PER_S;
const PERIOD: usize = TICKS_PER_S;
const INDIRECT: usize = 3;
const SUSPICION: usize = 3 * PERIOD;
const NONE: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Design {
    A,
    B,
    C,
}

fn seconds(ticks: usize) -> f64 {
    ticks as f64 / TICKS_PER_S as f64
}

fn suspicion_deadline(first_ping: usize) -> usize {
    // One tick for direct timeout, one for indirect timeout, then suspicion.
    first_ping + 2 + SUSPICION
}

fn pick(rng: &mut Rng, n: usize) -> usize {
    (rng.unit() * n as f64) as usize
}

struct Delta {
    slot: usize,
    up: bool,
    at: usize,
    due: usize,
    detected: bool,
    known: Vec<bool>,
    count: usize,
}

#[derive(Debug, PartialEq)]
struct Stats {
    changes: usize,
    leaves: usize,
    joins: usize,
    superseded: usize,
    leader_pending: usize,
    accurate_ticks: usize,
    inconsistent_run: usize,
    longest_inconsistent: usize,
    offered: f64,
    elections: Vec<usize>,
    ring: Vec<usize>,
    forced_leader: Option<usize>,
    forced_detection: Option<usize>,
    forced_ring: Option<usize>,
    disconnected: f64,
    lost: f64,
    forced_disconnected: f64,
    forced_lost: f64,
}

impl Stats {
    fn new() -> Self {
        Self {
            changes: 0,
            leaves: 0,
            joins: 0,
            superseded: 0,
            leader_pending: 0,
            accurate_ticks: 0,
            inconsistent_run: 0,
            longest_inconsistent: 0,
            offered: 0.0,
            elections: Vec::new(),
            ring: Vec::new(),
            forced_leader: None,
            forced_detection: None,
            forced_ring: None,
            disconnected: 0.0,
            lost: 0.0,
            forced_disconnected: 0.0,
            forced_lost: 0.0,
        }
    }
}

struct World {
    live: Vec<bool>,
    count: usize,
    offline: Vec<usize>,
    down_at: Vec<usize>,
    rejoin_at: Vec<usize>,
    changes: Vec<Delta>,
    delta_of: Vec<usize>,
    traffic: Vec<u64>, // send + receive (failed packets count transmit only)
    records: Vec<u64>, // piggybacked membership items and bootstrap snapshots
    forced: usize,
    stats: Stats,
}

impl World {
    fn new(m: usize) -> Self {
        Self {
            live: vec![true; m],
            count: m,
            offline: Vec::new(),
            down_at: vec![0; m],
            rejoin_at: vec![NONE; m],
            changes: Vec::new(),
            delta_of: vec![NONE; m],
            traffic: vec![0; m],
            records: vec![0; m],
            forced: NONE,
            stats: Stats::new(),
        }
    }

    fn m(&self) -> usize {
        self.live.len()
    }

    fn known_alive(&self, observer: usize, slot: usize) -> bool {
        let i = self.delta_of[slot];
        if i == NONE {
            self.live[slot]
        } else {
            let d = &self.changes[i];
            d.up == d.known[observer]
        }
    }

    fn new_delta(&mut self, slot: usize, up: bool, at: usize, due: usize) {
        assert_eq!(self.delta_of[slot], NONE);
        self.delta_of[slot] = self.changes.len();
        self.changes.push(Delta {
            slot,
            up,
            at,
            due,
            detected: false,
            known: vec![false; self.m()],
            count: 0,
        });
        self.stats.changes += 1;
    }

    fn down(&mut self, slot: usize, at: usize, forced: bool, due: usize) {
        assert!(self.live[slot]);
        // Only the forced crash can supersede a still-propagating join.
        // Peers that never saw the join already have the new (down) view.
        let previous = self.delta_of[slot];
        let old_view = if previous != NONE {
            let d = self.changes.swap_remove(previous);
            assert!(d.up && forced);
            if let Some(moved) = self.changes.get(previous) {
                self.delta_of[moved.slot] = previous;
            }
            self.delta_of[slot] = NONE;
            self.stats.superseded += 1;
            Some(d.known)
        } else {
            None
        };
        self.live[slot] = false;
        self.count -= 1;
        self.offline.push(slot);
        self.down_at[slot] = at;
        self.rejoin_at[slot] = if forced { NONE } else { at + REJOIN };
        for d in &mut self.changes {
            if d.known[slot] {
                d.count -= 1;
            }
        }
        self.new_delta(slot, false, at, due);
        if let Some(known) = old_view {
            let i = self.delta_of[slot];
            for (peer, saw_join) in known.into_iter().enumerate() {
                if !saw_join {
                    self.inform(i, peer);
                }
            }
        }
        if forced {
            self.forced = slot;
        } else {
            self.stats.leaves += 1;
        }
    }

    fn up(&mut self, slot: usize, at: usize, bootstrap: usize, due: usize) {
        self.live[slot] = true;
        self.count += 1;
        self.offline.retain(|&n| n != slot);
        self.rejoin_at[slot] = NONE;
        // Bootstrap snapshot includes converged changes implicitly; inherit the
        // bootstrap's view of every change still in flight.
        for d in &mut self.changes {
            d.known[slot] = d.known[bootstrap];
            d.count += usize::from(d.known[slot]);
        }
        // One abstract bootstrap response includes a full ring snapshot.
        self.records[slot] += self.m() as u64;
        self.records[bootstrap] += self.m() as u64;
        self.new_delta(slot, true, at, due);
        self.inform(self.delta_of[slot], slot);
        self.stats.joins += 1;
    }

    fn inform(&mut self, i: usize, node: usize) {
        let d = &mut self.changes[i];
        if self.live[node] && !d.known[node] {
            d.known[node] = true;
            d.count += 1;
        }
    }

    fn detect(&mut self, i: usize, now: usize) {
        let d = &mut self.changes[i];
        if !d.detected {
            d.detected = true;
            if d.slot == self.forced && !d.up {
                self.stats.forced_detection = Some(now - d.at);
            }
        }
    }

    fn packet(&mut self, a: usize, b: usize) -> bool {
        self.traffic[a] += 1;
        if self.live[b] {
            self.traffic[b] += 1;
            true
        } else {
            false
        }
    }

    fn delta_packet(&mut self, a: usize, b: usize) -> bool {
        let received = self.packet(a, b);
        // Carry all known outstanding deltas. The simulator stops sending a
        // delta at global convergence, an optimistic anti-entropy abstraction.
        // Count the actual record items separately from packet count.
        let mut records = 0;
        for d in &mut self.changes {
            if d.known[a] {
                records += 1;
                if received && !d.known[b] {
                    d.known[b] = true;
                    d.count += 1;
                }
            }
        }
        self.records[a] += records;
        if received {
            self.records[b] += records;
        }
        received
    }

    fn round_trip(&mut self, a: usize, b: usize) {
        if a != b && self.delta_packet(a, b) {
            self.delta_packet(b, a);
        }
    }
    fn finish_changes(&mut self, now: usize) {
        let mut i = 0;
        while i < self.changes.len() {
            let d = &self.changes[i];
            if !d.detected || d.count != self.count {
                i += 1;
                continue;
            }
            let d = self.changes.swap_remove(i);
            self.stats.ring.push(now - d.at);
            if d.slot == self.forced && !d.up {
                self.stats.forced_ring = Some(now - d.at);
            }
            self.delta_of[d.slot] = NONE;
            if let Some(moved) = self.changes.get(i) {
                self.delta_of[moved.slot] = i;
            }
        }
    }

    fn choose_known(&self, rng: &mut Rng, observer: usize, exclude: &[usize]) -> Option<usize> {
        let valid = |n| !exclude.contains(&n) && self.known_alive(observer, n);
        for _ in 0..32 {
            let n = pick(rng, self.m());
            if valid(n) {
                return Some(n);
            }
        }
        let start = pick(rng, self.m());
        (0..self.m())
            .map(|i| (start + i) % self.m())
            .find(|&n| valid(n))
    }
}

struct Gateway {
    children: Vec<usize>, // leaf slot or m + group index
    ranked: Vec<usize>,   // all descendant slots, highest rank first
    leader: Option<usize>,
    since: Option<usize>,
    due: usize,
    candidate: Option<usize>,
}

struct Tree {
    groups: Vec<Gateway>,
    local: Vec<usize>,
    m: usize,
}

impl Tree {
    fn new(ring: &Ring, g: usize, seed: u64, design: Design) -> Self {
        let m = ring.0.len();
        let mut current = ring.nodes();
        let mut groups: Vec<Gateway> = Vec::new();
        let mut local = vec![0; m];
        let g = if design == Design::A { m } else { g };
        while current.len() > 1 {
            let mut next = Vec::new();
            for chunk in current.chunks(g) {
                let i = groups.len();
                let mut ranked = Vec::new();
                for &child in chunk {
                    if child < m {
                        local[child] = i;
                        ranked.push(child);
                    } else {
                        ranked.extend_from_slice(&groups[child - m].ranked);
                    }
                }
                ranked.sort_unstable_by_key(|&n| std::cmp::Reverse(sampled::rank(seed, n)));
                let leader = if design == Design::C {
                    ranked[0]
                } else if chunk[0] < m {
                    chunk[0]
                } else {
                    groups[chunk[0] - m].leader.unwrap()
                };
                groups.push(Gateway {
                    children: chunk.to_vec(),
                    ranked,
                    leader: Some(leader),
                    since: None,
                    due: NONE,
                    candidate: None,
                });
                next.push(m + i);
            }
            current = next;
        }
        Self { groups, local, m }
    }

    fn root(&self) -> Option<usize> {
        self.groups.last().unwrap().leader
    }

    fn child_leader(&self, child: usize, world: &World) -> Option<usize> {
        if child < self.m {
            world.live[child].then_some(child)
        } else {
            self.groups[child - self.m]
                .leader
                .filter(|&n| world.live[n])
        }
    }

    fn candidates(&self, i: usize, world: &World) -> Vec<usize> {
        self.groups[i]
            .children
            .iter()
            .filter_map(|&n| self.child_leader(n, world))
            .collect()
    }

    fn voter_count(&self, i: usize, now: usize, world: &World) -> usize {
        self.groups[i]
            .children
            .iter()
            .filter(|&&child| {
                if self.child_leader(child, world).is_some() {
                    return true;
                }
                if child < self.m {
                    let d = world.delta_of[child];
                    d != NONE && !world.changes[d].up && world.changes[d].due > now
                } else {
                    // Each child group has one logical voter position; a newly
                    // elected gateway takes it over. Otherwise it expires.
                    self.groups[child - self.m]
                        .since
                        .is_some_and(|t| expiry_at(t) > now)
                }
            })
            .count()
    }

    fn finish_election(&mut self, i: usize, leader: usize, now: usize, world: &mut World) {
        let root = i + 1 == self.groups.len();
        let group = &mut self.groups[i];
        group.leader = Some(leader);
        if let Some(since) = group.since.take() {
            // Count actual contested gateway roles, not singleton passthroughs.
            if group.children.len() > 1 {
                world.stats.elections.push(now - since);
                if root && since == CRASH {
                    world.stats.forced_leader = Some(now - since);
                }
            }
        }
        group.due = NONE;
        group.candidate = None;
    }

    fn update(&mut self, now: usize, world: &mut World, rng: &mut Rng, design: Design) {
        for i in 0..self.groups.len() {
            if self.groups[i].leader.is_some_and(|n| !world.live[n]) {
                self.groups[i].leader = None;
                self.groups[i].since = Some(now);
            }
            if design == Design::C {
                // Recursive maximum is associative: the highest ranked live
                // descendant is the highest ranked gateway in this group.
                if let Some(best) = self.groups[i]
                    .ranked
                    .iter()
                    .copied()
                    .find(|&n| world.live[n])
                {
                    // Correct successor can serve once its own view excludes
                    // every higher-ranked departed node; no quorum is required.
                    let ready = self.groups[i]
                        .ranked
                        .iter()
                        .take_while(|&&n| n != best)
                        .all(|&n| !world.known_alive(best, n));
                    if ready && self.groups[i].leader != Some(best) {
                        self.finish_election(i, best, now, world);
                    }
                }
                continue;
            }
            if self.groups[i].leader.is_some() {
                continue;
            }
            let candidates = self.candidates(i, world);
            if candidates.is_empty() {
                self.groups[i].due = NONE;
                continue;
            }
            if self.groups[i].children.len() == 1 {
                self.finish_election(i, candidates[0], now, world);
                continue;
            }
            if self.groups[i].due == NONE {
                // First randomized election timeout wins, measured from the
                // last heartbeat. One tick models a successful vote round.
                let age = if now.is_multiple_of(HEARTBEAT_TICKS) {
                    HEARTBEAT_TICKS
                } else {
                    now % HEARTBEAT_TICKS
                };
                let (timeout, candidate) = candidates
                    .iter()
                    .map(|&n| (30 + pick(rng, 31), n))
                    .min()
                    .unwrap();
                self.groups[i].due = now + timeout - age + 1;
                self.groups[i].candidate = Some(candidate);
            }
            if now >= self.groups[i].due {
                let candidate = self.groups[i].candidate.unwrap();
                if !candidates.contains(&candidate) {
                    self.groups[i].due = NONE;
                    continue;
                }
                // RequestVote and response from each other reachable member.
                for &peer in &candidates {
                    if peer != candidate {
                        world.packet(candidate, peer);
                        world.packet(peer, candidate);
                    }
                }
                let voters = self.voter_count(i, now, world);
                // Vote requests to unreachable, still-tracked voters have
                // only a transmit side. A minority cannot elect a leader.
                world.traffic[candidate] += voters.saturating_sub(candidates.len()) as u64;
                if candidates.len() > voters / 2 {
                    self.finish_election(i, candidate, now, world);
                } else {
                    let (timeout, next) = candidates
                        .iter()
                        .map(|&n| (30 + pick(rng, 31), n))
                        .min()
                        .unwrap();
                    self.groups[i].due = now + timeout + 1;
                    self.groups[i].candidate = Some(next);
                }
            }
        }
    }

    fn raft_detect(&self, i: usize, now: usize, world: &mut World) {
        let slot = world.changes[i].slot;
        world.detect(i, now);
        for &peer in &self.groups[self.local[slot]].children {
            world.inform(i, peer);
        }
    }

    fn raft_tick(&self, now: usize, world: &mut World) {
        for i in 0..world.changes.len() {
            if !world.changes[i].detected && world.changes[i].due <= now {
                self.raft_detect(i, now, world);
            }
        }
        if !now.is_multiple_of(HEARTBEAT_TICKS) {
            return;
        }
        // Hello is an all-to-all exchange in each group. Aggregate counts;
        // there is no need to materialize O(M^2) packets for A.
        for i in 0..self.groups.len() {
            let candidates = self.candidates(i, world);
            if now.is_multiple_of(HELLO_TICKS) {
                let load = 2 * candidates.len().saturating_sub(1) as u64;
                for &n in &candidates {
                    world.traffic[n] += load;
                }
            }
            if let Some(leader) = self.groups[i].leader {
                for &peer in &candidates {
                    world.round_trip(leader, peer);
                }
            }
        }
    }
}

struct Swim {
    phases: Vec<Vec<usize>>,
    indirect: Vec<Vec<(usize, usize)>>,
    confirmations: Vec<Vec<(usize, usize, usize)>>,
}

impl Swim {
    fn new(m: usize, seed: u64) -> Self {
        let mut phases = vec![Vec::new(); PERIOD];
        for n in 0..m {
            phases[(hash(seed ^ 0xe36d_cdf9_a13f_a027 ^ n as u64) % PERIOD as u64) as usize]
                .push(n);
        }
        Self {
            phases,
            indirect: vec![Vec::new(); DURATION + 2],
            confirmations: vec![Vec::new(); DURATION + SUSPICION + 3],
        }
    }

    fn tick(&mut self, now: usize, world: &mut World, rng: &mut Rng) {
        for (source, target, departed_at) in std::mem::take(&mut self.confirmations[now]) {
            let i = world.delta_of[target];
            if world.live[source]
                && i != NONE
                && !world.changes[i].up
                && world.changes[i].at == departed_at
            {
                world.detect(i, now);
                world.inform(i, source);
            }
        }
        for (source, target) in std::mem::take(&mut self.indirect[now]) {
            if !world.live[source] || world.live[target] || !world.known_alive(source, target) {
                continue;
            }
            let mut excluded = vec![source, target];
            for _ in 0..INDIRECT {
                let Some(helper) = world.choose_known(rng, source, &excluded) else {
                    break;
                };
                excluded.push(helper);
                if world.delta_packet(source, helper) {
                    // Forward a ping to the unreachable target. No ack returns.
                    world.delta_packet(helper, target);
                }
            }
            let i = world.delta_of[target];
            if i != NONE && !world.changes[i].up {
                self.confirmations[suspicion_deadline(now - 1)].push((
                    source,
                    target,
                    world.changes[i].at,
                ));
            }
        }
        for &source in &self.phases[now % PERIOD] {
            if !world.live[source] {
                continue;
            }
            if let Some(target) = world.choose_known(rng, source, &[source]) {
                if world.delta_packet(source, target) {
                    world.delta_packet(target, source);
                } else {
                    self.indirect[now + 1].push((source, target));
                }
            }
        }
    }
}

fn expiry_at(now: usize) -> usize {
    // Churn happens before periodic sends on the same tick.
    let age = if now.is_multiple_of(HELLO_TICKS) {
        HELLO_TICKS
    } else {
        now % HELLO_TICKS
    };
    now + EXPIRY - age
}

fn stale_sources(
    world: &World,
    indices: &[usize],
    dest: usize,
    migrated: &[(usize, usize)],
    k: usize,
) -> usize {
    if indices.is_empty() {
        return 0;
    }
    // Locally connected targets bypass the ring. Each live relay owns K
    // clients, plus clients reconnected from departed home slots.
    let stale = |node: usize| indices.iter().any(|&i| !world.changes[i].known[node]);
    let own = if indices.len() == 1 {
        world.count - world.changes[indices[0]].count - usize::from(stale(dest))
    } else {
        // Overlapping adjacent changes are rare; account for the union of
        // their stale views rather than double-counting the same source.
        world
            .live
            .iter()
            .enumerate()
            .filter(|&(n, &up)| up && n != dest && stale(n))
            .count()
    };
    let extra = migrated
        .iter()
        .filter(|&&(_, n)| n != dest && stale(n))
        .count();
    (own + extra) * k
}

fn signal_losses(
    world: &mut World,
    now: usize,
    c: &Config,
    ring: &Ring,
    positions: &[usize],
    tree: &Tree,
    design: Design,
) {
    let m = world.m();
    let n = m * c.k;
    let mut migrated = Vec::new();
    let mut disconnected_slots = 0;
    for &slot in &world.offline {
        if now - world.down_at[slot] < RECONNECT {
            disconnected_slots += 1;
        } else {
            let pos = positions[slot];
            let dest = (1..m)
                .map(|i| ring.0[(pos + i) % m].1)
                .find(|&n| world.live[n])
                .unwrap();
            migrated.push((slot, dest));
        }
    }
    let connected = (m - disconnected_slots) * c.k;
    world.stats.offered += connected as f64 * c.r_sig / TICKS_PER_S as f64;
    let pair_rate = c.r_sig / (n - 1) as f64 / TICKS_PER_S as f64;
    let rate_per_target_slot = connected as f64 * c.k as f64 * pair_rate;
    world.stats.disconnected += rate_per_target_slot * disconnected_slots as f64;
    if world.forced != NONE && now - world.down_at[world.forced] < RECONNECT {
        world.stats.forced_disconnected += rate_per_target_slot;
    }
    if design == Design::A {
        if tree.root().is_none() {
            // Local pairs still work. Account for extra local pairs formed
            // when clients from departed homes reconnect to live relays.
            let mut clients = world
                .live
                .iter()
                .map(|&up| if up { c.k } else { 0 })
                .collect::<Vec<_>>();
            for &(_, dest) in &migrated {
                clients[dest] += c.k;
            }
            let local_pairs: f64 = clients
                .iter()
                .map(|&n| (n as f64) * n.saturating_sub(1) as f64)
                .sum();
            let pairs = (connected as f64) * connected.saturating_sub(1) as f64;
            let loss = (pairs - local_pairs).max(0.0) * pair_rate;
            world.stats.lost += loss;
            if tree.groups.last().unwrap().since == Some(CRASH) {
                world.stats.forced_lost += loss;
            }
        }
    } else {
        // An original home token maps to the first live successor in the
        // actual ring. A stale view misroutes if any departed token before
        // that successor still looks live, or the successor looks absent.
        // Integrate the exact expected number of uniform targeted events
        // under these home-placement assumptions, without event fan-out.
        let mut loss = 0.0;
        let mut forced_loss = 0.0;
        let mut indices = Vec::new();
        for &(slot, dest) in &migrated {
            indices.clear();
            let pos = positions[slot];
            for step in 0..m {
                let node = ring.0[(pos + step) % m].1;
                let i = world.delta_of[node];
                if i != NONE {
                    indices.push(i);
                }
                if node == dest {
                    break;
                }
            }
            let count = stale_sources(world, &indices, dest, &migrated, c.k);
            let events = count as f64 * c.k as f64 * pair_rate;
            loss += events;
            if slot == world.forced && world.delta_of[slot] != NONE {
                forced_loss += events;
            }
        }
        // Clients of newly joined (replacement) homes are back on their
        // original token; observers missing the join still route past it.
        for (i, d) in world.changes.iter().enumerate().filter(|(_, d)| d.up) {
            let count = stale_sources(world, &[i], d.slot, &migrated, c.k);
            loss += count as f64 * c.k as f64 * pair_rate;
        }
        world.stats.lost += loss;
        world.stats.forced_lost += forced_loss;
    }
}
fn simulate(m: usize, g: usize, c: &Config, design: Design) -> World {
    let ring = Ring::new(m, c.seed);
    let mut positions = vec![0; m];
    for (pos, &(_, slot)) in ring.0.iter().enumerate() {
        positions[slot] = pos;
    }
    let mut tree = Tree::new(&ring, g, c.seed, design);
    let mut world = World::new(m);
    let mut swim = Swim::new(m, c.seed);
    // Independent streams: the same proposed churn times and slots are used
    // for each design, regardless of the number of protocol random draws.
    let mut churn_rng = Rng(c.seed ^ 0x3c4d_b84a_09ac_ba73 ^ m as u64);
    let mut protocol_rng = Rng(c.seed ^ 0x980d_d6ab_5924_531f ^ m as u64);
    let sample_interval = |rng: &mut Rng| -(1.0 - rng.unit()).ln() * c.session_s / m as f64;
    let mut next = sample_interval(&mut churn_rng);
    for now in 0..DURATION {
        // Restore a departed slot with a fresh session after at least 30s and
        // convergence of the prior departure (no overlapping incarnations).
        let returning: Vec<_> = world
            .offline
            .iter()
            .copied()
            .filter(|&n| world.rejoin_at[n] <= now && world.delta_of[n] == NONE)
            .collect();
        for slot in returning {
            let bootstrap = if design == Design::C {
                let start = pick(&mut protocol_rng, m);
                (0..m).map(|i| (start + i) % m).find(|&n| world.live[n])
            } else {
                tree.groups[tree.local[slot]]
                    .children
                    .iter()
                    .copied()
                    .find(|&n| world.live[n])
                    .or_else(|| world.live.iter().position(|&up| up))
            };
            let Some(bootstrap) = bootstrap else { continue };
            world.up(slot, now, bootstrap, now);
            world.round_trip(slot, bootstrap);
            if design == Design::C {
                let i = world.delta_of[slot];
                world.detect(i, now);
            }
        }
        if now == CRASH {
            let serving = if design == Design::C {
                None
            } else {
                tree.root()
            };
            let victim = serving
                .filter(|&n| world.live[n])
                .or_else(|| {
                    tree.groups
                        .last()
                        .unwrap()
                        .ranked
                        .iter()
                        .copied()
                        .find(|&n| world.live[n])
                })
                .unwrap();
            world.down(victim, now, true, expiry_at(now));
        }
        while next <= seconds(now) {
            let slot = pick(&mut churn_rng, m);
            next += sample_interval(&mut churn_rng);
            let reserve = if now < CRASH { 2 } else { 1 };
            if world.count > reserve && world.live[slot] && world.delta_of[slot] == NONE {
                world.down(slot, now, false, expiry_at(now));
            }
        }
        if design == Design::C {
            swim.tick(now, &mut world, &mut protocol_rng);
            tree.update(now, &mut world, &mut protocol_rng, design);
        } else {
            tree.update(now, &mut world, &mut protocol_rng, design);
            tree.raft_tick(now, &mut world);
        }
        signal_losses(&mut world, now, c, &ring, &positions, &tree, design);
        world.finish_changes(now);
        if world.changes.is_empty() {
            world.stats.accurate_ticks += 1;
            world.stats.inconsistent_run = 0;
        } else {
            world.stats.inconsistent_run += 1;
            world.stats.longest_inconsistent = world
                .stats
                .longest_inconsistent
                .max(world.stats.inconsistent_run);
        }
    }
    world.stats.leader_pending = tree
        .groups
        .iter()
        .filter(|g| g.children.len() > 1 && g.since.is_some())
        .count();
    world
}

fn percentile(values: &[usize], percent: usize) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    Some(seconds(sorted[(sorted.len() * percent).div_ceil(100) - 1]))
}

fn value(v: Option<f64>) -> String {
    v.map_or_else(|| "NA".into(), |n| format!("{n:.2}"))
}

pub(super) fn run(c: &Config) -> io::Result<()> {
    let output = c
        .churn_output
        .clone()
        .unwrap_or_else(|| c.output.with_file_name("results-churn.csv"));
    let mut csv = String::from(
        "design,m,k,g,seed,session_s,duration_s,crash_s,tick_ms,forced_slot,natural_leaves,joins,changes,converged,leader_failovers,leader_p50_s,leader_max_s,forced_leader_s,forced_detect_s,ring_p50_s,ring_max_s,forced_ring_s,disconnected_target_events,lost_or_misrouted_events,forced_disconnected_events,forced_lost_or_misrouted_events,mean_membership_mps,max_membership_mps,mean_membership_records_per_s,max_membership_records_per_s,leader_failovers_pending,ring_pending,ring_superseded,r_sig,offered_targeted_events,global_accurate_pct,longest_inconsistent_s\n",
    );
    println!("\n## Churn and forced crash (300 s, expected targeted-event losses)");
    println!(
        "| Design | M | Leaves/joins | Leader failovers | Leader p50/max (s) | Forced leader (s) | Forced member detect (s) | Ring p50/max (s) | Forced ring (s) | Converged/changes | Lost/misrouted | Disconnected targets | Forced lost | Forced disconnected | Membership mean/max msg/s | Record mean/max per s | Pending leader/ring | Global accurate % |"
    );
    println!(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for &m in &c.churn_m {
        let designs = std::iter::once((Design::A, 0))
            .chain(c.g.iter().flat_map(|&g| [(Design::B, g), (Design::C, g)]));
        for (design, g) in designs {
            let name = match design {
                Design::A => "A-uncapped".into(),
                Design::B => format!("B-prime-g{g}"),
                Design::C => format!("C-g{g}"),
            };
            let w = simulate(m, g, c, design);
            let s = &w.stats;
            let leader_p50 = value(percentile(&s.elections, 50));
            let leader_max = value(percentile(&s.elections, 100));
            let ring_p50 = value(percentile(&s.ring, 50));
            let ring_max = value(percentile(&s.ring, 100));
            let forced_leader = value(s.forced_leader.map(seconds));
            let forced_detection = value(s.forced_detection.map(seconds));
            let forced_ring = value(s.forced_ring.map(seconds));
            let mean = w.traffic.iter().sum::<u64>() as f64 / m as f64 / seconds(DURATION);
            let max = *w.traffic.iter().max().unwrap() as f64 / seconds(DURATION);
            let record_mean = w.records.iter().sum::<u64>() as f64 / m as f64 / seconds(DURATION);
            let record_max = *w.records.iter().max().unwrap() as f64 / seconds(DURATION);
            let accurate = 100.0 * s.accurate_ticks as f64 / DURATION as f64;
            use std::fmt::Write;
            writeln!(csv, "{name},{m},{},{g},{},{},300,100,50,{},{},{},{},{},{},{leader_p50},{leader_max},{forced_leader},{forced_detection},{ring_p50},{ring_max},{forced_ring},{:.3},{:.3},{:.3},{:.3},{mean:.6},{max:.6},{record_mean:.6},{record_max:.6},{},{},{},{},{:.3},{accurate:.4},{:.2}",
                c.k, c.seed, c.session_s, w.forced, s.leaves, s.joins, s.changes, s.ring.len(), s.elections.len(),
                s.disconnected, s.lost, s.forced_disconnected, s.forced_lost, s.leader_pending, w.changes.len(), s.superseded, c.r_sig, s.offered, seconds(s.longest_inconsistent)).unwrap();
            println!(
                "| {name} | {m} | {}/{} | {} | {leader_p50}/{leader_max} | {forced_leader} | {forced_detection} | {ring_p50}/{ring_max} | {forced_ring} | {}/{} | {:.1} | {:.1} | {:.1} | {:.1} | {mean:.2}/{max:.2} | {record_mean:.2}/{record_max:.2} | {}/{} | {accurate:.1} |",
                s.leaves,
                s.joins,
                s.elections.len(),
                s.ring.len(),
                s.changes,
                s.lost,
                s.disconnected,
                s.forced_lost,
                s.forced_disconnected,
                s.leader_pending,
                w.changes.len()
            );
        }
    }
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(&output, csv)?;
    eprintln!("Churn CSV: {}", output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swim_detection_bound_after_first_failed_probe() {
        for t in [0, 1, 19, 20, 1000] {
            let deadline = suspicion_deadline(t);
            assert_eq!(deadline - t, 3 * PERIOD + 2);
            assert!(deadline - t < 4 * PERIOD);
        }
        // Random probing has no deterministic bound before the first ping.
        let mut w = World::new(4);
        w.down(1, 0, true, NONE);
        let mut swim = Swim::new(4, 42);
        swim.confirmations[suspicion_deadline(0)].push((0, 1, 0));
        let mut rng = Rng(1);
        swim.tick(suspicion_deadline(0), &mut w, &mut rng);
        assert_eq!(w.stats.forced_detection, Some(3 * PERIOD + 2));
        assert!(!w.known_alive(0, 1));
    }

    #[test]
    fn departure_and_join_views_converge() {
        let mut w = World::new(3);
        w.down(1, 0, false, 0);
        assert!(w.known_alive(0, 1));
        w.detect(0, 1);
        w.inform(0, 0);
        assert!(!w.known_alive(0, 1));
        assert!(w.known_alive(2, 1));
        w.round_trip(0, 2);
        w.finish_changes(2);
        assert_eq!(w.stats.ring, [2]);
        w.up(1, REJOIN, 0, REJOIN);
        assert!(!w.known_alive(0, 1));
        w.detect(0, REJOIN);
        w.round_trip(1, 0);
        w.round_trip(0, 2);
        w.finish_changes(REJOIN + 1);
        assert_eq!(w.stats.ring, [2, 1]);
        assert!(w.known_alive(2, 1));
    }

    #[test]
    fn forced_crash_recovers_in_small_network() {
        let c = Config {
            session_s: 1e15,
            ..Config::default()
        };
        for design in [Design::A, Design::B, Design::C] {
            let w = simulate(12, 3, &c, design);
            assert_eq!(w.stats.changes, 1);
            assert_eq!(w.stats.ring.len(), 1);
            assert!(w.stats.forced_leader.is_some());
            assert!(w.stats.forced_ring.is_some());
            assert!(w.stats.forced_disconnected > 0.0);
            assert!(w.stats.forced_lost > 0.0);
        }
    }

    #[test]
    fn raft_two_voters_wait_for_expiry() {
        let c = Config {
            session_s: 1e15,
            ..Config::default()
        };
        let w = simulate(2, 2, &c, Design::A);
        let duration = w.stats.forced_leader.unwrap();
        assert!(duration >= expiry_at(CRASH) - CRASH);
        assert!(duration <= expiry_at(CRASH) - CRASH + 3 * TICKS_PER_S + 1);
        assert_eq!(w.stats.forced_ring, Some(expiry_at(CRASH) - CRASH));
    }

    #[test]
    fn swim_indirect_probes_and_confirmation() {
        let mut w = World::new(5);
        w.down(1, 0, true, NONE);
        let mut swim = Swim::new(5, 42);
        swim.phases.iter_mut().for_each(Vec::clear);
        swim.indirect[1].push((0, 1));
        let mut rng = Rng(1);
        swim.tick(1, &mut w, &mut rng);
        // Three request sends+receives, three forwards to dead target.
        assert_eq!(w.traffic.iter().sum::<u64>(), 9);
        for now in 2..suspicion_deadline(0) {
            swim.tick(now, &mut w, &mut rng);
            assert!(w.stats.forced_detection.is_none());
        }
        swim.tick(suspicion_deadline(0), &mut w, &mut rng);
        assert_eq!(w.stats.forced_detection, Some(suspicion_deadline(0)));
    }

    #[test]
    fn stale_sources_exclude_local_and_include_reconnected_clients() {
        let mut w = World::new(5);
        w.down(0, 0, false, NONE);
        w.inform(0, 1);
        // Four live relays, one informed. A stale source at the actual
        // destination (2) delivers locally. One migrated client set at
        // stale relay 3 also sends to the affected target.
        assert_eq!(stale_sources(&w, &[0], 2, &[(0, 3)], 20), 60);
    }

    #[test]
    fn deterministic_churn() {
        let c = Config {
            session_s: 120.0,
            ..Config::default()
        };
        let a = simulate(30, 4, &c, Design::C);
        let b = simulate(30, 4, &c, Design::C);
        assert_eq!(a.stats, b.stats);
        assert_eq!(a.traffic, b.traffic);
        assert_eq!(a.records, b.records);
        assert_eq!(
            a.stats.changes,
            a.stats.ring.len() + a.changes.len() + a.stats.superseded
        );
    }
}
