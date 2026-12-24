use super::*;
use crate::authz::{AccessMode, Action, LimitOverride, Rule};
use chrono::Duration;
use mist_auth::state::{self, Device, GrantRevocation, Revocations, StateChanges};

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_793_664_000_000).unwrap()
}

fn ids() -> (Identity, Identity, Identity) {
    (
        crate::identity::for_test(),
        crate::identity::for_test(),
        crate::identity::for_test(),
    )
}

fn grant(
    issuer: &Identity,
    leaf: &Identity,
    purpose: Purpose,
    rel: Relationship,
    parent: Option<&Grant>,
    limit: Option<UsageLimit>,
) -> Grant {
    grant::issue(
        IssueParams {
            id: &crate::net::peer_auth::fresh_nonce(),
            issuer: issuer.did(),
            audience: leaf.did(),
            purpose,
            actions: &[purpose.actions()[0]],
            relationship: rel,
            resource: parent.map_or("*", |p| p.links()[0].resource.as_str()),
            nbf: now().timestamp_millis(),
            exp: (now() + Duration::hours(1)).timestamp_millis(),
            parent,
            verifiers: None,
            limit,
        },
        |bytes| issuer.sign(bytes),
    )
    .unwrap()
}

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mistl-grants-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn service(local: &Identity) -> Store {
    let mut store = Store {
        local_did: Some(local.did().into()),
        ..Store::default()
    };
    store.policy.ai.mode = AccessMode::Allowlist;
    store.policy.escrow.mode = AccessMode::Allowlist;
    store
}

fn rule(identity: &Identity) -> Rule {
    Rule {
        subject: identity.did().into(),
        ..Rule::default()
    }
}

fn peer(identity: &Identity) -> AuthenticatedPeer {
    AuthenticatedPeer::for_test("room/a", identity.did())
}

fn principal(identity: &Identity) -> Principal {
    Principal::from(&peer(identity).into())
}

fn present(store: &mut Store, grant: &Grant, sender: &Identity) {
    let peer = peer(sender);
    signed_for(grant, peer.did()).unwrap();
    store
        .caps
        .insert_presented(peer.node(), grant.clone(), true);
}

fn req(purpose: Purpose, action: &'static str, resource: &'static str) -> Request<'static> {
    Request {
        purpose,
        action,
        resource,
        now: now(),
        owner: None,
        grants_available: true,
    }
}

fn allow_ai(
    store: &mut Store,
    principal: Principal,
    states: &StateStore,
    now: DateTime<Utc>,
) -> Result<super::super::Authorized, super::super::Denied> {
    store.authorize_peer_owned(
        Service::Ai,
        Action::Infer,
        principal,
        Request {
            now,
            ..req(Purpose::Ai, "infer", "*")
        },
        states,
        0,
    )
}

fn ingest(
    states: &mut StateStore,
    issuer: &Identity,
    devices: &[Device],
    revocations: &Revocations,
    ts: DateTime<Utc>,
) -> state::State {
    let record = state::issue(
        states.root(issuer.did()).and_then(state::RootState::latest),
        StateChanges {
            root: issuer.did(),
            next: None,
            predecessor: None,
            devices,
            revocations,
        },
        ts.timestamp_millis(),
        |bytes| issuer.sign(bytes),
    )
    .unwrap();
    states
        .ingest(
            record.to_json().unwrap().as_bytes(),
            &[issuer.did()],
            now().timestamp_millis(),
        )
        .unwrap();
    record
}

#[test]
fn device_uses_person_rule_and_shared_quota() {
    let (root, phone, laptop) = ids();
    let local = crate::identity::for_test();
    let mut store = service(&local);
    let states = StateStore::default();
    for device in [&phone, &laptop] {
        present(
            &mut store,
            &grant(&root, device, Purpose::Ai, Relationship::Device, None, None),
            device,
        );
    }
    assert!(allow_ai(&mut store, principal(&phone), &states, now()).is_err());
    store.policy.ai.allow.push(rule(&root));
    store.policy.ai.overrides.push(LimitOverride {
        subject: root.did().into(),
        limits: Limits {
            max_requests: Some(1),
            ..Limits::default()
        },
    });
    let allowed = allow_ai(&mut store, principal(&phone), &states, now()).unwrap();
    let actor = allowed.principal.unwrap();
    assert_eq!(actor.did.as_deref(), Some(phone.did()));
    assert_eq!(actor.person.as_deref(), Some(root.did()));
    assert_eq!(actor.chain_dids, vec![root.did()]);
    assert_eq!(
        allow_ai(&mut store, principal(&laptop), &states, now())
            .unwrap_err()
            .code,
        "usage_limit_exceeded"
    );
}

