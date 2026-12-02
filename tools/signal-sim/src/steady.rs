use super::*;

#[derive(Clone, Default)]
pub(super) struct Relay {
    pub(super) tx: [f64; KINDS],
    pub(super) rx: [f64; KINDS],
    pub(super) level: usize,
    pub(super) rendezvous: bool,
    pub(super) sharded: bool,
}

impl Relay {
    pub(super) fn count(&self, kind: usize) -> f64 {
        self.tx[kind] + self.rx[kind]
    }
    pub(super) fn total(&self) -> f64 {
        self.tx.iter().sum::<f64>() + self.rx.iter().sum::<f64>()
    }
    fn role(&self) -> String {
        let role: String = match (self.level, self.rendezvous) {
            (0, false) => "relay".into(),
            (0, true) => "rendezvous".into(),
            (level, false) => format!("leader-L{level}"),
            (level, true) => format!("leader-L{level}+rendezvous"),
        };
        if self.sharded {
            format!("{role}+shard")
        } else {
            role
        }
    }
}

pub(super) fn send(relays: &mut [Relay], from: usize, to: usize, kind: usize, rate: f64) {
    if from != to {
        relays[from].tx[kind] += rate;
        relays[to].rx[kind] += rate;
    }
}

fn heartbeat(relays: &mut [Relay], leader: usize, follower: usize) {
    send(relays, leader, follower, HB, HEARTBEAT);
    send(relays, follower, leader, HB, HEARTBEAT);
}

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) expected: f64,
    pub(super) hops: [f64; 3], // delivery rates by logical relay-to-relay hop count
}

impl Delivery {
    pub(super) fn delivered(&self) -> f64 {
        self.hops.iter().sum()
    }
    pub(super) fn mean(&self) -> f64 {
        if self.delivered() > 0.0 {
            (self.hops[1] + 2.0 * self.hops[2]) / self.delivered()
        } else {
            0.0
        }
    }
    pub(super) fn max(&self) -> usize {
        self.hops.iter().rposition(|&v| v > 0.0).unwrap_or(0)
    }
    pub(super) fn fraction(&self) -> f64 {
        if self.expected > 0.0 {
            (self.delivered() / self.expected).min(1.0)
        } else {
            1.0
        }
    }
}

pub(super) struct Simulation {
    pub(super) relays: Vec<Relay>,
    pub(super) sig: Delivery,
    pub(super) ad: Delivery,
    pub(super) complete: bool,
    pub(super) max_room_shards: usize,
    pub(super) max_shard_members: usize,
}

impl Simulation {
    pub(super) fn new(m: usize, c: &Config) -> Self {
        let mut relays = vec![Relay::default(); m];
        for relay in &mut relays {
            if m * c.k > 1 {
                relay.rx[CLIENT_SIG] = c.k as f64 * c.r_sig;
            }
            relay.rx[CLIENT_AD] = c.k as f64 * c.r_ad;
        }
        Self {
            relays,
            sig: Delivery::default(),
            ad: Delivery::default(),
            complete: true,
            max_room_shards: 0,
            max_shard_members: 0,
        }
    }
}

