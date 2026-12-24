//! Protocol checks and in-process scenarios using real identities and wires.

mod network;
pub(super) mod records;

use std::time::Instant;

use serde_json::{Value, json};

use crate::config::{AgentNetAccept, AgentNetCapability, AgentNetConfig, Config};
use crate::dm::limits::{GLOBAL_PER_WINDOW, PER_SENDER_PER_WINDOW, WINDOW};
use crate::identity::{self, Identity};

use super::GLOBAL;
use super::card::{CACHE_CAPACITY, Cache, Card, TTL_MS};
use super::limits::{self, Inbox};
use super::policy::{self, Admission, Reject};
use super::task::{Offer, Terms};
use super::wire::{self, Op};

const NOW: u64 = 1_700_000_000_000;

fn valid_wire(sender: &Identity, to: &str) -> Value {
    serde_json::from_slice(
        &wire::build(
            sender,
            Op::Publish,
            GLOBAL,
            to,
            NOW,
            &json!({"topic": "news/ja", "data": 1}),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn precheck_rejects_invalid_envelopes_in_order() {
    use wire::Reject::*;

    let sender = identity::for_test();
    let receiver = identity::for_test();
    let node = sender.node_id();
    let to = receiver.did();
    let raw = vec![0; wire::MAX_BYTES + 1];
    assert_eq!(
        wire::precheck(&raw, &node, to, GLOBAL, NOW).err(),
        Some(Oversized)
    );
    assert_eq!(
        wire::precheck(b"[]", &node, to, GLOBAL, NOW).err(),
        Some(NotOurs)
    );
    assert_eq!(
        wire::precheck(b"{\"t\":\"mistl-agentnet-v1\"", &node, to, GLOBAL, NOW).err(),
        Some(Malformed)
    );

    let original = valid_wire(&sender, to);
    let mut envelope = original.clone();
    envelope["t"] = json!("mistl-agentnet-v0");
    envelope["op"] = json!("unknown");
    envelope["ts"] = json!(NOW - wire::MAX_SKEW_MS - 1);
    envelope["node"] = json!("wrong");
    envelope["from"] = json!(to);
    envelope["to"] = json!(sender.did());
    envelope["net"] = json!("private");
    envelope["id"] = json!("wrong");
    let check = |value: &Value| {
        wire::precheck(&serde_json::to_vec(value).unwrap(), &node, to, GLOBAL, NOW).err()
    };
    for (field, reason) in [
        ("t", NotOurs),
        ("op", UnknownOp),
        ("ts", Stale),
        ("node", NodeMismatch),
        ("from", DidMismatch),
        ("to", WrongRecipient),
        ("net", WrongNetwork),
        ("id", Malformed),
    ] {
        assert_eq!(check(&envelope), Some(reason));
        envelope[field] = original[field].clone();
    }
    for (field, value) in [
        ("ts", json!(-1)),
        ("ts", json!("timestamp")),
        ("node", json!([])),
        ("from", Value::Null),
        ("to", json!(false)),
        ("body", json!([])),
    ] {
        let mut invalid = original.clone();
        invalid[field] = value;
        assert_eq!(check(&invalid), Some(Malformed), "{field}");
    }
    assert!(check(&original).is_none());
}

#[test]
fn precheck_accepts_broadcast_and_both_skew_boundaries() {
    let sender = identity::for_test();
    let receiver = identity::for_test();
    let node = sender.node_id();
    for ts in [NOW - wire::MAX_SKEW_MS, NOW + wire::MAX_SKEW_MS] {
        let body = json!({});
        let bytes = wire::build(&sender, Op::Query, GLOBAL, "*", ts, &body).unwrap();
        assert!(
            wire::precheck(&bytes, &node, receiver.did(), GLOBAL, NOW)
                .unwrap()
                .verify()
                .is_ok()
        );
    }
    let bytes = wire::build(
        &sender,
        Op::Query,
        GLOBAL,
        "*",
        NOW + wire::MAX_SKEW_MS + 1,
        &json!({}),
    )
    .unwrap();
    assert_eq!(
        wire::precheck(&bytes, &node, receiver.did(), GLOBAL, NOW).err(),
        Some(wire::Reject::Stale)
    );
}

#[test]
fn wire_rejects_signature_tampering_and_oversized_sends() {
    let sender = identity::for_test();
    let receiver = identity::for_test();
    let node = sender.node_id();
    let to = receiver.did();
    let original = valid_wire(&sender, to);
    assert!(original.get("fromId").is_none());
    let verify = |value: &Value| {
        let data = serde_json::to_vec(value).unwrap();
        wire::precheck(&data, &node, to, GLOBAL, NOW)
            .unwrap()
            .verify()
            .err()
    };
    assert!(verify(&original).is_none());
    for (field, value) in [
        ("body", json!({"topic": "news/ja", "data": 2})),
        ("op", json!("query")),
        ("to", json!("*")),
        ("ts", json!(NOW + 1)),
        ("id", json!(wire::fresh_id())),
        ("extra", json!(true)),
        ("signature", Value::Null),
    ] {
        let mut tampered = original.clone();
        tampered[field] = value;
        assert_eq!(
            verify(&tampered),
            Some(wire::Reject::BadSignature),
            "{field}"
        );
    }
    assert!(
        wire::build(
            &sender,
            Op::Publish,
            GLOBAL,
            to,
            NOW,
            &json!({
                "topic": "news/ja", "data": "x".repeat(wire::MAX_BYTES),
            })
        )
        .is_err()
    );
}

#[test]
fn dedupe_is_sender_scoped_and_precedes_rate_limiting() {
    let t0 = Instant::now();
    let mut inbox = Inbox::new(t0);
    assert!(inbox.check("node-a", "a", "id", t0).is_ok());
    assert!(inbox.check("node-a", "a", "id", t0).is_ok()); // Still unverified.
    assert!(inbox.remember("a", "id", t0));
    for _ in 0..PER_SENDER_PER_WINDOW {
        assert_eq!(
            inbox.check("node-a", "a", "id", t0),
            Err(limits::Reject::Duplicate)
        );
    }
    for _ in 2..PER_SENDER_PER_WINDOW {
        assert!(inbox.check("node-a", "a", "other", t0).is_ok());
    }
    assert_eq!(
        inbox.check("node-a", "a", "other", t0),
        Err(limits::Reject::RateLimited)
    );
    assert!(inbox.check("node-b", "b", "id", t0).is_ok());
    assert!(inbox.remember("b", "id", t0));
    assert!(inbox.check("node-a", "a", "other", t0 + WINDOW).is_ok());
}

#[test]
fn global_rate_limit_spans_senders() {
    let t0 = Instant::now();
    let mut inbox = Inbox::new(t0);
    for n in 0..GLOBAL_PER_WINDOW {
        let sender = n.to_string();
        assert!(inbox.check(&sender, &sender, "id", t0).is_ok());
    }
    assert_eq!(
        inbox.check("other", "other", "id", t0),
        Err(limits::Reject::RateLimited)
    );
    assert!(inbox.check("other", "other", "id", t0 + WINDOW).is_ok());
}

fn config_for(cap: &str) -> AgentNetConfig {
    AgentNetConfig {
        enabled: true,
        caps: vec![AgentNetCapability {
            id: cap.into(),
            desc: "Echo".into(),
            tools: Vec::new(),
            executor: Default::default(),
        }],
        ..Default::default()
    }
}

fn offer_from(did: &str, now: u64) -> Offer {
    Offer {
        task: wire::fresh_id(),
        cap: "echo".into(),
        input: json!({"b": 2, "a": 1}),
        terms: Terms::ceilings(now),
        hop: 2,
        chain: vec![did.into()],
    }
}

#[test]
fn policy_checks_membership_deny_allow_capability_and_concurrency_in_order() {
    let did = identity::did_for_seed(1);
    let mut offer = offer_from(&did, NOW);
    let mut config = config_for("other");
    config.deny.push(did.clone());
    let decision =
        |config: &AgentNetConfig, offer: &Offer, admitted, peer_active, active, private_member| {
            policy::check(
                config,
                offer,
                Admission {
                    from: &did,
                    admitted,
                    private_member,
                    peer_active,
                    active,
                    now: NOW,
                },
            )
        };
    assert_eq!(
        decision(&config, &offer, false, true, 4, false),
        Err(Reject::Membership)
    );
    assert_eq!(
        decision(&config, &offer, true, true, 4, false),
        Err(Reject::Deny)
    );
    config.deny.clear();
    config.allow = vec!["*".into()];
    assert_eq!(
        decision(&config, &offer, true, true, 4, false),
        Err(Reject::Allowlist)
    );
    assert_eq!(
        decision(&config, &offer, true, true, 4, true),
        Err(Reject::Capability)
    );
    config.allow = vec![did.clone()];
    assert_eq!(
        decision(&config, &offer, true, true, 4, false),
        Err(Reject::Capability)
    );
    config.caps = config_for("echo").caps;
    assert_eq!(
        decision(&config, &offer, true, true, 1, false),
        Err(Reject::Busy)
    );
    assert_eq!(
        decision(&config, &offer, true, false, 4, false),
        Err(Reject::Busy)
    );
    assert!(decision(&config, &offer, true, false, 3, false).is_ok());
    offer.input = json!("x".repeat(super::card::MAX_INPUT));
    assert_eq!(
        decision(&config, &offer, true, false, 0, false),
        Err(Reject::Capability)
    );
    offer.input = Value::Null;
    config.accept = AgentNetAccept::Off;
    assert_eq!(
        decision(&config, &offer, true, false, 0, false),
        Err(Reject::Off)
    );
    config.accept = AgentNetAccept::Members;
    config.allow.clear();
    assert!(decision(&config, &offer, true, false, 0, false).is_ok());
    assert_eq!(
        decision(&config, &offer, false, false, 0, false),
        Err(Reject::Membership)
    );
}

#[test]
fn terms_are_clamped_for_policy_comparison_and_never_silently_changed() {
    let did = identity::did_for_seed(1);
    let mut offer = offer_from(&did, NOW);
    let mut config = config_for("echo");
    config.allow.push(did.clone());
    let check = |offer: &Offer| {
        policy::check(
            &config,
            offer,
            Admission {
                from: &did,
                admitted: true,
                private_member: false,
                peer_active: false,
                active: 0,
                now: NOW,
            },
        )
    };
    let original = offer.terms.clone();
    assert_eq!(check(&offer), Ok(original.clone()));
    for excessive in [
        Terms {
            deadline_ms: original.deadline_ms + 1,
            ..original.clone()
        },
        Terms {
            max_rounds: original.max_rounds + 1,
            ..original.clone()
        },
        Terms {
            max_tool_calls: original.max_tool_calls + 1,
            ..original.clone()
        },
        Terms {
            max_output_chars: original.max_output_chars + 1,
            ..original.clone()
        },
    ] {
        assert_eq!(excessive.clamp(&original), original);
        offer.terms = excessive;
        assert_eq!(check(&offer), Err(Reject::Terms));
    }
    offer.terms = Terms {
        deadline_ms: NOW,
        ..original
    };
    assert_eq!(check(&offer), Err(Reject::Terms));
}

#[test]
fn terms_digest_uses_canonical_json_and_binds_input_and_terms() {
    let mut offer = offer_from(&identity::did_for_seed(1), NOW);
    // Keep the original signed terms as a cross-version digest fixture.
    offer.terms.max_tool_calls = 0;
    offer.task = "0123456789abcdef0123456789abcdef".into();
    let digest = offer.terms_digest();
    assert_eq!(
        digest,
        "9e8cd375ebee9d148693114395388a3a24dea95739e6d5184760e6d588dae570"
    );
    offer.input = serde_json::from_str(r#"{"a": 1, "b": 2}"#).unwrap();
    assert_eq!(offer.terms_digest(), digest);
    offer.terms.max_rounds -= 1;
    assert_ne!(offer.terms_digest(), digest);
    offer.terms.max_rounds += 1;
    offer.input["a"] = json!(3);
    assert_ne!(offer.terms_digest(), digest);
}

#[test]
fn hop_budget_and_chain_reject_loops_and_invalid_paths() {
    let origin = identity::did_for_seed(1);
    let provider = identity::did_for_seed(2);
    let other = identity::did_for_seed(3);
    let mut offer = offer_from(&origin, NOW);
    assert_eq!(offer.check_path(&origin, &provider, 2), Ok(()));
    assert_eq!(offer.check_path(&origin, &provider, 1), Err(Reject::Hop));
    assert_eq!(offer.check_path(&origin, &origin, 2), Err(Reject::Chain));
    assert_eq!(offer.check_path(&other, &provider, 2), Err(Reject::Chain));
    let (hop, chain) = offer.delegate_path(&provider).unwrap();
    offer.hop = hop;
    offer.chain = chain;
    assert_eq!(offer.check_path(&provider, &other, 2), Ok(()));
    assert_eq!(offer.check_path(&provider, &origin, 2), Err(Reject::Chain));
    offer.hop += 1;
    assert_eq!(offer.check_path(&provider, &other, 2), Err(Reject::Hop));
    offer.hop = 0;
    assert!(offer.delegate_path(&other).is_none());
    assert_eq!(offer.check_path(&provider, &other, 2), Ok(()));
    offer.chain.insert(0, origin);
    assert_eq!(offer.check_path(&provider, &other, 2), Err(Reject::Chain));
}

#[test]
fn retained_result_expires_ten_minutes_after_completion() {
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::task::{Agreement, Inbound, Key, RETENTION, Reply, Tasks};

    let now = Instant::now();
    let key = Key::new("peer", "task");
    let mut tasks = Tasks::default();
    let mut agreement = Agreement {
        fingerprint: "fingerprint".into(),
        digest: "digest".into(),
        state: Inbound::Running(std::sync::Arc::new(CancellationToken::new())),
        record: None,
    };
    agreement.finish(
        "task",
        Reply::new(Op::Result, json!({"task": "task", "output": 42})),
        now,
    );
    tasks.inbound.insert(key.clone(), agreement);
    assert_eq!(RETENTION, std::time::Duration::from_secs(600));
    tasks.prune(now + std::time::Duration::from_secs(599));
    assert_eq!(tasks.inbound[&key].replies("task")[1].body["output"], 42);
    tasks.prune(now + RETENTION);
    assert!(tasks.inbound.is_empty());
}

#[test]
fn caller_requires_accept_for_the_offered_digest() {
    use super::task::{CallOutcome, Outbound};
    let mut outbound = Outbound {
        digest: "original".into(),
        terms: Terms::ceilings(NOW),
        offer_wire: json!({ "net": GLOBAL }),
        agreement: None,
        terminal: None,
        result: tokio::sync::oneshot::channel().0,
    };
    assert!(
        outbound
            .response(
                Op::Accept,
                &json!({ "terms_digest": "different" }),
                &Value::Null
            )
            .is_none()
    );
    assert!(outbound.agreement.is_none());
    assert!(
        outbound
            .response(Op::Result, &json!({ "output": 42 }), &Value::Null)
            .is_none()
    );
    assert!(matches!(outbound.response(
            Op::Accept, &json!({ "task": wire::fresh_id(), "terms_digest": "original" }), &Value::Null
        ), Some((CallOutcome::Output(value), Some(_))) if value == 42));
}

#[test]
fn discovery_cache_expires_caps_and_evicts_least_recently_used() {
    let mut cache = Cache::default();
    let announcement = Card::local(&config_for("echo"), vec!["news/ja".into()], NOW);
    for i in 0..CACHE_CAPACITY {
        assert!(cache.insert(&format!("peer-{i}"), announcement.clone(), NOW, NOW));
    }
    assert_eq!(
        cache.provider("echo", 1, &[], NOW).as_deref(),
        Some("peer-0")
    );
    assert!(cache.insert("new", announcement.clone(), NOW, NOW));
    let peers = cache.peers(NOW);
    assert_eq!(peers.len(), CACHE_CAPACITY);
    assert!(peers.iter().any(|peer| peer.did == "peer-0"));
    assert!(!peers.iter().any(|peer| peer.did == "peer-1"));
    assert!(cache.provider("other", 1, &[], NOW).is_none());
    assert!(
        cache
            .provider("echo", super::card::MAX_INPUT + 1, &[], NOW)
            .is_none()
    );
    let mut too_long = announcement;
    too_long.exp += 1;
    assert!(!cache.insert("bad-exp", too_long, NOW, NOW));
    assert!(cache.peers(NOW + TTL_MS).is_empty());
}

#[test]
fn config_defaults_and_cli_parsing() {
    use crate::cli::{AgentnetAction, Cli, Command};
    use clap::Parser;

    let config: Config = toml::from_str("").unwrap();
    assert!(!config.agentnet.enabled);
    assert!(config.agentnet.global);
    assert_eq!(config.agentnet.max_hops, 2);
    assert_eq!(config.agentnet.accept, AgentNetAccept::Allowlist);
    assert!(config.agentnet.caps.is_empty());
    let config: Config = toml::from_str(
        r#"
        [agentnet]
        enabled = true
        global = false
        max_hops = 0
        accept = "members"
        [[agentnet.caps]]
        id = "echo"
        desc = "Echo input"
        tools = []
    "#,
    )
    .unwrap();
    config.agentnet.validate().unwrap();
    assert!(config.agentnet.enabled);
    assert!(!config.agentnet.global);
    assert_eq!(config.agentnet.caps[0].id, "echo");
    assert_eq!(
        config.agentnet.caps[0].executor,
        crate::config::AgentNetExecutor::Echo
    );
    let parsed = Cli::try_parse_from([
        "mistl",
        "agentnet",
        "call",
        "echo",
        "null",
        "--timeout",
        "12",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Some(Command::Agentnet {
            action: AgentnetAction::Call {
                timeout: Some(12),
                ..
            }
        })
    ));
    for command in [
        &["mistl", "agentnet", "status"][..],
        &["mistl", "agentnet", "peers"],
        &[
            "mistl",
            "agentnet",
            "agreements",
            "--net",
            "global",
            "--limit",
            "2",
        ],
        &["mistl", "agentnet", "verify-agreement", "record.json"],
        &["mistl", "agentnet", "publish", "topic", "data"],
        &[
            "mistl", "agentnet", "publish", "topic", "data", "--net", "global",
        ],
        &["mistl", "agentnet", "net", "create", "team"],
        &[
            "mistl", "agentnet", "net", "invite", "id", "--did", "did", "--role", "admin", "--ttl",
            "3600",
        ],
        &["mistl", "agentnet", "net", "join", "agentnet1.token"],
        &["mistl", "agentnet", "net", "leave", "id"],
        &["mistl", "agentnet", "net", "revoke", "id", "did"],
        &["mistl", "agentnet", "net", "list"],
        &[
            "mistl",
            "agentnet",
            "net",
            "policy",
            "id",
            "--accept",
            "off",
            "--clear-allow",
        ],
    ] {
        assert!(Cli::try_parse_from(command).is_ok());
    }
    assert!(Cli::try_parse_from(["mistl", "agentnet", "net", "invite", "id"]).is_err());
}

#[test]
fn tool_allowlist_requires_exact_builtin_names() {
    let mut config: Config = toml::from_str(
        r#"
        [[agentnet.caps]]
        id = "transform"
        executor = "agent"
        tools = ["mesh_call", "read_file"]
        "#,
    )
    .unwrap();
    assert_eq!(
        config.agentnet.caps[0].executor,
        crate::config::AgentNetExecutor::Agent
    );
    config.agentnet.validate().unwrap();
    config.agentnet.caps[0].tools.push("mcp__read_file".into());
    let error = config.agentnet.validate().unwrap_err().to_string();
    assert!(
        error.contains("unknown agentnet tool \"mcp__read_file\""),
        "{error}"
    );
}

#[test]
fn a_key_bound_node_id_is_accepted_only_for_its_own_key() {
    let (id, to) = (identity::for_test(), identity::for_test());
    let accepts = |node: &str| {
        let bytes = wire::build(&id, Op::Query, GLOBAL, "*", NOW, &json!({})).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let bytes = text.replace(&id.node_id(), node).into_bytes();
        wire::precheck(&bytes, node, to.did(), GLOBAL, NOW).is_ok()
    };
    let bound = crate::identity::key_bound_node_id_for_did(id.did());
    assert!(accepts(&bound));
    assert!(accepts(&id.node_id()));
    for wrong in crate::identity::wrong_node_ids_for_did(id.did()) {
        assert!(!accepts(&wrong), "{wrong}");
    }
}
