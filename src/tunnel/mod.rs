//! WebRTC P2P tunnel: TCP/UDP port forwarding and a stdio-command bridge over
//! a mistlib room, ported near-verbatim from the standalone `p2p` binary
//! (`C:\Projects\tik-choco\p2p`) so mistl absorbs it as a first-class daemon
//! service instead of a separate executable a user would have to run and
//! keep track of on the side.
//!
//! ## Wire compatibility is deliberate
//!
//! `wire::TunnelMessage` and `rtc`'s `P2pPayload` envelope are never renamed
//! or restructured here (see their own module docs for the exact shape): a
//! `p2p` binary already deployed somewhere must keep being able to tunnel
//! against a `mistl` daemon, and vice versa. Only the seams around that wire
//! -- how a session is built, where its state lives, how a front end drives
//! it -- are re-seated onto mistl's daemon.
//!
//! ## Module map
//!
//! | module | concern |
//! |---|---|
//! | [`rtc`] | mistlib-room-backed signaling/data-channel manager |
//! | [`wire`] | on-the-wire `TunnelMessage` framing (base64 byte fields) |
//! | [`tcp`], [`udp`], [`proxy`] | the actual forwarded data planes |
//! | [`controller`], [`forward_args`], [`forward_runtime`], [`forward_store`] | forward lifecycle: add/remove/list, CLI argument parsing, disk persistence |
//! | [`negotiation`], [`auth`] | the two independent gates: negotiating a forward with a peer, and authorizing an incoming connection |
//! | [`room_store`] | recently-used room ids, for the dashboard/TUI room picker |
//! | [`session`] | [`session::SessionContext`], the shared state every front end (this module's IPC handler, the dashboard, the TUI) drives |
//! | [`stdio`], [`control_shell`] | side channels riding the same `RTCManager` (a stdio command bridge, a line-oriented shell) |
//! | [`tui`] | `mistl tunnel tui`: a daemon IPC client, not an in-process session (see its own module doc) |
//!
//! ## Sharing `crate::net` with ai/chat_relay/stream
//!
//! Every other daemon service that talks p2p (`ai`, `chat_relay`, `stream`)
//! goes through the same [`crate::net`] transport, which fans mistlib's one
//! process-wide raw-message handler out to every joined room. Nothing about
//! that changes here: [`rtc::RTCManagerHandle`] joins its room via
//! `net::ensure_started` like everyone else, and sends/receives through
//! `net::send_direct`/`net::send_broadcast`/a registered room handler. The
//! reason the tunnel's own traffic never collides with ai's or the chat
//! relay's on that shared byte stream is purely a matter of shape, the same
//! way those already coexist: tc-chat wires are tagged by a `type` field
//! naming a `tc-chat:*` kind, ai's by `v` + `type`, and the tunnel's `P2pPayload`/
//! `wire::TunnelMessage` envelope is tagged by `kind` (an internally-tagged
//! enum, `#[serde(tag = "kind")]`, snake_case, matching `p2p` byte-for-byte)
//! -- three disjoint discriminants on the same raw byte stream, so each
//! handler's own parse of someone else's bytes either fails outright or
//! (extremely unlikely) decodes into a shape it silently ignores. This is
//! exactly the contract [`crate::net`]'s own module doc describes, just with
//! a fourth participant added.
//!
//! ## What this module (as opposed to `session`) owns
//!
//! [`session::SessionContext`] is the portable, front-end-agnostic session
//! core (also driven directly by [`tui::run`] via daemon IPC, and by the
//! dashboard through the generic `POST /api/call` route -- see
//! `src/daemon/mod.rs::dispatch`). This top-level module owns the *daemon
//! integration* around it:
//!
//! - one session per joined room, primary first, sharing trust and forward storage;
//! - [`spawn_background`], the `[tunnel] enabled` autostart hook called from
//!   `daemon::daemon_main`, mirroring `crate::ai::spawn_provide_autoresume`'s
//!   posture: never fails daemon startup, just logs and leaves the tunnel
//!   not running;
//! - the background outcome-drain loop, which upstream's `p2p web` ran
//!   every 500ms (`p2p/src/web.rs`'s `BROADCAST_INTERVAL` loop) so
//!   forward-negotiation answers from peers get applied even between IPC
//!   calls -- ported here verbatim minus the state-broadcast half (no
//!   WebSocket push channel in this design; dashboard/TUI clients poll
//!   `tunnel.status` on their own schedule instead);
//! - [`handle`], implementing every `tunnel.*` IPC command in the
//!   integration contract verbatim -- see each match arm's doc comment below
//!   for its exact request/response shape. W6's dashboard panel and W7's
//!   `mistl tunnel tui` are both plain IPC clients of this same list, so
//!   changing a shape here is a wire break for both.

