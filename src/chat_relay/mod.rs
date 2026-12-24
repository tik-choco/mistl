//! tc-chat relay: joins configured tc-chat rooms so signed `tc-chat:*` wires
//! keep arriving -- and get answered/replayed to other late joiners -- even
//! while no tc-chat browser tab is open on this machine. A standing
//! relay/bot for tc-chat's own wire protocol, sharing only the `crate::net`
//! transport with the daemon's other room-scoped protocols (`ai`, `storage`,
//! `tunnel`, the stream relay).
//!
//! IPC surface: `chat.rooms` and `chat.log`, handled by [`handle`].
//!
//! ## Protocol (interop contract with tc-chat's web client)
//!
//! - Every relayed message is a JSON object tagged `type: "tc-chat:post"`
//!   (`tc-chat/src/hooks/usePostStream.ts`), or one of its siblings
//!   `"tc-chat:reaction"` / `"tc-chat:post-edit"` / `"tc-chat:post-delete"`.
//!   Do **not** target the older `"tc-chat:message"` type the tc-chat *CLI*
//!   (`tc-chat/cli/src/wire.rs`) still uses -- the web client (and thus real
//!   users) speaks `tc-chat:post`.
//! - `signature` is an Ed25519 signature, base64url-encoded *without*
//!   padding, over the UTF-8 bytes of [`crate::wiresign::stable_stringify`]
//!   applied to the wire with `signature` itself removed -- byte-identical to
//!   tc-chat's `src/lib/wireSign.ts` `signingPayload`. It is keyed by
//!   `fromId`, a `did:key:z...` string using the *same* did:key derivation as
//!   [`crate::identity`], so [`crate::identity::verify`] verifies these wires
//!   directly.
//! - The same four types also arrive as Signed Envelope v2 records (`v: 2`,
//!   see [`post`]). Those have no top-level `id`; `recordId` takes its place.
//!   A record is stored only when its signed `collection` names the room it
//!   arrived in, and input claiming v2 is never retried under the v1 rules.
//! - The room id is the raw, unhashed room string (tc-chat's own room ids
//!   match `^[A-Za-z0-9_-]{1,64}$`); joining the same room string joins the
//!   same mistlib swarm, the same convention `crate::stream::relay` uses.
//! - There are no acks. Catch-up is by history replay: on join, a peer
//!   broadcasts an (unsigned, untargeted) `tc-chat:history-request
//!   {id, roomId}`; any peer already in the room -- a tc-chat tab, or another
//!   mistl relay -- unicasts back every wire in its per-room log, verbatim,
//!   including the original signature. Because the signature covers the
//!   original `fromId` and not the relayer, this is trust-free: the receiver
//!   re-verifies every replayed wire exactly like a live broadcast (see
//!   `tc-chat/src/hooks/useHistorySync.ts`, and the CLI's port of the same
//!   idea in `tc-chat/cli/src/archive.rs`). This module persists and replays
//!   wires **verbatim** (the exact bytes received) rather than
//!   re-serializing them, both because re-serializing through a
//!   `serde_json::Value` would reorder keys (breaking nothing
//!   cryptographically, since verification re-canonicalizes anyway, but
//!   breaking the "byte-identical replay" contract this module aims for) and
//!   because it's simply less code.
//! - Structured post kinds (`text`/`project`/`event`) carry only a `cid`; the
//!   JSON body (`{title?, text?, ...}`) lives in mistlib's own
//!   process-singleton content store (`mistlib::app::storage_get`/`storage_add`,
//!   wired up by `crate::net::start_engine`) -- a **different** store than
//!   [`crate::storage`], which is mistl's own local, independently-configured
//!   block store. `chat.log` best-effort-resolves this for display;
//!   see [`resolve_body_text`].
//! - tc-chat peers' mistlib node ids are random per-session UUIDs unrelated
//!   to their DID. Signed `fromId` identifies the leaf key; `chat.log`
//!   reports a verified grant's root as `senderId` when available.
//!
//! ## Room disambiguation
//!
//! `crate::net::register_handler`'s raw-event fan-out doesn't tag which of
//! this process's several joined rooms an event arrived from -- fine for
//! the daemon's other room protocols (whose wires are self-contained and
//! room-agnostic), but not fine here: with more than one `chat_relay.rooms` entry configured, an
//! older v1 `tc-chat:post` wire carries no room id of its own (it relies entirely on
//! room-scoped transport delivery), so two rooms could not be told apart from
//! payload alone. Wires that do name a room (`roomId` in v1, `collection` in
//! v2) are checked against the room they arrived in. This module uses
//! [`crate::net::register_room_handler`], which mistlib does tag with the
//! originating room.
//!
//! ## mistlib gotchas (see `crate::net`'s module doc for the general version)
//!
//! `join_room` (via `crate::net::ensure_started`) is fire-and-forget with no
//! "room ready" signal, so a send immediately after joining can transiently
//! fail with `"room '<id>' is not joined"` while the session is still being
//! built. [`request_history`] waits [`HISTORY_REQUEST_DELAY`] before its
//! first broadcast (mirroring tc-chat's own `REQUEST_DELAY_MS`) and retries
//! on failure a few times with a short backoff -- the same idiom
//! `crate::stream::relay`'s cascade republish uses.

pub(crate) mod post;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, OnceCell};
use tracing::{debug, warn};

use crate::daemon::AppState;
use crate::net::RoomUse;
use post::ChatWire;

/// Handle `chat.*` IPC commands:
/// - `chat.rooms` `{}` -> `{enabled, rooms: [{room, joined, join_state, join_error}]}`
///   (relay status; see `net::add_join_state`)
/// - `chat.log` `{room, limit?}` -> `[{id, type, fromId, senderId, delegated, ...}]`
///   (relayed tc-chat wires for `room`, oldest first; `root` is present only
///   for a valid grant, `legacy_delegation` for an old delegation; see
///   [`chat_log`])
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "chat.rooms" => rooms_status(state).await,
        "chat.log" => {
            let args: ChatLogArgs =
                serde_json::from_value(args).context("chat.log: invalid arguments")?;
            chat_log(state, &args.room, args.limit.unwrap_or(50)).await
        }
        _ => bail!("unknown chat command: {cmd}"),
    }
}

#[derive(Deserialize)]
struct ChatLogArgs {
    room: String,
    #[serde(default)]
    limit: Option<usize>,
}

/// Random lowercase-hex wire id (16 bytes -> 32 hex chars), matching the id
/// shape tc-chat's own client generates.
fn random_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

const WIRE_POST: &str = "tc-chat:post";
const WIRE_REACTION: &str = "tc-chat:reaction";
const WIRE_POST_EDIT: &str = "tc-chat:post-edit";
const WIRE_POST_DELETE: &str = "tc-chat:post-delete";
const WIRE_HISTORY_REQUEST: &str = "tc-chat:history-request";

