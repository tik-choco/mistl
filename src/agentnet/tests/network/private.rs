mod board;

use std::path::PathBuf;

use crate::agentnet::card::Card;
use crate::agentnet::membership::{Member, Revocation, Role};
use crate::agentnet::private::{Invite, PrivateNetwork, PrivatePolicy};
use crate::agentnet::store::{SavedNetwork, Store};
use crate::agentnet::wire::{self, BROADCAST, BodyCipher};

use super::*;

struct TestStore {
    dir: PathBuf,
    store: Arc<Store>,
}

impl TestStore {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mistl-agentnet-test-{}", wire::fresh_id()));
        let store = Arc::new(Store::load(dir.clone()).unwrap());
        Self { dir, store }
    }

    fn save(&self, invite: Invite, did: &str) -> PrivateNetwork {
        let saved = SavedNetwork {
            invite,
            policy: PrivatePolicy::default(),
        };
        let private =
            PrivateNetwork::new(saved.clone(), self.store.clone(), did, now_ms()).unwrap();
        assert!(private.local_active(now_ms()));
        self.store.insert(saved).unwrap();
        private
    }
}

impl Drop for TestStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn invite(private: &Engine, did: &str, role: Role) -> Invite {
    let encoded = private
        .private
        .as_ref()
        .unwrap()
        .invite(&private.identity, did, role, 60, now_ms())
        .unwrap();
    Invite::decode(&encoded).unwrap()
}

fn attach(
    bus: &Arc<Bus>,
    identity: Arc<Identity>,
    private: PrivateNetwork,
    executor: impl Executor + 'static,
    journal: Option<Arc<Journal>>,
) -> Arc<Engine> {
    let transport = Arc::new(FakeTransport {
        bus: bus.clone(),
        node: identity.node_id(),
        lose_once: Mutex::new(None),
    });
    Engine::start(
        identity,
        config_for("echo"),
        transport,
        Arc::new(executor),
        Some(private),
        journal,
        None,
    )
}

fn create(bus: &Arc<Bus>, store: &TestStore, identity: Arc<Identity>, name: &str) -> Arc<Engine> {
    let invite = Invite::create(&identity, name.into(), now_ms()).unwrap();
    let private = store.save(invite, identity.did());
    attach(bus, identity, private, EchoExecutor, None)
}

fn join(
    bus: &Arc<Bus>,
    store: &TestStore,
    identity: Arc<Identity>,
    invite: Invite,
    executor: impl Executor + 'static,
) -> Arc<Engine> {
    let private = store.save(invite, identity.did());
    attach(bus, identity, private, executor, None)
}

#[tokio::test]
async fn private_agreement_keeps_ciphertext_and_verifies_with_or_without_the_secret() {
    let bus = Bus::new();
    let mut frames = bus.tap();
    let caller_store = TestStore::new();
    let provider_store = TestStore::new();
    let provider = Arc::new(identity::for_test());
    let caller = Arc::new(identity::for_test());
    let server_invite = Invite::create(&provider, "sealed".into(), now_ms()).unwrap();
    let server = attach(
        &bus,
        provider.clone(),
        provider_store.save(server_invite, provider.did()),
        EchoExecutor,
        Some(Arc::new(Journal::open(provider_store.dir.clone()).unwrap())),
    );
    let client_invite = invite(&server, caller.did(), Role::Member);
    let client = attach(
        &bus,
        caller.clone(),
        caller_store.save(client_invite, caller.did()),
        EchoExecutor,
        Some(Arc::new(Journal::open(caller_store.dir.clone()).unwrap())),
    );
    greet(&client, &server);
    greet(&server, &client);
    let result = client
        .call("echo", json!("confidential"), Some(provider.did()), 3)
        .await
        .unwrap();
    assert_eq!(result.output, "confidential");
    let offer = wire::decode_local(&frame(&mut frames, Op::Offer, &caller).await.bytes);
    let accept = wire::decode_local(&frame(&mut frames, Op::Accept, &provider).await.bytes);
    for store in [&caller_store, &provider_store] {
        let records = Journal::open(store.dir.clone())
            .unwrap()
            .recent(Some(&client.network), 10)
            .unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.offer, offer);
        assert_eq!(record.accept, accept);
        assert!(record.offer["body"]["input"].is_null());
        assert!(record.accept["body"]["terms_digest"].is_null());
        assert!(!record.verify(None).unwrap());
        let cipher = Store::saved_cipher(&store.dir, &client.network)
            .unwrap()
            .unwrap();
        assert!(record.verify(Some(&cipher)).unwrap());
        assert!(record.verify(Some(&BodyCipher::new(&[42; 32]))).is_err());
        let mut changed = record.clone();
        changed.terms.max_rounds += 1;
        assert!(changed.verify(Some(&cipher)).is_err());
        let mut changed = record.clone();
        changed.accept["body"]["ciphertext"] = json!("AAAAAAAAAAAAAAAAAAAAAA");
        assert!(changed.verify(None).is_err());
        assert!(record.outcome.as_ref().unwrap().envelope_digest.is_some());
    }
}