pub mod auth;
pub mod control_shell;
pub mod controller;
pub mod forward_args;
pub mod forward_runtime;
pub mod forward_store;
pub mod graph;
pub mod invite;
pub mod negotiation;
pub mod notice;
pub(crate) mod origin;
pub mod proposal_rules;
pub mod proxy;
pub mod room_store;
mod rooms;
mod status;
pub(crate) use rooms::set_room_if_unset;
use rooms::{SESSIONS, Sessions, room_join, room_leave, room_set, start, stop};
use status::status;
pub mod rtc;
pub mod session;
pub mod stdio;
pub mod tcp;
pub mod tui;
pub mod udp;
pub mod wire;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::daemon::AppState;
use crate::tunnel::auth::{AuthDecision, TrustKey};
use crate::tunnel::controller::{Direction, ForwardSpec, Proto};
use crate::tunnel::invite::Invite;
use crate::tunnel::negotiation::OutgoingForward;
use crate::tunnel::room_store::{RoomStore, default_room_store_path};
use crate::tunnel::session::{SessionContext, SessionError};

/// How often the background loop drains forward-negotiation outcomes for
/// the requester side (peers that answered a forward we asked them for --
/// see `SessionContext::drain_and_apply_outcomes`). Matches upstream `p2p
/// web`'s `BROADCAST_INTERVAL` (`p2p/src/web.rs`); there is no
/// state-broadcast half here because every front end (dashboard, TUI) polls
/// `tunnel.status` on its own schedule instead of subscribing to a push
/// channel the way upstream's WebSocket clients did.
const DRAIN_INTERVAL: Duration = Duration::from_millis(500);

const STOPPED: &str = "tunnel session is not running; run `mistl tunnel start` first";

fn next_pending_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub async fn active_conns() -> usize {
    let sessions = SESSIONS.read().await;
    let mut total = 0;
    for ctx in sessions.live() {
        total += ctx
            .controller
            .list_forwards()
            .await
            .iter()
            .map(|f| f.active_conns)
            .sum::<usize>();
    }
    total
}

/// Resume all configured rooms without failing daemon startup.
pub fn spawn_background(state: Arc<AppState>) {
    if !state.config().tunnel.enabled {
        info!("tunnel: disabled via config; not auto-starting (run `mistl tunnel start` manually)");
        return;
    }
    tokio::spawn(async move {
        // A config save may have disabled the service while startup was queued.
        let _apply = state.config_apply.lock().await;
        if !state.network.permitted() || !state.config().tunnel.enabled {
            return;
        }
        match start(&state).await {
            Ok(result) => info!(%result, "tunnel: auto-started from [tunnel] enabled = true"),
            Err(error) => warn!(
                %error,
                "tunnel: [tunnel] enabled = true, but auto-start failed; the daemon keeps running \
                 without a tunnel session -- fix the problem and run `mistl tunnel start`"
            ),
        }
    });
}

fn room_arg(args: &Value) -> Result<Option<&str>> {
    match args.get("room") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(room)) => Ok(Some(room.trim())),
        _ => bail!("room must be a string"),
    }
}

fn candidates<'a>(sessions: &'a Sessions, args: &Value) -> Result<Vec<&'a SessionContext>> {
    if let Some(room) = room_arg(args)? {
        return Ok(vec![sessions.ctx(Some(room))?]);
    }
    anyhow::ensure!(sessions.running(), "{STOPPED}");
    Ok(sessions.live().collect())
}

fn unique_room<'a>(rooms: &[&'a str], item: &str, primary: Option<&str>) -> Result<&'a str> {
    match rooms {
        [] => bail!("not found: {item}"),
        [only] => Ok(only),
        _ => {
            if let Some(room) = rooms.iter().find(|room| Some(**room) == primary) {
                return Ok(room);
            }
            bail!(
                "{item} is in multiple rooms ({}); specify a room",
                rooms.join(", ")
            )
        }
    }
}

