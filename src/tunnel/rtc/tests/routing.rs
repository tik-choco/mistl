//! Ported verbatim from `p2p/src/rtc/manager/tests/routing.rs`, except
//! `crate::rtc::TunnelMessage` -> `crate::tunnel::wire::TunnelMessage`
//! (upstream's `p2p::rtc` re-export of its own `tunnel_message` module is
//! this port's separate `crate::tunnel::wire` module -- see
//! `TUNNEL_INTEGRATION_CONTRACT.md`'s frozen API for `crate::tunnel::wire`).

use std::sync::{Arc, Mutex};

use super::super::event::{handle_join, handle_leave, handle_payload};
use super::super::payload::P2pPayload;
use super::super::state::PeerRole;
use super::{encode, test_manager};
use crate::net::session::AuthenticatedPeer;
use crate::tunnel::wire::TunnelMessage;

fn encode_tunnel(target: &str, conn_id: &str) -> Vec<u8> {
    serde_json::to_vec(&TunnelMessage {
        msg_type: "data".to_string(),
        conn_id: conn_id.to_string(),
        target: target.to_string(),
        payload: Some(vec![42]),
        seq: None,
    })
    .unwrap()
}

#[test]
fn tunnel_message_payload_is_encoded_as_hex_string() {
    let encoded = encode_tunnel("tcp:80", "conn-1");

    assert_eq!(
        String::from_utf8(encoded).unwrap(),
        r#"{"type":"data","conn_id":"conn-1","target":"tcp:80","payload":"b64:Kg=="}"#
    );
}

#[test]
fn legacy_tunnel_message_payload_array_is_still_accepted() {
    let decoded: TunnelMessage =
        serde_json::from_slice(br#"{"type":"data","conn_id":"conn-1","payload":[42]}"#).unwrap();

    assert_eq!(decoded.payload, Some(vec![42]));
}

#[test]
fn legacy_tunnel_message_payload_hex_is_still_accepted() {
    let decoded: TunnelMessage =
        serde_json::from_slice(br#"{"type":"data","conn_id":"conn-1","payload":"2a"}"#).unwrap();

    assert_eq!(decoded.payload, Some(vec![42]));
}

#[tokio::test]
async fn capability_payload_tracks_targeted_server_peers() {
    let manager = test_manager("self", PeerRole::Client);

    handle_payload(
        manager.inner.clone(),
        "server-1".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        }),
    )
    .await;
    handle_payload(
        manager.inner.clone(),
        "server-2".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:5432".to_string()],
        }),
    )
    .await;

    assert_eq!(
        manager.get_server_peers_for("tcp:5432").await,
        vec!["server-2".to_string()]
    );
}

#[tokio::test]
async fn select_server_peer_pins_the_first_pick_and_ignores_later_advertisers() {
    let manager = test_manager("self", PeerRole::Client);
    let advertise = |peer: &'static str| {
        let inner = manager.inner.clone();
        async move {
            handle_payload(
                inner,
                peer.to_string(),
                encode(P2pPayload::Capabilities {
                    forwards: vec!["tcp:80".to_string()],
                }),
            )
            .await;
        }
    };

    advertise("server-b").await;
    advertise("server-c").await;
    // First pick is deterministic (sorted) and then sticks.
    for _ in 0..4 {
        assert_eq!(
            manager.select_server_peer_for("tcp:80").await.as_deref(),
            Some("server-b")
        );
    }
    // A late advertiser sorting earlier must not take the traffic over.
    advertise("server-a").await;
    assert_eq!(
        manager.select_server_peer_for("tcp:80").await.as_deref(),
        Some("server-b")
    );
}

#[tokio::test]
async fn pinned_peer_gone_yields_none_until_cleared() {
    let manager = test_manager("self", PeerRole::Client);
    for peer in ["server-a", "server-b"] {
        handle_payload(
            manager.inner.clone(),
            peer.to_string(),
            encode(P2pPayload::Capabilities {
                forwards: vec!["tcp:80".to_string()],
            }),
        )
        .await;
    }
    assert_eq!(
        manager.select_server_peer_for("tcp:80").await.as_deref(),
        Some("server-a")
    );
    // The pinned peer stops advertising: no silent fail-over to server-b.
    handle_payload(
        manager.inner.clone(),
        "server-a".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: Vec::new(),
        }),
    )
    .await;
    assert_eq!(manager.select_server_peer_for("tcp:80").await, None);
    // Explicit re-target (forward removal) releases the pin.
    manager.clear_route_pin("tcp:80").await;
    assert_eq!(
        manager.select_server_peer_for("tcp:80").await.as_deref(),
        Some("server-b")
    );
}

