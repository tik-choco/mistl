use super::tests::{Network, wait_for};
use super::*;
use crate::config::EscrowReplication;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};

struct ControlHarness {
    dir: PathBuf,
    network: Arc<Network>,
    identities: Vec<Arc<Identity>>,
    nodes: Vec<Arc<Cluster>>,
    genesis: Vec<String>,
    seed: Option<String>,
    /// The node whose settings lack the `migration_seed` of the others.
    seedless: Option<usize>,
    quota: Option<(u64, u64)>,
}
impl ControlHarness {
    fn new(seed: bool) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mistl-control-{:016x}", rand::random::<u64>()));
        let identities: Vec<_> = (0..4)
            .map(|_| Arc::new(crate::identity::for_test()))
            .collect();
        let genesis = identities[..3].iter().map(|id| id.node_id()).collect();
        let migration_seed = seed.then(|| identities[0].node_id());
        Self {
            dir,
            network: Arc::new(Network::default()),
            identities,
            nodes: vec![],
            genesis,
            seed: migration_seed,
            seedless: None,
            quota: None,
        }
    }
    fn open(&self, index: usize) -> Arc<Cluster> {
        let identity = self.identities[index].clone();
        let id = identity.node_id();
        let cfg = EscrowConfig {
            max_blob_bytes: self
                .quota
                .map_or(EscrowConfig::default().max_blob_bytes, |q| q.0),
            max_total_bytes: self
                .quota
                .map_or(EscrowConfig::default().max_total_bytes, |q| q.1),
            rooms: vec!["test-room".into()],
            replication: vec![EscrowReplication {
                room: "test-room".into(),
                voters: self.genesis.clone(),
                learners: if index == 3 { vec![id.clone()] } else { vec![] },
                migration_seed: self.seed.clone().filter(|_| self.seedless != Some(index)),
            }],
            ..Default::default()
        };
        let node = Cluster::open_with_sender(
            self.dir.join(&id),
            "test-room".into(),
            self.genesis.clone(),
            identity,
            cfg,
            self.network.sender(id.clone()),
        )
        .unwrap();
        self.network
            .nodes
            .lock()
            .unwrap()
            .insert(id, Arc::downgrade(&node));
        node
    }
    fn start(&self, index: usize) {
        let network = self.network.clone();
        let seed = self.seed.clone();
        let id = self.identities[index].node_id();
        let base = network.puller(id.clone());
        let pull: Puller = Arc::new(move |room, from, head| {
            let network = network.clone();
            let base = base.clone();
            let seed = seed.clone();
            let id = id.clone();
            Box::pin(async move {
                network.unstalled(&id).await;
                if seed.as_deref() == Some(&from) {
                    if let Some(bytes) = network.files.lock().unwrap().get(&head.hash()).cloned() {
                        return Ok(bytes);
                    }
                }
                base(room, from, head).await
            })
        });
        self.nodes[index].start(pull).unwrap();
    }
    async fn leader(&self) -> usize {
        wait_for(|| {
            self.nodes
                .iter()
                .filter(|node| node.status()["role"] == "leader")
                .count()
                == 1
        })
        .await;
        self.nodes
            .iter()
            .position(|node| node.status()["role"] == "leader")
            .unwrap()
    }
    /// Hold elections until this node leads.
    async fn elect(&self, index: usize) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.leader().await != index {
                self.nodes[index].event(Event::ElectionTimeout, &mut Timers::new(), false);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("the node was not elected");
    }
    /// A write may cross an election, which answers "busy", or lose its reply
    /// to one after it was committed.
    async fn put_acked(&self, head: &Head) -> Value {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let reply = self.put(self.leader().await, head).await;
                if reply["code"] == "busy" {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                } else if reply["code"] == "conflict" && reply["head"] == json!(head) {
                    return head.ack("put");
                } else {
                    return reply;
                }
            }
        })
        .await
        .expect("the write stayed busy")
    }
    /// Request one membership until it is committed. An election can reject
    /// the change, or lose the reply to one that was committed.
    async fn change(&self, voters: &[String], learners: &[String]) {
        let desired = membership::configuration(voters, learners).unwrap();
        let mut last = Value::Null;
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let node = &self.nodes[self.leader().await];
                if node.inner.lock().unwrap().engine.committed_membership() == desired {
                    return;
                }
                last = node
                    .change_membership(voters.to_vec(), learners.to_vec())
                    .await
                    .unwrap();
                if last["accepted"] == true {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the membership change stayed rejected: {last}"));
    }
    async fn put(&self, index: usize, head: &Head) -> Value {
        tokio::time::timeout(
            Duration::from_secs(12),
            self.nodes[index].request(
                "browser",
                &json!({"v":1,"type":"escrow_put","id":"put","head":head}),
            ),
        )
        .await
        .unwrap()
        .unwrap()
    }
}
impl Drop for ControlHarness {
    fn drop(&mut self) {
        for node in &self.nodes {
            node.stop();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn learner_catches_up_then_joint_change_removes_leader_without_losing_data() {
    let mut h = ControlHarness::new(false);
    for index in 0..3 {
        h.nodes.push(h.open(index));
        h.start(index);
    }
    let head = h
        .network
        .fixture(b"encrypted membership checkpoint", 1, None);
    assert_eq!(h.put_acked(&head).await, head.ack("put"));
    let learner = h.identities[3].node_id();
    h.change(&h.genesis, std::slice::from_ref(&learner)).await;
    h.nodes.push(h.open(3));
    h.start(3);
    wait_for(|| h.nodes[3].inner.lock().unwrap().state.head(&head.slot) == Some(head.clone()))
        .await;
    wait_for(|| {
        h.nodes.iter().any(|node| {
            let inner = node.inner.lock().unwrap();
            inner.engine.role() == Role::Leader
                && inner.engine.matched_index(&NodeId(learner.clone()))
                    >= inner.engine.commit_index()
        })
    })
    .await;
    assert_eq!(h.nodes[3].status()["role"], "follower");
    let leader = h.leader().await;
    let voters: Vec<_> = h
        .identities
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != leader)
        .map(|(_, id)| id.node_id())
        .collect();
    h.change(&voters, &[]).await;
    let desired = membership::configuration(&voters, &[]).unwrap();
    wait_for(|| {
        h.nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != leader)
            .all(|(_, node)| node.inner.lock().unwrap().engine.committed_membership() == desired)
    })
    .await;
    let new_leader = h.leader().await;
    assert_ne!(new_leader, leader);
    let next = h
        .network
        .fixture(b"checkpoint after replacement", 2, Some(head.hash()));
    assert_eq!(h.put_acked(&next).await, next.ack("put"));
    wait_for(|| h.nodes[3].inner.lock().unwrap().state.head(&next.slot) == Some(next.clone()))
        .await;
    h.nodes[3].stop();
    h.nodes[3] = h.open(3);
    assert_eq!(
        h.nodes[3]
            .inner
            .lock()
            .unwrap()
            .engine
            .committed_membership(),
        desired
    );
    assert_eq!(
        h.nodes[3].archive.load(&next).unwrap().0,
        b"checkpoint after replacement"
    );
}

#[tokio::test]
async fn explicit_seed_migrates_multiple_batches_and_restart_keeps_sealed_state() {
    let mut h = ControlHarness::new(true);
    let key = SigningKey::from_bytes(&[7; 32]);
    let mut heads = vec![];
    for index in 0..15u64 {
        let mut head = h
            .network
            .fixture(format!("legacy ciphertext {index}").as_bytes(), 1, None);
        let data = h
            .network
            .files
            .lock()
            .unwrap()
            .remove(&head.hash())
            .unwrap();
        head.slot = format!("{index:032x}");
        head.sig = URL_SAFE_NO_PAD.encode(key.sign(&head.signing_payload()).to_bytes());
        h.network.files.lock().unwrap().insert(head.hash(), data);
        heads.push(head);
    }
    for index in 0..3 {
        h.nodes.push(h.open(index));
    }
    h.nodes[0].set_migration_source(heads.clone()).unwrap();
    // A different voter leads, exercising signed seed request/reply and body pulls.
    h.nodes[1].event(Event::ElectionTimeout, &mut Timers::new(), false);
    for index in 0..3 {
        h.start(index);
    }
    wait_for(|| {
        h.nodes
            .iter()
            .all(|node| node.status()["migration_finished"] == true)
    })
    .await;
    for node in &h.nodes {
        for head in &heads {
            assert_eq!(
                node.inner.lock().unwrap().state.head(&head.slot),
                Some(head.clone())
            );
            assert!(node.archive.has(head));
        }
    }
    let leader = h.leader().await;
    h.nodes[leader].stop();
    h.nodes[leader] = h.open(leader);
    assert_eq!(h.nodes[leader].status()["migration_finished"], true);
    for head in &heads {
        assert!(h.nodes[leader].archive.has(head));
    }
}

/// Read, replace and delete, as a client sends them.
fn client_requests(next: &Head) -> [Value; 3] {
    let mut request = Delete {
        slot: next.slot.clone(),
        seq: next.seq,
        head: next.hash(),
        sig: String::new(),
    };
    let key = SigningKey::from_bytes(&[7; 32]);
    request.sig = URL_SAFE_NO_PAD.encode(key.sign(&request.signing_payload()).to_bytes());
    [
        json!({"v":1,"type":"escrow_get","id":"get","slot":next.slot}),
        json!({"v":1,"type":"escrow_put","id":"put","head":next}),
        json!({"v":1,"type":"escrow_delete","id":"delete","slot":request.slot,
            "seq":request.seq,"head":request.head,"sig":request.sig}),
    ]
}

/// Hold a migration halfway with `leader` in charge. Every node must answer
/// client requests with "busy" at once, and serve them after the migration.
async fn migration_answers_busy_then_serves(seedless: Option<usize>, leader: usize) {
    let mut h = ControlHarness::new(true);
    h.seedless = seedless;
    let legacy = h.network.fixture(b"legacy ciphertext", 1, None);
    let next = h
        .network
        .fixture(b"after migration", 2, Some(legacy.hash()));
    let requests = client_requests(&next);
    for index in 0..3 {
        h.nodes.push(h.open(index));
    }
    h.nodes[0]
        .set_migration_source(vec![legacy.clone()])
        .unwrap();
    h.network
        .stalled
        .lock()
        .unwrap()
        .extend(h.genesis.iter().cloned());
    for index in 0..3 {
        h.start(index);
    }
    // Only a leader with the seed starts the migration.
    h.elect(1).await;
    wait_for(|| {
        h.nodes
            .iter()
            .all(|node| node.inner.lock().unwrap().state.migrating())
    })
    .await;
    h.elect(leader).await;
    for node in &h.nodes {
        for request in &requests {
            let reply =
                tokio::time::timeout(Duration::from_secs(2), node.request("browser", request))
                    .await
                    .expect("the request waited for the migration")
                    .unwrap();
            assert_eq!(
                reply,
                json!({"v":1,"type":"escrow_error","id":request["id"],
                    "code":"busy","message":"busy"})
            );
        }
    }
    assert_eq!(h.leader().await, leader);
    assert!(h.nodes[leader].inner.lock().unwrap().state.migrating());

    h.network.stalled.lock().unwrap().clear();
    h.network.wake.notify_waiters();
    h.elect(1).await;
    wait_for(|| {
        h.nodes
            .iter()
            .all(|node| node.status()["migration_finished"] == true)
    })
    .await;
    h.elect(leader).await;
    let expected = [
        json!({"v":1,"type":"escrow_head","id":"get","slot":legacy.slot,"head":legacy}),
        next.ack("put"),
        json!({"v":1,"type":"escrow_deleted","id":"delete","slot":next.slot}),
    ];
    for (request, expected) in requests.iter().zip(expected) {
        let reply = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let reply = h.nodes[leader].request("browser", request).await.unwrap();
                if reply["code"] != "busy" {
                    return reply;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the request stayed busy after the migration");
        assert_eq!(reply, expected);
    }
}

#[tokio::test]
async fn migration_answers_busy_at_once_then_serves_the_same_requests() {
    migration_answers_busy_then_serves(None, 1).await;
}

#[tokio::test]
async fn migration_answers_busy_when_only_the_leader_lacks_the_seed_setting() {
    migration_answers_busy_then_serves(Some(2), 2).await;
}

#[tokio::test]
async fn forwarded_migrating_reply_of_an_earlier_version_becomes_busy() {
    let mut h = ControlHarness::new(false);
    for index in 0..3 {
        h.nodes.push(h.open(index));
    }
    let node = h.nodes[0].clone();
    let leader = h.genesis[1].clone();
    let head = h.network.fixture(b"forwarded", 1, None);
    for request in client_requests(&head) {
        let id = request["id"].as_str().unwrap();
        let answer = async {
            wait_for(|| !node.forward.lock().unwrap().is_empty()).await;
            let ticket = node.forward.lock().unwrap().keys().next().unwrap().clone();
            let decoded = Decoded {
                from: leader.clone(),
                did: String::new(),
                boot: 1,
                seq: 1,
                ts_ms: 0,
                body: Body::Reply {
                    ticket,
                    response: Error::new("migrating").reply(id),
                },
            };
            node.incoming(decoded, &mut Timers::new());
        };
        let (reply, ()) = tokio::join!(
            node.forward_request(&leader, "browser", &request, id),
            answer
        );
        assert_eq!(reply, Error::new("busy").reply(id));
    }
}

#[tokio::test]
async fn ciphertext_pressure_compacts_before_entry_threshold_and_reclaims_capacity() {
    let mut h = ControlHarness::new(false);
    h.quota = Some((16 * 1024, 128 * 1024));
    for index in 0..3 {
        h.nodes.push(h.open(index));
        h.start(index);
    }
    let leader = h.leader().await;
    let mut parent = None;
    let mut first = None;
    for seq in 1..=12 {
        let head = h
            .network
            .fixture(&vec![seq as u8; 16 * 1024], seq, parent.clone());
        assert_eq!(h.put(leader, &head).await, head.ack("put"));
        if first.is_none() {
            first = Some(head.clone());
        }
        parent = Some(head.hash());
    }
    assert!(h.nodes[leader].status()["snapshot_index"].as_u64().unwrap() > 0);
    assert!(h.nodes[leader].status()["commit_index"].as_u64().unwrap() < 128);
    assert!(!h.nodes[leader].archive.has(&first.unwrap()));
    assert!(h.nodes[leader].archive.total_bytes() < 128 * 1024);
}