pub(super) fn baseline(
    m: usize,
    c: &Config,
    nodes: &[usize],
    rooms: &[Room],
    capped: bool,
) -> Simulation {
    let mut sim = Simulation::new(m, c);
    let leader = nodes[0];
    let peers = if capped { (m - 1).min(CAP) } else { m - 1 };
    let mut covered = vec![false; m];
    sim.relays[leader].level = 1;
    // Balanced capped hello graph: each node tracks the next `peers` ring nodes.
    for relay in &mut sim.relays {
        relay.tx[HI] = peers as f64 * HELLO;
        relay.rx[HI] = peers as f64 * HELLO;
    }
    // Optimistic cap model: all producers can reach the one leader; only its
    // tracked followers receive re-broadcasts. Local delivery still works.
    for &node in &nodes[..=peers] {
        covered[node] = true;
        heartbeat(&mut sim.relays, leader, node);
        for (kind, rate) in [(SIG, c.r_sig), (AD, c.r_ad)] {
            send(&mut sim.relays, leader, node, kind, (m * c.k) as f64 * rate);
        }
    }
    for &node in nodes {
        for (kind, rate) in [(SIG, c.r_sig), (AD, c.r_ad)] {
            send(&mut sim.relays, node, leader, kind, c.k as f64 * rate);
        }
    }
    let n = m * c.k;
    let k = c.k as f64;
    if n > 1 {
        // Uniform target among all other clients, conditioned on K clients/home.
        let local = k * (k - 1.0) * c.r_sig / (n - 1) as f64;
        let remote = k * k * c.r_sig / (n - 1) as f64;
        sim.sig.expected = n as f64 * c.r_sig;
        for (node, &is_covered) in covered.iter().enumerate() {
            let (one, two) = if node == leader {
                (remote * (m - 1) as f64, 0.0)
            } else if is_covered {
                (remote, remote * (m - 2) as f64)
            } else {
                (0.0, 0.0)
            };
            sim.sig.hops[0] += local;
            sim.sig.hops[1] += one;
            sim.sig.hops[2] += two;
            sim.relays[node].tx[CLIENT_SIG] += local + one + two;
        }
    }
    for room in rooms {
        let size = room.size as f64;
        sim.ad.expected += size * size * c.r_ad;
        let leader_count = room
            .members
            .iter()
            .find(|&&(node, _)| node == leader)
            .map_or(0.0, |&(_, count)| count as f64);
        for &(node, count) in &room.members {
            let count = count as f64;
            let local = count * count * c.r_ad;
            let (one, two) = if node == leader {
                ((size - count) * count * c.r_ad, 0.0)
            } else if covered[node] {
                (
                    leader_count * count * c.r_ad,
                    (size - count - leader_count) * count * c.r_ad,
                )
            } else {
                (0.0, 0.0)
            };
            sim.ad.hops[0] += local;
            sim.ad.hops[1] += one;
            sim.ad.hops[2] += two;
            sim.relays[node].tx[CLIENT_AD] += local + one + two;
        }
    }
    sim.complete = peers == m - 1;
    sim
}

pub(super) fn hierarchical(
    m: usize,
    c: &Config,
    nodes: Vec<usize>,
    rooms: &[Room],
    g: usize,
) -> Simulation {
    let mut sim = Simulation::new(m, c);
    if m == 1 {
        sim.relays[0].level = 1;
    }
    for group in hierarchy(nodes, g) {
        let leader = group.members[0];
        sim.relays[leader].level = group.level;
        let hello_rate = (group.members.len() - 1) as f64 * HELLO;
        for &node in &group.members {
            sim.relays[node].tx[HI] += hello_rate;
            sim.relays[node].rx[HI] += hello_rate;
            heartbeat(&mut sim.relays, leader, node);
        }
    }
    // Direct ring routing, not traversal of the leader tree. Membership deltas
    // are zero in steady state. Known pubkeys map to their K-client home relay.
    let n = m * c.k;
    if n > 1 {
        let per_home = c.k as f64 * c.r_sig;
        let local = per_home * (c.k - 1) as f64 / (n - 1) as f64;
        let remote = per_home - local;
        sim.sig.expected = n as f64 * c.r_sig;
        sim.sig.hops[0] = local * m as f64;
        sim.sig.hops[1] = remote * m as f64;
        for relay in &mut sim.relays {
            relay.tx[SIG] = remote;
            relay.rx[SIG] = remote;
            relay.tx[CLIENT_SIG] = per_home;
        }
    }
    for room in rooms.iter().filter(|r| r.size > 0) {
        let dest = room.rendezvous;
        let size = room.size as f64;
        sim.relays[dest].rendezvous = true;
        // Room members subscribe directly at rendezvous; their client-bound
        // messages are counted there, not as extra relay-to-relay hops.
        for &(source, count) in &room.members {
            let rate = count as f64 * c.r_ad;
            send(&mut sim.relays, source, dest, AD, rate);
            sim.ad.hops[usize::from(source != dest)] += rate * size;
        }
        sim.ad.expected += size * size * c.r_ad;
        sim.relays[dest].tx[CLIENT_AD] += size * size * c.r_ad;
    }
    sim
}