/// Maps a [`SessionError`] to the `anyhow::Error` shape the integration
/// contract promises callers: `NotFound` messages are prefixed `not found: `
/// so a client can tell "the id/target you asked about is already gone"
/// apart from every other failure without string-matching the rest of the
/// message.
fn session_err(err: SessionError) -> anyhow::Error {
    match err {
        SessionError::NotFound(msg) => anyhow::anyhow!("not found: {msg}"),
        SessionError::Invalid(msg) => anyhow::anyhow!("{msg}"),
    }
}

/// `tunnel.room.list {} -> {"rooms":[{"room":"..","last_used_ms":0}]}`
///
/// Reads the on-disk room-history store directly (no live session needed --
/// mirrors upstream's Web UI `GET /api/rooms`, which read the same store
/// independent of `SessionContext`).
async fn room_list() -> Result<Value> {
    let store = RoomStore::load(default_room_store_path())
        .await
        .context("tunnel: loading room store")?;
    let rooms: Vec<Value> = store
        .list()
        .await
        .into_iter()
        .map(|entry| json!({ "room": entry.room_id, "last_used_ms": entry.last_used_ms }))
        .collect();
    Ok(json!({ "rooms": rooms }))
}

/// `tunnel.forward.add {"direction":"serve|connect","proto":"tcp|udp","addr":"..","listen_port":0,"target":".."} -> {"added":true}`
///
/// Adds the forward directly to the running controller -- this is the
/// "I already know I want this forward" path (mirrors upstream `p2p
/// serve`/`p2p connect`'s own direct `controller.add_forward` calls), not
/// the peer-negotiated "ask a peer to let me forward through them" path
/// (that's `tunnel.forward.accept`/`tunnel.forward.reject`, the other side
/// of `SessionContext::resolve_forward`). Requires a running session.
async fn forward_add(args: Value) -> Result<Value> {
    let sessions = SESSIONS.write().await;
    let ctx = sessions.ctx(room_arg(&args)?)?;

    let direction = match args.get("direction").and_then(Value::as_str) {
        Some("serve") => Direction::Serve,
        Some("connect") => Direction::Connect,
        other => bail!(
            "tunnel.forward.add: `direction` must be \"serve\" or \"connect\" (got {other:?})"
        ),
    };
    let proto_name = args
        .get("proto")
        .and_then(Value::as_str)
        .context("tunnel.forward.add requires `proto`")?;
    let proto = Proto::from_name(proto_name)
        .with_context(|| format!("tunnel.forward.add: {proto_name:?}"))?;
    let addr = args
        .get("addr")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let listen_port = args
        .get("listen_port")
        .and_then(Value::as_i64)
        .unwrap_or(-1) as i32;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .context("tunnel.forward.add requires `target`")?
        .to_string();

    let spec = ForwardSpec {
        direction,
        proto,
        addr,
        listen_port,
        target,
    };
    add_local_forward(ctx, spec).await?;
    Ok(json!({ "added": true }))
}

/// Adds and persists a forward the local user asked for.
async fn add_local_forward(ctx: &SessionContext, spec: ForwardSpec) -> Result<()> {
    let graph = ctx.manager.graph();
    let _guard = graph.mutation.lock().await;
    crate::tunnel::controller::check_listen_available(&spec)?;
    ctx.controller
        .add_forward(spec.clone())
        .await
        .with_context(|| format!("tunnel.forward.add: {:?}", spec.target))?;
    // Best-effort persistence: a forward that starts working this session
    // but fails to save to disk (full disk, permissions) still works now --
    // it just won't be restored automatically on the next `tunnel.start`,
    // exactly like `SessionContext::apply_forward_outcome` treats its own
    // `forward_store.add` call upstream.
    if let Err(error) = ctx.forward_store.add(&ctx.room, &spec).await {
        warn!(%error, forward_target = %spec.target, "tunnel: forward added but failed to persist; it will not survive a restart");
    }
    Ok(())
}

fn invite_arg(args: &Value) -> Result<Invite> {
    Invite::parse(
        args.get("link")
            .and_then(Value::as_str)
            .context("an invite link (`link`) is required")?,
    )
}