#[test]
fn session_did_is_required_and_proof_is_checked_for_each_request() {
    let (local, holder, other) = ids();
    let mut store = service(&local);
    let g = grant(
        &local,
        &holder,
        Purpose::Ai,
        Relationship::Device,
        None,
        None,
    );
    present(&mut store, &g, &holder);
    store.policy.ai.allow.push(rule(&local));
    let mut states = StateStore::default();
    assert!(allow_ai(&mut store, principal(&holder), &states, now()).is_ok());
    assert!(signed_for(&g, other.did()).is_err());
    let unverified = Principal::from(&crate::net::session::Sender::from(holder.node_id()));
    assert!(allow_ai(&mut store, unverified, &states, now()).is_err());
    assert!(allow_ai(&mut store, principal(&other), &states, now()).is_err());
    assert!(
        allow_ai(
            &mut store,
            principal(&holder),
            &states,
            now() + Duration::hours(1)
        )
        .is_err()
    );
    assert!(
        store
            .candidates(
                holder.did(),
                req(Purpose::Escrow, "read", "room/slot"),
                &states
            )
            .is_empty()
    );
    let blocked = Request {
        grants_available: false,
        ..req(Purpose::Ai, "infer", "*")
    };
    assert!(store.candidates(holder.did(), blocked, &states).is_empty());
    ingest(
        &mut states,
        &local,
        &[],
        &Revocations {
            devices: Vec::new(),
            grants: vec![GrantRevocation {
                id: g.links()[0].id.clone(),
                at: now().timestamp_millis(),
            }],
        },
        now(),
    );
    assert!(allow_ai(&mut store, principal(&holder), &states, now()).is_err());
}

#[test]
fn denies_cover_the_leaf_root_and_intermediate_of_any_presented_chain() {
    let (local, guest, device) = ids();
    let mut store = service(&local);
    let parent = grant(
        &local,
        &guest,
        Purpose::Escrow,
        Relationship::Guest,
        None,
        None,
    );
    let g = grant(
        &guest,
        &device,
        Purpose::Escrow,
        Relationship::Device,
        Some(&parent),
        None,
    );
    present(&mut store, &g, &device);
    store.policy.ai.allow.push(rule(&device));
    let states = StateStore::default();
    assert!(allow_ai(&mut store, principal(&device), &states, now()).is_ok());
    for denied in [&local, &guest, &device] {
        let mut by_node = rule(denied);
        by_node.subject = denied.node_id();
        store.policy.ai.deny = vec![by_node];
        assert!(allow_ai(&mut store, principal(&device), &states, now()).is_err());
        store.policy.ai.deny = vec![rule(denied)];
        for at in [now(), now() + Duration::hours(2)] {
            assert!(allow_ai(&mut store, principal(&device), &states, at).is_err());
        }
    }
}