/// Most-recent wires kept per room, matching tc-chat's own replay cap
/// (`useHistorySync.ts` persists/replays up to 600).
const WIRELOG_CAP: usize = 600;
/// Minimum gap between two history replays sent to the same requester in the
/// same room, matching tc-chat's `ANSWER_THROTTLE_MS`.
const REPLAY_THROTTLE: Duration = Duration::from_secs(3);
/// Delay before this relay's own catch-up `tc-chat:history-request`, giving
/// the room's session (and other subscribers) time to settle after join --
/// matches tc-chat's own `REQUEST_DELAY_MS`.
const HISTORY_REQUEST_DELAY: Duration = Duration::from_millis(700);
/// Largest raw wire accepted from a peer (checked before any parsing,
/// verification or persistence).
const MAX_WIRE_BYTES: usize = 64 * 1024;
/// Extra lines the log may grow past [`WIRELOG_CAP`] before it is compacted,
/// so a full log is not rewritten on every single message.
const WIRELOG_COMPACT_SLACK: usize = 64;
/// Minimum gap between two history replays across all requesters/rooms.
const REPLAY_GLOBAL_THROTTLE: Duration = Duration::from_secs(1);
/// Signature verifications per transport node: burst, refill per minute.
const NODE_VERIFY_BURST: f64 = 600.0;
const NODE_VERIFY_PER_MIN: f64 = 120.0;
/// Stored wires per signed `fromId`: burst, refill per minute.
const FROM_ID_BURST: f64 = 60.0;
const FROM_ID_PER_MIN: f64 = 20.0;
/// Stored wires overall: burst (a full catch-up replay), refill per minute.
const GLOBAL_STORE_BURST: f64 = 600.0;
const GLOBAL_STORE_PER_MIN: f64 = 300.0;
/// Bucket-map size beyond which idle (full) buckets are pruned.
const MAX_TRACKED_KEYS: usize = 4096;
/// Most bytes of stored wires sent in reply to one history request (newest
/// entries win); the log itself can hold 600 x 64 KiB.
const REPLAY_BYTE_BUDGET: usize = 4 * 1024 * 1024;
/// Replay-throttle entries older than this are pruned once the map grows.
const REPLAY_THROTTLE_PRUNE_AFTER: Duration = Duration::from_secs(60);
/// `chat.log` resolves at most this many (newest) post bodies per call.
const MAX_BODY_RESOLVES: usize = 50;
/// Per-CID timeout and size cap for resolving a post body.
const BODY_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY_BYTES: usize = 256 * 1024;
const SEND_RETRY_ATTEMPTS: u32 = 3;
const SEND_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Token-bucket rate limiter keyed by string (`""` for a global bucket).
struct RateLimiter {
    burst: f64,
    per_sec: f64,
    buckets: HashMap<String, (f64, Instant)>,
}

impl RateLimiter {
    fn new(burst: f64, per_minute: f64) -> Self {
        Self {
            burst,
            per_sec: per_minute / 60.0,
            buckets: HashMap::new(),
        }
    }

