use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;

use mist_auth::grant::{self, Context, Grant, IssueParams, Purpose, Relationship};
use mist_auth::state::{
    self, DeviceKind, GrantRevocation, Revocations, RootState, State, StateChanges,
};

use super::gossip::{Gossip, Message, Outbound, Tag};
use super::storage::{FILE, ISSUE_INTERVAL, Store};
use crate::identity::{Identity, identity_from_seed};
use crate::net::session::AuthenticatedPeer;

const NOW: i64 = 1_800_000_000_000;
const ROOM: &str = "dummy-room";
const ID: &str = "00000000000000000000000000000001";

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("auth-state-test-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn issue(identity: &Identity, previous: Option<&State>, at: i64, revoked: Revocations) -> State {
    state::issue(
        previous,
        StateChanges {
            root: identity.did(),
            next: None,
            predecessor: None,
            devices: &[],
            revocations: &revoked,
        },
        at,
        |bytes| identity.sign(bytes),
    )
    .unwrap()
}

fn signed_grant(root: &Identity, holder: &Identity, id: &str) -> Grant {
    grant::issue(
        IssueParams {
            id,
            issuer: root.did(),
            audience: holder.did(),
            relationship: Relationship::Device,
            purpose: Purpose::Ai,
            actions: &["infer"],
            resource: "*",
            nbf: NOW,
            exp: NOW + 120 * ISSUE_INTERVAL,
            parent: None,
            verifiers: None,
            limit: None,
        },
        |bytes| root.sign(bytes),
    )
    .unwrap()
}

fn revoked(id: &str, at: i64) -> Revocations {
    Revocations {
        devices: Vec::new(),
        grants: vec![GrantRevocation {
            id: id.to_owned(),
            at,
        }],
    }
}

fn state_message(records: impl IntoIterator<Item = String>) -> Message {
    Message::State {
        t: Tag::Auth,
        v: 1,
        records: records.into_iter().collect(),
    }
}

fn want(root: &str) -> Message {
    Message::Want {
        t: Tag::Auth,
        v: 1,
        roots: vec![root.to_owned()],
    }
}

#[test]
fn a_conflicting_record_stops_reissuing() {
    super::init_for_test();
    let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
    super::device_added(&root, leaf.did(), DeviceKind::Native).unwrap();
    assert!(super::may_reissue(root.did(), leaf.did(), ID));
    for at in [NOW, NOW + 1] {
        let record = issue(&root, None, at, Revocations::default());
        super::service()
            .store
            .signed
            .ingest(record.to_json().unwrap().as_bytes(), &[root.did()], NOW + 2)
            .unwrap();
    }
    assert!(!super::may_reissue(root.did(), leaf.did(), ID));
}