/// Every node has `role=server` by default. One that shows up before the peer
/// that serves the target must not hold the route until a restart.
#[tokio::test]
async fn a_peer_picked_for_its_role_yields_to_the_first_advertiser() {
    let manager = test_manager("self", PeerRole::Client);
    let role = |peer: &'static str| {
        let role = "server".to_string();
        let data = encode(P2pPayload::Role { role });
        handle_payload(manager.inner.clone(), peer.to_string(), data)
    };
    let advertise = |peer: &'static str| {
        let forwards = vec!["tcp:80".to_string()];
        let data = encode(P2pPayload::Capabilities { forwards });
        handle_payload(manager.inner.clone(), peer.to_string(), data)
    };
    let selected = || async { manager.select_server_peer_for("tcp:80").await };

    role("node-b").await;
    assert_eq!(selected().await.as_deref(), Some("node-b"));
    // Another role alone does not take over.
    role("node-a").await;
    assert_eq!(selected().await.as_deref(), Some("node-b"));
    role("node-d").await;
    advertise("node-d").await;
    assert_eq!(selected().await.as_deref(), Some("node-d"));
    // From here on the route is pinned for good.
    advertise("node-a").await;
    advertise("node-b").await;
    assert_eq!(selected().await.as_deref(), Some("node-d"));
}

#[tokio::test]
async fn select_server_peer_returns_none_without_advertised_peers() {
    let manager = test_manager("self", PeerRole::Client);
    assert_eq!(manager.select_server_peer_for("tcp:80").await, None);
}

#[tokio::test]
async fn targeted_tunnel_handlers_receive_only_matching_targets() {
    let manager = test_manager("self", PeerRole::Client);
    let tcp_80 = Arc::new(Mutex::new(Vec::new()));
    let tcp_5432 = Arc::new(Mutex::new(Vec::new()));

    {
        let tcp_80 = tcp_80.clone();
        manager
            .on_tunnel_message_for("tcp:80".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                tcp_80.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }
    {
        let tcp_5432 = tcp_5432.clone();
        manager
            .on_tunnel_message_for("tcp:5432".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                tcp_5432.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }

    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:5432", "conn-5432"),
        }),
    )
    .await;

    assert!(tcp_80.lock().unwrap().is_empty());
    assert_eq!(
        *tcp_5432.lock().unwrap(),
        vec![("peer-1".into(), "conn-5432".to_string())]
    );
}

#[tokio::test]
async fn empty_tunnel_target_routes_to_first_registered_target() {
    let manager = test_manager("self", PeerRole::Client);
    let first = Arc::new(Mutex::new(Vec::new()));
    let second = Arc::new(Mutex::new(Vec::new()));

    {
        let first = first.clone();
        manager
            .on_tunnel_message_for("tcp:80".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                first.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }
    {
        let second = second.clone();
        manager
            .on_tunnel_message_for("tcp:5432".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                second.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }

    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("", "legacy-conn"),
        }),
    )
    .await;

    assert_eq!(
        *first.lock().unwrap(),
        vec![("peer-1".into(), "legacy-conn".to_string())]
    );
    assert!(second.lock().unwrap().is_empty());
}

#[tokio::test]
async fn removed_tunnel_handler_no_longer_receives_targeted_messages() {
    let manager = test_manager("self", PeerRole::Client);
    let received = Arc::new(Mutex::new(Vec::new()));

    let handler_id = {
        let received = received.clone();
        manager
            .on_tunnel_message_for("tcp:80".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                received.lock().unwrap().push((peer, tm.conn_id));
            })
            .await
    };

    assert!(manager.remove_tunnel_message_handler(handler_id).await);
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:80", "conn-80"),
        }),
    )
    .await;

    assert!(received.lock().unwrap().is_empty());
}

