use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};

use crate::{
    DAY, Result, canonical, did,
    grant::{self, Context, Grant, IssueParams, Period, Purpose, Relationship, UsageLimit},
    state::{
        self, Device, DeviceKind, DeviceRevocation, GrantRevocation, Outcome, Predecessor,
        Revocations, State, StateChanges, StateStore,
    },
};

const ID: &str = "12345678901234567890123456789012";
const CHILD_ID: &str = "12345678901234567890123456789013";

struct Actor {
    key: SigningKey,
    did: String,
}

impl Actor {
    fn new(seed: u32) -> Self {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&seed.to_be_bytes());
        let key = SigningKey::from_bytes(&bytes);
        let did = did::from_key(&key.verifying_key()).unwrap();
        Self { key, did }
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.key.sign(message).to_bytes().to_vec()
    }

    fn grant<'a>(&'a self, audience: &'a Actor) -> IssueParams<'a> {
        IssueParams {
            id: ID,
            issuer: &self.did,
            audience: &audience.did,
            relationship: Relationship::Device,
            purpose: Purpose::Ai,
            actions: &["infer"],
            resource: "*",
            nbf: 0,
            exp: DAY,
            parent: None,
            verifiers: None,
            limit: None,
        }
    }

    fn empty_state(&self, previous: Option<&State>, now: i64) -> State {
        state::issue(
            previous,
            StateChanges {
                root: &self.did,
                next: None,
                predecessor: None,
                devices: &[],
                revocations: &Revocations::default(),
            },
            now,
            |message| self.sign(message),
        )
        .unwrap()
    }

    fn ingest(&self, store: &mut StateStore, state: &State, now: i64) -> Outcome {
        store
            .ingest(state.to_json().unwrap().as_bytes(), &[&self.did], now)
            .unwrap()
            .outcome
    }
}

fn restore(store: &StateStore) -> StateStore {
    let bytes = serde_json::to_vec(&store.snapshot().unwrap()).unwrap();
    StateStore::restore(serde_json::from_slice(&bytes).unwrap()).unwrap()
}

fn sign_value(actor: &Actor, mut value: Value, domain: &str) -> String {
    let message = canonical::signing_string(domain, &value, "sig").unwrap();
    value["sig"] = json!(did::encode_signature(&actor.key.sign(message.as_bytes())));
    canonical::serialize(&value).unwrap()
}

#[test]
fn grant_issue_verify_and_meter_chain() {
    let alice = Actor::new(1);
    let bob = Actor::new(2);
    let laptop = Actor::new(3);
    let parent_limit = UsageLimit {
        period: Period::Day,
        max_requests: Some(5),
        max_output_chars: None,
        max_stored_bytes: None,
    };
    let child_limit = UsageLimit {
        max_requests: Some(3),
        max_output_chars: Some(20),
        ..parent_limit
    };
    let parent = grant::issue(
        IssueParams {
            relationship: Relationship::Guest,
            limit: Some(parent_limit),
            ..alice.grant(&bob)
        },
        |message| alice.sign(message),
    )
    .unwrap();
    let child = grant::issue(
        IssueParams {
            id: CHILD_ID,
            parent: Some(&parent),
            exp: DAY / 2,
            limit: Some(child_limit),
            verifiers: Some(&[&alice.did]),
            ..bob.grant(&laptop)
        },
        |message| bob.sign(message),
    )
    .unwrap();

    let raw = child.to_json().unwrap();
    let ctx = Context {
        at: 1,
        time_proven: false,
        holder: &laptop.did,
        verifier: &alice.did,
        purpose: Purpose::Ai.as_str(),
        action: "infer",
        resource: "*",
        trusted_roots: &[&alice.did],
    };
    let identity = grant::verify(raw.as_bytes(), &ctx, &StateStore::default()).unwrap();
    assert_eq!(identity.holder, laptop.did);
    assert_eq!(identity.person, bob.did);
    assert_eq!(identity.authority, alice.did);
    let parsed = grant::check_shape(raw.as_bytes()).unwrap();
    assert_eq!(
        parsed.limits().collect::<Vec<_>>(),
        [
            grant::MeteringLimit {
                issuer: &bob.did,
                id: CHILD_ID,
                limit: child_limit
            },
            grant::MeteringLimit {
                issuer: &alice.did,
                id: ID,
                limit: parent_limit
            },
        ]
    );
    assert_eq!(
        grant::issue(
            IssueParams {
                parent: Some(&parent),
                ..bob.grant(&laptop)
            },
            |_| panic!("issuance must reject dropped parent limit before signing")
        )
        .unwrap_err(),
        "attenuation"
    );
    assert_eq!(
        grant::verify(
            raw.as_bytes(),
            &Context {
                resource: "/",
                ..ctx
            },
            &StateStore::default()
        ),
        Err("resource")
    );
}