/// `tunnel.invite.create {"targets":["tcp:8080"]?,"name":".."?} ->
/// {"link":"..","room":"..","peer":"..","services":[{"proto":"tcp","port":8080}],"name":".."}`
///
/// `targets` may be omitted while exactly one service is served. Forwards a
/// remote peer created through a graph grant are never offered.
async fn invite_create(args: Value) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let ctx = sessions.ctx(room_arg(&args)?)?;
    let targets: Vec<String> = match args.get("targets") {
        None | Some(Value::Null) => Vec::new(),
        Some(targets) => serde_json::from_value(targets.clone())
            .context("tunnel.invite.create: `targets` must be a list of strings")?,
    };
    let graph = ctx.manager.graph();
    let mut served = Vec::new();
    for forward in ctx.controller.list_forwards().await {
        if forward.spec.direction == Direction::Serve
            && !graph.is_remote_forward(&forward.spec.target).await
        {
            served.push(forward.spec.target);
        }
    }
    let room = ctx.room.clone();
    let invite = Invite::new(
        room,
        ctx.manager.self_id().to_string(),
        invite::select_services(&served, &targets)?,
        args.get("name").and_then(Value::as_str).unwrap_or_default(),
    )?;
    let mut value = invite.to_json();
    value["link"] = json!(invite.link()?);
    Ok(value)
}

/// `tunnel.invite.parse {"link":".."} -> {"room","peer","services","name",
/// "current_room":"..","already_joined":bool,"switches_room":false}`. Shows what a link would do,
/// without doing it.
async fn invite_parse(state: &Arc<AppState>, args: Value) -> Result<Value> {
    let invite = invite_arg(&args)?;
    let sessions = SESSIONS.read().await;
    let current = sessions
        .names(&state.config().tunnel)
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut value = invite.to_json();
    value["switches_room"] = json!(false);
    value["already_joined"] = json!(sessions.live().any(|ctx| ctx.room == invite.room));
    value["current_room"] = json!(current);
    Ok(value)
}

/// `tunnel.invite.join {"link":"..","listen_port":0?} -> {"room","peer","name",
/// "previous_room":null,"services":[{"proto","port","target",
/// "local":"127.0.0.1:8080","already_connected":bool}]}`
///
/// Enters the invite's room and opens a loopback listener per service, pinned
/// to the host. Repeating it keeps the listeners (see [`invite::plan`]).
async fn invite_join(state: &Arc<AppState>, args: Value) -> Result<Value> {
    let invite = invite_arg(&args)?;
    let listen_port = match args.get("listen_port") {
        None | Some(Value::Null) => None,
        Some(port) => Some(
            serde_json::from_value::<u16>(port.clone())
                .ok()
                .filter(|port| *port > 0)
                .context("the local port must be 1-65535")?,
        ),
    };
    if crate::identity::current(state).await?.node_id() == invite.peer {
        bail!("this invite link was made on this node; open it on the other machine");
    }
    let mut sessions = SESSIONS.write().await;
    // A stopped session may restore this exact listener. Validate the
    // request shape now and plan ports once every saved room has resumed.
    anyhow::ensure!(
        listen_port.is_none() || invite.services.len() == 1,
        "a local port can only be chosen for an invite with one service"
    );
    sessions.join(state, &invite.room).await?;
    let ctx = sessions.ctx(Some(&invite.room))?;
    let mut others = Vec::new();
    for other in sessions.live().filter(|c| c.room != invite.room) {
        others.extend(other.controller.list_forwards().await);
    }
    let plans = invite::plan(
        &invite,
        &ctx.controller.list_forwards().await,
        &others,
        listen_port,
    )?;
    let mut services = Vec::new();
    for (service, plan) in invite.services.iter().zip(plans) {
        services.push(json!({
            "proto": service.proto,
            "port": service.port,
            "target": plan.spec().target,
            "local": plan.local(),
            "already_connected": matches!(plan, invite::Plan::Keep(_)),
        }));
        if let invite::Plan::Add { spec, replace } = plan {
            if replace {
                ctx.remove_forward(&spec.target)
                    .await
                    .map_err(session_err)?;
            }
            add_local_forward(ctx, spec).await?;
        }
    }
    Ok(json!({
        "room": invite.room,
        "peer": invite.peer,
        "name": invite.name,
        "previous_room": null,
        "services": services,
    }))
}