    /// Takes one token for `key`; false when the bucket is empty.
    fn allow(&mut self, key: &str, now: Instant) -> bool {
        let (burst, per_sec) = (self.burst, self.per_sec);
        if self.buckets.len() >= MAX_TRACKED_KEYS && !self.buckets.contains_key(key) {
            self.buckets.retain(|_, (tokens, last)| {
                *tokens + now.saturating_duration_since(*last).as_secs_f64() * per_sec < burst
            });
        }
        let entry = self.buckets.entry(key.to_string()).or_insert((burst, now));
        let elapsed = now.saturating_duration_since(entry.1).as_secs_f64();
        entry.0 = (entry.0 + elapsed * per_sec).min(burst);
        entry.1 = now;
        if entry.0 >= 1.0 {
            entry.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Inbound-wire abuse limits (see the `MAX_*` / `*_BURST` constants).
struct WireLimits {
    node_verify: RateLimiter,
    from_id: RateLimiter,
    global_store: RateLimiter,
    last_replay: Option<Instant>,
}

impl WireLimits {
    fn new() -> Self {
        Self {
            node_verify: RateLimiter::new(NODE_VERIFY_BURST, NODE_VERIFY_PER_MIN),
            from_id: RateLimiter::new(FROM_ID_BURST, FROM_ID_PER_MIN),
            global_store: RateLimiter::new(GLOBAL_STORE_BURST, GLOBAL_STORE_PER_MIN),
            last_replay: None,
        }
    }
}

/// In-memory index of one room's wirelog: the stored wire ids in file order
/// (oldest first) plus a set for O(1) dedupe.
#[derive(Default)]
struct RoomIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl RoomIds {
    fn from_lines(lines: &[Vec<u8>]) -> Self {
        let mut ids = Self::default();
        for id in lines.iter().filter_map(|line| line_id(line)) {
            ids.push(id);
        }
        ids
    }

    fn push(&mut self, id: String) {
        if self.set.insert(id.clone()) {
            self.order.push_back(id);
        }
    }
}

/// Lazily-initialized relay state, `None` when unconfigured
/// (`chat_relay.enabled = false`, or `chat_relay.rooms` empty).
static SERVICE: OnceCell<Option<Arc<ChatRelayService>>> = OnceCell::const_new();

pub struct ChatRelayService {
    /// This node's mistlib id, used only to recognize (and ignore) our own
    /// broadcast `tc-chat:history-request` echo.
    node_id: String,
    /// Rooms actually joined: the subset of `config.chat_relay.rooms` that
    /// passed [`is_valid_room_id`] and joined successfully.
    rooms: Vec<String>,
    /// `<data_dir>/relay`; each room gets its own `<room>/wirelog.jsonl`.
    data_dir: PathBuf,
    /// Guards wirelog file read-modify-write sequences so concurrent IPC
    /// requests and inbound-wire appends never race on the same file. The
    /// guarded map indexes each room's stored wire ids (loaded lazily) so
    /// persisting a wire never re-reads or re-parses the whole log.
    wirelog_lock: Mutex<HashMap<String, RoomIds>>,
    /// Abuse limits for inbound wires and history replays.
    limits: std::sync::Mutex<WireLimits>,
    /// Per-`(room, requester)` last-replay time (see [`REPLAY_THROTTLE`]).
    replay_throttle: std::sync::Mutex<HashMap<(String, String), Instant>>,
    /// Handle to the daemon's own tokio runtime, captured so the (plain,
    /// non-async) room-handler callback -- invoked from mistlib's own
    /// dispatch thread, not ours -- can spawn async work back onto it. Same
    /// reason `crate::ai`'s and `crate::tunnel`'s services capture one.
    runtime: tokio::runtime::Handle,
}

/// Get the chat relay service, starting it (room joins, handler
/// registration, catch-up history request) on first call. Returns `None`
/// when unconfigured; callers should treat that as "relay disabled", not an
/// error.
async fn ensure_started(state: &Arc<AppState>) -> Result<Option<Arc<ChatRelayService>>> {
    let service = SERVICE
        .get_or_try_init(|| async { init_service(state).await })
        .await?;
    Ok(service.clone())
}

/// Starts the relay in the background if configured, so it is already
/// running for the whole daemon lifetime instead of only springing to life
/// on the first `chat.*` IPC call -- the point of the feature is
/// receiving tc-chat traffic while nobody is asking. A fast no-op when
/// unconfigured. Mirrors `crate::update::spawn_auto_update`'s "spawn once at
/// daemon start, check my own config" shape.
pub fn spawn_background(state: Arc<AppState>) {
    tokio::spawn(async move {
        if let Err(err) = ensure_started(&state).await {
            warn!(%err, "chat relay: failed to start");
        }
    });
}

async fn init_service(state: &Arc<AppState>) -> Result<Option<Arc<ChatRelayService>>> {
    let cfg = state.config().chat_relay;
    if !cfg.enabled || cfg.rooms.is_empty() {
        return Ok(None);
    }

    let identity = crate::identity::current(state)
        .await
        .context("chat relay: loading identity")?;
    let node_id = identity.node_id();

    let data_dir = crate::config::data_dir()
        .context("chat relay: resolving data dir")?
        .join("relay");
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("chat relay: creating {}", data_dir.display()))?;

    let mut rooms = Vec::new();
    for room in &cfg.rooms {
        if !is_valid_room_id(room) {
            warn!(
                room,
                "chat relay: skipping invalid room id (expected 1-64 chars of [A-Za-z0-9_-])"
            );
            continue;
        }
        match crate::net::ensure_started(state, RoomUse::ChatRelay, room.clone()).await {
            Ok(_) => rooms.push(room.clone()),
            Err(err) => warn!(%err, room, "chat relay: failed to join room"),
        }
    }
    if rooms.is_empty() {
        return Ok(None);
    }

    let service = Arc::new(ChatRelayService {
        node_id,
        rooms: rooms.clone(),
        data_dir,
        wirelog_lock: Mutex::new(HashMap::new()),
        limits: std::sync::Mutex::new(WireLimits::new()),
        replay_throttle: std::sync::Mutex::new(HashMap::new()),
        runtime: tokio::runtime::Handle::current(),
    });

    register_handler(service.clone());

    // Catch up on anything missed while this daemon was offline: broadcast a
    // history-request into each room, mirroring tc-chat's own
    // `useHistorySync` -- any peer present (a tc-chat tab, or another mistl
    // relay) will unicast-replay its stored wires back to us.
    for room in &rooms {
        let service = service.clone();
        let room = room.clone();
        tokio::spawn(async move {
            tokio::time::sleep(HISTORY_REQUEST_DELAY).await;
            request_history(&service, &room).await;
        });
    }

    Ok(Some(service))
}

fn register_handler(service: Arc<ChatRelayService>) {
    let rooms: HashSet<String> = service.rooms.iter().cloned().collect();
    crate::net::register_room_handler(move |event_type, room_id, from_id, data| {
        if event_type != crate::net::EVENT_RAW {
            return;
        }
        if !rooms.contains(room_id) {
            return; // some other joined room (ai/stream/tunnel, or a
            // tc-chat room this daemon isn't configured to relay)
        }
        if data.len() > MAX_WIRE_BYTES {
            return; // oversized: never parse, verify or persist
        }
        let Ok(value) = serde_json::from_slice::<Value>(data) else {
            return; // not JSON (or truncated); not ours
        };
        let wire_type = match value.get("type").and_then(Value::as_str) {
            Some(t) if t.starts_with("tc-chat:") => t.to_string(),
            _ => return, // not tc-chat's protocol
        };

        let room = room_id.to_string();
        let from = from_id.to_string();
        let raw = data.to_vec();
        let service = service.clone();
        let rt = service.runtime.clone();
        rt.spawn(async move {
            if let Err(err) = handle_wire(&service, &room, &from, &wire_type, raw, value).await {
                warn!(%err, room, from, wire_type, "chat relay: error handling wire");
            }
        });
    });
}

async fn handle_wire(
    service: &Arc<ChatRelayService>,
    room: &str,
    from_node: &str,
    wire_type: &str,
    raw: Vec<u8>,
    value: Value,
) -> Result<()> {
    if raw.len() > MAX_WIRE_BYTES {
        return Ok(());
    }
    if wire_type == WIRE_HISTORY_REQUEST {
        let Value::Object(obj) = value else {
            return Ok(());
        };
        return handle_history_request(service, room, from_node, &obj).await;
    }

    if !matches!(
        wire_type,
        WIRE_POST | WIRE_REACTION | WIRE_POST_EDIT | WIRE_POST_DELETE
    ) {
        return Ok(()); // some other/future tc-chat:* wire type; ignore rather than guess
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let Some(wire) = ChatWire::read(&raw, &value, room, now_ms) else {
        debug!(
            room,
            from = from_node,
            wire_type,
            "chat relay: dropping a malformed wire or one signed for another room"
        );
        return Ok(());
    };
    let Some(id) = wire.str("id") else {
        return Ok(());
    };

    // Already stored (live delivery overlapping a replay): nothing to verify.
    if wire_known(service, room, id).await? {
        return Ok(());
    }

    let verify_allowed = service
        .limits
        .lock()
        .expect("chat relay limits poisoned")
        .node_verify
        .allow(from_node, Instant::now());
    if !verify_allowed {
        debug!(
            room,
            from = from_node,
            "chat relay: peer over verify rate limit; dropping wire"
        );
        return Ok(());
    }

    if !wire.verify() {
        warn!(
            id,
            room,
            from = from_node,
            "chat relay: dropping tc-chat wire with an invalid signature"
        );
        return Ok(());
    }

    // The signed `fromId` remains the rate key even for a delegation: each
    // bucket is bound to the leaf key that actually signed the wire.
    let from_id = wire.str("fromId").unwrap_or_default();
    {
        let mut limits = service.limits.lock().expect("chat relay limits poisoned");
        let now = Instant::now();
        if !limits.from_id.allow(from_id, now) || !limits.global_store.allow("", now) {
            debug!(
                room,
                from_id, "chat relay: wire rate limit hit; dropping wire"
            );
            return Ok(());
        }
    }

    persist_wire(service, room, id, &raw).await
}

/// Verifies a v1 wire: `obj.signature` against every other field, keyed by
/// `obj.fromId`. Mirrors tc-chat's `verifyWire` -- untrusted peer input, so
/// this must reject anything malformed rather than panic.
fn verify_wire(obj: &Map<String, Value>) -> bool {
    let Some(from_id) = obj.get("fromId").and_then(Value::as_str) else {
        return false;
    };
    let Some(signature) = obj.get("signature").and_then(Value::as_str) else {
        return false;
    };
    let payload = crate::wiresign::signing_payload(obj);
    let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(signature) else {
        return false;
    };
    crate::identity::verify(from_id, payload.as_bytes(), &sig_bytes).unwrap_or(false)
}

async fn handle_history_request(
    service: &Arc<ChatRelayService>,
    room: &str,
    from_node: &str,
    obj: &Map<String, Value>,
) -> Result<()> {
    if from_node == service.node_id {
        return Ok(()); // our own broadcast echoing back
    }
    let Some(requested_room) = obj.get("roomId").and_then(Value::as_str) else {
        return Ok(());
    };
    if requested_room != room {
        return Ok(()); // a request naming a different room than the swarm it arrived on
    }

    {
        let mut throttle = service
            .replay_throttle
            .lock()
            .expect("chat relay replay throttle poisoned");
        let now = Instant::now();
        let key = (room.to_string(), from_node.to_string());
        if let Some(&last) = throttle.get(&key)
            && now.duration_since(last) < REPLAY_THROTTLE
        {
            return Ok(());
        }
        let mut limits = service.limits.lock().expect("chat relay limits poisoned");
        if limits
            .last_replay
            .is_some_and(|last| now.duration_since(last) < REPLAY_GLOBAL_THROTTLE)
        {
            return Ok(());
        }
        limits.last_replay = Some(now);
        throttle.insert(key, now);
        // Never pruned before: drop stale entries so it stays bounded.
        if throttle.len() > 256 {
            throttle.retain(|_, last| now.duration_since(*last) < REPLAY_THROTTLE_PRUNE_AFTER);
        }
    }

    // Read off the async runtime and without the log lock: rewrites are
    // atomic renames and appends are single writes, so at worst the final
    // line is torn -- which the JSON check below drops.
    let path = wirelog_path(&service.data_dir, room);
    let lines = tokio::task::spawn_blocking(move || read_wirelog_lines(&path))
        .await
        .context("wirelog read task failed")??;
    let skip = lines.len().saturating_sub(WIRELOG_CAP);
    // Newest-first within a byte budget, then replayed oldest-first.
    let mut budget = REPLAY_BYTE_BUDGET;
    let mut selected: Vec<Vec<u8>> = Vec::new();
    for line in lines.into_iter().skip(skip).rev() {
        if line_id(&line).is_none() {
            continue;
        }
        if line.len() > budget {
            break;
        }
        budget -= line.len();
        selected.push(line);
    }
    selected.reverse();
    for line in selected {
        // Best-effort, matching tc-chat's own fire-and-forget replay: one
        // failed unicast shouldn't abort the rest of the log.
        if let Err(err) = crate::net::send_direct(room, from_node, line).await {
            debug!(%err, room, to = from_node, "chat relay: history replay send failed");
        }
    }
    Ok(())
}

/// Broadcasts this relay's own catch-up `tc-chat:history-request` into
/// `room`, retrying transient failures (see the module doc's mistlib
/// gotchas section) a few times before giving up quietly.
async fn request_history(service: &Arc<ChatRelayService>, room: &str) {
    let _ = service; // reserved for future per-service bookkeeping (e.g. metrics)
    let wire = json!({
        "type": WIRE_HISTORY_REQUEST,
        "id": random_id(),
        "roomId": room,
    });
    let Ok(bytes) = serde_json::to_vec(&wire) else {
        return;
    };
    for attempt in 1..=SEND_RETRY_ATTEMPTS {
        match crate::net::send_broadcast(room, bytes.clone()).await {
            Ok(()) => return,
            Err(err) if attempt < SEND_RETRY_ATTEMPTS => {
                debug!(%err, room, attempt, "chat relay: history request broadcast failed; retrying");
                tokio::time::sleep(SEND_RETRY_DELAY).await;
            }
            Err(err) => warn!(%err, room, "chat relay: history request broadcast failed"),
        }
    }
}

/// True if `room` matches tc-chat's own room id shape
/// (`^[A-Za-z0-9_-]{1,64}$`), which this module also relies on to be safe to
/// use directly as a filesystem directory name.
fn is_valid_room_id(room: &str) -> bool {
    !room.is_empty()
        && room.len() <= 64
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn wirelog_path(data_dir: &Path, room: &str) -> PathBuf {
    data_dir.join(room).join("wirelog.jsonl")
}

/// Reads `path`'s lines (one raw wire's original JSON bytes each), oldest
/// first. A missing file reads as empty.
fn read_wirelog_lines(path: &Path) -> Result<Vec<Vec<u8>>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| line.to_vec())
        .collect())
}

/// Overwrites `path` with `lines`, one per line. Atomic-ish: temp file in the
/// same directory then rename over the target, so a crash mid-write can never
/// leave a truncated log.
fn write_wirelog_lines(path: &Path, lines: &[Vec<u8>]) -> Result<()> {
    let mut body = Vec::new();
    for line in lines {
        body.extend_from_slice(line);
        body.push(b'\n');
    }
    crate::statefile::write_private(path, &body)
        .with_context(|| format!("writing {}", path.display()))
}

fn line_id(line: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<Value>(line).ok()?;
    post::wire_id(&value).map(str::to_string)
}

/// Appends `raw` (the exact bytes received off the wire) to `room`'s log,
/// deduplicated by wire `id` and capped at [`WIRELOG_CAP`] most-recent
/// entries (oldest dropped first). A no-op if `id` is already present --
/// live delivery and a later replay of the same wire are expected to
/// overlap.
async fn persist_wire(
    service: &Arc<ChatRelayService>,
    room: &str,
    id: &str,
    raw: &[u8],
) -> Result<()> {
    if raw.contains(&b'\n') {
        // Every wire this module relays is compact single-line JSON (as
        // produced by `JSON.stringify`/`serde_json::to_vec`, never
        // pretty-printed), so a literal embedded newline would corrupt the
        // JSONL log; refuse rather than silently splitting a line.
        warn!(
            room,
            id, "chat relay: refusing to persist a wire containing a raw newline byte"
        );
        return Ok(());
    }
    let mut guard = service.wirelog_lock.lock().await;
    let path = wirelog_path(&service.data_dir, room);
    let ids = room_ids(&mut guard, &path, room)?;
    if ids.set.contains(id) {
        return Ok(());
    }

    let dir = path
        .parent()
        .context("wirelog path has no parent directory")?;
    crate::statefile::create_private_dir(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let mut line = raw.to_vec();
    line.push(b'\n');
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        // Append-style log: created 0600 up front (never briefly
        // world-readable) instead of rewritten atomically per message.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.write_all(&line)
            .with_context(|| format!("appending to {}", path.display()))?;
    }
    ids.push(id.to_string());

    if ids.order.len() > WIRELOG_CAP + WIRELOG_COMPACT_SLACK {
        let mut lines = read_wirelog_lines(&path)?;
        let excess = lines.len().saturating_sub(WIRELOG_CAP);
        lines.drain(0..excess);
        write_wirelog_lines(&path, &lines)?;
        *ids = RoomIds::from_lines(&lines);
    }
    Ok(())
}

/// The room's in-memory id index, loading it from the log on first use.
fn room_ids<'a>(
    map: &'a mut HashMap<String, RoomIds>,
    path: &Path,
    room: &str,
) -> Result<&'a mut RoomIds> {
    if !map.contains_key(room) {
        let lines = read_wirelog_lines(path)?;
        map.insert(room.to_string(), RoomIds::from_lines(&lines));
    }
    Ok(map.get_mut(room).expect("just inserted"))
}