#[test]
fn grant_issue_rejects_overlong_lifetimes_and_invalid_actions() {
    let alice = Actor::new(1);
    let bob = Actor::new(2);
    for purpose in [
        Purpose::Chat,
        Purpose::Profile,
        Purpose::Ai,
        Purpose::Escrow,
        Purpose::Tunnel,
        Purpose::FileSign,
        Purpose::Agreement,
    ] {
        assert!(purpose.default_lifetime_ms() <= purpose.max_lifetime_ms());
        // chat and profile keep a device recognised for 14 days by default,
        // so a daemon stopped for a fortnight does not turn it into a stranger.
        let expected_default = match purpose {
            Purpose::Chat | Purpose::Profile => 14 * crate::DAY,
            Purpose::Tunnel | Purpose::Agreement => crate::DAY,
            _ => 7 * crate::DAY,
        };
        assert_eq!(purpose.default_lifetime_ms(), expected_default);
        assert_eq!(
            purpose.browser_default(),
            grant::BROWSER_DEFAULT.contains(&purpose)
        );
        let params = IssueParams {
            purpose,
            actions: &purpose.actions()[..1],
            exp: purpose.max_lifetime_ms() + 1,
            ..alice.grant(&bob)
        };
        assert_eq!(
            grant::issue(params, |_| panic!("overlong grant signed")).unwrap_err(),
            "lifetime"
        );
    }
    let params = IssueParams {
        actions: &["unknown"],
        ..alice.grant(&bob)
    };
    assert_eq!(
        grant::issue(params, |_| panic!("grant with unknown action signed")).unwrap_err(),
        "unknown-action"
    );
    let params = IssueParams {
        purpose: Purpose::Chat,
        relationship: Relationship::Guest,
        actions: &["post"],
        ..alice.grant(&bob)
    };
    assert_eq!(
        grant::issue(params, |_| panic!("invalid relationship signed")).unwrap_err(),
        "rel"
    );
}