pub(super) struct Metrics {
    pub(super) name: String,
    pub(super) m: usize,
    pub(super) g: usize,
    pub(super) rooms: usize,
    pub(super) depth: usize,
    pub(super) mean: f64,
    pub(super) p99: f64,
    pub(super) max: f64,
    pub(super) role: String,
    pub(super) max_id: usize,
    pub(super) swim: f64,
    pub(super) queries: f64,
    pub(super) leader_swim: f64,
    pub(super) max_room_shards: usize,
    pub(super) max_shard_members: usize,
    pub(super) total: f64,
    pub(super) peer_total: f64,
    pub(super) bytes: f64,
    pub(super) max_bytes: f64,
    pub(super) leader: f64,
    pub(super) leader_hb: f64,
    pub(super) leader_hb_tx: f64,
    pub(super) leader_hi: f64,
    pub(super) leader_fwd: f64,
    pub(super) leader_client: f64,
    pub(super) hops: f64,
    pub(super) max_hops: usize,
    pub(super) complete: bool,
    pub(super) sig_fraction: f64,
    pub(super) ad_fraction: f64,
}

pub(super) fn summarize(
    name: String,
    g: usize,
    rooms: usize,
    sim: &Simulation,
    c: &Config,
) -> Metrics {
    let m = sim.relays.len();
    let mut ordered: Vec<_> = sim.relays.iter().collect();
    ordered.sort_by(|a, b| a.total().total_cmp(&b.total()));
    let max = ordered[m - 1];
    let leader = ordered.iter().rev().find(|r| r.level > 0).unwrap();
    let mut wire = [0.0; KINDS];
    for r in &sim.relays {
        for (i, v) in wire.iter_mut().enumerate() {
            *v += r.tx[i]
                + if matches!(i, CLIENT_SIG | CLIENT_AD | QUERY) {
                    r.rx[i]
                } else {
                    0.0
                };
        }
    }
    let sizes = [
        c.sizes[HB],
        c.sizes[HI],
        c.sizes[SIG],
        c.sizes[AD],
        c.sizes[SIG],
        c.sizes[AD],
        c.sizes[HI], // SWIM packet
        c.sizes[HI], // discovery query
    ];
    let delivered = sim.sig.delivered() + sim.ad.delivered();
    Metrics {
        name,
        m,
        g,
        rooms,
        depth: if g > 0 && m == 1 {
            0
        } else {
            sim.relays.iter().map(|r| r.level).max().unwrap()
        },
        mean: sim.relays.iter().map(Relay::total).sum::<f64>() / m as f64,
        p99: ordered[(99 * m).div_ceil(100) - 1].total(),
        max: max.total(),
        role: max.role(),
        max_id: sim
            .relays
            .iter()
            .position(|r| std::ptr::eq(r, max))
            .unwrap(),
        swim: wire[SWIM],
        queries: wire[QUERY],
        leader_swim: leader.count(SWIM),
        max_room_shards: sim.max_room_shards,
        max_shard_members: sim.max_shard_members,
        total: wire.iter().sum(),
        peer_total: wire[..4].iter().sum::<f64>() + wire[SWIM],
        bytes: wire.iter().zip(sizes).map(|(v, s)| v * s as f64).sum(),
        max_bytes: sim
            .relays
            .iter()
            .map(|r| {
                sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &s)| r.count(i) * s as f64)
                    .sum::<f64>()
            })
            .fold(0.0, f64::max),
        leader: leader.total(),
        leader_hb: leader.count(HB),
        leader_hb_tx: leader.tx[HB],
        leader_hi: leader.count(HI),
        leader_fwd: leader.count(SIG) + leader.count(AD),
        leader_client: leader.count(CLIENT_SIG) + leader.count(CLIENT_AD) + leader.count(QUERY),
        hops: if delivered > 0.0 {
            (sim.sig.mean() * sim.sig.delivered() + sim.ad.mean() * sim.ad.delivered()) / delivered
        } else {
            0.0
        },
        max_hops: sim.sig.max().max(sim.ad.max()),
        complete: sim.complete,
        sig_fraction: sim.sig.fraction(),
        ad_fraction: sim.ad.fraction(),
    }
}