/// Whether wire `id` is already stored for `room`.
async fn wire_known(service: &Arc<ChatRelayService>, room: &str, id: &str) -> Result<bool> {
    let mut guard = service.wirelog_lock.lock().await;
    let path = wirelog_path(&service.data_dir, room);
    Ok(room_ids(&mut guard, &path, room)?.set.contains(id))
}

/// Backs `chat.rooms`: configured rooms plus whether each is
/// currently joined.
async fn rooms_status(state: &Arc<AppState>) -> Result<Value> {
    let cfg = state.config().chat_relay;
    let service = ensure_started(state).await?;
    let joined: Vec<String> = service
        .as_ref()
        .map(|s| s.rooms.clone())
        .unwrap_or_default();
    let items: Vec<Value> = cfg
        .rooms
        .iter()
        .map(|room| {
            let mut value = json!({ "room": room, "joined": joined.contains(room) });
            crate::net::add_join_state(&mut value, room);
            value
        })
        .collect();
    Ok(json!({ "enabled": cfg.enabled, "rooms": items }))
}

/// Backs `chat.log`: recently relayed posts/reactions/edits/deletes
/// for `room`, oldest first (newest last). `limit` caps how many are
/// returned, taken from the tail of the stored log. Display sender identities
/// are resolved at read time without changing the persisted signed wires.
async fn chat_log(state: &Arc<AppState>, room: &str, limit: usize) -> Result<Value> {
    let service = ensure_started(state).await?.context(
        "chat relay is not enabled (set chat_relay.enabled = true and chat_relay.rooms, then restart the daemon)",
    )?;
    if !service.rooms.iter().any(|r| r == room) {
        bail!("room {room:?} is not a configured/joined chat relay room");
    }

    let lines = {
        let _guard = service.wirelog_lock.lock().await;
        read_wirelog_lines(&wirelog_path(&service.data_dir, room))?
    };
    let limit = limit.clamp(1, WIRELOG_CAP);
    let tail: Vec<&Vec<u8>> = lines.iter().rev().take(limit).collect();

    let mut items = Vec::with_capacity(tail.len());
    let total = tail.len();
    for (index, line) in tail.into_iter().rev().enumerate() {
        if let Ok(value) = serde_json::from_slice::<Value>(line) {
            // Only the newest MAX_BODY_RESOLVES entries get a network fetch.
            let resolve = index + MAX_BODY_RESOLVES >= total;
            items.push(describe_entry(value, resolve).await);
        }
    }
    Ok(json!(items))
}

