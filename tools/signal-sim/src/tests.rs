use super::*;

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-8 * expected.abs().max(1.0),
        "{actual} != {expected}"
    );
}

#[test]
fn ring_clockwise_lookup_and_wrap() {
    let ring = Ring(vec![(10, 2), (20, 0), (30, 1)]);
    assert_eq!(ring.owner(0), 2);
    assert_eq!(ring.owner(10), 2);
    assert_eq!(ring.owner(11), 0);
    assert_eq!(ring.owner(30), 1);
    assert_eq!(ring.owner(31), 2);
    assert_eq!(ring.nodes(), [2, 0, 1]);
    assert_eq!(Ring::new(100, 42).0, Ring::new(100, 42).0);
    assert_ne!(Ring::new(100, 42).0, Ring::new(100, 43).0);
}

#[test]
fn hierarchy_partitions_and_has_expected_depth() {
    for g in [2, 8, 16] {
        for m in [1, 2, 8, 9, 16, 65, 100, 10000] {
            let nodes = Ring::new(m, 42).nodes();
            let groups = hierarchy(nodes.clone(), g);
            let mut current = nodes;
            let mut depth = 0;
            while current.len() > 1 {
                depth += 1;
                let level: Vec<_> = groups.iter().filter(|x| x.level == depth).collect();
                assert_eq!(level.len(), current.len().div_ceil(g));
                assert!(
                    level
                        .iter()
                        .all(|x| !x.members.is_empty() && x.members.len() <= g)
                );
                assert_eq!(
                    level
                        .iter()
                        .flat_map(|x| x.members.iter().copied())
                        .collect::<Vec<_>>(),
                    current
                );
                current = level.iter().map(|x| x.members[0]).collect();
            }
            assert_eq!(groups.last().map_or(0, |x| x.level), depth);
            assert_eq!(
                groups.iter().map(|x| x.members.len() - 1).sum::<usize>(),
                m - 1
            );
            assert_eq!(
                depth,
                if m == 1 {
                    0
                } else {
                    (m as f64).log(g as f64).ceil() as usize
                }
            );
        }
    }
}

#[test]
fn baseline_heartbeat_hello_and_forwarding_analytical() {
    let c = Config::default();
    let m = 100;
    let nodes = Ring::new(m, c.seed).nodes();
    let sim = baseline(m, &c, &nodes, &[], false);
    let leader = &sim.relays[nodes[0]];
    close(leader.tx[HB], (m - 1) as f64 / 0.5);
    close(leader.rx[HB], (m - 1) as f64 / 0.5);
    close(leader.tx[HI], (m - 1) as f64 / 5.0);
    close(leader.tx[SIG], ((m - 1) * m * c.k) as f64 * c.r_sig);
    close(leader.rx[SIG], ((m - 1) * c.k) as f64 * c.r_sig);
    close(sim.sig.fraction(), 1.0);
    assert!(sim.complete);
    let r = summarize("A".into(), 0, 0, &sim, &c);
    let client = sim
        .relays
        .iter()
        .map(|x| x.count(CLIENT_SIG) + x.count(CLIENT_AD))
        .sum::<f64>();
    close(r.total, r.peer_total + client);
    close(r.mean * m as f64, 2.0 * r.peer_total + client);
    close(
        r.leader,
        r.leader_hb + r.leader_hi + r.leader_fwd + r.leader_client,
    );
}

#[test]
fn cap_boundary_and_delivery() {
    let c = Config::default();
    for m in [65, 66, 100] {
        let nodes = Ring::new(m, c.seed).nodes();
        let room = Room {
            size: m * c.k,
            members: (0..m).map(|i| (i, c.k)).collect(),
            rendezvous: 0,
        };
        let sim = baseline(m, &c, &nodes, &[room], true);
        close(sim.relays[nodes[0]].tx[HB], 64.0 / 0.5);
        assert_eq!(sim.complete, m <= 65);
        let local_fraction = (c.k - 1) as f64 / (m * c.k - 1) as f64;
        close(
            sim.sig.fraction(),
            65.0 / m as f64 + (1.0 - 65.0 / m as f64) * local_fraction,
        );
        close(
            sim.ad.fraction(),
            65.0 / m as f64 + (1.0 - 65.0 / m as f64) / m as f64,
        );
    }
}

#[test]
fn direct_routing_and_rendezvous_delivery() {
    let c = Config {
        k: 1,
        r_sig: 1.0,
        r_ad: 1.0,
        ..Config::default()
    };
    let rooms = [Room {
        size: 3,
        members: vec![(0, 1), (1, 1), (2, 1)],
        rendezvous: 2,
    }];
    let b = hierarchical(3, &c, vec![0, 1, 2], &rooms, 2);
    close(b.sig.delivered(), 3.0);
    close(b.sig.mean(), 1.0);
    close(b.ad.delivered(), 9.0);
    close(b.ad.mean(), 2.0 / 3.0);
    close(b.relays[2].tx[CLIENT_AD], 9.0);
    close(b.relays.iter().map(|x| x.tx[AD]).sum(), 2.0);
    close(b.relays.iter().map(|x| x.tx[HB]).sum(), 8.0);
    assert!(b.complete);
    let a = baseline(3, &c, &[0, 1, 2], &rooms, false);
    close(a.ad.delivered(), 9.0);
    close(a.sig.mean(), 4.0 / 3.0);
    close(a.ad.mean(), 8.0 / 9.0);
    assert_eq!(a.sig.max(), 2);
}

#[test]
fn seeded_workload_is_repeatable_and_accounts_for_all_clients() {
    let c = Config::default();
    let ring = Ring::new(100, c.seed);
    let a = workload(100, &c, &ring);
    let b = workload(100, &c, &ring);
    assert_eq!(a.len(), 200);
    assert_eq!(a.iter().map(|r| r.size).sum::<usize>(), 2000);
    for (a, b) in a.iter().zip(&b) {
        assert_eq!(a.members, b.members);
        assert_eq!(a.rendezvous, b.rendezvous);
        assert_eq!(a.size, a.members.iter().map(|&(_, count)| count).sum());
    }
    assert!(a[0].size > a[1].size);
}