#[test]
fn state_issue_carries_revocations_and_rejects_commitment_changes() {
    let alice = Actor::new(1);
    let phone = Actor::new(2);
    let next = state::successor_commitment(&Actor::new(3).did).unwrap();
    let first = state::issue(
        None,
        StateChanges {
            root: &alice.did,
            next: Some(&next),
            predecessor: None,
            devices: &[],
            revocations: &Revocations {
                devices: vec![DeviceRevocation {
                    did: phone.did.clone(),
                    at: 9,
                }],
                grants: vec![GrantRevocation {
                    id: ID.to_owned(),
                    at: 8,
                }],
            },
        },
        10,
        |message| alice.sign(message),
    )
    .unwrap();
    let second = state::issue(
        Some(&first),
        StateChanges {
            root: &alice.did,
            next: None,
            predecessor: None,
            devices: &[],
            revocations: &Revocations {
                devices: vec![DeviceRevocation {
                    did: phone.did.clone(),
                    at: 11,
                }],
                grants: vec![GrantRevocation {
                    id: ID.to_owned(),
                    at: 7,
                }],
            },
        },
        11,
        |message| alice.sign(message),
    )
    .unwrap();
    let parsed = State::parse(second.to_json().unwrap().as_bytes()).unwrap();
    assert_eq!(parsed.sequence(), 2);
    assert_eq!(parsed.previous_digest(), Some(first.digest()));
    assert_eq!(parsed.next(), Some(next.as_str()));
    assert_eq!(parsed.revocations().devices[0].at, 9);
    assert_eq!(parsed.revocations().grants[0].at, 7);
    let mut store = StateStore::default();
    assert_eq!(alice.ingest(&mut store, &first, 10), Outcome::Updated);
    assert_eq!(alice.ingest(&mut store, &second, 11), Outcome::Updated);

    let changed = state::successor_commitment(&Actor::new(4).did).unwrap();
    assert_eq!(
        state::issue(
            Some(&second),
            StateChanges {
                root: &alice.did,
                next: Some(&changed),
                predecessor: None,
                devices: &[],
                revocations: &Revocations::default(),
            },
            12,
            |_| panic!("changed commitment signed")
        )
        .unwrap_err(),
        "conflict"
    );
    assert_eq!(
        state::issue(
            Some(&second),
            StateChanges {
                root: &alice.did,
                next: None,
                predecessor: None,
                devices: &[Device {
                    did: phone.did,
                    kind: DeviceKind::Native,
                    added: 10
                }],
                revocations: &Revocations::default(),
            },
            12,
            |_| panic!("revoked device listed")
        )
        .unwrap_err(),
        "schema"
    );
}

#[test]
fn restoration_retains_evicted_revocations_and_conflicting_succession() {
    let alice = Actor::new(1);
    let next = Actor::new(2);
    let other = Actor::new(3);
    let phone = Actor::new(4);
    let genesis = |successor: &Actor, revocations: &Revocations| {
        state::issue(
            None,
            StateChanges {
                root: &alice.did,
                next: Some(&state::successor_commitment(&successor.did).unwrap()),
                predecessor: None,
                devices: &[],
                revocations,
            },
            10,
            |message| alice.sign(message),
        )
        .unwrap()
    };
    let clean = genesis(&next, &Revocations::default());
    let fork = genesis(
        &other,
        &Revocations {
            devices: vec![DeviceRevocation {
                did: phone.did.clone(),
                at: 9,
            }],
            grants: vec![GrantRevocation {
                id: ID.to_owned(),
                at: 8,
            }],
        },
    );

    let mut store = StateStore::default();
    assert_eq!(alice.ingest(&mut store, &clean, 10), Outcome::Updated);
    assert_eq!(alice.ingest(&mut store, &fork, 10), Outcome::Conflict);
    let mut alice_latest = clean.clone();
    for i in 1..=state::MAX_RECORDS + 1 {
        alice_latest = alice.empty_state(Some(&alice_latest), 10 + 3_600_000 * i as i64);
        assert_eq!(
            alice.ingest(&mut store, &alice_latest, alice_latest.timestamp()),
            Outcome::Updated
        );
    }
    assert_eq!(
        store
            .root(&alice.did)
            .unwrap()
            .latest_usable(10)
            .map(State::sequence),
        None
    );
    let succeeded = |successor: &Actor, at| {
        state::issue(
            None,
            StateChanges {
                root: &successor.did,
                next: None,
                predecessor: Some(&Predecessor {
                    root: alice.did.clone(),
                    at,
                }),
                devices: &[],
                revocations: &Revocations::default(),
            },
            100,
            |message| successor.sign(message),
        )
        .unwrap()
    };
    let next_record = succeeded(&next, 70);
    let earlier_next = succeeded(&next, 40);
    let other_record = succeeded(&other, 90);
    for record in [&next_record, &earlier_next, &other_record] {
        store
            .ingest(record.to_json().unwrap().as_bytes(), &[], 100)
            .unwrap();
    }

    let mut store = restore(&store);
    assert_eq!(store.retired_at(&alice.did), Some(40));
    assert_eq!(store.successors(&alice.did).count(), 2);
    let root = store.root(&alice.did).unwrap();
    let evidence = root.conflict_evidence().unwrap();
    assert_eq!(evidence[0].digest(), clean.digest());
    assert_eq!(evidence[1].digest(), fork.digest());
    assert_eq!(root.latest().unwrap().digest(), alice_latest.digest());
    assert_eq!(alice.ingest(&mut store, &fork, 100), Outcome::Duplicate);
    let oldest = sign_value(
        &alice,
        json!({
            "t": "mist-state", "v": 1, "root": alice.did, "seq": 1, "ts": 1,
            "prev": null, "next": clean.next(), "pred": null, "devices": [],
            "revoked": {"devices": [], "grants": []},
        }),
        state::DOMAIN,
    );
    assert_eq!(
        store
            .ingest(oldest.as_bytes(), &[&alice.did], 100)
            .unwrap()
            .outcome,
        Outcome::Stale
    );
    let newer = alice.empty_state(Some(&alice_latest), alice_latest.timestamp() + 1);
    assert_eq!(
        alice.ingest(&mut store, &newer, newer.timestamp()),
        Outcome::Updated
    );
    let root = store.root(&alice.did).unwrap();
    assert_eq!(root.revoked_device_at(&phone.did), Some(9));
    assert_eq!(root.revoked_grant_at(ID), Some(8));

    let mut corrupt = serde_json::to_value(store.snapshot().unwrap()).unwrap();
    corrupt["roots"].as_array_mut().unwrap().pop();
    assert!(StateStore::restore(serde_json::from_value(corrupt).unwrap()).is_err());

    let guest = Actor::new(9);
    let grant = grant::issue(
        IssueParams {
            relationship: Relationship::Guest,
            ..guest.grant(&alice)
        },
        |message| guest.sign(message),
    )
    .unwrap();
    assert_eq!(
        grant.verify(
            &Context {
                at: 1,
                time_proven: false,
                holder: &alice.did,
                verifier: &guest.did,
                purpose: "ai",
                action: "infer",
                resource: "*",
                trusted_roots: &[&guest.did],
            },
            &store
        ),
        Err("revoked")
    );
}