/// Builds one `chat.log` display item from a stored wire.
async fn describe_entry(value: Value, resolve: bool) -> Value {
    let Some(wire) = ChatWire::stored(&value) else {
        return json!({});
    };
    let sender = wire.sender();
    let obj = wire.fields;
    let str_field = |key: &str| obj.get(key).and_then(Value::as_str).map(|s| s.to_string());
    let wire_type = str_field("type").unwrap_or_default();

    let mut item = json!({
        "type": wire_type,
        "id": str_field("id"),
        "fromId": str_field("fromId"),
        "senderId": sender.as_ref().map(|sender| sender.id.as_str()),
        "delegated": sender.as_ref().is_some_and(|sender| sender.delegated()),
        "fromName": str_field("fromName"),
        "timestamp": obj.get("timestamp").cloned().unwrap_or(Value::Null),
        // Only signature-verified wires are ever persisted (see
        // `handle_wire`), so anything read back from the log is verified.
        "verified": true,
    });
    if sender
        .as_ref()
        .is_some_and(|sender| sender.legacy_delegation)
    {
        // Old delegation: shown as the signing key, not verified as its root.
        item["legacy_delegation"] = json!(true);
    }
    if let Some(root) = sender.and_then(|sender| sender.root) {
        item["root"] = json!(root);
    }

    match wire_type.as_str() {
        WIRE_POST => {
            item["surface"] = json!(str_field("surface"));
            item["kind"] = json!(str_field("kind"));
            item["cid"] = json!(str_field("cid"));
            item["mimeType"] = json!(str_field("mimeType"));
            item["fileName"] = json!(str_field("fileName"));
            item["fileSize"] = obj.get("fileSize").cloned().unwrap_or(Value::Null);
            if resolve
                && matches!(
                    str_field("kind").as_deref(),
                    Some("text") | Some("project") | Some("event")
                )
                && let Some(cid) = str_field("cid")
            {
                item["text"] = resolve_body_text(&cid).await;
            }
        }
        WIRE_REACTION => {
            item["targetId"] = json!(str_field("targetId"));
            item["emoji"] = json!(str_field("emoji"));
            item["op"] = json!(str_field("op"));
        }
        WIRE_POST_EDIT | WIRE_POST_DELETE => {
            item["surface"] = json!(str_field("surface"));
            item["targetId"] = json!(str_field("targetId"));
        }
        _ => {}
    }

    item
}

