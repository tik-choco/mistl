//! The mistlib-backed peer/session manager for the P2P tunnel: peer role and
//! forward-capability tracking, event routing to the chat/tunnel/stdio/
//! forward-event subscribers registered in `handlers.rs`, and the outbound
//! `send_*`/`publish_*` API the rest of `tunnel` drives.
//!
//! Ported near-verbatim from `p2p/src/rtc/manager.rs`. Everything **except**
//! the seams below is unchanged logic; see `TUNNEL_INTEGRATION_CONTRACT.md`
//! for the full rationale and the frozen API surface every other tunnel
//! worker codes against.
//!
//! ## Seams that changed from upstream
//!
//! 1. **No direct mistlib singleton calls.** Upstream's `new` called
//!    `mistlib::init`/`init_with_config` and `mistlib::join_room` directly,
//!    and read a `P2P_MISTLIB_CONFIG_JSON` env var to build an optional
//!    signaling config override. mistl already has exactly one process-wide
//!    mistlib engine shared by ai/chat_relay/stream relay/etc
//!    (`crate::net::ensure_started`, which configures signaling centrally in
//!    `net::start_engine`), so that per-instance override has no meaning
//!    here and is dropped entirely -- there is no `mistlib_config()`
//!    equivalent in this port. `new` instead calls
//!    `crate::net::ensure_started(state, RoomUse::Tunnel, room)`, and takes `self_id` from
//!    the returned `Transport::node_id` (mistl's DID-derived 16-hex-char
//!    node id, an opaque string on the wire, so this is fully
//!    wire-compatible with a `p2p` peer's random per-install uuid).
//! 2. **Room-filtered, room-tagged event registration.** Upstream registered
//!    one process-wide `mistlib::register_raw_handler`. mistl's `crate::net`
//!    supports many concurrently-joined rooms sharing one dispatch fan-out,
//!    so `new` registers via `crate::net::register_room_handler` instead,
//!    and the registered closure ignores every event whose room doesn't
//!    match this manager's *current* room (see `RTCManagerInner::room` in
//!    `state.rs`) before ever handing it to `event::dispatch_event`. This
//!    also covers tc-chat/ai payloads arriving on the same wire:
//!    `event::handle_payload` (ported unchanged) already silently drops
//!    bytes that don't deserialize as a `payload::P2pPayload`.
//! 3. **`send_payload` goes through `crate::net`.** An empty `peer_id` calls
//!    `crate::net::send_broadcast`; otherwise `crate::net::send_direct`.
//!    Both are scoped to [`RTCManagerHandle::current_room`] rather than a
//!    single implicit mistlib room.
//! 4. **`close` only releases this manager's room.** `crate::net::leave_room`
//!    is refcounted and never touches mistlib's single global raw-handler
//!    slot -- unlike upstream's `mistlib::clear_raw_handler()`, which would
//!    silence *every* module sharing the process (ai, chat_relay, stream
//!    relay, every other tunnel room). There is deliberately no
//!    `clear_room_handler` call here or anywhere else in this file.
//! 5. Each manager stays in its original room. Switching primary rooms
//!    replaces the manager so old callbacks cannot address new peers.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock, Weak};

use anyhow::Result;

use super::event::{self, dispatch_event};
use super::payload::P2pPayload;
use super::state::{PeerRole, RTCManagerInner, RoutePin};
use crate::daemon::AppState;
use crate::net::RoomUse;
use crate::net::session::{self, Purpose, Sender};
use crate::tunnel::forward_args::{node_scoped_target, split_node_scope};

// One permanent net callback. Removing a room drops its sender and stops
// its FIFO worker even if other services keep the transport room alive.
struct Route {
    manager: Weak<RTCManagerInner>,
    tx: event::RawEventSender,
    worker: tokio::task::JoinHandle<()>,
}

static ROUTES: LazyLock<RwLock<HashMap<String, Route>>> = LazyLock::new(|| {
    crate::net::register_room_handler(|kind, room, from, data| {
        route_event(kind, room, from.into(), data);
    });
    session::register_handler(Purpose::Tunnel, |peer, data| {
        route_event(mistlib::EVENT_RAW, peer.room(), peer.clone().into(), data);
    });
    RwLock::new(HashMap::new())
});

fn route_event(kind: u32, room: &str, from: Sender, data: &[u8]) {
    let routes = ROUTES.read().expect("tunnel routes poisoned");
    if let Some(route) = routes.get(room) {
        dispatch_event(&route.manager, &route.tx, kind, from, data.to_vec());
    }
}

