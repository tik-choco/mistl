use super::*;

#[test]
fn ring_predecessors_wrap_and_include_self_even_without_an_ad() {
    // IDs stand for sorted (rank, pubkey) tuples. Subject 0 wraps around.
    let table = [100, 100, 100, 100, 0];
    assert_eq!(
        predecessors(&table, 4, 0, 10).take(2).collect::<Vec<_>>(),
        [4, 3]
    );
    assert!(should_request(&table, 4, 0, 10));
    assert!(should_request(&table, 3, 0, 10));
    assert!(!should_request(&[100; 5], 2, 0, 10));
    assert!(!should_request(&table, 0, 0, 10));
    // Without wraparound.
    assert_eq!(
        predecessors(&table, 1, 3, 10).take(2).collect::<Vec<_>>(),
        [2, 1]
    );
}

#[test]
fn partial_and_expired_tables_can_pick_more_than_two_global_responders() {
    let mut responders = Vec::new();
    for local in 0..5 {
        let full = [100; 6];
        assert_eq!(should_request(&full, local, 5, 10), local >= 3);
        // Each receiver knows the publisher and one other identity. Expiry
        // equality counts as expired, and unknown keys are not on its ring.
        let mut partial = [0; 6];
        partial[5] = 100;
        partial[1] = 10;
        partial[2] = 20;
        if should_request(&partial, local, 5, 10) {
            responders.push(local);
        }
    }
    assert_eq!(responders, [0, 1, 2, 3, 4]);
    let table = [0, 11, 10, 0, 20];
    assert_eq!(predecessors(&table, 4, 4, 10).collect::<Vec<_>>(), [1]);
}

#[test]
fn uniform_samples_are_bounded_distinct_and_repeatable() {
    let pool: Vec<_> = (0..100).collect();
    let a = uniform_sample(&mut Rng(42), &pool, &[0], 8);
    assert_eq!(a, uniform_sample(&mut Rng(42), &pool, &[0], 8));
    assert_eq!(a.len(), 8);
    assert_eq!(a.iter().copied().collect::<HashSet<_>>().len(), 8);
    assert!(!a.contains(&0));
    assert_ne!(a, uniform_sample(&mut Rng(43), &pool, &[0], 8));
    let mut small = uniform_sample(&mut Rng(42), &[0, 1, 2, 3], &[0, 3, 99], 8);
    small.sort_unstable();
    assert_eq!(small, [1, 2]);
    assert!(uniform_sample(&mut Rng(42), &[], &[], 8).is_empty());
    assert!(uniform_sample(&mut Rng(42), &pool, &[0], 0).is_empty());
}

#[test]
fn sticky_keeps_three_quarters_and_replaces_departed_recipients() {
    let live: Vec<_> = (0..50).collect();
    let previous: Vec<_> = (1..=16).collect();
    for k in [4, 8, 16] {
        let previous = &previous[..k];
        let sample = sticky_sample(&mut Rng(42), &live, 0, previous, |_| true, k);
        assert_eq!(sample.len(), k);
        assert_eq!(
            sample.iter().filter(|p| previous.contains(p)).count(),
            k * 3 / 4
        );
        assert_eq!(sample.iter().copied().collect::<HashSet<_>>().len(), k);
        assert!(!sample.contains(&0));
    }
    let live = [0, 16, 17, 18, 19, 20, 21, 22, 23];
    let sample = sticky_sample(&mut Rng(42), &live, 0, &previous, |p| live.contains(&p), 8);
    assert_eq!(sample.len(), 8);
    assert!(sample.iter().all(|&p| p != 0 && live.contains(&p)));
    assert_eq!(sample.iter().copied().collect::<HashSet<_>>().len(), 8);
    let tiny = sticky_sample(&mut Rng(42), &[0, 1, 2], 0, &[1, 2], |_| true, 8);
    assert_eq!(tiny.len(), 2);
    assert!(tiny.contains(&1) && tiny.contains(&2));
}