/// Best-effort resolution of a structured post's JSON body (title/text) via
/// mistlib's shared, room-replicated content store
/// (`mistlib::app::storage_get` -- distinct from [`crate::storage`], mistl's
/// own local block store; see the module doc). Returns `Value::Null` on any
/// failure (peer offline, block not yet replicated, malformed body, ...), in
/// which case `chat.log` still returns the wire's metadata, just
/// without resolved text.
async fn resolve_body_text(cid: &str) -> Value {
    let cid = cid.to_string();
    // mistlib's sync storage_get block_ons its internal runtime, which
    // panics on a tokio worker thread -- run it on a blocking thread, the
    // same pattern `crate::net::start_engine` uses for other mistlib calls.
    let fetch = tokio::task::spawn_blocking(move || mistlib::app::storage_get(&cid));
    let bytes = match tokio::time::timeout(BODY_FETCH_TIMEOUT, fetch).await {
        Ok(Ok(Ok(bytes))) if bytes.len() <= MAX_BODY_BYTES => bytes,
        _ => return Value::Null,
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return Value::Null;
    };
    body.get("text")
        .cloned()
        .filter(|v| !v.is_null())
        .or_else(|| body.get("title").cloned())
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::RngCore;
    use rand::rngs::OsRng;

    /// Fresh Ed25519 keypair plus its `did:key:z...` string, using the same
    /// derivation as `crate::identity` (multicodec `0xed 0x01` + base58btc)
    /// so `crate::identity::verify` accepts signatures made with it.
    fn test_did_and_signer() -> (String, SigningKey) {
        let signing_key = SigningKey::generate(&mut OsRng);
        let pubkey = signing_key.verifying_key().to_bytes();
        let mut bytes = vec![0xed, 0x01];
        bytes.extend_from_slice(&pubkey);
        let did = format!("did:key:z{}", bs58::encode(bytes).into_string());
        (did, signing_key)
    }

    /// Signs `fields` (everything except `signature`) the way tc-chat's
    /// `signWireFields` does, returning the exact wire bytes a peer would
    /// send.
    fn sign_wire(signing_key: &SigningKey, mut fields: Map<String, Value>) -> Vec<u8> {
        let payload = crate::wiresign::stable_stringify(&Value::Object(fields.clone()));
        let signature = signing_key.sign(payload.as_bytes());
        fields.insert(
            "signature".to_string(),
            json!(URL_SAFE_NO_PAD.encode(signature.to_bytes())),
        );
        serde_json::to_vec(&Value::Object(fields)).expect("wire always serializes")
    }

    fn sample_post_fields(did: &str) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("type".into(), json!(WIRE_POST));
        fields.insert("surface".into(), json!("chat"));
        fields.insert("id".into(), json!("wire-1"));
        fields.insert("parentId".into(), Value::Null);
        fields.insert("fromId".into(), json!(did));
        fields.insert("fromName".into(), json!("tester"));
        fields.insert("timestamp".into(), json!(1_234_567u64));
        fields.insert("kind".into(), json!("text"));
        fields.insert("cid".into(), json!("bafy-test"));
        fields
    }

    fn signed_delegation(
        root: &crate::identity::Identity,
        leaf: &str,
        issued: chrono::DateTime<chrono::Utc>,
    ) -> Value {
        let mut delegation = json!({
            "v": 1,
            "root": root.did(),
            "leaf": leaf,
            "iat": issued.to_rfc3339(),
            "exp": (issued + chrono::Duration::days(1)).to_rfc3339(),
        });
        let payload = crate::wiresign::stable_stringify(&delegation);
        delegation["sig"] = json!(URL_SAFE_NO_PAD.encode(root.sign(payload.as_bytes())));
        delegation
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let mut suffix_bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut suffix_bytes);
        let suffix: String = suffix_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!(
            "mistl-chat-relay-test-{name}-{}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_service(data_dir: PathBuf, rooms: Vec<String>) -> Arc<ChatRelayService> {
        Arc::new(ChatRelayService {
            node_id: "test-local-node".into(),
            rooms,
            data_dir,
            wirelog_lock: Mutex::new(HashMap::new()),
            limits: std::sync::Mutex::new(WireLimits::new()),
            replay_throttle: std::sync::Mutex::new(HashMap::new()),
            runtime: tokio::runtime::Handle::current(),
        })
    }

    #[test]
    fn verify_wire_accepts_a_validly_signed_post_and_rejects_tampering() {
        let (did, signing_key) = test_did_and_signer();
        let raw = sign_wire(&signing_key, sample_post_fields(&did));
        let Value::Object(signed) = serde_json::from_slice::<Value>(&raw).unwrap() else {
            panic!("wire must decode to an object")
        };
        assert!(verify_wire(&signed));

        let mut tampered = signed.clone();
        tampered.insert("cid".into(), json!("bafy-different"));
        assert!(
            !verify_wire(&tampered),
            "tampering with a signed field must invalidate the signature"
        );

        let mut wrong_signer = signed;
        let (other_did, _other_key) = test_did_and_signer();
        wrong_signer.insert("fromId".into(), json!(other_did));
        assert!(
            !verify_wire(&wrong_signer),
            "signature must not verify against a different DID"
        );
    }

    #[test]
    fn verify_wire_rejects_missing_signature_or_from_id() {
        let mut fields = sample_post_fields("did:key:zNotUsed");
        assert!(
            !verify_wire(&fields),
            "no signature field at all must be rejected"
        );

        fields.insert("signature".into(), json!("not-base64url!!"));
        assert!(
            !verify_wire(&fields),
            "malformed base64url signature must be rejected, not panic"
        );
    }

    #[tokio::test]
    async fn post_wire_round_trips_parse_verify_persist_replay_byte_identical() {
        let (did, signing_key) = test_did_and_signer();
        let raw = sign_wire(&signing_key, sample_post_fields(&did));
        let value: Value = serde_json::from_slice(&raw).unwrap();

        let dir = scratch_dir("roundtrip");
        let service = test_service(dir.clone(), vec!["room-a".into()]);

        handle_wire(
            &service,
            "room-a",
            "peer-node",
            WIRE_POST,
            raw.clone(),
            value,
        )
        .await
        .expect("handling a validly-signed post must succeed");

        let lines = read_wirelog_lines(&wirelog_path(&service.data_dir, "room-a")).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0], raw,
            "replayed bytes must be byte-identical to the original wire"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stored_wires_resolve_delegation_for_log_without_changing_bytes() {
        let root = crate::identity::for_test();
        let (leaf, signing_key) = test_did_and_signer();
        let (other_leaf, _) = test_did_and_signer();
        let now = chrono::Utc::now();
        let valid = signed_delegation(&root, &leaf, now);
        let expired = signed_delegation(&root, &leaf, now - chrono::Duration::days(3));
        let foreign = signed_delegation(&root, &other_leaf, now);
        let mut invalid = valid.clone();
        invalid["sig"] = json!("not-a-signature");
        let dir = scratch_dir("delegated-log");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let mut originals = Vec::new();

        for (id, delegation) in [
            ("valid", Some(valid)),
            ("expired", Some(expired)),
            ("foreign", Some(foreign)),
            ("invalid", Some(invalid)),
            ("plain", None),
        ] {
            let mut fields = sample_post_fields(&leaf);
            fields.insert("id".into(), json!(id));
            if let Some(delegation) = delegation {
                fields.insert("delegation".into(), delegation);
            }
            let raw = sign_wire(&signing_key, fields);
            let value = serde_json::from_slice(&raw).unwrap();
            handle_wire(&service, "room-a", "peer", WIRE_POST, raw.clone(), value)
                .await
                .unwrap();
            originals.push(raw);
        }

        let lines = read_wirelog_lines(&wirelog_path(&service.data_dir, "room-a")).unwrap();
        assert_eq!(
            lines, originals,
            "the wirelog must preserve the signed bytes"
        );
        for (index, line) in lines.iter().enumerate() {
            let item = describe_entry(serde_json::from_slice(line).unwrap(), false).await;
            assert_eq!(item["fromId"], leaf);
            assert_eq!(item["delegated"], false);
            assert_eq!(item["legacy_delegation"] == true, index == 0);
            assert_eq!(item["senderId"], leaf);
            assert!(item.get("root").is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handle_wire_drops_an_invalidly_signed_post_without_persisting_it() {
        let (did, signing_key) = test_did_and_signer();
        let mut raw = sign_wire(&signing_key, sample_post_fields(&did));
        // Flip a byte inside the JSON text body (not the signature field) so
        // the signature no longer matches.
        let idx = raw.windows(5).position(|w| w == b"bafy-").unwrap() + 5;
        raw[idx] = b'X';
        let value: Value = serde_json::from_slice(&raw).unwrap();

        let dir = scratch_dir("invalid-sig");
        let service = test_service(dir.clone(), vec!["room-a".into()]);

        handle_wire(&service, "room-a", "peer-node", WIRE_POST, raw, value)
            .await
            .unwrap();

        let lines = read_wirelog_lines(&wirelog_path(&service.data_dir, "room-a")).unwrap();
        assert!(
            lines.is_empty(),
            "an invalidly-signed wire must never be persisted"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v2 wires (post, reaction, edit, delete) for `room-a`, signed by the
    /// published `@tik-choco/mistseed` 0.4.1 `signEnvelope` with a dummy seed.
    fn v2_wires() -> Vec<Vec<u8>> {
        include_str!("fixtures/v2-wires.jsonl")
            .lines()
            .map(|line| line.as_bytes().to_vec())
            .collect()
    }

    /// Handles `raw` as if it arrived in `room`.
    async fn receive(service: &Arc<ChatRelayService>, room: &str, raw: &[u8]) {
        let value: Value = serde_json::from_slice(raw).unwrap();
        let wire_type = value["type"].as_str().unwrap().to_string();
        handle_wire(service, room, "peer", &wire_type, raw.to_vec(), value)
            .await
            .unwrap();
    }

    fn stored(service: &ChatRelayService, room: &str) -> Vec<Vec<u8>> {
        read_wirelog_lines(&wirelog_path(&service.data_dir, room)).unwrap()
    }

    fn v2_post(identity: &crate::identity::Identity) -> Value {
        json!({
            "v": 2,
            "kind": "record",
            "type": WIRE_POST,
            "fromId": identity.did(),
            "personId": identity.did(),
            "ts": chrono::Utc::now().timestamp_millis(),
            "collection": "tc-chat:room:room-a",
            "recordId": "v2-1",
            "rev": 1,
            "op": "put",
            "body": {"surface": "chat", "kind": "text", "cid": "bafy-dummy"},
        })
    }

    #[tokio::test]
    async fn v2_wires_are_stored_verbatim_once_and_only_in_their_own_room() {
        let dir = scratch_dir("v2-room");
        let rooms = vec!["room-a".into(), "room-b".into()];
        let service = test_service(dir.clone(), rooms.clone());
        let wires = v2_wires();
        for raw in &wires {
            receive(&service, "room-b", raw).await;
            receive(&service, "room-a", raw).await;
            receive(&service, "room-a", raw).await;
        }
        assert!(stored(&service, "room-b").is_empty());
        assert_eq!(stored(&service, "room-a"), wires);

        // Replays skip lines without an id, and a restart rebuilds the index.
        assert!(wires.iter().all(|line| line_id(line).is_some()));
        let restarted = test_service(dir.clone(), rooms);
        receive(&restarted, "room-a", &wires[0]).await;
        assert_eq!(stored(&restarted, "room-a"), wires);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v2_wires_appear_in_the_log_view_like_v1() {
        let mut items = Vec::new();
        for raw in v2_wires() {
            items.push(describe_entry(serde_json::from_slice(&raw).unwrap(), false).await);
        }
        assert_eq!(items[0]["id"], "v2-post");
        assert_eq!(items[0]["type"], WIRE_POST);
        assert_eq!(items[0]["timestamp"], 1_785_211_800_000_i64);
        assert_eq!(items[0]["fromName"], "例 🌱");
        assert_eq!(items[0]["cid"], "bafy-dummy");
        assert_eq!(items[0]["senderId"], items[0]["fromId"]);
        assert_eq!(items[0]["delegated"], false);
        assert_eq!(items[1]["op"], "add");
        assert_eq!(items[1]["emoji"], "👍");
        assert_eq!(items[2]["targetId"], "v2-post");
        assert_eq!(items[3]["targetId"], "v2-post");
    }

    #[tokio::test]
    async fn tampered_or_malformed_v2_wires_are_dropped() {
        use crate::signed_envelope::sign_for_test;
        let dir = scratch_dir("v2-bad");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let identity = crate::identity::for_test();
        let base = v2_post(&identity);

        // Changed after signing, including a move to this room.
        let mut other_room = base.clone();
        other_room["collection"] = json!("tc-chat:room:room-b");
        let moved = String::from_utf8(sign_for_test(other_room, &identity))
            .unwrap()
            .replace("room-b", "room-a");
        receive(&service, "room-a", moved.as_bytes()).await;
        let edited = String::from_utf8(sign_for_test(base.clone(), &identity))
            .unwrap()
            .replace("bafy-dummy", "bafy-other");
        receive(&service, "room-a", edited.as_bytes()).await;

        // Correctly signed, but not a valid tc-chat record.
        let far_ahead = chrono::Utc::now().timestamp_millis() + 600_000;
        for (path, value) in [
            ("/collection", json!("room-a")),
            ("/collection", json!("tc-chat:room:")),
            ("/rev", json!(2)),
            ("/op", json!("delete")),
            ("/kind", json!("peer")),
            ("/ts", json!(far_ahead)),
            ("/personId", json!(crate::identity::for_test().did())),
        ] {
            let mut envelope = base.clone();
            *envelope.pointer_mut(path).unwrap() = value;
            receive(&service, "room-a", &sign_for_test(envelope, &identity)).await;
        }
        for key in ["type", "id", "roomId", "fromId", "timestamp", "signature"] {
            let mut envelope = base.clone();
            envelope["body"][key] = json!("room-a");
            receive(&service, "room-a", &sign_for_test(envelope, &identity)).await;
        }
        // A duplicate key that an ordinary JSON parser would hide.
        let duplicate = String::from_utf8(sign_for_test(base.clone(), &identity))
            .unwrap()
            .replacen('{', r#"{"recordId":"other","#, 1);
        receive(&service, "room-a", duplicate.as_bytes()).await;
        assert!(stored(&service, "room-a").is_empty());

        receive(&service, "room-a", &sign_for_test(base, &identity)).await;
        assert_eq!(stored(&service, "room-a").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_wire_claiming_v2_is_never_accepted_under_the_v1_rules() {
        let dir = scratch_dir("v2-downgrade");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let (did, signing_key) = test_did_and_signer();
        for version in [json!(2), json!(2.0)] {
            // A valid v1 signature over a wire that also claims v2.
            let mut fields = sample_post_fields(&did);
            fields.insert("v".into(), version);
            fields.insert("recordId".into(), json!("wire-1"));
            receive(&service, "room-a", &sign_wire(&signing_key, fields)).await;
        }
        // A v2 record stripped of its version has no valid v1 signature.
        let mut stripped: Value = serde_json::from_slice(&v2_wires()[0]).unwrap();
        stripped.as_object_mut().unwrap().remove("v");
        stripped["id"] = json!("v2-post");
        receive(&service, "room-a", stripped.to_string().as_bytes()).await;
        assert!(stored(&service, "room-a").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v2_delegations_are_checked_at_the_signed_time() {
        use crate::signed_envelope::sign_for_test;
        let dir = scratch_dir("v2-delegation");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
        let issued = chrono::Utc::now() - chrono::Duration::days(30);
        let delegated = |id: &str, ts: chrono::DateTime<chrono::Utc>| {
            let mut envelope = v2_post(&leaf);
            envelope["recordId"] = json!(id);
            envelope["ts"] = json!(ts.timestamp_millis());
            envelope["personId"] = json!(root.did());
            envelope["delegation"] = signed_delegation(&root, leaf.did(), issued);
            sign_for_test(envelope, &leaf)
        };
        // Expired by now, but valid when the post was signed.
        let good = delegated("good", issued + chrono::Duration::hours(1));
        receive(&service, "room-a", &good).await;
        // Unlike v1, a bad delegation drops the wire instead of its root.
        let late = delegated("late", chrono::Utc::now());
        receive(&service, "room-a", &late).await;
        assert_eq!(stored(&service, "room-a"), std::slice::from_ref(&good));

        let item = describe_entry(serde_json::from_slice(&good).unwrap(), false).await;
        assert_eq!(item["fromId"], leaf.did());
        assert_eq!(item["senderId"], leaf.did());
        assert!(item.get("root").is_none());
        assert_eq!(item["delegated"], false);
        assert_eq!(item["legacy_delegation"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v1_wires_naming_another_room_are_dropped() {
        let dir = scratch_dir("v1-room");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let (did, signing_key) = test_did_and_signer();
        for (id, room) in [
            ("same", Some(json!("room-a"))),
            ("none", None),
            ("other", Some(json!("room-b"))),
            ("null", Some(Value::Null)),
        ] {
            let mut fields = sample_post_fields(&did);
            fields.insert("id".into(), json!(id));
            if let Some(room) = room {
                fields.insert("roomId".into(), room);
            }
            receive(&service, "room-a", &sign_wire(&signing_key, fields)).await;
        }
        let ids: Vec<_> = stored(&service, "room-a")
            .iter()
            .filter_map(|line| line_id(line))
            .collect();
        assert_eq!(ids, ["same", "none"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persist_wire_dedupes_by_id() {
        let dir = scratch_dir("dedupe");
        let service = test_service(dir.clone(), vec!["room-a".into()]);

        persist_wire(&service, "room-a", "same-id", br#"{"id":"same-id","n":1}"#)
            .await
            .unwrap();
        persist_wire(&service, "room-a", "same-id", br#"{"id":"same-id","n":1}"#)
            .await
            .unwrap();
        let lines = read_wirelog_lines(&wirelog_path(&service.data_dir, "room-a")).unwrap();
        assert_eq!(lines.len(), 1, "the same wire id must not be stored twice");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limiter_enforces_burst_and_refills() {
        let mut limiter = RateLimiter::new(3.0, 60.0); // 1 token / s
        let t0 = Instant::now();
        assert!(limiter.allow("a", t0));
        assert!(limiter.allow("a", t0));
        assert!(limiter.allow("a", t0));
        assert!(!limiter.allow("a", t0));
        assert!(limiter.allow("b", t0), "keys are independent");
        assert!(limiter.allow("a", t0 + Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn handle_wire_drops_oversized_wires_and_rate_limits_per_from_id() {
        let (did, signing_key) = test_did_and_signer();
        let dir = scratch_dir("limits");
        let service = test_service(dir.clone(), vec!["room-a".into()]);

        // Oversized: dropped before verification even if otherwise valid.
        let mut fields = sample_post_fields(&did);
        fields.insert("id".into(), json!("big"));
        fields.insert("pad".into(), json!("x".repeat(MAX_WIRE_BYTES)));
        let raw = sign_wire(&signing_key, fields);
        let value: Value = serde_json::from_slice(&raw).unwrap();
        handle_wire(&service, "room-a", "peer", WIRE_POST, raw, value)
            .await
            .unwrap();
        let path = wirelog_path(&service.data_dir, "room-a");
        assert!(read_wirelog_lines(&path).unwrap().is_empty());

        // Per-fromId bucket: only FROM_ID_BURST of many valid wires stored.
        let total = FROM_ID_BURST as usize + 10;
        for n in 0..total {
            let mut fields = sample_post_fields(&did);
            fields.insert("id".into(), json!(format!("w{n}")));
            let raw = sign_wire(&signing_key, fields);
            let value: Value = serde_json::from_slice(&raw).unwrap();
            handle_wire(&service, "room-a", "peer", WIRE_POST, raw, value)
                .await
                .unwrap();
        }
        assert_eq!(
            read_wirelog_lines(&path).unwrap().len(),
            FROM_ID_BURST as usize
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persist_wire_caps_the_log_after_compaction() {
        let dir = scratch_dir("cap");
        let service = test_service(dir.clone(), vec!["room-a".into()]);
        let total = WIRELOG_CAP + WIRELOG_COMPACT_SLACK + 5;
        for n in 0..total {
            let id = format!("id{n}");
            let raw = format!(r#"{{"id":"{id}"}}"#);
            persist_wire(&service, "room-a", &id, raw.as_bytes())
                .await
                .unwrap();
        }
        let lines = read_wirelog_lines(&wirelog_path(&service.data_dir, "room-a")).unwrap();
        assert!(lines.len() <= WIRELOG_CAP + WIRELOG_COMPACT_SLACK);
        assert!(lines.len() >= WIRELOG_CAP);
        assert_eq!(
            line_id(lines.last().unwrap()).unwrap(),
            format!("id{}", total - 1)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_valid_room_id_matches_tc_chats_room_id_shape() {
        assert!(is_valid_room_id("tc-chat-room_1"));
        assert!(is_valid_room_id("a"));
        assert!(!is_valid_room_id(""));
        assert!(!is_valid_room_id(&"a".repeat(65)));
        assert!(!is_valid_room_id("has a space"));
        assert!(!is_valid_room_id("../etc/passwd"));
    }
}