/// `tunnel.forward.propose` accepts either of two argument shapes:
///
/// * **friendly** (ported byte-for-byte from p2p's `post_forwards` --
///   `{"proto":"tcp|udp","local":"127.0.0.1:8080","remote":"host:port",
///   "peer_id":".."(optional)}`), the shape the dashboard's "propose a
///   forward" form sends. `local`/`remote` are required and trimmed;
///   `listen_port` is parsed out of `local` via
///   [`crate::tunnel::session::parse_addr_port`] (rejecting anything that
///   isn't `host:port`), and `target` is built as
///   `node_scoped_target(&forward_key(&proto, remote), &peer_id)`
///   (`proto:port@peer`) so the proposal is pinned to whichever peer ends up
///   handling it. When `peer_id` is omitted or blank it is resolved from
///   [`crate::tunnel::rtc::RTCManager::connected_peers`] instead of making
///   the caller look it up first: exactly one connected peer is used
///   automatically, zero is `"no peers connected"`, and two or more is
///   `"multiple peers connected; peer_id is required"`. This single-peer
///   default is the main thing that makes p2p's UI feel easy (propose a
///   forward without first having to go copy a peer id out of the peer
///   list), so it is ported here verbatim rather than only in the frontend.
/// * **explicit** (the original shape, still used by `mistl tunnel
///   propose`) -- `{"peer_id":"..","proto":"tcp|udp","listen_port":0,
///   "local_addr":"..","remote_addr":"..","target":".."}`, where the caller
///   already built `target` and `listen_port` itself and `peer_id` is
///   mandatory.
///
/// Which shape was sent is detected by the presence of `local`/`remote`
/// (friendly) vs. `target` (explicit); a request with neither is rejected.
/// Both shapes converge on the same [`OutgoingForward`] draft and the same
/// `ctx.send_outgoing_forward` call, so the negotiation itself (landing in
/// the peer's `pending_forwards` queue, `tunnel.status`'s
/// `pending_outgoing`, auto-establishing the connect-side forward on
/// acceptance -- see `SessionContext::apply_forward_outcome`) behaves
/// identically either way.
///
/// `-> {"ok":true, "message":"..", "peer_id":"<the peer actually used>",
/// "target":"<the target actually built>"}` -- `peer_id`/`target` are
/// echoed back in both shapes (not just the friendly one) so a caller that
/// omitted `peer_id` can see which peer was auto-selected.
async fn forward_propose(args: Value) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let ctx = if let Some(room) = room_arg(&args)? {
        sessions.ctx(Some(room))?
    } else if let Some(peer) = args["peer_id"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let mut matches = Vec::new();
        for ctx in sessions.live() {
            if ctx
                .manager
                .connected_peers()
                .await
                .iter()
                .any(|p| p == peer)
            {
                matches.push(ctx.room.as_str());
            }
        }
        let primary = sessions.0.first().context(STOPPED)?.room.as_str();
        sessions.ctx(Some(unique_room(
            &matches,
            &format!("connected peer {peer}"),
            Some(primary),
        )?))?
    } else {
        sessions.ctx(None)?
    };

    let proto = args
        .get("proto")
        .and_then(Value::as_str)
        .unwrap_or("tcp")
        .trim()
        .to_lowercase();
    // Validated up front so an unknown protocol fails here rather than
    // after the proposal has already been sent to the peer.
    Proto::from_name(&proto).with_context(|| format!("tunnel.forward.propose: {proto:?}"))?;

    let friendly_shape = args.get("local").is_some() || args.get("remote").is_some();

    let draft = if friendly_shape {
        let local = args
            .get("local")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let remote = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if local.is_empty() || remote.is_empty() {
            bail!("tunnel.forward.propose requires `local` and `remote`");
        }
        let Some(listen_port) = crate::tunnel::session::parse_addr_port(local) else {
            bail!("tunnel.forward.propose: `local` must be host:port");
        };

        let peer_id = match args
            .get("peer_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p) => p.to_string(),
            None => {
                let peers = ctx.manager.connected_peers().await;
                match peers.len() {
                    0 => bail!("no peers connected"),
                    1 => peers[0].clone(),
                    _ => bail!("multiple peers connected; peer_id is required"),
                }
            }
        };

        // The target is a forward key (`proto:port@node`), not `proto:host:port`:
        // the receiver only accepts that grammar (it becomes a trust-store
        // key) and silently drops anything else. The host still travels in
        // `remote_addr`.
        let target = crate::tunnel::forward_args::node_scoped_target(
            &crate::tunnel::forward_args::forward_key(&proto, remote),
            &peer_id,
        );
        OutgoingForward {
            peer_id,
            proto,
            listen_port,
            local_addr: local.to_string(),
            remote_addr: remote.to_string(),
            target,
            ..Default::default()
        }
    } else {
        let peer_id = args
            .get("peer_id")
            .and_then(Value::as_str)
            .context("tunnel.forward.propose requires `peer_id`")?
            .to_string();
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .context("tunnel.forward.propose requires `local`/`remote` or `target`")?
            .to_string();
        // `mistl tunnel propose` sends only the target; without an address the
        // peer's serve forward would have nothing to connect to, so default
        // to the target port on the peer's loopback.
        let remote_addr = args
            .get("remote_addr")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let (base, _) = crate::tunnel::forward_args::split_node_scope(&target);
                let port = base.rsplit(':').next().unwrap_or_default();
                format!("127.0.0.1:{port}")
            });
        OutgoingForward {
            peer_id,
            proto,
            listen_port: args
                .get("listen_port")
                .and_then(Value::as_i64)
                .unwrap_or(-1) as i32,
            local_addr: args
                .get("local_addr")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            remote_addr,
            target,
            ..Default::default()
        }
    };

    // The local listener only opens once the peer accepts; refuse a busy
    // port now rather than after the round trip.
    crate::tunnel::controller::check_listen_port(
        Proto::from_name(&draft.proto)?,
        &draft.local_addr,
        draft.listen_port,
    )?;
    // The peer drops a proposal whose target it would refuse without
    // answering, so refuse it here where the caller can see why.
    if !crate::tunnel::forward_args::is_valid_remote_target(&draft.target) {
        bail!(
            "tunnel.forward.propose: invalid target {:?} (expected proto:port[@node])",
            draft.target
        );
    }
    let peer_id = draft.peer_id.clone();
    let target = draft.target.clone();
    let message = ctx
        .send_outgoing_forward(draft)
        .await
        .map_err(session_err)?;
    Ok(json!({ "ok": true, "message": message, "peer_id": peer_id, "target": target }))
}