/// Coverage for (B)/(4) in the manager-layer audit: capabilities survive a
/// leave (so a transient session recovery doesn't permanently blind
/// routing), routing itself excludes a departed peer regardless, and after a
/// rejoin the retained capabilities count until a newer advertisement replaces
/// them: a peer whose own side stayed connected does not advertise again.
#[tokio::test]
async fn retained_capabilities_route_again_after_a_rejoin_until_replaced() {
    let manager = test_manager("self", PeerRole::Client);

    handle_join(manager.inner.clone(), "peer-1".to_string()).await;
    handle_payload(
        manager.inner.clone(),
        "peer-1".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        }),
    )
    .await;
    assert_eq!(
        manager.get_server_peers_for("tcp:80").await,
        vec!["peer-1".to_string()]
    );

    handle_leave(manager.inner.clone(), "peer-1".to_string()).await;

    // Capabilities are still cached...
    assert!(
        manager
            .inner
            .peer_forward_keys
            .read()
            .await
            .get("peer-1")
            .is_some_and(|keys| keys.contains("tcp:80"))
    );
    // ...but routing only considers currently-present peers.
    assert!(manager.get_server_peers_for("tcp:80").await.is_empty());

    handle_join(manager.inner.clone(), "peer-1".to_string()).await;
    assert_eq!(
        manager.get_server_peers_for("tcp:80").await,
        vec!["peer-1".to_string()]
    );

    // A newer advertisement replaces the old one.
    handle_payload(
        manager.inner.clone(),
        "peer-1".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:81".to_string()],
        }),
    )
    .await;
    assert!(manager.get_server_peers_for("tcp:80").await.is_empty());
    assert_eq!(
        manager.get_server_peers_for("tcp:81").await,
        vec!["peer-1".to_string()]
    );
}

/// The peer advertises as soon as its side is connected, which can reach us
/// before our own JOIN event. It does not repeat itself, so dropping that
/// advertisement on JOIN left the tunnel dead until a restart.
#[tokio::test]
async fn capabilities_that_arrive_before_the_join_are_kept() {
    let manager = test_manager("self", PeerRole::Client);
    for payload in [
        P2pPayload::Role {
            role: "server".to_string(),
        },
        P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        },
    ] {
        handle_payload(manager.inner.clone(), "peer-1".to_string(), encode(payload)).await;
    }
    handle_join(manager.inner.clone(), "peer-1".to_string()).await;
    assert_eq!(
        manager.select_server_peer_for("tcp:80").await.as_deref(),
        Some("peer-1")
    );
    assert_eq!(manager.get_server_peers().await, vec!["peer-1".to_string()]);
}

#[tokio::test]
async fn scoped_target_always_selects_pinned_peer_without_round_robin() {
    let manager = test_manager("self", PeerRole::Client);

    // Two peers both advertise the base target; only "peer-a" also
    // advertises the peer-a-scoped variant.
    handle_payload(
        manager.inner.clone(),
        "peer-a".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string(), "tcp:80@peer-a".to_string()],
        }),
    )
    .await;
    handle_payload(
        manager.inner.clone(),
        "peer-b".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        }),
    )
    .await;

    for _ in 0..6 {
        assert_eq!(
            manager.select_server_peer_for("tcp:80@peer-a").await,
            Some("peer-a".to_string())
        );
    }
}

#[tokio::test]
async fn scoped_target_returns_none_when_pinned_peer_not_live() {
    let manager = test_manager("self", PeerRole::Client);

    // "peer-b" is live and advertises the base target, but the pinned peer
    // ("peer-a") never joined -- there must be no fallback to peer-b.
    handle_payload(
        manager.inner.clone(),
        "peer-b".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        }),
    )
    .await;

    assert!(
        manager
            .get_server_peers_for("tcp:80@peer-a")
            .await
            .is_empty()
    );
    assert_eq!(manager.select_server_peer_for("tcp:80@peer-a").await, None);
}