#[test]
fn revocation_overflow_survives_restart_and_fails_closed() {
    let alice = Actor::new(1);
    let phone = Actor::new(2);
    let grant = grant::issue(
        IssueParams {
            purpose: Purpose::FileSign,
            actions: &["sign"],
            ..alice.grant(&phone)
        },
        |message| alice.sign(message),
    )
    .unwrap();
    let ctx = Context {
        at: 1,
        time_proven: true,
        holder: &phone.did,
        verifier: &alice.did,
        purpose: "file-sign",
        action: "sign",
        resource: "*",
        trusted_roots: &[],
    };
    let mut devices: Vec<_> = (10..10 + state::MAX_STORED_REVOCATIONS as u32 + 1)
        .map(|seed| json!({"did": Actor::new(seed).did, "at": 2}))
        .collect();
    devices.sort_unstable_by(|a, b| a["did"].as_str().cmp(&b["did"].as_str()));
    let grants: Vec<_> = (0..=state::MAX_STORED_REVOCATIONS)
        .map(|id| json!({"id": format!("{id:032x}"), "at": 2}))
        .collect();

    for (category, records, cap) in [
        ("devices", devices, state::MAX_DEVICE_REVOCATIONS),
        ("grants", grants, state::MAX_GRANT_REVOCATIONS),
    ] {
        let mut store = StateStore::default();
        let mut previous = None;
        for (index, chunk) in records.chunks(cap).enumerate() {
            let mut revoked = json!({"devices": [], "grants": []});
            revoked[category] = json!(chunk);
            let raw = sign_value(
                &alice,
                json!({
                    "t": "mist-state", "v": 1, "root": alice.did, "seq": index + 1, "ts": 2,
                    "prev": previous, "next": null, "pred": null, "devices": [], "revoked": revoked,
                }),
                state::DOMAIN,
            );
            let ingested = store.ingest(raw.as_bytes(), &[&alice.did], 2).unwrap();
            assert_eq!(ingested.outcome, Outcome::Updated);
            previous = Some(ingested.digest);
            if index < state::MAX_STORED_REVOCATIONS / cap {
                assert!(grant.verify(&ctx, &store).is_ok());
            }
        }
        let store = restore(&store);
        let root = store.root(&alice.did).unwrap();
        assert!(root.revocation_overflow());
        assert!(root.conflict_evidence().is_none());
        assert_eq!(
            root.revoked_devices().len() + root.revoked_grants().len(),
            state::MAX_STORED_REVOCATIONS
        );
        assert_eq!(grant.verify(&ctx, &store), Err("revoked"));
    }
}