/// `tunnel.forward.propose.cancel {"req_id":".."} -> {"ok":bool}`. Withdraws
/// a proposal this node sent and the peer has not answered yet (`req_id` is
/// `pending_outgoing[].req_id`). The peer is told best-effort so its approval
/// row disappears; `ok` is `false` when the proposal was already answered or
/// is unknown.
async fn forward_propose_cancel(args: Value) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let req_id = args
        .get("req_id")
        .and_then(Value::as_str)
        .context("tunnel.forward.propose.cancel requires `req_id`")?;
    for ctx in candidates(&sessions, &args)? {
        if ctx.cancel_outgoing_forward(req_id).await {
            return Ok(json!({"ok":true}));
        }
    }
    Ok(json!({"ok":false}))
}

/// `tunnel.forward.remove {"target":".."} -> {"removed":true}`
async fn forward_remove(args: Value) -> Result<Value> {
    let sessions = SESSIONS.write().await;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .context("tunnel.forward.remove requires `target`")?;
    let mut matches = Vec::new();
    for ctx in candidates(&sessions, &args)? {
        if ctx
            .controller
            .list_forwards()
            .await
            .iter()
            .any(|f| f.key == target)
        {
            matches.push(ctx.room.as_str());
        }
    }
    let room = unique_room(&matches, &format!("forward {target}"), None)?;
    sessions
        .ctx(Some(room))?
        .remove_forward(target)
        .await
        .map_err(session_err)?;
    Ok(json!({ "removed": true }))
}

