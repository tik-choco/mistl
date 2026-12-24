//! Shared board channels over two or three engines in one fake room.

use super::*;
use crate::board::{Action, Service, TaskRequest, Who};

struct Node {
    engine: Arc<Engine>,
    board: Arc<Service>,
    who: Who,
    _store: TestStore,
}

impl Node {
    async fn new(engine: Arc<Engine>, store: TestStore, name: &'static str) -> Self {
        let board = Service::open(store.dir.clone(), engine.identity.clone()).unwrap();
        let who = board.agent_for_test(name).await;
        Self {
            engine,
            board,
            who,
            _store: store,
        }
    }

    async fn share(&self, channel: &'static str) {
        let net = self.engine.network.clone();
        self.board.share_for_test(channel, &net).await;
    }

    async fn post(&self, body: &str, task: bool) -> String {
        self.board.post_for_test(&self.who, "dev", body, task).await
    }

    async fn bodies(&self) -> Vec<String> {
        let (posts, _) = self
            .board
            .with(|board| board.since(Some(0), Some("dev")))
            .await
            .unwrap();
        posts
            .iter()
            .map(|post| post["body"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn until(&self, expected: &[&str]) {
        timeout(Duration::from_secs(10), async {
            while self.bodies().await != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("posts did not arrive: {expected:?}"));
    }
}

async fn member(bus: &Arc<Bus>, owner: &Arc<Engine>, name: &'static str) -> Node {
    let store = TestStore::new();
    let identity = Arc::new(identity::for_test());
    let ticket = invite(owner, identity.did(), Role::Member);
    let engine = join(bus, &store, identity, ticket, EchoExecutor);
    Node::new(engine, store, name).await
}

async fn know(node: &Node, peer: &Node) {
    greet(&node.engine, &peer.engine);
    timeout(Duration::from_secs(5), async {
        while !node
            .engine
            .peers()
            .iter()
            .any(|card| card.did == peer.engine.identity.did())
        {
            peer.engine.send_card(BROADCAST, true);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("peer card");
}

#[tokio::test]
async fn channels_sync_and_tasks_have_one_holder_across_daemons() {
    let bus = Bus::new();
    let store = TestStore::new();
    let engine = create(&bus, &store, Arc::new(identity::for_test()), "team");
    let owner = Node::new(engine, store, "owner").await;
    let worker = member(&bus, &owner.engine, "worker").await;
    know(&owner, &worker).await;
    know(&worker, &owner).await;

    // History is exchanged when the sync starts, and new posts are pushed.
    owner.share("dev").await;
    worker.share("dev").await;
    owner.post("before", false).await;
    crate::agentnet::board::attach(&owner.engine, owner.board.clone());
    crate::agentnet::board::attach(&worker.engine, worker.board.clone());
    worker.until(&["before"]).await;
    let task = owner
        .board
        .post_with_meta_for_test(
            &owner.who,
            "dev",
            "build",
            true,
            [("repo".into(), "mistl".into())].into(),
        )
        .await;
    worker.until(&["before", "build"]).await;

    let request = |action| TaskRequest {
        task: task.clone(),
        action,
        lease_ms: 60_000,
        body: "built".into(),
    };
    let owner_did = owner.engine.identity.did();
    let until = worker
        .engine
        .board_task(owner_did, &worker.who, request(Action::Claim))
        .await
        .unwrap();
    assert!(until.is_some());
    let (who, claim) = (owner.who.clone(), request(Action::Claim));
    let refused = owner
        .board
        .with(move |board| board.update_task(&who, None, &claim))
        .await
        .unwrap();
    assert!(refused.is_err());
    worker
        .engine
        .board_task(owner_did, &worker.who, request(Action::Done))
        .await
        .unwrap();
    let error = worker
        .engine
        .board_task(owner_did, &worker.who, request(Action::Claim))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("already done"), "{error}");
    worker.until(&["before", "build", "built", "built"]).await;

    // A member that joins later gets the owner's posts from the worker.
    let late = member(&bus, &owner.engine, "late").await;
    let owner_engine = owner.engine.clone();
    bus.nodes
        .lock()
        .unwrap()
        .remove(&owner_engine.identity.node_id());
    owner_engine.stop();
    know(&worker, &late).await;
    know(&late, &worker).await;
    late.share("dev").await;
    crate::agentnet::board::attach(&late.engine, late.board.clone());
    late.until(&["before", "build", "built", "built"]).await;
    assert_eq!(
        late.board
            .with(move |board| board.view(board.find(&task).unwrap()))
            .await
            .unwrap()["meta"],
        serde_json::json!({ "repo": "mistl" }),
    );
}

#[tokio::test]
async fn unshared_channels_stay_local() {
    let bus = Bus::new();
    let mut frames = bus.tap();
    let store = TestStore::new();
    let engine = create(&bus, &store, Arc::new(identity::for_test()), "team");
    let owner = Node::new(engine, store, "owner").await;
    let member = member(&bus, &owner.engine, "member").await;
    know(&owner, &member).await;
    know(&member, &owner).await;
    member.share("dev").await;
    crate::agentnet::board::attach(&owner.engine, owner.board.clone());
    crate::agentnet::board::attach(&member.engine, member.board.clone());
    owner.post("private", false).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(member.bodies().await.is_empty());
    while let Ok(frame) = frames.try_recv() {
        assert!(frame.op != Op::Board || frame.from != owner.engine.identity.node_id());
    }
}

#[tokio::test]
async fn only_current_members_reach_the_kept_channels() {
    let bus = Bus::new();
    let store = TestStore::new();
    let engine = create(&bus, &store, Arc::new(identity::for_test()), "team");
    let owner = Node::new(engine, store, "owner").await;
    let member = member(&bus, &owner.engine, "member").await;
    let node = member.engine.identity.node_id();
    let (place, theirs) = (
        crate::agentnet::board::place(&owner.engine).unwrap(),
        crate::agentnet::board::place(&member.engine).unwrap(),
    );
    assert_eq!((&place.code, &place.room), (&theirs.code, &theirs.room));
    let access = place.access.unwrap();
    know(&owner, &member).await;
    know(&member, &owner).await;
    assert!(access(&node) && !access("0123456789abcdef"));
    assert!((theirs.active)());

    let private = owner.engine.private.as_ref().unwrap();
    let did = member.engine.identity.did();
    let wire = private
        .revocation_for(&owner.engine.identity, did, now_ms())
        .unwrap();
    owner
        .engine
        .apply_revocation(private, &wire, now_ms())
        .unwrap();
    assert!(!access(&node));
    let private = member.engine.private.as_ref().unwrap();
    member
        .engine
        .apply_revocation(private, &wire, now_ms())
        .unwrap();
    assert!(!(theirs.active)());
    assert!(!(theirs.access.unwrap())(&owner.engine.identity.node_id()));
}