#[test]
fn newcomer_cache_replaces_publications_evicts_and_respects_original_ttl() {
    let mut cache = Cache::default();
    let ads = [(0, 0), (1, 100), (0, 200), (2, 300), (3, 400)].map(|(author, at)| Ad {
        author,
        at,
        responders: 0,
    });
    for id in 0..4 {
        cache.insert(&ads, id, 3);
    }
    assert_eq!(cache.0, [1, 2, 3]); // only latest ad from publisher 0
    cache.insert(&ads, 4, 3);
    assert_eq!(cache.0, [2, 3, 4]); // oldest distinct author evicted
    let mut rng = Rng(42);
    let sample = cache.sample(&ads, TTL + 250, &mut rng, 8);
    assert_eq!(sample.len(), 2);
    assert!(sample.contains(&3) && sample.contains(&4));
    assert!(cache.sample(&ads, TTL + 400, &mut rng, 8).is_empty());
}

fn tiny_workload() -> Workload {
    Workload {
        sessions: (0..4)
            .map(|ordinal| Session {
                ordinal,
                join: ordinal as Time * SECOND,
                leave: 100 * SECOND,
            })
            .collect(),
        start: 0,
        end: 10 * SECOND,
        horizon: 10 * SECOND,
        scenario: Scenario::Steady,
    }
}

#[test]
fn full_and_sampled_push_and_newcomer_replay_accounting() {
    let workload = tiny_workload();
    let settings = Settings::default();
    for design in [
        Design::Full,
        Design::Uniform(2),
        Design::Sticky(2),
        Design::Newcomer(2),
    ] {
        let data = Sim::new(&workload, design, &settings).run();
        assert_eq!(data.totals.ad_publications, 4);
        let expected = match design {
            Design::Full => 10,        // 1 + 2 + 3 + 4 incl. self
            Design::Newcomer(_) => 10, // 0 + 1 + 2 + 2 live, plus same replay
            _ => 5,
        };
        assert_eq!(data.totals.ad_deliveries, expected);
        assert_eq!(data.received.iter().sum::<u64>(), expected);
        assert_eq!(
            data.totals.replay_deliveries,
            if design == Design::Newcomer(2) { 5 } else { 0 }
        );
        assert_eq!(data.totals.targeted_deliveries, 0);
        assert!(data.totals.broadcast_deliveries >= data.totals.requests());
        assert_eq!(
            data.load_bins.iter().sum::<u64>(),
            data.totals.total_deliveries()
        );
        assert_eq!(data.graph.last().unwrap().components, 1);
    }
}

#[test]
fn overlay_can_fill_links_but_cannot_merge_disjoint_components() {
    let workload = tiny_workload();
    let settings = Settings::default();
    let mut sim = Sim::new(&workload, Design::Uniform(2), &settings);
    sim.events.clear();
    for id in 0..4 {
        sim.join(id);
    }
    sim.connect(0, 1, true);
    sim.connect(2, 3, true);
    for round in 1..=6 {
        sim.now = round * OVERLAY_PERIOD;
        sim.overlay();
    }
    assert_eq!(
        Components::from_graph(&sim.edges, &sim.live).groups.len(),
        2
    );
    sim.connect(1, 2, true); // only discovery may bridge the two components
    for round in 7..=9 {
        sim.now = round * OVERLAY_PERIOD;
        sim.overlay();
        assert_eq!(sim.edges.iter().map(Vec::len).sum::<usize>(), 6);
    }
    for round in 10..=12 {
        sim.now = round * OVERLAY_PERIOD;
        sim.overlay();
    }
    assert_eq!(
        Components::from_graph(&sim.edges, &sim.live).groups.len(),
        1
    );
    assert!(sim.edges.iter().all(|e| e.len() == 3));
    sim.leave(1);
    assert!(sim.edges[1].is_empty());
    assert!(sim.edges.iter().all(|e| !e.contains(&1)));
}

#[test]
fn repeatable_workload_and_protocol_results() {
    let settings = Settings::default();
    let workload = Workload::new(50, Scenario::Churn, &settings);
    let second = Workload::new(50, Scenario::Churn, &settings);
    assert_eq!(workload.sessions, second.sessions);
    let a = Sim::new(&workload, Design::Sticky(4), &settings).run();
    let b = Sim::new(&workload, Design::Sticky(4), &settings).run();
    assert_eq!(a.totals, b.totals);
    assert_eq!(a.received, b.received);
    assert_eq!(a.first, b.first);
    assert_eq!(a.second, b.second);
    assert_eq!(a.graph, b.graph);
    assert_eq!(a.load_bins, b.load_bins);
    assert_eq!(a.dead, b.dead);
    assert!(
        a.graph
            .iter()
            .filter(|p| p.at >= COLD_JOIN_WINDOW)
            .all(|p| p.members == 50)
    );
}