/// A peer's proposal to establish a forward: the peer wants to reach
/// `remote_addr` on this node, multiplexed under `target`.
#[derive(Debug, Clone)]
pub struct ForwardRequestEvent {
    pub req_id: String,
    pub proto: String,
    pub remote_addr: String,
    pub target: String,
}

/// A peer's answer to a previously sent [`ForwardRequestEvent`].
#[derive(Debug, Clone)]
pub struct ForwardResponseEvent {
    pub req_id: String,
    pub target: String,
    pub accepted: bool,
}

#[derive(Clone)]
pub struct RTCManagerHandle {
    /// `pub(super)` (upstream: private) so the sibling `tests` module --
    /// which this port's file layout places at `rtc::tests` rather than
    /// upstream's `rtc::manager::tests` (see
    /// `TUNNEL_INTEGRATION_CONTRACT.md`'s file ownership table) -- can still
    /// reach into manager state directly the way upstream's tests did.
    /// Visible throughout `rtc` and its descendants only; never crosses the
    /// `tunnel` module boundary.
    pub(super) inner: Arc<RTCManagerInner>,
}

#[allow(dead_code)]
impl RTCManagerHandle {
    pub fn graph(&self) -> Arc<crate::tunnel::graph::GraphState> {
        self.inner.graph.clone()
    }

    /// Reuse the data-plane lifecycle hooks without removing room membership.
    /// This closes idle sockets after a link is revoked, and cancels pending
    /// close timers when the owner reconnects the peer during the grace window.
    pub async fn graph_connection_changed(&self, peer: &str, allowed: bool) {
        let (tunnel, stdio) = if allowed {
            (
                &self.inner.tunnel_open_handlers,
                &self.inner.stdio_open_handlers,
            )
        } else {
            (
                &self.inner.tunnel_close_handlers,
                &self.inner.stdio_close_handlers,
            )
        };
        for handler in tunnel.read().await.iter() {
            handler(peer.to_string());
        }
        for handler in stdio.read().await.iter() {
            handler(peer.to_string());
        }
    }

    pub async fn send_graph(
        &self,
        peer: &str,
        message: crate::tunnel::graph::Message,
    ) -> Result<()> {
        let room = self.current_room().await;
        self.send_payload(peer, P2pPayload::Graph { room, message })
            .await
    }
    /// Builds a handle backed by fresh in-memory state, without touching
    /// `crate::net` or any real transport. Lets other modules' tests (e.g.
    /// `crate::tunnel::tcp`) register/fire handlers and drive join/leave
    /// notifications deterministically. The room is a fixed placeholder
    /// (`"test-room"`) since a handle built this way never calls
    /// `crate::net`, so no real room filtering is ever exercised against it.
    #[cfg(test)]
    pub fn for_test(self_id: &str) -> Self {
        Self {
            inner: Arc::new(RTCManagerInner::new(
                self_id.to_string(),
                PeerRole::Client,
                "test-room".to_string(),
            )),
        }
    }

    /// Joins `room` via mistl's shared transport and wires this manager's
    /// event pipeline to it. See this module's doc comment (seams 1-2) for
    /// what differs from upstream and why.
    pub async fn new(state: &Arc<AppState>, room: String, is_server: bool) -> Result<Self> {
        let role = if is_server {
            PeerRole::Server
        } else {
            PeerRole::Client
        };

        // `ensure_started` performs the one-time process-wide engine bring-up
        // (identity, signaling config, media-track wiring) the first time
        // *any* module calls it, and joins `room` (additively -- other
        // modules already in `room`, or in a different room, are
        // unaffected). `self_id` is mistl's DID-derived node id, taken from
        // the returned `Transport` rather than generated per-instance the
        // way the standalone `p2p` binary did.
        let transport = crate::net::ensure_started(state, RoomUse::Tunnel, room.clone()).await?;
        let self_id = transport.node_id.clone();

        let handle = Self {
            inner: Arc::new(RTCManagerInner::new(self_id, role, room)),
        };

        handle.register_route();
        handle.send_role_to_all().await;
        Ok(handle)
    }

    /// One FIFO worker per room keeps joins, leaves and payloads in order.
    fn register_route(&self) {
        let manager = Arc::downgrade(&self.inner);
        let (tx, rx) = event::raw_event_channel();
        let worker = tokio::spawn(event::run_payload_worker(manager.clone(), rx));
        ROUTES.write().expect("tunnel routes poisoned").insert(
            self.inner.room.clone(),
            Route {
                manager,
                tx,
                worker,
            },
        );
    }

    pub fn self_id(&self) -> &str {
        &self.inner.self_id
    }