const CSV_HEADER: &str = "design,m,k,g,rooms,zipf,seed,r_sig,r_ad,heartbeat_bytes,hello_bytes,sig_bytes,ad_bytes,depth,mean_relay_mps,p99_relay_mps,max_relay_mps,max_role,total_mps,peer_total_mps,total_bytes_per_s,max_relay_bytes_per_s,max_leader_mps,leader_heartbeat_mps,leader_heartbeat_tx_mps,leader_hello_mps,leader_forwarding_mps,leader_client_mps,mean_delivery_hops,max_delivery_hops,complete,signal_delivery_fraction,ad_delivery_fraction,max_relay_id,swim_mps,leader_swim_mps,query_mps,samples,shard_size,r_refresh,max_room_shards,max_shard_members";

fn csv_line(r: &Metrics, c: &Config) -> String {
    format!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.6},{:.6},{:.6},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{},{},{:.9},{:.9},{},{:.6},{:.6},{:.6},{},{},{:.9},{},{}",
        r.name,
        r.m,
        c.k,
        r.g,
        r.rooms,
        c.zipf,
        c.seed,
        c.r_sig,
        c.r_ad,
        c.sizes[0],
        c.sizes[1],
        c.sizes[2],
        c.sizes[3],
        r.depth,
        r.mean,
        r.p99,
        r.max,
        r.role,
        r.total,
        r.peer_total,
        r.bytes,
        r.max_bytes,
        r.leader,
        r.leader_hb,
        r.leader_hb_tx,
        r.leader_hi,
        r.leader_fwd,
        r.leader_client,
        r.hops,
        r.max_hops,
        r.complete,
        r.sig_fraction,
        r.ad_fraction,
        r.max_id,
        r.swim,
        r.leader_swim,
        r.queries,
        c.samples,
        c.shard_size,
        c.r_refresh.unwrap_or(c.r_ad),
        r.max_room_shards,
        r.max_shard_members
    )
}

pub(super) fn run(c: &Config) -> io::Result<()> {
    let mut csv = String::from(CSV_HEADER);
    csv.push('\n');
    println!(
        "| Design | M | Depth | Mean/relay | p99/relay | Max/relay | Max relay | Max role | Total msg/s | Peer msg/s | Total MB/s | Max leader | HB | Hello | SWIM (total/leader) | Queries/s | Forward | Client | Mean hops | Max hops | Complete | Sig % | Ad % |"
    );
    println!(
        "|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|"
    );
    for &m in &c.m {
        let ring = Ring::new(m, c.seed);
        let nodes = ring.nodes();
        let rooms = workload(m, c, &ring);
        let mut results: Vec<_> = [true, false]
            .into_iter()
            .map(|cap| {
                let name = if cap { "A-cap" } else { "A-uncapped" };
                summarize(
                    name.into(),
                    0,
                    rooms.len(),
                    &baseline(m, c, &nodes, &rooms, cap),
                    c,
                )
            })
            .collect();
        for &g in &c.g {
            results.push(summarize(
                format!("B-g{g}"),
                g,
                rooms.len(),
                &hierarchical(m, c, nodes.clone(), &rooms, g),
                c,
            ));
            for swim in [false, true] {
                let name = if swim { "C" } else { "B-prime" };
                results.push(summarize(
                    format!("{name}-g{g}"),
                    g,
                    rooms.len(),
                    &sampled::simulate(m, c, &ring, &rooms, g, swim),
                    c,
                ));
            }
        }
        for r in results {
            csv.push_str(&csv_line(&r, c));
            csv.push('\n');
            println!(
                "| {} | {} | {} | {:.1} | {:.1} | {:.1} | {} | {} | {:.1} | {:.1} | {:.3} | {:.1} | {:.1} | {:.1} | {:.1}/{:.1} | {:.1} | {:.1} | {:.1} | {:.3} | {} | {} | {:.2} | {:.2} |",
                r.name,
                r.m,
                r.depth,
                r.mean,
                r.p99,
                r.max,
                r.max_id,
                r.role,
                r.total,
                r.peer_total,
                r.bytes / 1e6,
                r.leader,
                r.leader_hb,
                r.leader_hi,
                r.swim,
                r.leader_swim,
                r.queries,
                r.leader_fwd,
                r.leader_client,
                r.hops,
                r.max_hops,
                if r.complete { "yes" } else { "no" },
                r.sig_fraction * 100.0,
                r.ad_fraction * 100.0
            );
        }
    }
    if let Some(parent) = c.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(&c.output, csv)?;
    eprintln!("CSV: {}", c.output.display());
    Ok(())
}