#[test]
fn bootstrap_uses_refresh_priority_and_only_six_unrequested_candidates() {
    let workload = Workload {
        sessions: (0..10)
            .map(|ordinal| Session {
                ordinal,
                join: 0,
                leave: 100 * SECOND,
            })
            .collect(),
        start: 0,
        end: 10 * SECOND,
        horizon: 10 * SECOND,
        scenario: Scenario::Steady,
    };
    let settings = Settings::default();
    let mut sim = Sim::new(&workload, Design::Full, &settings);
    sim.events.clear();
    sim.join(0);
    let node = sim.nodes[0].as_mut().unwrap();
    node.expires.fill(TTL);
    node.requested.insert(1); // already probed on the ordinary ring
    node.expires[2] = 100; // expired at the first poll
    node.bootstrap.ad(8, 40 * SECOND, SECOND, 0);
    node.bootstrap.ad(9, 90 * SECOND, 90 * SECOND, 0);
    sim.now = SECOND;
    sim.bootstrap(0);
    let targets = |sim: &Sim<'_>| {
        sim.nodes[0]
            .as_ref()
            .unwrap()
            .outbox
            .iter()
            .map(|p| p.target)
            .collect::<Vec<_>>()
    };
    assert_eq!(targets(&sim), [8, 9, 3, 4]);
    sim.now += SECOND;
    sim.bootstrap(0);
    assert_eq!(targets(&sim), [8, 9, 3, 4, 5, 6]);
    sim.now += SECOND;
    sim.bootstrap(0);
    assert_eq!(targets(&sim).len(), 6);
    assert!(!sim.nodes[0].as_ref().unwrap().bootstrap.open());
}

#[test]
fn retry_and_probe_priorities_and_pacing_are_bounded() {
    let mut node = Node::new(50);
    for i in 0..OUTBOX_CAPACITY {
        assert_eq!(
            node.enqueue(Pending {
                target: i,
                kind: RequestKind::Ordinary(i),
                queued_at: 0,
                delay: 500
            }),
            None
        );
    }
    assert_eq!(node.send_deadline(), Some(500));
    assert_eq!(
        node.enqueue(Pending {
            target: 40,
            kind: RequestKind::Reply,
            queued_at: 100,
            delay: 0
        }),
        Some(0)
    );
    assert!(!node.outbox.iter().any(|p| p.target == 0));
    assert_eq!(node.outbox.len(), OUTBOX_CAPACITY);
    assert_eq!(node.outbox[node.next_index().unwrap()].target, 40);
    assert_eq!(node.send_deadline(), Some(100));
    node.last_send = Some(100);
    assert_eq!(node.send_deadline(), Some(200));
}

#[test]
fn sustained_signed_mailbox_activity_prioritizes_provider_before_readvertisement() {
    let mut bootstrap = Bootstrap::default();
    let expires = [u32::MAX; 12];
    for peer in 1..=10 {
        let at = (1000 + peer as Time) * SECOND;
        bootstrap.ad(peer, at, at, 0);
    }
    bootstrap.ad(11, 400 * SECOND, 400 * SECOND, 0);
    assert!(bootstrap.activity(11, 900 * SECOND));
    assert!(bootstrap.activity(1, 1002 * SECOND));
    assert!(!bootstrap.activity(12, 2000 * SECOND));
    assert_eq!(bootstrap.evidence(12), Evidence::default());
    assert_eq!(
        bootstrap.evidence(1),
        Evidence {
            refreshed: false,
            latest: 1002 * SECOND
        }
    );
    assert_eq!(
        bootstrap.poll(BOOTSTRAP_DELAY, 0, &expires, &HashSet::new(), 0),
        [11, 10, 9, 8]
    );
}