    /// The room this manager currently addresses sends to / filters inbound
    /// events against. New relative to upstream, which kept the room
    /// entirely outside `RTCManagerHandle` (mistlib, as `p2p` used it, only
    /// ever had one).
    pub async fn current_room(&self) -> String {
        self.inner.room.clone()
    }

    pub async fn get_server_peers(&self) -> Vec<String> {
        self.get_server_peers_for("").await
    }

    /// Roles and forward keys are retained across a peer's leave (see
    /// `event::handle_leave`) so a transient disconnect doesn't lose routing
    /// information, so this filters both branches down to peers currently
    /// present in `peers` -- otherwise a departed peer whose capabilities we
    /// still remember would keep being routed to.
    ///
    /// A node-scoped `target` (`"{base}@{peer_id}"`, see
    /// [`crate::tunnel::forward_args::split_node_scope`]) pins routing to
    /// that one peer: this returns `vec![peer_id]` only if the peer is
    /// currently live AND has advertised the exact scoped target string, and
    /// returns an empty vec otherwise. A scoped target never falls back to
    /// the server-role-peer list below -- that fallback would route pinned
    /// traffic to a node the caller didn't ask for. Unscoped targets keep
    /// their original behavior: exact advertiser match, falling back to
    /// every live server-role peer when nobody advertises the target.
    pub async fn get_server_peers_for(&self, target: &str) -> Vec<String> {
        let live = self.inner.peers.read().await;

        if !target.is_empty() {
            let (_, scope) = split_node_scope(target);
            if let Some(scope) = scope {
                let keys = self.inner.peer_forward_keys.read().await;
                return if live.contains(scope)
                    && keys.get(scope).is_some_and(|k| k.contains(target))
                {
                    vec![scope.to_string()]
                } else {
                    Vec::new()
                };
            }

            let keys = self.inner.peer_forward_keys.read().await;
            let matched = keys
                .iter()
                .filter_map(|(id, keys)| {
                    if keys.contains(target) && live.contains(id) {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            if !matched.is_empty() {
                return matched;
            }
        }

        let roles = self.inner.peer_roles.read().await;
        roles
            .iter()
            .filter_map(|(id, role)| {
                if *role == PeerRole::Server && live.contains(id) {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Selects a single server peer for the given target and pins it: the
    /// first eligible peer (sorted by id) is remembered per target and keeps
    /// being returned while it is live and advertising, so a peer that shows
    /// up later cannot capture the traffic (this replaces upstream's
    /// round-robin load balancing/failover on purpose). Returns `None` when no
    /// peer is available yet, or when the pinned peer is currently gone.
    ///
    /// A node-scoped target (see [`get_server_peers_for`](Self::get_server_peers_for))
    /// always resolves to the same single pinned peer (or `None`) -- the
    /// round-robin cursor is a no-op in that case since there is at most one
    /// candidate.
    pub async fn select_server_peer_for(&self, target: &str) -> Option<String> {
        let mut peers = self.get_server_peers_for(target).await;
        let mut allowed = Vec::new();
        for peer in peers {
            if self.inner.graph.allows_traffic(&peer).await {
                allowed.push(peer);
            }
        }
        peers = allowed;
        if peers.is_empty() {
            return None;
        }
        if split_node_scope(target).1.is_some() {
            // Already pinned to one peer by the target itself.
            return peers.into_iter().next();
        }
        // Route pinning: the first peer chosen for a target keeps it. A
        // later peer advertising the same target (or `role=server`) never
        // takes over; if the pinned peer is currently unavailable we return
        // `None` (callers retry) instead of silently re-pinning elsewhere.
        // The pin is dropped by `clear_route_pin` when the forward is removed
        // -- the user's explicit re-target.
        // Exception: a peer picked for its role alone, before anyone had
        // advertised the target, makes way for the first one that does. It may
        // be any other node in the room whose role arrived earlier.
        let advertised = {
            let keys = self.inner.peer_forward_keys.read().await;
            keys.get(&peers[0]).is_some_and(|k| k.contains(target))
        };
        let mut pins = self.inner.route_pins.write().await;
        if let Some(pin) = pins.get(target)
            && (pin.advertised || !advertised)
        {
            return peers.contains(&pin.peer_id).then(|| pin.peer_id.clone());
        }
        // Deterministic first pick regardless of map iteration order, unless the
        // peer picked for its role turns out to advertise the target too.
        peers.sort();
        let kept = pins.get(target).filter(|pin| peers.contains(&pin.peer_id));
        let peer_id = kept.map_or_else(|| peers[0].clone(), |pin| pin.peer_id.clone());
        let pin = RoutePin {
            peer_id: peer_id.clone(),
            advertised,
        };
        pins.insert(target.to_string(), pin);
        Some(peer_id)
    }

    /// Forgets the pinned serve peer for `target` so the next selection
    /// picks afresh. Called when the user removes (or re-targets) a forward.
    pub async fn clear_route_pin(&self, target: &str) {
        self.inner.route_pins.write().await.remove(target);
    }

    /// The peer's current session epoch: incremented on each `EVENT_PEER_CONNECTED`
    /// for `peer_id`, `0` if the peer has never joined. Lets callers detect
    /// a fresh session for a peer_id (e.g. to purge state scoped to the
    /// prior session) versus a peer that never disconnected.
    pub async fn peer_epoch(&self, peer_id: &str) -> u64 {
        self.inner
            .peer_epochs
            .read()
            .await
            .get(peer_id)
            .copied()
            .unwrap_or(0)
    }

    pub async fn connected_peers(&self) -> Vec<String> {
        let mut peers = self
            .inner
            .peers
            .read()
            .await
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        peers.sort();
        peers
    }

    pub async fn send_forward_request(&self, peer_id: &str, ev: ForwardRequestEvent) -> Result<()> {
        self.send_payload(
            peer_id,
            P2pPayload::ForwardRequest {
                req_id: ev.req_id,
                proto: ev.proto,
                remote_addr: ev.remote_addr,
                target: ev.target,
            },
        )
        .await
    }

    pub async fn send_forward_response(
        &self,
        peer_id: &str,
        ev: ForwardResponseEvent,
    ) -> Result<()> {
        self.send_payload(
            peer_id,
            P2pPayload::ForwardResponse {
                req_id: ev.req_id,
                target: ev.target,
                accepted: ev.accepted,
            },
        )
        .await
    }

    /// Advertises `target` as servable by this node. When `target` is
    /// unscoped, this also advertises the self-scoped variant
    /// (`"{target}@{self_id}"`, see [`node_scoped_target`]) so a connecting
    /// client can pin to this specific node even though it was started with
    /// a plain, unscoped target. An already-scoped `target` is published
    /// as-is only.
    pub async fn publish_tunnel_target(&self, target: &str) {
        let mut keys = self.inner.self_forward_keys.write().await;
        keys.insert(target.to_string());
        if split_node_scope(target).1.is_none() {
            keys.insert(node_scoped_target(target, &self.inner.self_id));
        }
        drop(keys);
        self.send_capabilities_to_all().await;
    }

    /// Reverses [`publish_tunnel_target`](Self::publish_tunnel_target),
    /// removing the self-scoped variant alongside an unscoped `target` too.
    pub async fn unpublish_tunnel_target(&self, target: &str) {
        let mut keys = self.inner.self_forward_keys.write().await;
        keys.remove(target);
        if split_node_scope(target).1.is_none() {
            keys.remove(&node_scoped_target(target, &self.inner.self_id));
        }
        drop(keys);
        self.send_capabilities_to_all().await;
    }

    /// Sends a `t`-tagged side message (see [`crate::tunnel::notice`]) to one
    /// peer in the tunnel room. Not subject to the graph traffic policy: it
    /// carries UI state only, never tunneled data.
    pub async fn send_aux_to(&self, peer_id: &str, message: &serde_json::Value) -> Result<()> {
        anyhow::ensure!(
            !self
                .inner
                .graph
                .closed
                .load(std::sync::atomic::Ordering::Acquire),
            "tunnel session stopped"
        );
        let data = serde_json::to_vec(message)?;
        let room = self.current_room().await;
        session::send(&room, peer_id, Purpose::Tunnel, data).await
    }

    pub async fn send_tunnel_to(&self, peer_id: &str, data: Vec<u8>) -> Result<()> {
        self.send_payload(peer_id, P2pPayload::Tunnel { data })
            .await
    }

    pub async fn send_stdio_to(&self, peer_id: &str, data: Vec<u8>) -> Result<()> {
        self.send_payload(peer_id, P2pPayload::Stdio { data }).await
    }

    async fn send_role_to_all(&self) {
        let _ = self
            .send_payload(
                "",
                P2pPayload::Role {
                    role: self.inner.self_role.as_str().to_string(),
                },
            )
            .await;
    }

    async fn send_capabilities_to_all(&self) {
        let forwards = self
            .inner
            .self_forward_keys
            .read()
            .await
            .iter()
            .cloned()
            .collect();
        let _ = self
            .send_payload("", P2pPayload::Capabilities { forwards })
            .await;
    }

    /// Sends `payload` (JSON-encoded, as the `P2pPayload` wire envelope) to
    /// `peer_id` scoped to [`current_room`](Self::current_room), or
    /// broadcasts it room-wide when `peer_id` is empty. Messages to one peer go
    /// through an authenticated session (see [`crate::net::session`]) -- the same
    /// empty-string-means-broadcast convention `crate::net::send_broadcast`
    /// and mistlib-core's underlying send both use. Upstream called
    /// `mistlib::send_message_direct` directly (no room scoping, since
    /// mistlib, as `p2p` used it, only ever addressed one room); this
    /// crate's integration contract forbids that anywhere under
    /// `src/tunnel/`, so this goes through `crate::net` instead (see this
    /// module's doc comment, seam 3).
    async fn send_payload(&self, peer_id: &str, payload: P2pPayload) -> Result<()> {
        anyhow::ensure!(
            !self
                .inner
                .graph
                .closed
                .load(std::sync::atomic::Ordering::Acquire),
            "tunnel session stopped"
        );
        if matches!(
            &payload,
            P2pPayload::Tunnel { .. } | P2pPayload::Stdio { .. }
        ) {
            anyhow::ensure!(
                !peer_id.is_empty() && self.inner.graph.allows_traffic(peer_id).await,
                "graph policy blocks this connection"
            );
        }
        let data = serde_json::to_vec(&payload)?;
        let room = self.current_room().await;
        if peer_id.is_empty() {
            crate::net::send_broadcast(&room, data).await
        } else {
            session::send(&room, peer_id, Purpose::Tunnel, data).await
        }
    }

    /// Unregister only this room and break callbacks that hold manager clones.
    pub async fn close(&self) {
        self.inner
            .graph
            .closed
            .store(true, std::sync::atomic::Ordering::Release);
        let route = ROUTES
            .write()
            .expect("tunnel routes poisoned")
            .remove(&self.inner.room);
        if let Some(route) = route {
            route.worker.abort();
            let _ = route.worker.await;
        }
        self.inner.forward_request_handlers.write().await.clear();
        self.inner.forward_response_handlers.write().await.clear();
        self.inner.peer_leave_handlers.write().await.clear();
        self.inner.aux_handlers.write().await.clear();
        self.inner.tunnel_msg_handlers.write().await.clear();
        self.inner.tunnel_open_handlers.write().await.clear();
        self.inner.tunnel_close_handlers.write().await.clear();
        self.inner.stdio_msg_handlers.write().await.clear();
        self.inner.stdio_open_handlers.write().await.clear();
        self.inner.stdio_close_handlers.write().await.clear();
        let _ = crate::net::leave_room(RoomUse::Tunnel, &self.inner.room).await;
    }
}

/// Backward-compatible alias: the standalone `p2p` crate's
/// `rtc::RTCManager` name for the same type, kept so ported call sites (and
/// this port's frozen API surface) can use either name.
pub type RTCManager = RTCManagerHandle;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::session::AuthenticatedPeer;

    #[tokio::test]
    async fn same_peer_tunnel_and_stdio_stay_in_their_own_room_after_leave() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut managers = Vec::new();
        for room in ["route-a", "route-b"] {
            let manager = RTCManagerHandle {
                inner: Arc::new(RTCManagerInner::new(
                    "self".into(),
                    PeerRole::Client,
                    room.into(),
                )),
            };
            let tunnel = tx.clone();
            manager
                .on_tunnel_message(move |_, data| {
                    let _ = tunnel.send((room, "tunnel", data));
                })
                .await;
            let stdio = tx.clone();
            manager
                .on_stdio_message(move |_, data| {
                    let _ = stdio.send((room, "stdio", data));
                })
                .await;
            manager.register_route();
            managers.push(manager);
        }
        let send = |room: &str, byte| {
            for payload in [
                P2pPayload::Tunnel { data: vec![byte] },
                P2pPayload::Stdio { data: vec![byte] },
            ] {
                route_event(
                    mistlib::EVENT_RAW,
                    room,
                    AuthenticatedPeer::from("peer").into(),
                    &serde_json::to_vec(&payload).unwrap(),
                );
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for (room, byte) in [("route-a", 1), ("route-b", 2)] {
                send(room, byte);
                assert_eq!(rx.recv().await, Some((room, "tunnel", vec![byte])));
                assert_eq!(rx.recv().await, Some((room, "stdio", vec![byte])));
            }
            managers[0].close().await;
            send("route-a", 3);
            send("route-b", 4);
            assert_eq!(rx.recv().await, Some(("route-b", "tunnel", vec![4])));
            assert_eq!(rx.recv().await, Some(("route-b", "stdio", vec![4])));
            managers[1].close().await;
        })
        .await
        .unwrap();
    }
}