#[tokio::test]
async fn scoped_target_returns_none_when_pinned_peer_advertises_unrelated_key() {
    let manager = test_manager("self", PeerRole::Client);

    // "peer-a" is live, but only advertises an unrelated key -- not the
    // scoped target, and not even the unscoped base target.
    handle_payload(
        manager.inner.clone(),
        "peer-a".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:5432".to_string()],
        }),
    )
    .await;
    handle_payload(
        manager.inner.clone(),
        "peer-b".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80".to_string()],
        }),
    )
    .await;

    assert!(
        manager
            .get_server_peers_for("tcp:80@peer-a")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn scoped_target_ignores_the_key_when_advertised_by_a_different_peer() {
    let manager = test_manager("self", PeerRole::Client);

    // "peer-a" is live but doesn't advertise the scoped key itself; the
    // literal string "tcp:80@peer-a" is instead advertised by "peer-b".
    // The pinned peer's own advertisement is what must be checked, not
    // whether the string is advertised by *someone*.
    handle_payload(
        manager.inner.clone(),
        "peer-a".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:5432".to_string()],
        }),
    )
    .await;
    handle_payload(
        manager.inner.clone(),
        "peer-b".to_string(),
        encode(P2pPayload::Capabilities {
            forwards: vec!["tcp:80@peer-a".to_string()],
        }),
    )
    .await;

    assert!(
        manager
            .get_server_peers_for("tcp:80@peer-a")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn scoped_message_reaches_base_target_handler_only_when_pinned_to_self() {
    let manager = test_manager("self", PeerRole::Client);
    let received = Arc::new(Mutex::new(Vec::new()));

    {
        let received = received.clone();
        manager
            .on_tunnel_message_for("tcp:80".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                received.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }

    // Pinned to a different node -- must not reach the "tcp:80" handler.
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:80@other", "conn-other"),
        }),
    )
    .await;
    assert!(received.lock().unwrap().is_empty());

    // Pinned to "self" -- reaches the "tcp:80" handler.
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:80@self", "conn-self"),
        }),
    )
    .await;
    assert_eq!(
        *received.lock().unwrap(),
        vec![("peer-1".into(), "conn-self".to_string())]
    );
}

#[tokio::test]
async fn base_target_message_reaches_scoped_handler_only_from_pinned_sender() {
    let manager = test_manager("self", PeerRole::Client);
    let received = Arc::new(Mutex::new(Vec::new()));

    {
        let received = received.clone();
        manager
            .on_tunnel_message_for("tcp:80@peer-a".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                received.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }

    // Base-target message from an unrelated sender -- must not reach the
    // "tcp:80@peer-a"-scoped handler.
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-b"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:80", "conn-from-b"),
        }),
    )
    .await;
    assert!(received.lock().unwrap().is_empty());

    // Base-target message from the pinned sender "peer-a" -- reaches it.
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-a"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("tcp:80", "conn-from-a"),
        }),
    )
    .await;
    assert_eq!(
        *received.lock().unwrap(),
        vec![("peer-a".into(), "conn-from-a".to_string())]
    );
}

#[tokio::test]
async fn publish_tunnel_target_also_advertises_self_scoped_variant() {
    let manager = test_manager("node-x", PeerRole::Server);

    manager.publish_tunnel_target("tcp:80").await;

    let keys = manager.inner.self_forward_keys.read().await;
    assert!(keys.contains("tcp:80"));
    assert!(keys.contains("tcp:80@node-x"));
    drop(keys);

    manager.unpublish_tunnel_target("tcp:80").await;
    let keys = manager.inner.self_forward_keys.read().await;
    assert!(!keys.contains("tcp:80"));
    assert!(!keys.contains("tcp:80@node-x"));
}

#[tokio::test]
async fn publish_tunnel_target_with_scope_does_not_add_a_second_scope() {
    let manager = test_manager("node-x", PeerRole::Server);

    manager.publish_tunnel_target("tcp:80@node-y").await;

    let keys = manager.inner.self_forward_keys.read().await;
    assert!(keys.contains("tcp:80@node-y"));
    assert!(!keys.contains("tcp:80"));
    assert!(!keys.contains("tcp:80@node-x"));
}

#[tokio::test]
async fn empty_tunnel_target_uses_next_handler_after_default_removed() {
    let manager = test_manager("self", PeerRole::Client);
    let first = Arc::new(Mutex::new(Vec::new()));
    let second = Arc::new(Mutex::new(Vec::new()));

    let first_handler = {
        let first = first.clone();
        manager
            .on_tunnel_message_for("tcp:80".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                first.lock().unwrap().push((peer, tm.conn_id));
            })
            .await
    };
    {
        let second = second.clone();
        manager
            .on_tunnel_message_for("tcp:5432".to_string(), move |peer, data| {
                let tm: TunnelMessage = serde_json::from_slice(&data).unwrap();
                second.lock().unwrap().push((peer, tm.conn_id));
            })
            .await;
    }

    assert!(manager.remove_tunnel_message_handler(first_handler).await);
    handle_payload(
        manager.inner.clone(),
        AuthenticatedPeer::from("peer-1"),
        encode(P2pPayload::Tunnel {
            data: encode_tunnel("", "legacy-conn"),
        }),
    )
    .await;

    assert!(first.lock().unwrap().is_empty());
    assert_eq!(
        *second.lock().unwrap(),
        vec![("peer-1".into(), "legacy-conn".to_string())]
    );
}