#[test]
fn provisional_roots_are_admitted_atomically_and_expire_after_restore() {
    let holder = Actor::new(1);
    let mut store = StateStore::default();
    let now = 1;
    let track = |store: &mut StateStore, seed| -> Result<Grant> {
        let actor = Actor::new(seed);
        let grant = grant::issue(actor.grant(&holder), |message| actor.sign(message))?;
        store.track_presented_grant(&grant, &holder.did, &[], now)?;
        Ok(grant)
    };
    for seed in 2..2 + state::MAX_PROVISIONAL_ROOTS as u32 {
        track(&mut store, seed).unwrap();
    }
    assert_eq!(track(&mut store, 500).unwrap_err(), "provisional-limit");
    assert_eq!(store.roots().count(), state::MAX_PROVISIONAL_ROOTS);
    assert!(store.root(&Actor::new(500).did).is_none());

    let body = Actor::new(2).empty_state(None, now).to_json().unwrap();
    let unknown = Actor::new(501).empty_state(None, now).to_json().unwrap();
    let mut store = restore(&store);
    assert_eq!(
        store.ingest(unknown.as_bytes(), &[], now),
        Err("unknown-root")
    );
    assert_eq!(
        store.ingest(body.as_bytes(), &[], DAY - 1).unwrap().outcome,
        Outcome::Updated
    );
    assert_eq!(store.ingest(body.as_bytes(), &[], DAY), Err("unknown-root"));
    store.prune_expired(DAY, &[]);
    assert_eq!(store.roots().count(), 0);
}

#[test]
fn malformed_input_and_deep_json_are_rejected_without_panics() {
    let alice = Actor::new(1);
    let phone = Actor::new(2);
    let mut store = StateStore::default();
    let ctx = Context {
        at: i64::MIN,
        time_proven: false,
        holder: &phone.did,
        verifier: &alice.did,
        purpose: "ai",
        action: "infer",
        resource: "*",
        trusted_roots: &[],
    };
    let grant = grant::issue(alice.grant(&phone), |message| alice.sign(message)).unwrap();
    let state = alice.empty_state(None, 1);
    let grant = grant.to_json().unwrap();
    let state = state.to_json().unwrap();

    let deep = format!("{}0{}", "[".repeat(1000), "]".repeat(1000));
    let too_wide = vec![0; state::MAX_BYTES + 1];
    assert_eq!(canonical::parse(deep.as_bytes()), Err("depth"));
    assert_eq!(canonical::parse(b"1.0x"), Err("syntax"));
    assert_eq!(canonical::parse(b"1e1000"), Err("number"));
    assert_eq!(grant::check_shape(&too_wide).unwrap_err(), "size");
    assert_eq!(store.ingest(&too_wide, &[], 0), Err("size"));

    let mut seed = 123_453_u32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for original in [
        grant.as_bytes(),
        state.as_bytes(),
        r#"["🌀", "\ud800\udc00", -30, false]"#.as_bytes(),
    ] {
        for _ in 0..768 {
            let mut input = original.to_vec();
            match random() % 3 {
                0 => input.truncate(random() as usize % input.len()),
                1 => {
                    let index = random() as usize % input.len();
                    input[index] = random() as u8;
                }
                _ => {
                    let index = random() as usize % input.len();
                    input.insert(index, random() as u8);
                }
            }
            let _ = canonical::parse(&input).and_then(|value| canonical::serialize(&value));
            let _ = grant::verify(&input, &ctx, &store);
            let _ = State::parse(&input);
            let _ = store.ingest(&input, &[&alice.did], 0);
        }
    }
}

