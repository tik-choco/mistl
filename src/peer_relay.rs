//! Peer relay: carries traffic between members of a room that cannot connect
//! to each other, typically two browsers, but can both reach this node.
//!
//! mistlib does the work (`peerRelay.serve`): it forwards frames sealed end to
//! end between the two members. This module keeps the daemon in the rooms of
//! `[peer_relay]`, where no other feature may hold them; `crate::net` passes
//! the limits on when the engine starts. mistlib serves every joined room, so
//! rooms held by other features are relayed as well.
//!
//! `local_link` adds mistlib's local link: browsers on this machine that have
//! no WebRTC connect over a loopback WebSocket. mistlib joins the rooms their
//! pages name and leaves them again; a room a feature holds is never left.
//! `crate::net` keeps the events of the other rooms from the features.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{info, warn};

use crate::daemon::AppState;
use crate::net::RoomUse;

const JOIN_RETRY: Duration = Duration::from_secs(30);

/// Joins the configured rooms and stays in them. Settings are read once; a
/// change restarts the daemon.
pub fn spawn_background(state: Arc<AppState>) {
    let config = state.config().peer_relay;
    if !config.enabled {
        return;
    }
    if config.local_link {
        if local_link_supported() {
            // Rooms are joined on demand, so nothing else may start the engine.
            let state = state.clone();
            tokio::spawn(async move {
                while let Err(error) = crate::net::start(&state).await {
                    warn!("peer relay: failed to start the local link: {error:#}");
                    tokio::time::sleep(JOIN_RETRY).await;
                }
            });
        } else {
            warn!("peer relay: ignoring local_link; this build's mistlib has no local link");
        }
    }
    for room in config.rooms {
        let state = state.clone();
        tokio::spawn(async move {
            while let Err(error) =
                crate::net::ensure_started(&state, RoomUse::PeerRelay, room.clone()).await
            {
                warn!(room, "peer relay: failed to join room: {error:#}");
                tokio::time::sleep(JOIN_RETRY).await;
            }
            info!(room, "peer relay: serving room");
        });
    }
}

/// Whether the bundled mistlib has the local link (see `build.rs`).
pub fn local_link_supported() -> bool {
    cfg!(mistlib_local_link)
}

#[cfg(mistlib_local_link)]
fn listening() -> Option<std::net::SocketAddr> {
    mistlib::local_link_addr()
}

#[cfg(not(mistlib_local_link))]
fn listening() -> Option<std::net::SocketAddr> {
    None
}

/// `null` when off, else `{rooms: [{room, joined, join_state, join_error}],
/// circuits, forwarded_bytes, dropped_bytes, rejected_opens, quic_peers,
/// local_link}`. `quic_peers` are nodes linked by QUIC in any room.
/// `local_link` is `null` when off, else `{listen, listening, pages}`, where
/// `listening` is false while the port is taken; mistlib keeps trying.
pub fn status(state: &AppState, joined: &[String]) -> Value {
    let config = state.config().peer_relay;
    if !config.enabled {
        return Value::Null;
    }
    let rooms: Vec<Value> = config
        .rooms
        .iter()
        .map(|room| {
            let mut value = json!({ "room": room, "joined": joined.contains(room) });
            crate::net::add_join_state(&mut value, room);
            value
        })
        .collect();
    let stats: Value = serde_json::from_str(&mistlib::app::get_stats()).unwrap_or_default();
    let count = |key: &str| stats["peerRelay"][key].as_u64().unwrap_or(0);
    let quic_peers = stats["nodes"].as_array().map_or(0, |nodes| {
        let quic =
            |node: &&Value| node["link"] == "iceQuic" && node["connectionState"] == "connected";
        nodes.iter().filter(quic).count()
    });
    let local_link = config.local_link.then(|| {
        json!({
            "listen": config.local_listen,
            "listening": listening().is_some(),
            "pages": stats["localLinks"].as_array().map_or(0, Vec::len),
        })
    });
    json!({
        "rooms": rooms,
        "circuits": count("servedCircuits"),
        "forwarded_bytes": count("forwardedBytes"),
        "dropped_bytes": count("droppedBytes"),
        "rejected_opens": count("rejectedOpens"),
        "quic_peers": quic_peers,
        "local_link": local_link,
    })
}