#[test]
fn strict_wire_shape_and_limits() {
    let root = identity_from_seed([1; 32]);
    let digest = "00".repeat(32);
    let want_json = format!(
        r#"{{"t":"mist-auth","v":1,"type":"want","roots":["{}"]}}"#,
        root.did()
    );
    let have_json = format!(
        r#"{{"t":"mist-auth","v":1,"type":"have","states":[{{"root":"{}","seq":1,"digest":"{digest}","conflict":[]}}]}}"#,
        root.did()
    );
    let state_json = r#"{"t":"mist-auth","v":1,"type":"state","records":["{\"seq\":1}"]}"#;
    let grant_json = r#"{"t":"mist-auth","v":1,"type":"grant","grants":["{\"aud\":\"dummy\"}"]}"#;
    for json in [&want_json, &have_json, state_json, grant_json] {
        let message = Message::decode(json.as_bytes()).unwrap();
        assert_eq!(message.encode().unwrap(), json.as_bytes());
    }
    for invalid in [
        want_json.replace(r#""v":1"#, r#""v":1,"v":1"#),
        want_json.replace(r#""v":1"#, r#""v":2"#),
        want_json.replace(r#""v":1"#, r#""v":1,"extra":true"#),
        want_json.replace(r#""type":"want""#, r#""type":"want","type":"want""#),
        want_json.replace("mist-auth", "mistl-cap-v1"),
        have_json.replace(r#""seq":1"#, r#""seq":1,"seq":2"#),
        have_json.replace(r#""seq":1"#, r#""seq":9007199254740992"#),
        have_json.replace(r#""seq":1"#, r#""seq":1,"extra":true"#),
        state_json.replace(r#""records":["{\"seq\":1}"]"#, r#""records":[{"seq":1}]"#),
        serde_json::json!({"t":"mist-auth","v":1,"type":"state","records": vec![""; 9]})
            .to_string(),
        serde_json::json!({"t":"mist-auth","v":1,"type":"want","roots": vec![root.did(); 65]})
            .to_string(),
        format!("{grant_json}{}", " ".repeat(512 * 1024)),
    ] {
        assert!(
            Message::decode(invalid.as_bytes()).is_none(),
            "{:.120}",
            invalid
        );
    }
}

#[test]
fn first_issue_refresh_and_immutable_next() {
    let dir = TestDir::new();
    let root = identity_from_seed([1; 32]);
    let next = identity_from_seed([2; 32]);
    let device = identity_from_seed([3; 32]);
    let mut store = Store::open(&dir.0);
    assert!(!store.set_next(&root, next.did(), NOW).unwrap());
    assert!(store.signed.root(root.did()).is_none());
    assert!(
        store
            .device_added(&root, device.did(), DeviceKind::Browser, NOW)
            .unwrap()
    );
    let first = store
        .signed
        .root(root.did())
        .unwrap()
        .latest()
        .unwrap()
        .clone();
    assert_eq!(first.sequence(), 1);
    assert_eq!(
        first.next(),
        Some(state::successor_commitment(next.did()).unwrap().as_str())
    );
    assert!(store.set_next(&root, device.did(), NOW).is_err());
    assert!(
        !store
            .issue_due(&root, NOW + 6 * 60 * ISSUE_INTERVAL - 1)
            .unwrap()
    );
    assert!(
        store
            .issue_due(&root, NOW + 6 * 60 * ISSUE_INTERVAL)
            .unwrap()
    );
    let refreshed = store.signed.root(root.did()).unwrap().latest().unwrap();
    assert_eq!(refreshed.sequence(), 2);
    assert_eq!(refreshed.previous_digest(), Some(first.digest()));
    assert_eq!(refreshed.devices(), first.devices());
    assert_eq!(refreshed.next(), first.next());
}

#[test]
fn restart_preserves_queued_revocations_and_they_block_grants_immediately() {
    let dir = TestDir::new();
    let root = identity_from_seed([1; 32]);
    let device = identity_from_seed([2; 32]);
    let other = identity_from_seed([3; 32]);
    let grant = signed_grant(&root, &device, ID);
    let other_grant = signed_grant(&root, &other, "00000000000000000000000000000002");
    let uses = |holder| Context {
        holder,
        verifier: root.did(),
        purpose: "ai",
        action: "infer",
        resource: "*",
        at: NOW + 5,
        trusted_roots: &[],
        time_proven: false,
    };

    let mut store = Store::open(&dir.0);
    assert!(
        store
            .device_added(&root, device.did(), DeviceKind::Browser, NOW)
            .unwrap()
    );
    assert!(grant.verify(&uses(device.did()), &store.signed).is_ok());
    assert!(
        !store
            .revoke_grants(&root, &[ID.to_owned()], NOW + 1)
            .unwrap()
    );
    assert!(
        !store
            .revoke_devices(&root, [(other.did().to_owned(), NOW + 2)], false, NOW + 2)
            .unwrap()
    );
    assert_eq!(
        grant.verify(&uses(device.did()), &store.signed),
        Err("revoked")
    );
    assert_eq!(
        other_grant.verify(&uses(other.did()), &store.signed),
        Err("revoked")
    );
    assert_eq!(
        store
            .signed
            .root(root.did())
            .unwrap()
            .latest()
            .unwrap()
            .sequence(),
        1
    );

    drop(store);
    let mut store = Store::open(&dir.0);
    assert!(store.fault().is_none());
    assert_eq!(
        grant.verify(&uses(device.did()), &store.signed),
        Err("revoked")
    );
    assert_eq!(
        other_grant.verify(&uses(other.did()), &store.signed),
        Err("revoked")
    );
    assert!(!store.issue_due(&root, NOW + ISSUE_INTERVAL - 1).unwrap());
    assert!(store.issue_due(&root, NOW + ISSUE_INTERVAL).unwrap());
    let stored = store.signed.root(root.did()).unwrap();
    assert_eq!(stored.latest().unwrap().sequence(), 2);
    assert_eq!(stored.revoked_grant_at(ID), Some(NOW + 1));
    assert_eq!(stored.revoked_device_at(other.did()), Some(NOW + 2));
    assert!(store.local[root.did()].queued.is_empty());
    drop(store);

    let store = Store::open(&dir.0);
    assert_eq!(
        grant.verify(&uses(device.did()), &store.signed),
        Err("revoked")
    );
    assert_eq!(
        other_grant.verify(&uses(other.did()), &store.signed),
        Err("revoked")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.0.join(FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn damaged_file_blocks_and_is_kept() {
    let dir = TestDir::new();
    let path = dir.0.join(FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let root = identity_from_seed([1; 32]);
    let newer = br#"{"payload":{"version":2},"checksum":""}"#;
    for bytes in [b"".as_slice(), b"{}", b"{malformed", b"null", newer] {
        std::fs::write(&path, bytes).unwrap();
        let mut store = Store::open(&dir.0);
        assert!(
            store
                .fault()
                .unwrap()
                .contains("Restore auth-state/records.json")
        );
        assert!(store.revoke_grants(&root, &[ID.to_owned()], NOW).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    std::fs::remove_file(&path).unwrap();
    let mut store = Store::open(&dir.0);
    store.revoke_grants(&root, &[ID.to_owned()], NOW).unwrap();
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["payload"]["local"] = serde_json::json!({});
    let corrupt = serde_json::to_vec(&file).unwrap();
    std::fs::write(&path, &corrupt).unwrap();
    assert!(Store::open(&dir.0).fault().unwrap().contains("checksum"));
    assert_eq!(std::fs::read(&path).unwrap(), corrupt);
}

struct Node {
    identity: Identity,
    store: Store,
    gossip: Gossip,
    known: BTreeSet<String>,
}

impl Node {
    fn new(seed: u8) -> Self {
        let identity = identity_from_seed([seed; 32]);
        Self {
            known: BTreeSet::from([identity.did().to_owned()]),
            identity,
            store: Store::default(),
            gossip: Gossip::default(),
        }
    }

    fn peer(&self) -> AuthenticatedPeer {
        AuthenticatedPeer::for_test(ROOM, self.identity.did())
    }

    fn know(&mut self, did: &str) {
        self.known.insert(did.to_owned());
    }

    fn receive(&mut self, peer: &AuthenticatedPeer, msg: Message, now: i64) -> Vec<Outbound> {
        let known: Vec<_> = self.known.iter().map(String::as_str).collect();
        self.gossip
            .receive(&mut self.store, self.identity.did(), &known, peer, msg, now)
    }

    fn establish(&mut self, peer: &AuthenticatedPeer, now: i64) -> Vec<Outbound> {
        let known: Vec<_> = self.known.iter().map(String::as_str).collect();
        self.gossip
            .established(&self.store.signed, self.identity.did(), &known, peer, now)
    }

    fn retry(&mut self, now: i64) -> Vec<Outbound> {
        self.gossip
            .retry(&self.store.signed, self.identity.did(), now)
    }

    fn latest(&self, root: &str) -> &State {
        self.store
            .signed
            .root(root)
            .and_then(RootState::latest)
            .unwrap()
    }

    fn put(&mut self, record: &State, now: i64) {
        let known: Vec<_> = self.known.iter().map(String::as_str).collect();
        self.store
            .signed
            .ingest(record.to_json().unwrap().as_bytes(), &known, now)
            .unwrap();
    }
}

fn pump(nodes: &mut [Node], from: usize, out: Vec<Outbound>, now: i64) {
    let mut wire: VecDeque<_> = out
        .into_iter()
        .map(|(peer, msg)| (from, peer, msg))
        .collect();
    let mut messages = 0;
    while let Some((from, to, msg)) = wire.pop_front() {
        messages += 1;
        assert!(messages < 100, "state exchange did not converge");
        let index = nodes
            .iter()
            .position(|node| node.identity.did() == to.did())
            .unwrap();
        let from_peer = nodes[from].peer();
        let msg = Message::decode(&msg.encode().unwrap()).unwrap();
        wire.extend(
            nodes[index]
                .receive(&from_peer, msg, now)
                .into_iter()
                .map(|(peer, reply)| (index, peer, reply)),
        );
    }
}

#[test]
fn partition_then_reconnect_converges_and_old_replay_is_inert() {
    let mut nodes = [Node::new(1), Node::new(2)];
    let a = nodes[0].peer();
    let b = nodes[1].peer();
    nodes[1].know(a.did());
    let first = issue(&nodes[0].identity, None, NOW, Revocations::default());
    nodes[0].put(&first, NOW);
    let out = nodes[0].establish(&b, NOW);
    pump(&mut nodes, 0, out, NOW);
    assert_eq!(nodes[1].latest(a.did()).sequence(), 1);

    let later = NOW + ISSUE_INTERVAL;
    let second = issue(&nodes[0].identity, Some(&first), later, revoked(ID, later));
    nodes[0].put(&second, later);
    assert_eq!(nodes[1].latest(a.did()).sequence(), 1);
    let reconnect = nodes[0].establish(&b, later);
    pump(&mut nodes, 0, reconnect, later);
    let before = serde_json::to_vec(&nodes[1].store.signed.snapshot().unwrap()).unwrap();
    assert!(
        nodes[1]
            .receive(&a, state_message([first.to_json().unwrap()]), later)
            .is_empty()
    );
    assert_eq!(nodes[1].latest(a.did()).digest(), second.digest());
    assert_eq!(
        nodes[1]
            .store
            .signed
            .root(a.did())
            .unwrap()
            .revoked_grant_at(ID),
        Some(later)
    );
    assert_eq!(
        serde_json::to_vec(&nodes[1].store.signed.snapshot().unwrap()).unwrap(),
        before
    );
}

#[test]
fn conflict_propagates_to_three_related_nodes_and_stops_issuance() {
    let mut nodes = [Node::new(1), Node::new(2), Node::new(3)];
    let a = nodes[0].peer();
    let b = nodes[1].peer();
    let c = nodes[2].peer();
    nodes[1].know(a.did());
    nodes[2].know(a.did());
    let presented = signed_grant(&nodes[0].identity, &nodes[1].identity, ID);
    nodes[1].gossip.share(&c, &presented, NOW);
    nodes[2].gossip.share(&b, &presented, NOW);

    let first = issue(&nodes[0].identity, None, NOW, Revocations::default());
    let fork = issue(&nodes[0].identity, None, NOW, revoked(ID, NOW));
    nodes[0].put(&first, NOW);
    nodes[1].put(&first, NOW);
    nodes[2].put(&fork, NOW);

    let out = nodes[1].establish(&a, NOW);
    pump(&mut nodes, 1, out, NOW);
    let out = nodes[2].establish(&b, NOW);
    pump(&mut nodes, 2, out, NOW);
    let out = nodes[1].establish(&c, NOW);
    pump(&mut nodes, 1, out, NOW);
    let other_id = "00000000000000000000000000000002";
    for node in &nodes {
        let stored = node.store.signed.root(a.did()).unwrap();
        let evidence: BTreeSet<_> = stored
            .conflict_evidence()
            .unwrap()
            .iter()
            .map(State::digest)
            .collect();
        assert_eq!(evidence, BTreeSet::from([first.digest(), fork.digest()]));
        assert_eq!(stored.revoked_grant_at(ID), Some(NOW));
    }

    let owner = &mut nodes[0];
    assert!(
        !owner
            .store
            .revoke_grants(
                &owner.identity,
                &[other_id.to_owned()],
                NOW + ISSUE_INTERVAL
            )
            .unwrap()
    );
    let stored = owner.store.signed.root(a.did()).unwrap();
    assert_eq!(stored.latest().unwrap().sequence(), 1);
    assert_eq!(
        stored.revoked_grant_at(other_id),
        Some(NOW + ISSUE_INTERVAL)
    );
}

#[test]
fn unknown_root_is_dropped_and_contact_records_are_not_disclosed() {
    let mut nodes = [Node::new(1), Node::new(2), Node::new(3)];
    let a = nodes[0].peer();
    let b = nodes[1].peer();
    let c = nodes[2].peer();
    let record = issue(&nodes[2].identity, None, NOW, Revocations::default());
    assert!(
        nodes[0]
            .receive(&b, state_message([record.to_json().unwrap()]), NOW)
            .is_empty()
    );
    assert!(nodes[0].store.signed.root(c.did()).is_none());
    nodes[0].know(c.did());
    nodes[0].put(&record, NOW);
    assert!(nodes[0].receive(&b, want(c.did()), NOW).is_empty());
    let disclosure = nodes[0].establish(&b, NOW);
    assert!(disclosure.iter().all(|(_, msg)| {
        !String::from_utf8(msg.encode().unwrap())
            .unwrap()
            .contains(c.did())
    }));
    let grants = signed_grant(&nodes[2].identity, &nodes[1].identity, ID);
    assert!(
        nodes[0]
            .store
            .signed
            .track_presented_grant(&grants, b.did(), &[a.did()], NOW)
            .is_ok()
    );
    nodes[0].gossip.share(&b, &grants, NOW);
    assert!(!nodes[0].receive(&b, want(c.did()), NOW).is_empty());
}

#[test]
fn rate_limited_old_records_are_requested_again() {
    let mut nodes = [Node::new(1), Node::new(2)];
    let a = nodes[0].peer();
    let b = nodes[1].peer();
    nodes[1].know(a.did());

    // Keep gaps between independently issued records. Each retained older record
    // contributes a revocation absent from the latest one.
    let ids: Vec<_> = (0..7).map(|n| format!("{n:032x}")).collect();
    for (index, id) in ids.iter().enumerate() {
        let mut previous = None;
        for _ in 0..index * 2 {
            previous = Some(issue(
                &nodes[0].identity,
                previous.as_ref(),
                NOW,
                Revocations::default(),
            ));
        }
        let record = issue(&nodes[0].identity, previous.as_ref(), NOW, revoked(id, NOW));
        nodes[0].put(&record, NOW);
    }

    let out = nodes[0].establish(&b, NOW);
    pump(&mut nodes, 0, out, NOW);
    assert_eq!(
        nodes[1]
            .store
            .signed
            .root(a.did())
            .unwrap()
            .revoked_grants()
            .len(),
        5
    );
    assert!(nodes[1].retry(NOW + ISSUE_INTERVAL - 1).is_empty());
    for minute in [1, 2] {
        let later = NOW + minute * ISSUE_INTERVAL;
        let retry = nodes[1].retry(later);
        assert_eq!(retry, vec![(a.clone(), want(a.did()))]);
        nodes[1].gossip.sent(&a, &retry[0].1, later);
        pump(&mut nodes, 1, retry, later);
        assert_eq!(
            nodes[1]
                .store
                .signed
                .root(a.did())
                .unwrap()
                .revoked_grants()
                .len(),
            5 + minute as usize
        );
    }
    assert!(nodes[1].retry(NOW + 3 * ISSUE_INTERVAL).is_empty());
}

#[test]
fn a_committed_successor_is_learned_without_transferring_trust() {
    let mut nodes = [Node::new(1), Node::new(2), Node::new(3)];
    let original = nodes[0].peer();
    let observer = nodes[1].peer();
    let successor = nodes[2].peer();
    nodes[1].know(original.did());
    let commitment = state::successor_commitment(successor.did()).unwrap();
    let old = state::issue(
        None,
        StateChanges {
            root: original.did(),
            next: Some(&commitment),
            predecessor: None,
            devices: &[],
            revocations: &Revocations::default(),
        },
        NOW,
        |bytes| nodes[0].identity.sign(bytes),
    )
    .unwrap();
    let successor_first = state::issue(
        None,
        StateChanges {
            root: successor.did(),
            next: None,
            predecessor: Some(&state::Predecessor {
                root: original.did().to_owned(),
                at: NOW + 1,
            }),
            devices: &[],
            revocations: &Revocations::default(),
        },
        NOW + 1,
        |bytes| nodes[2].identity.sign(bytes),
    )
    .unwrap();

    nodes[1].put(&old, NOW);
    nodes[2].put(&successor_first, NOW + 1);
    let summary = nodes[2].establish(&observer, NOW + 1);
    pump(&mut nodes, 2, summary, NOW + 1);
    assert_eq!(
        nodes[1].store.signed.retired_at(original.did()),
        Some(NOW + 1)
    );
    assert_eq!(
        nodes[1].latest(successor.did()).digest(),
        successor_first.digest()
    );
    assert!(!nodes[1].known.contains(successor.did()));
}

#[test]
fn rate_limit_is_shared_by_a_peers_routes() {
    let mut receiver = Node::new(1);
    let forwarder = Node::new(2);
    let normal_route = forwarder.peer();
    let other_route =
        AuthenticatedPeer::key_bound_for_test("another-dummy-room", forwarder.identity.did());

    for (index, seed) in [3, 4, 5].into_iter().enumerate() {
        let issuer = identity_from_seed([seed; 32]);
        receiver.know(issuer.did());
        let mut records = Vec::new();
        let mut previous = None;
        for _ in 0..4 {
            previous = Some(issue(
                &issuer,
                previous.as_ref(),
                NOW,
                Revocations::default(),
            ));
            records.push(previous.as_ref().unwrap().to_json().unwrap());
        }
        let route = if index < 2 {
            &normal_route
        } else {
            &other_route
        };
        receiver.receive(route, state_message(records.clone()), NOW);
        assert_eq!(
            receiver.latest(issuer.did()).sequence(),
            if index < 2 { 4 } else { 2 }
        );
        if index == 2 {
            receiver.receive(route, state_message(records), NOW + ISSUE_INTERVAL);
            assert_eq!(receiver.latest(issuer.did()).sequence(), 4);
        }
    }
}

#[test]
fn record_limit_uses_received_bytes() {
    let mut a = Node::new(1);
    let b = Node::new(2);
    let peer = b.peer();
    a.know(peer.did());
    let record = issue(&b.identity, None, NOW, Revocations::default());
    let raw = record.to_json().unwrap();
    let exact = format!("{raw}{}", " ".repeat(state::MAX_BYTES - raw.len()));
    a.receive(&peer, state_message([format!("{exact} ")]), NOW);
    assert!(a.store.signed.root(peer.did()).is_none());
    a.receive(&peer, state_message([exact]), NOW);
    assert_eq!(a.latest(peer.did()).digest(), record.digest());
}

#[test]
fn grants_are_routed_by_the_authenticated_did() {
    let own = identity_from_seed([1; 32]);
    let peer = identity_from_seed([2; 32]);
    let issuer = identity_from_seed([3; 32]);
    let presentation = signed_grant(&issuer, &peer, ID).to_json().unwrap();
    let delivery = signed_grant(&peer, &own, ID).to_json().unwrap();
    let wrong_issuer = signed_grant(&issuer, &own, ID).to_json().unwrap();
    let wrong_audience = signed_grant(&peer, &issuer, ID).to_json().unwrap();
    let received = vec![
        presentation.clone(),
        delivery.clone(),
        wrong_issuer,
        wrong_audience,
        "{}".to_owned(),
    ];
    assert_eq!(
        super::routed_grants(received, own.did(), peer.did()),
        vec![presentation, delivery]
    );
}

#[test]
fn a_takeover_is_saved_once_and_later_records_keep_it() {
    let dir = TestDir::new();
    let previous = identity_from_seed([1; 32]);
    let spare = identity_from_seed([2; 32]);
    let device = identity_from_seed([3; 32]);
    let mut store = Store::open(&dir.0);
    assert!(store.succeed(&spare, previous.did(), NOW + 1, NOW).is_err());
    store.succeed(&spare, previous.did(), NOW - 5, NOW).unwrap();
    let first = store.signed.root(spare.did()).unwrap().latest().unwrap();
    let first = first.clone();
    assert_eq!((first.sequence(), first.next()), (1, None));

    let mut store = Store::open(&dir.0);
    let again = store.succeed(&spare, previous.did(), NOW, NOW + 9).unwrap();
    assert_eq!(again, NOW - 5);
    assert!(store.succeed(&spare, device.did(), NOW, NOW).is_err());
    let root = store.signed.root(spare.did()).unwrap();
    assert_eq!(root.latest().unwrap().digest(), first.digest());
    assert!(root.conflict_evidence().is_none());

    let later = NOW + ISSUE_INTERVAL;
    store
        .device_added(&spare, device.did(), DeviceKind::Native, later)
        .unwrap();
    let store = Store::open(&dir.0);
    let latest = store.signed.root(spare.did()).unwrap().latest().unwrap();
    assert_eq!(latest.sequence(), 2);
    assert_eq!(latest.predecessor(), first.predecessor());
}

#[test]
fn takeover_needs_a_commitment_that_names_the_spare() {
    super::init_for_test();
    let old = crate::identity::for_test();
    let spare = crate::identity::for_test();
    let other = crate::identity::for_test();
    let unknown = super::takeover(spare.did(), old.did()).unwrap();
    assert!(!unknown.warnings.is_empty());
    super::commit_next(&old, spare.did()).unwrap();
    super::device_added(&old, other.did(), DeviceKind::Native).unwrap();
    assert!(super::takeover(other.did(), old.did()).is_err());
    let plan = super::takeover(spare.did(), old.did()).unwrap();
    assert!(plan.warnings.is_empty());
    assert_eq!(plan.devices[0]["did"], other.did());
}

#[test]
fn a_successor_is_given_the_records_of_the_root_it_took_over() {
    let mut nodes = [Node::new(1), Node::new(2), Node::new(3)];
    let original = nodes[0].peer();
    let observer = nodes[1].peer();
    let successor = nodes[2].peer();
    nodes[1].know(original.did());
    nodes[2].know(original.did());
    let commitment = state::successor_commitment(successor.did()).unwrap();
    let issue_first = |node: &Node, next: Option<&str>, pred: Option<&state::Predecessor>| {
        state::issue(
            None,
            StateChanges {
                root: node.identity.did(),
                next,
                predecessor: pred,
                devices: &[],
                revocations: &Revocations::default(),
            },
            NOW,
            |bytes| node.identity.sign(bytes),
        )
        .unwrap()
    };
    let old = issue_first(&nodes[0], Some(&commitment), None);
    let pred = state::Predecessor {
        root: original.did().to_owned(),
        at: NOW,
    };
    let new = issue_first(&nodes[2], None, Some(&pred));
    nodes[1].put(&old, NOW);
    nodes[2].put(&new, NOW);
    let summary = nodes[2].establish(&observer, NOW);
    pump(&mut nodes, 2, summary, NOW);
    assert_eq!(nodes[2].latest(original.did()).digest(), old.digest());
}

/// An old root that listed a device and committed to its successor, and the
/// successor's first record.
fn takeover_records(old: &Identity, new: &Identity, device: &str, at: i64) -> (State, State) {
    let commitment = state::successor_commitment(new.did()).unwrap();
    let devices = [state::Device {
        did: device.to_owned(),
        kind: DeviceKind::Native,
        added: at,
    }];
    let pred = state::Predecessor {
        root: old.did().to_owned(),
        at,
    };
    let first = |identity: &Identity, next, predecessor, devices| {
        let changes = StateChanges {
            root: identity.did(),
            next,
            predecessor,
            devices,
            revocations: &Revocations::default(),
        };
        state::issue(None, changes, at, |bytes| identity.sign(bytes)).unwrap()
    };
    (
        first(old, Some(&commitment), None, &devices),
        first(new, None, Some(&pred), &[]),
    )
}

fn have(record: &State) -> Message {
    let json = serde_json::json!({"t": "mist-auth", "v": 1, "type": "have", "states": [
        {"root": record.root(), "seq": record.sequence(), "digest": record.digest(), "conflict": []}
    ]});
    Message::decode(json.to_string().as_bytes()).unwrap()
}

/// mistseed announces the old root's record but never sends it unasked.
#[test]
fn a_new_root_lists_devices_from_a_peer_that_only_announces() {
    super::init_for_test();
    let (old, new) = (crate::identity::for_test(), crate::identity::for_test());
    let device = crate::identity::for_test();
    let at = super::now();
    let (record, _) = takeover_records(&old, &new, device.did(), at);
    super::issue_succession(&new, old.did(), Some(at)).unwrap();
    assert!(super::restorable(new.did()).unwrap().0.is_empty());

    let peer = AuthenticatedPeer::for_test(ROOM, device.did());
    let mut gossip = Gossip::default();
    let mut receive = |message| {
        let known = super::known_roots(new.did());
        let known: Vec<_> = known.iter().map(String::as_str).collect();
        let store = &mut super::service().store;
        gossip.receive(store, new.did(), &known, &peer, message, at)
    };
    assert_eq!(
        receive(have(&record)),
        [(peer.clone(), want(old.did()))],
        "asks for the announced record"
    );
    receive(state_message([record.to_json().unwrap()]));
    let (devices, _) = super::restorable(new.did()).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].did, device.did());
}

#[test]
fn rate_limited_records_of_the_old_root_are_requested_again() {
    let mut nodes = [Node::new(1), Node::new(2), Node::new(3)];
    let (old, observer) = (nodes[0].peer(), nodes[1].peer());
    let (_, first) = takeover_records(&nodes[0].identity, &nodes[2].identity, observer.did(), NOW);
    let new = &mut nodes[2];
    new.put(&first, NOW);
    new.know(old.did());
    let records: Vec<_> = (0..6)
        .map(|n| {
            let revoked = revoked(&format!("{n:032x}"), NOW);
            let record = issue(&nodes[0].identity, None, NOW, revoked);
            record.to_json().unwrap()
        })
        .collect();
    nodes[2].receive(&observer, state_message(records), NOW);
    let later = NOW + ISSUE_INTERVAL;
    assert_eq!(nodes[2].retry(later), [(observer, want(old.did()))]);
}

/// `fixtures/auth-message-v1.json` is a copy from the protocol repository
/// (`docs/data-contracts/test-vectors/`).
fn vectors(kind: &str) -> Vec<serde_json::Value> {
    let mut file: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/auth-message-v1.json")).unwrap();
    let serde_json::Value::Array(mut cases) = file["cases"].take() else {
        panic!("no cases");
    };
    cases.retain(|case| case["kind"] == kind);
    cases
}

fn sent_digests(out: Vec<Outbound>) -> serde_json::Value {
    use sha2::{Digest, Sha256};
    let mut sends = std::collections::BTreeMap::<String, BTreeSet<String>>::new();
    for (_, message) in out {
        let Message::State { records, .. } = message else {
            continue;
        };
        for raw in records {
            let doc = mist_auth::canonical::parse(raw.as_bytes()).unwrap();
            let bytes = mist_auth::canonical::serialize(&doc).unwrap();
            sends
                .entry(doc["root"].as_str().unwrap().to_owned())
                .or_default()
                .insert(hex::encode(Sha256::digest(bytes)));
        }
    }
    serde_json::json!(sends)
}

#[test]
fn takeover_vectors() {
    let cases = vectors("takeover");
    assert_eq!(cases.len(), 10);
    for case in cases {
        let (id, input) = (&case["id"], &case["input"]);
        let now = input["now"].as_i64().unwrap();
        let mut node = Node::new(99);
        let own = node.identity.did().to_owned();
        let roots = input["knownRoots"].as_array().unwrap();
        node.known = roots.iter().map(|r| r.as_str().unwrap().into()).collect();
        let known: Vec<_> = node.known.iter().map(String::as_str).collect();
        let mut old_roots = BTreeSet::new();
        for raw in input["records"].as_array().unwrap() {
            let raw = raw.as_str().unwrap();
            node.store
                .signed
                .ingest(raw.as_bytes(), &known, now)
                .unwrap();
            let doc: serde_json::Value = serde_json::from_str(raw).unwrap();
            old_roots.extend(doc["pred"]["root"].as_str().map(str::to_owned));
        }
        assert!(!node.known.contains(&own));
        let peer = AuthenticatedPeer::for_test(ROOM, input["peer"].as_str().unwrap());
        let expected = &case["expected"]["sends"];
        assert_eq!(&sent_digests(node.establish(&peer, now)), expected, "{id}");
        // Later requests get the same. A peer may always ask for its own root.
        for root in old_roots.iter().filter(|root| *root != peer.did()) {
            let out = node.receive(&peer, want(root), now);
            assert_eq!(&sent_digests(out), expected, "{id}");
        }
    }
}

#[test]
fn message_shape_vectors() {
    for case in vectors("parse") {
        let input = &case["input"];
        let mut message = input["message"].as_str().unwrap().as_bytes().to_vec();
        if let Some(size) = input["padTo"].as_u64() {
            message.resize(size as usize, b' ');
        }
        let accepted = Message::decode(&message).is_some();
        assert_eq!(accepted, case["expected"]["accepted"], "{}", case["id"]);
    }
}