/// `tunnel.port.check {"proto":"tcp|udp","addr":"127.0.0.1:8080"} ->
/// {"available":bool,"error"?:"..","suggestion"?:"127.0.0.1:8081"}`. Lets
/// the dashboard refuse a busy local listener address before it is
/// submitted. Needs no running session: it only bind-probes this machine.
async fn port_check(args: Value) -> Result<Value> {
    let proto = Proto::from_name(args.get("proto").and_then(Value::as_str).unwrap_or("tcp"))?;
    let addr = args
        .get("addr")
        .and_then(Value::as_str)
        .context("tunnel.port.check requires `addr`")?
        .trim()
        .to_string();
    let (host, _) = addr.rsplit_once(':').context("address must be host:port")?;
    let host = host.to_string();
    let port = crate::tunnel::session::parse_addr_port(&addr)
        .filter(|port| (1..=65535).contains(port))
        .context("port must be 1–65535")?;
    tokio::task::spawn_blocking(move || {
        match crate::tunnel::controller::check_listen_port(proto, &addr, port) {
            Ok(()) => json!({ "available": true }),
            Err(error) => {
                let suggestion = crate::tunnel::controller::suggest_listen_port(proto, &addr, port)
                    .map(|free| format!("{host}:{free}"));
                json!({ "available": false, "error": error.to_string(), "suggestion": suggestion })
            }
        }
    })
    .await
    .context("tunnel.port.check")
}

/// `tunnel.auth.approve {"id":1,"remember":bool} -> {"ok":true}` and its
/// `tunnel.auth.deny` sibling (`allow = false`). Resolves one entry from
/// `Snapshot.pending_auth` (the per-connection "a peer wants to reach target
/// X through this node" prompt) -- `remember` upgrades the decision to
/// `AllowAlways`/`DenyAlways` so the trust store remembers it for next time,
/// exactly like the TUI's `Y`/`N` keys (vs. plain `y`/`n`) do.
async fn auth_resolve(args: Value, allow: bool) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let id = args
        .get("id")
        .and_then(Value::as_u64)
        .context("tunnel.auth.approve/deny requires a numeric `id`")?;
    let remember = args
        .get("remember")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let decision = match (allow, remember) {
        (true, false) => AuthDecision::Allow,
        (true, true) => AuthDecision::AllowAlways,
        (false, false) => AuthDecision::Deny,
        (false, true) => AuthDecision::DenyAlways,
    };
    for ctx in candidates(&sessions, &args)? {
        if ctx.resolve_pending_auth(id, decision).await {
            return Ok(json!({"ok":true}));
        }
    }
    bail!("not found: pending authorization {id} no longer exists")
}

/// Find a proposal once, then resolve its process-wide numeric id. A
/// withdrawal and a new request with the same wire id must not redirect
/// an approval that is already in flight.
async fn find_proposal<'a>(
    contexts: Vec<&'a SessionContext>,
    args: &Value,
) -> Result<(&'a SessionContext, u64)> {
    let wire = args["req_id"].as_str();
    let local = args["id"].as_u64().or_else(|| args["req_id"].as_u64());
    anyhow::ensure!(
        wire.is_some() || local.is_some(),
        "tunnel.forward.accept/reject requires a string `req_id` or numeric `id`"
    );
    let mut found: Option<(&SessionContext, u64)> = None;
    for ctx in contexts {
        for row in ctx.negotiator.list_incoming().await {
            let matches = match wire {
                Some(req_id) => row.req_id == req_id,
                None => Some(row.id) == local,
            };
            if matches {
                if let Some((first, _)) = found {
                    bail!(
                        "ambiguous forward request in rooms {} and {}. Specify the numeric id",
                        first.room,
                        ctx.room
                    );
                }
                found = Some((ctx, row.id));
            }
        }
    }
    found.context("not found: forward request no longer exists")
}

async fn forward_resolve(args: Value, allow: bool) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let (ctx, id) = find_proposal(candidates(&sessions, &args)?, &args).await?;
    ctx.resolve_forward(id, allow).await.map_err(session_err)?;
    Ok(json!({ "ok": true }))
}

