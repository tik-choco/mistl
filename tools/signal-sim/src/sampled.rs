use super::*;
use std::collections::BTreeSet;

pub(super) fn shard_count(members: usize, h: usize) -> usize {
    members.div_ceil(h)
}

pub(super) fn rank(seed: u64, member: usize) -> (u64, usize) {
    (hash(seed ^ 0x8db3_32a1_d0ba_a193 ^ member as u64), member)
}

pub(super) fn ranked_leader(seed: u64, members: impl IntoIterator<Item = usize>) -> Option<usize> {
    members.into_iter().max_by_key(|&node| rank(seed, node))
}

fn room_key(seed: u64, room: usize) -> u64 {
    hash(seed ^ 0xab12_cd34_ef56_7890 ^ room as u64)
}

fn shard_owners(ring: &Ring, key: u64, count: usize) -> Vec<usize> {
    let mut used = BTreeSet::new();
    (0..count)
        .map(|i| {
            // Shard zero preserves B's rendezvous. Resolve collisions clockwise
            // until each physical relay has been used once.
            if used.len() == ring.0.len() {
                used.clear();
            }
            let token = if i == 0 { key } else { hash(key ^ i as u64) };
            let mut pos = ring.0.partition_point(|&(t, _)| t < token) % ring.0.len();
            while !used.insert(pos) {
                pos = (pos + 1) % ring.0.len();
            }
            ring.0[pos].1
        })
        .collect()
}

fn member_shard(key: u64, member: usize, count: usize) -> usize {
    (hash(key ^ 0xcf98_8a5d_9b14_27ab ^ member as u64) % count as u64) as usize
}

pub(super) fn simulate(
    m: usize,
    c: &Config,
    ring: &Ring,
    rooms: &[Room],
    g: usize,
    swim: bool,
) -> Simulation {
    let mut sim = hierarchical(m, c, ring.nodes(), &[], g);
    if swim {
        for r in &mut sim.relays {
            r.tx[HB] = 0.0;
            r.rx[HB] = 0.0;
            r.tx[HI] = 0.0;
            r.rx[HI] = 0.0;
            r.level = 0;
            // Expected steady-state ping + ack: each relay originates one
            // probe/period and is the target of one probe/period on average.
            if m > 1 {
                r.tx[SWIM] = 2.0;
                r.rx[SWIM] = 2.0;
            }
        }
        let mut nodes = ring.nodes();
        let mut level = 1;
        while nodes.len() > 1 {
            nodes = nodes
                .chunks(g)
                .map(|chunk| {
                    let leader = ranked_leader(c.seed, chunk.iter().copied()).unwrap();
                    sim.relays[leader].level = level;
                    leader
                })
                .collect();
            level += 1;
        }
        if m == 1 {
            sim.relays[0].level = 1;
        }
    }

    let refresh = c.r_refresh.unwrap_or(c.r_ad);
    for (i, room) in rooms.iter().enumerate().filter(|(_, r)| r.size > 0) {
        let key = room_key(c.seed, i);
        let count = shard_count(room.size, c.shard_size);
        let owners = shard_owners(ring, key, count);
        sim.max_room_shards = sim.max_room_shards.max(count);
        let mut sizes = vec![0usize; count];
        let mut remote = vec![0usize; count];
        for &(source, members) in &room.members {
            for ordinal in 0..members {
                // The room-local ordinal on a home relay uniquely identifies a
                // member within this room (the workload stores aggregated counts).
                let shard = member_shard(key, source * c.k + ordinal, count);
                let dest = owners[shard];
                sizes[shard] += 1;
                remote[shard] += usize::from(source != dest);
                send(&mut sim.relays, source, dest, AD, c.r_ad);
            }
        }
        for (shard, &dest) in owners.iter().enumerate() {
            let n = sizes[shard];
            sim.max_shard_members = sim.max_shard_members.max(n);
            if n == 0 {
                continue;
            }
            let relay = &mut sim.relays[dest];
            relay.rendezvous = true;
            relay.sharded |= count > 1;
            // Like B's subscriptions, queries use direct client connections
            // to the rendezvous. Each returned candidate is one ad message.
            let queries = n as f64 * refresh;
            let delivered = queries * c.samples.min(n - 1) as f64;
            relay.rx[QUERY] += queries;
            relay.tx[CLIENT_AD] += delivered;
            sim.ad.expected += delivered;
            // Candidate's original publication path into the warm store.
            let remote_fraction = remote[shard] as f64 / n as f64;
            sim.ad.hops[1] += delivered * remote_fraction;
            sim.ad.hops[0] += delivered * (1.0 - remote_fraction);
        }
    }
    sim
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharding_math_and_distinct_owners() {
        assert_eq!(shard_count(0, 256), 0);
        assert_eq!(shard_count(1, 256), 1);
        assert_eq!(shard_count(256, 256), 1);
        assert_eq!(shard_count(257, 256), 2);
        assert_eq!(shard_count(513, 256), 3);
        let ring = Ring::new(5, 42);
        let key = room_key(42, 0);
        let owners = shard_owners(&ring, key, 12);
        assert_eq!(owners[0], ring.owner(key));
        assert_eq!(owners[..5].iter().collect::<BTreeSet<_>>().len(), 5);
        assert_eq!(owners, shard_owners(&ring, key, 12));
        assert!((0..100).all(|i| member_shard(key, i, 3) < 3));
    }

    #[test]
    fn rank_choice_is_order_independent_and_excludes_dead() {
        let all = [0, 1, 2, 3, 4];
        let best = ranked_leader(42, all).unwrap();
        assert_eq!(ranked_leader(42, all.into_iter().rev()), Some(best));
        assert_eq!(ranked_leader(42, []), None);
        let second = ranked_leader(42, all.into_iter().filter(|&n| n != best)).unwrap();
        assert!(rank(42, second) < rank(42, best));
    }

    #[test]
    fn sampled_delivery_and_swim_accounting() {
        let c = Config {
            k: 2,
            samples: 2,
            r_ad: 1.0,
            r_refresh: Some(0.5),
            ..Config::default()
        };
        let ring = Ring::new(3, c.seed);
        let rooms = [Room {
            size: 6,
            members: vec![(0, 2), (1, 2), (2, 2)],
            rendezvous: ring.owner(room_key(c.seed, 0)),
        }];
        let b = simulate(3, &c, &ring, &rooms, 2, false);
        let c_sim = simulate(3, &c, &ring, &rooms, 2, true);
        assert_eq!(b.ad.delivered(), 6.0);
        assert_eq!(b.relays.iter().map(|r| r.rx[QUERY]).sum::<f64>(), 3.0);
        assert_eq!(c_sim.relays.iter().map(|r| r.tx[SWIM]).sum::<f64>(), 6.0);
        assert!(
            c_sim
                .relays
                .iter()
                .all(|r| r.count(HB) == 0.0 && r.count(HI) == 0.0)
        );
        assert_eq!(b.ad.delivered(), c_sim.ad.delivered());
    }
}