#[test]
fn guest_authority_and_each_link_are_checked_and_metered_atomically() {
    let (local, guest, holder) = ids();
    let verifier = crate::identity::for_test();
    let mut store = service(&verifier);
    let limit = |n| {
        Some(UsageLimit {
            period: grant::Period::Total,
            max_requests: Some(n),
            max_output_chars: None,
            max_stored_bytes: None,
        })
    };
    let parent = grant(
        &local,
        &guest,
        Purpose::Ai,
        Relationship::Guest,
        None,
        limit(2),
    );
    let child = grant(
        &guest,
        &holder,
        Purpose::Ai,
        Relationship::Device,
        Some(&parent),
        limit(1),
    );
    present(&mut store, &child, &holder);
    let states = StateStore::default();
    assert!(allow_ai(&mut store, principal(&holder), &states, now()).is_err());
    store.policy.ai.issuers.push(local.did().into());
    let proof = allow_ai(&mut store, principal(&holder), &states, now()).unwrap();
    assert_eq!(
        proof.principal.unwrap().person.as_deref(),
        Some(guest.did())
    );
    for g in [&parent, &child] {
        let link = &g.links()[0];
        let key = format!("{}/{}", link.issuer, link.id);
        assert_eq!(store.usage.grants[&key].requests, 1);
    }
    assert_eq!(
        allow_ai(&mut store, principal(&holder), &states, now())
            .unwrap_err()
            .code,
        "usage_limit_exceeded"
    );
    assert!(store.usage.grants.values().all(|m| m.requests == 1));
    let encoded = serde_json::to_vec(&store.usage).unwrap();
    serde_json::from_slice::<super::super::UsageBook>(&encoded)
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn tunnel_proof_needs_fresh_listed_state_and_a_live_holder() {
    let (local, root, device) = ids();
    let mut store = service(&local);
    let g = grant(
        &root,
        &device,
        Purpose::Tunnel,
        Relationship::Device,
        None,
        None,
    );
    present(&mut store, &g, &device);
    let from = peer(&device);
    let request = req(Purpose::Tunnel, "connect", "tcp/localhost/443");
    let mut states = StateStore::default();
    assert!(
        resolve_person(&store, &from, request, &states)
            .person
            .is_none()
    );
    let devices = vec![Device {
        did: device.did().into(),
        kind: DeviceKind::Native,
        added: (now() - Duration::days(2)).timestamp_millis(),
    }];
    ingest(
        &mut states,
        &root,
        &devices,
        &Revocations::default(),
        now() - Duration::hours(25),
    );
    assert!(
        resolve_person(&store, &from, request, &states)
            .person
            .is_none()
    );
    ingest(
        &mut states,
        &root,
        &[],
        &Revocations::default(),
        now() - Duration::minutes(2),
    );
    assert!(
        resolve_person(&store, &from, request, &states)
            .person
            .is_none()
    );
    ingest(
        &mut states,
        &root,
        &devices,
        &Revocations::default(),
        now() - Duration::minutes(1),
    );
    let verified = resolve_person(&store, &from, request, &states);
    assert_eq!(verified.person.as_deref(), Some(root.did()));
    assert_eq!(verified.denied_dids, vec![root.did()]);
    assert!(
        resolve_person(
            &store,
            &from,
            req(Purpose::Tunnel, "stdio", "stdio/stdio"),
            &states
        )
        .person
        .is_none()
    );

    for ts in [now() - Duration::seconds(2), now() - Duration::seconds(1)] {
        let fork = state::issue(
            None,
            StateChanges {
                root: device.did(),
                next: None,
                predecessor: None,
                devices: &[],
                revocations: &Revocations::default(),
            },
            ts.timestamp_millis(),
            |bytes| device.sign(bytes),
        )
        .unwrap();
        states
            .ingest(
                fork.to_json().unwrap().as_bytes(),
                &[device.did()],
                now().timestamp_millis(),
            )
            .unwrap();
    }
    assert!(resolve_person(&store, &from, request, &states).stopped);
}

#[test]
fn succession_stops_direct_holder_rules() {
    let (local, holder, successor) = ids();
    let mut store = service(&local);
    store.policy.ai.allow.push(rule(&holder));
    let mut states = StateStore::default();
    let next = state::successor_commitment(successor.did()).unwrap();
    for (signer, next, pred) in [
        (&holder, Some(next.as_str()), None),
        (
            &successor,
            None,
            Some(state::Predecessor {
                root: holder.did().into(),
                at: now().timestamp_millis(),
            }),
        ),
    ] {
        let record = state::issue(
            None,
            StateChanges {
                root: signer.did(),
                next,
                predecessor: pred.as_ref(),
                devices: &[],
                revocations: &Revocations::default(),
            },
            now().timestamp_millis(),
            |bytes| signer.sign(bytes),
        )
        .unwrap();
        states
            .ingest(
                record.to_json().unwrap().as_bytes(),
                &[holder.did(), successor.did()],
                now().timestamp_millis(),
            )
            .unwrap();
    }
    assert!(allow_ai(&mut store, principal(&holder), &states, now()).is_err());
}

#[test]
fn escrow_exact_owner_and_encoded_room() {
    let (local, root, holder) = ids();
    let mut store = service(&local);
    let slot = "0123456789abcdef0123456789abcdef";
    let resource = format!("{}/{slot}", super::super::room_segment("room/a %雪"));
    assert_eq!(resource, format!("room%2Fa%20%25%E9%9B%AA/{slot}"));
    let scoped = grant::issue(
        IssueParams {
            id: "0123456789abcdef0123456789abcdef",
            issuer: root.did(),
            audience: holder.did(),
            relationship: Relationship::Guest,
            purpose: Purpose::Escrow,
            actions: &["read"],
            resource: &resource,
            nbf: now().timestamp_millis(),
            exp: (now() + Duration::hours(1)).timestamp_millis(),
            parent: None,
            verifiers: None,
            limit: None,
        },
        |bytes| root.sign(bytes),
    )
    .unwrap();
    present(&mut store, &scoped, &holder);
    let request = Request {
        purpose: Purpose::Escrow,
        action: "read",
        resource: &resource,
        owner: None,
        now: now(),
        grants_available: true,
    };
    let states = StateStore::default();
    assert!(store.candidates(holder.did(), request, &states).is_empty());
    let owned = Request {
        owner: Some(root.did()),
        ..request
    };
    assert_eq!(store.candidates(holder.did(), owned, &states).len(), 1);
    assert!(
        store
            .candidates(
                holder.did(),
                Request {
                    resource: "room/*",
                    ..owned
                },
                &states
            )
            .is_empty()
    );
}

#[test]
fn delivered_renewal_replaces_and_legacy_files_and_grants_stay_outside() {
    crate::auth_state::init_for_test();
    let (issuer, holder, _) = ids();
    let mut book = Book::default();
    let old = grant(
        &issuer,
        &holder,
        Purpose::Ai,
        Relationship::Guest,
        None,
        None,
    );
    let new = grant::issue(
        IssueParams {
            id: "fedcba9876543210fedcba9876543210",
            issuer: issuer.did(),
            audience: holder.did(),
            relationship: Relationship::Guest,
            purpose: Purpose::Ai,
            actions: &["infer"],
            resource: "*",
            nbf: now().timestamp_millis(),
            exp: (now() + Duration::hours(2)).timestamp_millis(),
            parent: None,
            verifiers: None,
            limit: None,
        },
        |bytes| issuer.sign(bytes),
    )
    .unwrap();
    let at = now().timestamp_millis();
    book.import(old.clone(), holder.did(), at, true).unwrap();
    book.import(new.clone(), holder.did(), at, true).unwrap();
    book.import(old, holder.did(), at, true).unwrap();
    assert_eq!(book.held.len(), 1);
    assert_eq!(book.held[0].0.as_json(), new.as_json());

    let mut old_wire = json!({"t":"mistl-cap-v1","id":"fedcba9876543210fedcba9876543210",
        "fromId":issuer.did(),"aud":holder.did(),"svc":"ai","act":["infer"],"res":"*",
        "nbf":at,"exp":(now() + Duration::hours(1)).timestamp_millis()});
    crate::wiresign::sign_wire(&mut old_wire, &issuer).unwrap();
    assert!(cap_arg(&json!({"cap": old_wire})).is_err());
    let dir = temp_dir();
    let authz = dir.join("authz");
    std::fs::create_dir_all(&authz).unwrap();
    for name in ["issued.json", "held.json", "revoked.json"] {
        std::fs::write(authz.join(name), b"dummy legacy data").unwrap();
    }
    let mut store = Store::load(&dir, now()).unwrap();
    assert!(store.caps.held.is_empty());
    store
        .cap_command(
            "authz.cap.import",
            &json!({"cap": new.as_json()}),
            &holder,
            now(),
        )
        .unwrap();
    for name in ["issued.json", "held.json", "revoked.json"] {
        assert_eq!(
            std::fs::read(authz.join(name)).unwrap(),
            b"dummy legacy data"
        );
    }
    assert_eq!(Store::load(&dir, now()).unwrap().caps.held.len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unreadable_local_block_list_refuses_grants() {
    let (local, holder, _) = ids();
    let dir = temp_dir();
    let authz = dir.join("authz");
    std::fs::create_dir_all(&authz).unwrap();
    std::fs::write(authz.join(BLOCKED), b"{invalid").unwrap();
    let mut store = Store::load(&dir, now()).unwrap();
    store.local_did = Some(local.did().into());
    store.policy.ai.mode = AccessMode::Allowlist;
    present(
        &mut store,
        &grant(
            &local,
            &holder,
            Purpose::Ai,
            Relationship::Guest,
            None,
            None,
        ),
        &holder,
    );
    assert!(
        allow_ai(
            &mut store,
            principal(&holder),
            &StateStore::default(),
            now()
        )
        .is_err()
    );
    assert_eq!(std::fs::read(authz.join(BLOCKED)).unwrap(), b"{invalid");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn issue_uses_the_purpose_lifetime_and_default_relationship() {
    crate::auth_state::init_for_test();
    let (issuer, holder, _) = ids();
    let store = service(&issuer);
    let ai = store
        .issue(
            &json!({"aud": holder.did(), "use": "ai",
        "limits": {"max_requests": 10}}),
            &issuer,
            now(),
        )
        .unwrap();
    assert_eq!(ai.as_json()["t"], "mist-grant");
    assert_eq!(ai.as_json()["v"], 1);
    assert!(ai.as_json()["par"].is_null());
    assert_eq!(ai.as_json()["lim"]["max_requests"], 10);
    assert_eq!(ai.links()[0].relationship, Relationship::Guest);
    assert_eq!(
        ai.links()[0].exp - ai.links()[0].nbf,
        grant::DEFAULT_LIFETIME_MS
    );
    let mut args = json!({"aud": holder.did(), "use": "tunnel", "rel": "device",
        "resource": "tcp/localhost/443"});
    let tunnel = store.issue(&args, &issuer, now()).unwrap();
    assert_eq!(tunnel.links()[0].relationship, Relationship::Device);
    assert_eq!(
        tunnel.links()[0].exp - tunnel.links()[0].nbf,
        grant::SHORT_LIFETIME_MS
    );
    args["ttl_secs"] = json!(86_401);
    assert!(store.issue(&args, &issuer, now()).is_err());
}