/// `tunnel.trust.revoke {"key":..} -> {"ok":bool}`
///
/// `key` accepts either shape a caller naturally has to hand:
///
/// * the **opaque string** a `trust` entry in `tunnel.status` carries as its
///   own `key` field (`SessionContext::trust_key_id`) -- what the dashboard
///   and the TUI echo straight back from the row they rendered, without
///   needing to know how the id is composed; or
/// * the **object** `TrustKey` serializes as
///   (`{"peer_id":"..","forward_key":".."}`) -- what `mistl tunnel trust
///   --revoke <peer_id>@<forward_key>` builds directly from CLI arguments,
///   where no snapshot row was ever fetched to echo.
///
/// `ok` is `false` (not an error) when the entry was already gone, mirroring
/// `TrustStore::remove`'s own `Result<bool>`.
async fn trust_revoke(args: Value) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let ctx = sessions.live().next().context(STOPPED)?;
    let key_value = args
        .get("key")
        .cloned()
        .context("tunnel.trust.revoke requires `key`")?;
    let removed = match key_value {
        Value::String(key) => ctx.remove_trust_by_key(&key).await.map_err(session_err)?,
        other => {
            let key: TrustKey = serde_json::from_value(other).context(
                "tunnel.trust.revoke: `key` must be either the opaque string a `trust` entry in \
                 `tunnel.status` carries, or the object {\"peer_id\":\"..\",\"forward_key\":\"..\"}",
            )?;
            ctx.remove_trust(&key.peer_id, &key.forward_key)
                .await
                .map_err(session_err)?
        }
    };
    Ok(json!({ "ok": removed }))
}

/// Rule edits work while stopped and immediately re-evaluate a live queue.
async fn rules_edit(args: Value, update: bool) -> Result<Value> {
    let patch: proposal_rules::RulePatch = serde_json::from_value(args.clone())?;
    let store = proposal_rules::store().await?;
    let rule = if update {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .context("tunnel.rules.update requires `id`")?
            .trim();
        store.update(id, patch).await?
    } else {
        store.add(patch).await?
    };
    let sessions = SESSIONS.read().await;
    let mut applied = 0;
    for ctx in sessions.live() {
        applied += ctx.apply_proposal_rules().await;
    }
    Ok(json!({ "rule": rule, "applied": applied }))
}

/// IPC entry point for every `tunnel.*` command (see the integration
/// contract's frozen `tunnel.*` list -- W6's dashboard panel and W7's `mistl
/// tunnel tui` are both plain clients of exactly this list, so every
/// request/response shape here is load-bearing for both).
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "tunnel.status" => status(state).await,
        "tunnel.rules.list" => Ok(json!({ "rules": proposal_rules::store().await?.list().await })),
        "tunnel.rules.add" => rules_edit(args, false).await,
        "tunnel.rules.update" => rules_edit(args, true).await,
        "tunnel.rules.remove" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .context("tunnel.rules.remove requires `id`")?
                .trim();
            Ok(json!({ "ok": proposal_rules::store().await?.remove(id).await? }))
        }
        "tunnel.graph.command" => {
            let sessions = SESSIONS.read().await;
            let room = room_arg(&args)?.context("room is required")?;
            let ctx = sessions.ctx(Some(room))?;
            let node_id = args
                .get("node_id")
                .and_then(Value::as_str)
                .context("node_id is required")?;
            let action =
                serde_json::from_value(args.get("action").cloned().context("action is required")?)?;
            ctx.graph_command(node_id, action, room).await
        }
        "tunnel.start" => start(state).await,
        "tunnel.stop" => stop(state).await,
        "tunnel.room.set" => room_set(state, args).await,
        "tunnel.room.new" => room_set(state, json!({})).await,
        "tunnel.room.join" => room_join(state, args).await,
        "tunnel.room.leave" => room_leave(state, args).await,
        "tunnel.room.list" => room_list().await,
        "tunnel.forward.add" => forward_add(args).await,
        "tunnel.forward.propose" => forward_propose(args).await,
        "tunnel.forward.propose.cancel" => forward_propose_cancel(args).await,
        "tunnel.forward.remove" => forward_remove(args).await,
        "tunnel.port.check" => port_check(args).await,
        "tunnel.invite.create" => invite_create(args).await,
        "tunnel.invite.parse" => invite_parse(state, args).await,
        "tunnel.invite.join" => invite_join(state, args).await,
        "tunnel.auth.approve" => auth_resolve(args, true).await,
        "tunnel.auth.deny" => auth_resolve(args, false).await,
        "tunnel.forward.accept" => forward_resolve(args, true).await,
        "tunnel.forward.reject" => forward_resolve(args, false).await,
        "tunnel.trust.revoke" => trust_revoke(args).await,
        _ => bail!("unknown command: {cmd}"),
    }
}