#[test]
fn bootstrap_requests_live_alternate_excluded_by_dead_predecessors() {
    // Native test: eight departed predecessors have fresher, unexpired ads
    // than the one live provider. The newcomer has not decrypted its traffic.
    let workload = Workload {
        sessions: (0..10)
            .map(|ordinal| Session {
                ordinal,
                join: if ordinal == 9 { 60 * SECOND } else { 0 },
                leave: if (1..9).contains(&ordinal) {
                    99 * SECOND
                } else {
                    500 * SECOND
                },
            })
            .collect(),
        start: 0,
        end: 200 * SECOND,
        horizon: 500 * SECOND,
        scenario: Scenario::Steady,
    };
    let settings = Settings::default();
    for routing in [Routing::Broadcast, Routing::Directed] {
        let mut sim = Sim::with_routing(&workload, Design::Full, routing, &settings);
        sim.events.clear();
        sim.now = 100 * SECOND;
        sim.join(0);
        sim.join(9);
        let newcomer = sim.nodes[0].as_mut().unwrap();
        for dead in 1..9 {
            newcomer.expires[dead] = 99 * SECOND + TTL;
            newcomer.bootstrap.ad(
                dead,
                signed(99 * SECOND),
                signed(99 * SECOND),
                sim.now - SECOND,
            );
            sim.bootstrap_watchers[dead].insert(0);
        }
        sim.result.ads.push(Ad {
            author: 9,
            at: 60 * SECOND,
            responders: 0,
        });
        sim.receive_ad(0, 0, false);
        let newcomer = sim.nodes[0].as_ref().unwrap();
        assert!(!should_request(&newcomer.expires, 0, 9, sim.now));
        assert!(newcomer.outbox.is_empty());
        let before = newcomer.expires[9];
        // Provider's broadcast for another key is observed, but a directed
        // publication for the same key is not. No payload or TTL is changed.
        sim.observe_mailbox(9, 1);
        let newcomer = sim.nodes[0].as_ref().unwrap();
        assert_eq!(newcomer.expires[9], before);
        assert_eq!(
            newcomer.bootstrap.evidence(9).refreshed,
            routing == Routing::Broadcast
        );
        assert!(!newcomer.exchanges.peers.contains_key(&9));
        sim.bootstrap(0);
        let targets: Vec<_> = sim.nodes[0]
            .as_ref()
            .unwrap()
            .outbox
            .iter()
            .map(|p| p.target)
            .collect();
        if routing == Routing::Broadcast {
            assert_eq!(targets, [9, 1, 2, 3]);
        } else {
            assert_eq!(targets, [1, 2, 3, 4]);
        }
        let data = sim.run();
        if routing == Routing::Broadcast {
            assert!(
                data.first[0].is_some(),
                "live provider completes the exchange"
            );
        } else {
            assert!(
                data.first[0].is_none(),
                "dead candidates exhaust the bounded rounds"
            );
        }
    }
}

#[test]
fn mailbox_updates_only_admitted_bootstrap_and_existing_exchange_observers() {
    let mut workload = tiny_workload();
    workload.end = 100 * SECOND;
    workload.horizon = 100 * SECOND;
    let settings = Settings::default();
    for routing in [Routing::Broadcast, Routing::Directed] {
        let mut sim = Sim::with_routing(&workload, Design::Newcomer(4), routing, &settings);
        sim.events.clear();
        for id in 0..4 {
            sim.join(id);
        }
        sim.now = 5 * SECOND;
        sim.result.ads.push(Ad {
            author: 1,
            at: sim.now,
            responders: 0,
        });
        sim.receive_ad(0, 0, false);
        assert!(
            sim.nodes[0]
                .as_ref()
                .unwrap()
                .exchanges
                .peers
                .contains_key(&1)
        );
        let expiry = sim.nodes[0].as_ref().unwrap().expires[1];
        sim.now = 40 * SECOND;
        sim.reserve_request(1, 2, RequestKind::Probe, 0);
        sim.send(1);
        let observer = sim.nodes[0].as_ref().unwrap();
        let timestamp = signed(if routing == Routing::Broadcast {
            40 * SECOND
        } else {
            5 * SECOND
        });
        assert_eq!(observer.bootstrap.evidence(1).latest, timestamp);
        assert_eq!(
            observer.exchanges.peers[&1].observation.evidence.latest,
            timestamp
        );
        assert_eq!(observer.expires[1], expiry);
        assert_eq!(sim.nodes[3].as_ref().unwrap().expires[1], 0);
        assert!(
            !sim.nodes[3]
                .as_ref()
                .unwrap()
                .bootstrap
                .observations
                .contains_key(&1)
        );
        assert!(
            !sim.nodes[3]
                .as_ref()
                .unwrap()
                .exchanges
                .peers
                .contains_key(&1)
        );
        let recipient = sim.nodes[2].as_ref().unwrap();
        assert_eq!(
            recipient.exchanges.peers[&1].observation.evidence.latest,
            signed(sim.now)
        );
        assert!(recipient.expires[1] > sim.now);
    }
}