fn deliver(receiver: &Arc<Engine>, sender: &Identity, op: Op, to: &str, body: Value) {
    let cipher = &receiver.private.as_ref().unwrap().cipher;
    let bytes = wire::build_with_cipher(
        sender,
        op,
        &receiver.network,
        to,
        now_ms(),
        &body,
        Some(cipher),
    )
    .unwrap();
    receiver.receive(&sender.node_id(), &bytes);
}

fn greet(receiver: &Arc<Engine>, sender: &Arc<Engine>) {
    deliver(
        receiver,
        &sender.identity,
        Op::Hello,
        receiver.identity.did(),
        sender.private.as_ref().unwrap().hello(false),
    );
}

#[tokio::test]
async fn create_invite_join_discover_and_call_over_ciphertext() {
    let bus = Bus::new();
    let mut records = bus.tap();
    let owner_store = TestStore::new();
    let caller_store = TestStore::new();
    let owner = Arc::new(identity::for_test());
    let caller = Arc::new(identity::for_test());
    let provider = create(&bus, &owner_store, owner.clone(), "editors");
    frame(&mut records, Op::Announce, &owner).await;

    let ticket = invite(&provider, caller.did(), Role::Member);
    let saved = SavedNetwork {
        invite: ticket.clone(),
        policy: PrivatePolicy::default(),
    };
    assert!(PrivateNetwork::new(saved, owner_store.store.clone(), owner.did(), now_ms()).is_err());
    let client = join(&bus, &caller_store, caller.clone(), ticket, EchoExecutor);
    let input = json!({"secret_prompt": "custom private text"});
    let result = client.call("echo", input.clone(), None, 3).await.unwrap();
    assert_eq!(result.output, input);
    assert_eq!(client.peers()[0].did, owner.did());

    let offer = frame(&mut records, Op::Offer, &caller).await;
    let wire_text = std::str::from_utf8(&offer.bytes).unwrap();
    assert!(!wire_text.contains("secret_prompt") && !wire_text.contains("custom private text"));
    assert!(offer.body["ciphertext"].is_string() && offer.body["nonce"].is_string());
    let verified = wire::precheck(
        &offer.bytes,
        &caller.node_id(),
        owner.did(),
        &client.network,
        now_ms(),
    )
    .unwrap();
    verified.verify().unwrap();
    assert_eq!(
        verified
            .open(&provider.private.as_ref().unwrap().cipher)
            .unwrap()["input"],
        input
    );

    let disk = Store::load(caller_store.dir.clone()).unwrap();
    let saved = disk.get(&client.network).unwrap();
    assert_eq!(saved.invite.network.room().len(), 64);
    assert_eq!(saved.invite.network.owner, owner.did());
    assert_eq!(saved.policy.accept, crate::config::AgentNetAccept::Members);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(caller_store.dir.join("agentnet-networks.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    disk.remove(&client.network).unwrap();
    assert!(
        Store::load(caller_store.dir.clone())
            .unwrap()
            .get(&client.network)
            .is_none()
    );
}

#[tokio::test]
async fn valid_ciphertext_and_sender_signature_require_a_current_membership_hello() {
    let room = Bus::new();
    let store = TestStore::new();
    let owner = create(&room, &store, Arc::new(identity::for_test()), "gated");
    owner.subscribe("staff").unwrap();
    let outsider = identity::for_test();
    let private = owner.private.as_ref().unwrap();
    let send_publish = |data| {
        deliver(
            &owner,
            &outsider,
            Op::Publish,
            BROADCAST,
            json!({"topic":"staff", "data": data}),
        );
    };
    let hello = |credential| {
        deliver(
            &owner,
            &outsider,
            Op::Hello,
            BROADCAST,
            json!({"credential": credential, "request": false}),
        );
    };
    send_publish(1);
    assert!(owner.poll("staff", 0).await.unwrap().is_none());

    hello(private.local.wire.clone());
    send_publish(2);
    assert!(owner.poll("staff", 0).await.unwrap().is_none());

    let now = now_ms();
    let expired = Member::issue(
        &private.network,
        &owner.identity,
        outsider.did(),
        Role::Member,
        now - 1000,
        now - 1,
        None,
    )
    .unwrap();
    hello(expired);
    send_publish(3);
    assert!(owner.poll("staff", 0).await.unwrap().is_none());

    let valid = invite(&owner, outsider.did(), Role::Member);
    hello(valid.credential);
    send_publish(4);
    assert_eq!(
        owner.poll("staff", 0).await.unwrap().unwrap().data,
        json!(4)
    );
}

#[test]
fn only_owner_and_direct_admin_can_issue_credentials_and_revocations() {
    let now = now_ms();
    let owner = identity::for_test();
    let admin = identity::for_test();
    let member = identity::for_test();
    let target = identity::for_test();
    let network = Invite::create(&owner, "team".into(), now).unwrap().network;
    let admin_wire = Member::issue(
        &network,
        &owner,
        admin.did(),
        Role::Admin,
        now,
        now + 10_000,
        None,
    )
    .unwrap();
    let delegated = Member::issue(
        &network,
        &admin,
        member.did(),
        Role::Member,
        now,
        now + 1000,
        Some(&admin_wire),
    )
    .unwrap();
    assert!(Member::verify(&network, delegated.clone(), member.did(), now).is_ok());

    let member_wire = Member::issue(
        &network,
        &owner,
        member.did(),
        Role::Member,
        now,
        now + 1000,
        None,
    )
    .unwrap();
    for invalid in [
        Member::issue(
            &network,
            &member,
            target.did(),
            Role::Member,
            now,
            now + 1000,
            Some(&member_wire),
        )
        .unwrap(),
        Member::issue(
            &network,
            &admin,
            target.did(),
            Role::Admin,
            now,
            now + 1000,
            Some(&admin_wire),
        )
        .unwrap(),
        Member::issue(
            &network,
            &admin,
            target.did(),
            Role::Member,
            now,
            now + 20_000,
            Some(&admin_wire),
        )
        .unwrap(),
        Member::issue(
            &network,
            &member,
            target.did(),
            Role::Member,
            now,
            now + 1000,
            Some(&delegated),
        )
        .unwrap(),
    ] {
        assert!(Member::verify(&network, invalid, target.did(), now).is_err());
    }

    let admin_claim = Member::verify(&network, admin_wire, admin.did(), now).unwrap();
    let list = Revocation::issue(&network, &admin, &admin_claim, None, target.did(), now).unwrap();
    assert!(
        Revocation::verify(&network, list, now, None)
            .unwrap()
            .contains(target.did())
    );
    let member_claim = Member::verify(&network, member_wire, member.did(), now).unwrap();
    assert!(Revocation::issue(&network, &member, &member_claim, None, target.did(), now).is_err());
}

#[tokio::test]
async fn revocation_persists_removes_cards_cancels_work_and_ignores_an_older_snapshot() {
    let bus = Bus::new();
    let owner_store = TestStore::new();
    let caller_store = TestStore::new();
    let provider_store = TestStore::new();
    let owner = create(
        &bus,
        &owner_store,
        Arc::new(identity::for_test()),
        "revocable",
    );
    let caller = Arc::new(identity::for_test());
    let provider = Arc::new(identity::for_test());
    let caller_ticket = invite(&owner, caller.did(), Role::Member);
    let caller_credential = caller_ticket.credential["id"].as_str().unwrap().to_owned();
    let client = join(
        &bus,
        &caller_store,
        caller.clone(),
        caller_ticket,
        EchoExecutor,
    );
    let worker = BlockingExecutor::default();
    let server = join(
        &bus,
        &provider_store,
        provider.clone(),
        invite(&owner, provider.did(), Role::Member),
        worker.clone(),
    );
    greet(&client, &owner);
    greet(&server, &owner);
    greet(&server, &client);
    deliver(
        &server,
        &caller,
        Op::Announce,
        BROADCAST,
        json!(Card::local(&client.config, vec![], now_ms())),
    );
    assert!(server.peers().iter().any(|peer| peer.did == caller.did()));
    server.subscribe("staff").unwrap();

    let call = {
        let did = provider.did().to_owned();
        let client = client.clone();
        tokio::spawn(async move { client.call("echo", json!("running"), Some(&did), 3).await })
    };
    timeout(Duration::from_secs(2), worker.started.notified())
        .await
        .unwrap();
    assert_eq!(server.tasks().inbound.len(), 1);
    let private = owner.private.as_ref().unwrap();
    let now = now_ms();
    let unrelated = identity::for_test();
    let old = private
        .revocation_for(&owner.identity, unrelated.did(), now)
        .unwrap();
    owner.apply_revocation(private, &old, now).unwrap();
    let new = private
        .revocation_for(&owner.identity, &caller_credential, now)
        .unwrap();
    owner.apply_revocation(private, &new, now).unwrap();
    owner.send(Op::Revoke, BROADCAST, &new).await.unwrap();
    assert_eq!(
        call.await.unwrap().unwrap_err().to_string(),
        "agentnet task failed: membership_inactive"
    );
    timeout(Duration::from_secs(2), async {
        while !worker.stopped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    deliver(&server, &owner.identity, Op::Revoke, BROADCAST, old);
    deliver(
        &server,
        &caller,
        Op::Publish,
        BROADCAST,
        json!({"topic":"staff", "data": 1}),
    );
    assert!(server.poll("staff", 0).await.unwrap().is_none());
    assert!(!server.peers().iter().any(|peer| peer.did == caller.did()));
    assert!(server.tasks().inbound.is_empty());
    let disk = Store::load(provider_store.dir.clone()).unwrap();
    let saved = disk.get(&server.network).unwrap();
    assert_eq!(saved.invite.revocation.as_ref().unwrap()["version"], 2);
    let restored = PrivateNetwork::new(saved, Arc::new(disk), provider.did(), now_ms()).unwrap();
    assert!(
        !restored
            .state()
            .revocation
            .as_ref()
            .unwrap()
            .contains(provider.did())
    );
    assert!(
        restored
            .state()
            .revocation
            .as_ref()
            .unwrap()
            .contains(&caller_credential)
    );
}

#[tokio::test]
async fn tampered_aead_and_wrong_key_are_rejected_even_with_valid_outer_signatures() {
    let bus = Bus::new();
    let store = TestStore::new();
    let receiver = create(&bus, &store, Arc::new(identity::for_test()), "aead");
    let sender = identity::for_test();
    let credential = invite(&receiver, sender.did(), Role::Member).credential;
    deliver(
        &receiver,
        &sender,
        Op::Hello,
        BROADCAST,
        json!({"credential": credential, "request":false}),
    );
    receiver.subscribe("sealed").unwrap();
    let build = |cipher| {
        wire::build_with_cipher(
            &sender,
            Op::Publish,
            &receiver.network,
            BROADCAST,
            now_ms(),
            &json!({"topic":"sealed", "data":42}),
            Some(cipher),
        )
        .unwrap()
    };
    let private = receiver.private.as_ref().unwrap();
    let original = build(&private.cipher);
    let mut altered: Value = serde_json::from_slice(&original).unwrap();
    let mut ciphertext = altered["body"]["ciphertext"].as_str().unwrap().to_owned();
    let first = if ciphertext.starts_with('A') {
        "B"
    } else {
        "A"
    };
    ciphertext.replace_range(..1, first);
    altered["body"]["ciphertext"] = json!(ciphertext);
    crate::wiresign::sign_wire_from(&mut altered, &sender, "from").unwrap();
    let mut moved: Value = serde_json::from_slice(&original).unwrap();
    moved["id"] = json!(wire::fresh_id());
    crate::wiresign::sign_wire_from(&mut moved, &sender, "from").unwrap();

    for bytes in [
        serde_json::to_vec(&altered).unwrap(),
        serde_json::to_vec(&moved).unwrap(),
        build(&BodyCipher::new(&[42; 32])),
    ] {
        wire::precheck(
            &bytes,
            &sender.node_id(),
            receiver.identity.did(),
            &receiver.network,
            now_ms(),
        )
        .unwrap()
        .verify()
        .unwrap();
        receiver.receive(&sender.node_id(), &bytes);
    }
    assert!(receiver.poll("sealed", 0).await.unwrap().is_none());
    receiver.receive(&sender.node_id(), &original);
    assert_eq!(
        receiver.poll("sealed", 0).await.unwrap().unwrap().data,
        json!(42)
    );
}

#[tokio::test]
async fn private_task_policy_is_local_and_persisted() {
    use crate::config::AgentNetAccept;

    let room = Bus::new();
    let owner_store = TestStore::new();
    let member_store = TestStore::new();
    let owner = create(
        &room,
        &owner_store,
        Arc::new(identity::for_test()),
        "policy",
    );
    let member = Arc::new(identity::for_test());
    let client = join(
        &room,
        &member_store,
        member.clone(),
        invite(&owner, member.did(), Role::Member),
        EchoExecutor,
    );
    let private = owner.private.as_ref().unwrap();
    private
        .policy(PrivatePolicy {
            accept: AgentNetAccept::Allowlist,
            allow: vec!["*".into()],
            deny: vec![member.did().into()],
        })
        .unwrap();
    let error = client
        .call("echo", json!("blocked"), Some(owner.identity.did()), 3)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "agentnet task rejected: deny");
    private
        .policy(PrivatePolicy {
            accept: AgentNetAccept::Allowlist,
            allow: vec!["*".into()],
            deny: Vec::new(),
        })
        .unwrap();
    let result = client
        .call("echo", json!("allowed"), Some(owner.identity.did()), 3)
        .await
        .unwrap();
    assert_eq!(result.output, "allowed");
    let persisted = Store::load(owner_store.dir.clone())
        .unwrap()
        .get(&owner.network)
        .unwrap()
        .policy;
    assert_eq!(persisted.accept, AgentNetAccept::Allowlist);
    assert_eq!(persisted.allow, ["*"]);
    assert!(persisted.deny.is_empty());
}

#[tokio::test]
async fn concurrent_private_networks_do_not_share_agreements_or_subscriptions() {
    let public = Bus::new();
    let room_a = Bus::new();
    let room_b = Bus::new();
    let store_caller = TestStore::new();
    let store_provider = TestStore::new();
    let caller = Arc::new(identity::for_test());
    let provider = Arc::new(identity::for_test());
    let mut public_records = public.tap();
    let global_client = public.attach(caller.clone(), AgentNetConfig::default(), EchoExecutor);
    let _global_server = public.attach(
        provider.clone(),
        provider_config("echo", &caller),
        EchoExecutor,
    );
    let caller_a = create(&room_a, &store_caller, caller.clone(), "A");
    let caller_b = create(&room_b, &store_caller, caller.clone(), "B");
    let worker = BlockingExecutor::default();
    let provider_a = join(
        &room_a,
        &store_provider,
        provider.clone(),
        invite(&caller_a, provider.did(), Role::Member),
        worker.clone(),
    );
    let provider_b = join(
        &room_b,
        &store_provider,
        provider.clone(),
        invite(&caller_b, provider.did(), Role::Member),
        EchoExecutor,
    );
    assert_eq!(
        global_client
            .call("echo", json!("public"), Some(provider.did()), 3)
            .await
            .unwrap()
            .output,
        json!("public"),
    );
    assert_eq!(
        frame(&mut public_records, Op::Offer, &caller).await.body["input"],
        "public"
    );
    assert_ne!(caller_a.network, caller_b.network);
    greet(&caller_a, &provider_a);
    greet(&caller_b, &provider_b);
    greet(&provider_a, &caller_a);
    caller_a.subscribe("team").unwrap();
    caller_b.subscribe("team").unwrap();
    provider_a
        .send(Op::Publish, BROADCAST, &json!({"topic":"team","data":"A"}))
        .await
        .unwrap();
    assert_eq!(
        caller_a.poll("team", 1).await.unwrap().unwrap().data,
        json!("A")
    );
    assert!(caller_b.poll("team", 0).await.unwrap().is_none());

    let call = {
        let engine = caller_a.clone();
        let did = provider.did().to_owned();
        tokio::spawn(async move { engine.call("echo", json!("A request"), Some(&did), 3).await })
    };
    timeout(Duration::from_secs(2), worker.started.notified())
        .await
        .unwrap();
    let key = caller_a.tasks().outbound.keys().next().unwrap().clone();
    let wrong = provider_b
        .encode(
            Op::Result,
            caller.did(),
            &json!({"task":key.task,"output":"B reply"}),
        )
        .unwrap();
    caller_b.receive(&provider.node_id(), &wrong);
    caller_a.receive(&provider.node_id(), &wrong);
    assert!(caller_b.tasks().outbound.is_empty());
    assert!(caller_a.tasks().outbound[&key].terminal.is_none());
    assert!(!call.is_finished());
    provider_a
        .send(
            Op::Result,
            caller.did(),
            &json!({"task":key.task,"output":"A reply"}),
        )
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap().output, json!("A reply"));
    let _processing = provider_a.processing();
    provider_a.stop();
}