#[test]
fn did_rejects_weak_and_noncanonical_encodings() {
    let encoded = |bytes: [u8; 32]| {
        let mut raw = [0; 34];
        raw[..2].copy_from_slice(&[0xed, 1]);
        raw[2..].copy_from_slice(&bytes);
        format!("did:key:z{}", bs58::encode(raw).into_string())
    };
    let mut identity = [0; 32];
    identity[0] = 1;
    let mut noncanonical = [0xff; 32];
    noncanonical[0] = 0xed;
    noncanonical[31] = 0x7f;
    for did in [encoded(identity), encoded(noncanonical)] {
        assert_eq!(did::verifying_key(&did), Err("schema"));
    }
    let signer = Actor::new(1);
    assert!(did::verify(&signer.did, b"text", &signer.sign(b"text")).is_ok());
    assert_eq!(
        did::verify(&signer.did, b"changed", &signer.sign(b"text")),
        Err("signature")
    );
}

#[test]
fn succession_survives_temporary_admission_in_both_orders() {
    let old = Actor::new(1);
    let next = Actor::new(2);
    let holder = Actor::new(3);
    let grant = grant::issue(next.grant(&holder), |message| next.sign(message)).unwrap();
    let prior = state::issue(
        None,
        StateChanges {
            root: &old.did,
            next: Some(&state::successor_commitment(&next.did).unwrap()),
            predecessor: None,
            devices: &[],
            revocations: &Revocations::default(),
        },
        2,
        |message| old.sign(message),
    )
    .unwrap()
    .to_json()
    .unwrap();
    let successor = state::issue(
        None,
        StateChanges {
            root: &next.did,
            next: None,
            predecessor: Some(&Predecessor {
                root: old.did.clone(),
                at: 2,
            }),
            devices: &[],
            revocations: &Revocations::default(),
        },
        2,
        |message| next.sign(message),
    )
    .unwrap()
    .to_json()
    .unwrap();
    for records in [[&prior, &successor], [&successor, &prior]] {
        let mut store = StateStore::default();
        store
            .track_presented_grant(&grant, &holder.did, &[&old.did], 1)
            .unwrap();
        for record in records {
            store.ingest(record.as_bytes(), &[&old.did], 2).unwrap();
        }
        let mut store = restore(&store);
        store.prune_expired(DAY, &[&old.did]);
        assert_eq!(store.retired_at(&old.did), Some(2));
        assert_eq!(
            store.successors(&old.did).collect::<Vec<_>>(),
            [(&*next.did, 2)]
        );
    }
}

#[test]
fn store_does_not_evict_existing_roots_at_capacity() {
    let mut store = StateStore::default();
    for seed in 0..state::MAX_ROOTS as u32 {
        let actor = Actor::new(seed);
        let state = actor.empty_state(None, 1);
        assert_eq!(actor.ingest(&mut store, &state, 1), Outcome::Updated);
    }
    let extra = Actor::new(state::MAX_ROOTS as u32);
    let extra_state = extra.empty_state(None, 1).to_json().unwrap();
    assert_eq!(
        store.ingest(extra_state.as_bytes(), &[&extra.did], 1),
        Err("root-limit")
    );
    assert_eq!(store.roots().count(), state::MAX_ROOTS);
    assert!(store.root(&Actor::new(0).did).is_some());
    assert!(store.root(&extra.did).is_none());
}