#[test]
fn exchange_retry_budget_prioritizes_latest_activity_and_protects_pending_peers() {
    let mut exchanges = Exchanges::default();
    for peer in 0..13 {
        assert!(exchanges.reserve(peer, 0));
        exchanges.ad(peer, signed(0), signed(0));
    }
    // Old refresh evidence must not outrank fresh signed activity for retries.
    exchanges.ad(0, signed(40 * SECOND), signed(0));
    exchanges.activity(12, signed(89 * SECOND));
    assert!(!exchanges.activity(99, signed(90 * SECOND)));
    // The high-priority live exchange is still queued; retain a retry slot.
    exchanges.queue(12, Evidence::default());
    let due = exchanges.poll(90 * SECOND, &Bootstrap::default(), |p| p as u64);
    assert_eq!(due.len(), 11);
    assert_eq!(due[0], 0);
    assert!(!due.contains(&12));
    exchanges.sent(12, 90 * SECOND);
    let due = exchanges.poll(92 * SECOND, &Bootstrap::default(), |p| p as u64);
    assert_eq!(due, [12]);
    assert!(
        exchanges
            .poll(100 * SECOND, &Bootstrap::default(), |p| p as u64)
            .is_empty()
    );
}

#[test]
fn departed_key_keeps_ad_until_expiry_and_uses_real_retry_deadlines() {
    let mut workload = tiny_workload();
    workload.end = 20 * SECOND;
    workload.horizon = 20 * SECOND;
    let settings = Settings::default();
    for routing in [Routing::Broadcast, Routing::Directed] {
        let mut sim = Sim::with_routing(&workload, Design::Full, routing, &settings);
        sim.events.clear();
        sim.join(0);
        sim.join(1);
        sim.nodes[0].as_mut().unwrap().expires[1] = TTL;
        sim.leave(1);
        assert_eq!(sim.nodes[0].as_ref().unwrap().expires[1], TTL);
        sim.reserve_request(0, 1, RequestKind::Probe, 0);
        let data = sim.run();
        assert_eq!(data.dead[0].attempts, 4);
        assert_eq!(data.dead[0].probes, 1);
        assert_eq!(data.dead[0].retries, 3);
        assert_eq!(data.dead[0].timeouts, 4);
        assert_eq!(data.dead[0].timeout_ms, 16_500);
        assert_eq!(data.totals.dead_requests, 4);
        assert_eq!(
            data.totals.total_deliveries(),
            if routing == Routing::Broadcast { 4 } else { 0 }
        );
        assert!(data.first[0].is_none());
    }
}

#[test]
fn disruptions_use_same_workload_and_relay_reconnect_keeps_links() {
    let settings = Settings::default();
    let mass = Workload::new(50, Scenario::MassDeparture, &settings);
    assert_eq!(mass.sessions.len(), 75);
    assert_eq!(
        mass.sessions
            .iter()
            .filter(|s| s.leave == DISRUPTION)
            .count(),
        25
    );
    assert_eq!(
        mass.sessions
            .iter()
            .filter(|s| s.join >= DISRUPTION)
            .count(),
        25
    );
    let reconnect = Workload::new(50, Scenario::Reconnect, &settings);
    let data = Sim::new(&reconnect, Design::Full, &settings).run();
    let at = |time| data.graph.iter().find(|p| p.at == time).unwrap();
    assert_eq!(at(DISRUPTION).members, 50);
    assert_eq!(
        at(DISRUPTION).components,
        at(DISRUPTION - OVERLAY_PERIOD).components
    );
    assert_eq!(
        data.ads
            .iter()
            .filter(|a| a.at == DISRUPTION + RECONNECT_DELAY)
            .count(),
        50
    );
}
